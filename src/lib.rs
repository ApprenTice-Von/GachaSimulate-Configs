use std::{
    collections::HashMap,
    fmt::Write as _,
    fs::{self, File},
    io::{Cursor, Read, Write},
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicU64, Ordering},
};

pub use gachasimulate_config::{
    read_repository_index, validate_config_files, validate_config_package, BatchValidationError,
    ConfigManifest, ConfigPackageBytes, ConfigRepositoryEntry, ConfigRepositoryIndex,
    ConfigTermination, RepositoryError, TerminationSource, CONFIG_FILE, CONFIG_PACKAGE_FILE_LIMIT,
    CONFIG_PACKAGE_FILE_SIZE_LIMIT, CONFIG_REPOSITORY_FORMAT_VERSION, MANIFEST_FILE,
    REPOSITORY_CONFIG_LIMIT, REPOSITORY_INDEX_TEXT_LIMIT,
};
use sha2::{Digest, Sha256};
use zip::{write::SimpleFileOptions, CompressionMethod, DateTime, System, ZipWriter};

pub const CONFIG_PACKAGE_ARCHIVE_LIMIT: usize = 8 * 1024 * 1024;
const ZIP_UNIX_FILE_MODE: u32 = 0o100644;

static STAGE_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Copy)]
pub struct RepositoryLimits {
    pub config_limit: usize,
    pub package_file_limit: usize,
    pub package_file_size_limit: u64,
    pub package_archive_limit: usize,
    pub index_text_limit: usize,
}

impl Default for RepositoryLimits {
    fn default() -> Self {
        Self {
            config_limit: REPOSITORY_CONFIG_LIMIT,
            package_file_limit: CONFIG_PACKAGE_FILE_LIMIT,
            package_file_size_limit: CONFIG_PACKAGE_FILE_SIZE_LIMIT,
            package_archive_limit: CONFIG_PACKAGE_ARCHIVE_LIMIT,
            index_text_limit: REPOSITORY_INDEX_TEXT_LIMIT,
        }
    }
}

pub trait RepositoryValidator {
    fn validate_package(
        &self,
        directory_id: &str,
        files: &[ConfigPackageBytes],
    ) -> Result<ConfigManifest, String>;

    fn validate_config_files(
        &self,
        config_yaml: &str,
        terminations: &[TerminationSource],
    ) -> Result<(), Vec<String>>;

    fn validate_index(&self, index_json: &str) -> Result<(), String>;
}

#[derive(Debug, Default, Clone, Copy)]
pub struct DefaultRepositoryValidator;

impl RepositoryValidator for DefaultRepositoryValidator {
    fn validate_package(
        &self,
        directory_id: &str,
        files: &[ConfigPackageBytes],
    ) -> Result<ConfigManifest, String> {
        validate_config_package(directory_id, files).map_err(|error| error.to_string())
    }

    fn validate_config_files(
        &self,
        config_yaml: &str,
        terminations: &[TerminationSource],
    ) -> Result<(), Vec<String>> {
        validate_config_files(config_yaml, terminations).map_err(|error| error.failed_files)
    }

    fn validate_index(&self, index_json: &str) -> Result<(), String> {
        read_repository_index(index_json)
            .map(|_| ())
            .map_err(|error| error.to_string())
    }
}

pub fn build_repository(root: &Path) -> Result<ConfigRepositoryIndex, String> {
    build_repository_with(
        root,
        &DefaultRepositoryValidator,
        RepositoryLimits::default(),
    )
}

pub fn build_repository_with<V: RepositoryValidator>(
    root: &Path,
    validator: &V,
    limits: RepositoryLimits,
) -> Result<ConfigRepositoryIndex, String> {
    let configs_dir = root.join("configs");
    let mut config_ids = Vec::new();
    for entry in fs::read_dir(&configs_dir)
        .map_err(|error| format!("failed to read {}: {error}", configs_dir.display()))?
    {
        let entry = entry.map_err(|error| format!("failed to read configs entry: {error}"))?;
        let file_type = entry
            .file_type()
            .map_err(|error| format!("failed to inspect {}: {error}", entry.path().display()))?;
        if file_type.is_symlink() {
            return Err(format!(
                "{}: symbolic links are not allowed in configs/",
                entry.path().display()
            ));
        }
        if !file_type.is_dir() {
            continue;
        }
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| format!("non-UTF-8 directory name in {}", configs_dir.display()))?;
        config_ids.push(name);
    }
    config_ids.sort();
    if config_ids.len() > limits.config_limit {
        return Err("too many configurations".to_string());
    }

    let dist_dir = root.join("dist");
    fs::create_dir_all(&dist_dir)
        .map_err(|error| format!("failed to create {}: {error}", dist_dir.display()))?;
    let stage_dir = create_unique_staging_dir(&dist_dir)?;
    let stage_packages_dir = stage_dir.join("packages");
    fs::create_dir(&stage_packages_dir)
        .map_err(|error| format!("failed to create staging packages directory: {error}"))?;

    let build_result = (|| -> Result<ConfigRepositoryIndex, String> {
        let mut entries = Vec::with_capacity(config_ids.len());

        for id in &config_ids {
            let dir = configs_dir.join(id);
            let snapshot_files = read_directory_snapshot(root, id, &dir, limits)?;
            let manifest = validator.validate_package(id, &snapshot_files)?;

            let by_name: HashMap<&str, &[u8]> = snapshot_files
                .iter()
                .map(|file| (file.path.as_str(), file.bytes.as_slice()))
                .collect();

            let manifest_bytes = by_name
                .get(MANIFEST_FILE)
                .copied()
                .ok_or_else(|| format!("{id}: missing {MANIFEST_FILE}"))?;
            decode_utf8(id, MANIFEST_FILE, manifest_bytes)?;

            let config_bytes = by_name
                .get(CONFIG_FILE)
                .copied()
                .ok_or_else(|| format!("{id}: missing {CONFIG_FILE}"))?;
            let config_text = decode_utf8(id, CONFIG_FILE, config_bytes)?;

            let mut termination_sources = Vec::with_capacity(manifest.terminations.len());
            for termination in &manifest.terminations {
                let bytes = by_name
                    .get(termination.file.as_str())
                    .copied()
                    .ok_or_else(|| format!("{id}: missing {}", termination.file))?;
                let content = decode_utf8(id, &termination.file, bytes)?;
                termination_sources.push(TerminationSource {
                    file: termination.file.clone(),
                    content: content.to_string(),
                });
            }

            if let Err(failed) = validator.validate_config_files(config_text, &termination_sources)
            {
                return Err(format!("{id}: compiler rejected {}", failed.join(", ")));
            }

            // Build the reproducible ZIP strictly from the validated in-memory snapshot bytes.
            let mut ordered_files = Vec::with_capacity(2 + manifest.terminations.len());
            ordered_files.push((MANIFEST_FILE, manifest_bytes));
            ordered_files.push((CONFIG_FILE, config_bytes));
            for termination in &manifest.terminations {
                let bytes = by_name
                    .get(termination.file.as_str())
                    .copied()
                    .ok_or_else(|| format!("{id}: missing {}", termination.file))?;
                ordered_files.push((termination.file.as_str(), bytes));
            }
            if ordered_files.len() > limits.package_file_limit {
                return Err(format!("{id}: package limit exceeded"));
            }

            let archive = build_reproducible_zip(&ordered_files)?;
            if archive.len() > limits.package_archive_limit {
                return Err(format!("{id}: package limit exceeded"));
            }

            let package_path = stage_packages_dir.join(format!("{id}.zip"));
            write_file_0644(&package_path, &archive)?;

            entries.push(ConfigRepositoryEntry {
                id: id.clone(),
                name: manifest.name,
                description: manifest.description,
                download_url: format!("packages/{id}.zip"),
                sha256: sha256_hex(&archive),
            });
        }

        entries.sort_by(|a, b| a.id.cmp(&b.id));
        let index = ConfigRepositoryIndex {
            format_version: CONFIG_REPOSITORY_FORMAT_VERSION,
            configs: entries,
        };
        let mut index_json = serde_json::to_string_pretty(&index)
            .map_err(|error| format!("failed to serialize index.json: {error}"))?;
        index_json.push('\n');

        if index_json.len() > limits.index_text_limit {
            return Err("index.json exceeds 1 MiB".to_string());
        }
        validator.validate_index(&index_json)?;

        write_file_0644(&stage_dir.join("index.json"), index_json.as_bytes())?;
        commit_staging_dir(root, &stage_dir)?;
        Ok(index)
    })();

    if build_result.is_err() {
        let _ = fs::remove_dir_all(&stage_dir);
    }
    build_result
}

fn read_directory_snapshot(
    root: &Path,
    id: &str,
    dir: &Path,
    limits: RepositoryLimits,
) -> Result<Vec<ConfigPackageBytes>, String> {
    let mut entries = Vec::new();
    for entry in
        fs::read_dir(dir).map_err(|error| format!("{id}: failed to read directory: {error}"))?
    {
        let entry = entry.map_err(|error| format!("{id}: failed to read entry: {error}"))?;
        let file_type = entry
            .file_type()
            .map_err(|error| format!("{id}: failed to inspect entry: {error}"))?;
        if file_type.is_symlink() || !file_type.is_file() {
            return Err(format!("{id}: nested paths are not allowed"));
        }
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| format!("{id}: non-UTF-8 file name"))?;
        entries.push((name, entry.path()));
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));

    if entries.len() > limits.package_file_limit {
        return Err(format!("{id}: package limit exceeded"));
    }

    let mut files = Vec::with_capacity(entries.len());
    for (name, path) in entries {
        let bytes = read_bounded_file(root, &path, limits.package_file_size_limit)?;
        files.push(ConfigPackageBytes { path: name, bytes });
    }
    Ok(files)
}

fn read_bounded_file(root: &Path, path: &Path, limit: u64) -> Result<Vec<u8>, String> {
    let rel = path.strip_prefix(root).unwrap_or(path);
    let file =
        File::open(path).map_err(|error| format!("failed to open {}: {error}", rel.display()))?;
    let mut bytes = Vec::new();
    let max_to_read = limit.saturating_add(1);
    file.take(max_to_read)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("failed to read {}: {error}", rel.display()))?;
    if bytes.len() as u64 > limit {
        return Err(format!("{} exceeds 1 MiB", rel.display()));
    }
    Ok(bytes)
}

fn decode_utf8<'a>(id: &str, name: &str, bytes: &'a [u8]) -> Result<&'a str, String> {
    std::str::from_utf8(bytes).map_err(|error| format!("{id}/{name}: invalid UTF-8: {error}"))
}

pub fn build_reproducible_zip(files: &[(&str, &[u8])]) -> Result<Vec<u8>, String> {
    let mut cursor = Cursor::new(Vec::new());
    {
        let mut writer = ZipWriter::new(&mut cursor);
        let options = SimpleFileOptions::default()
            .compression_method(CompressionMethod::Deflated)
            .compression_level(Some(9))
            .last_modified_time(
                DateTime::from_date_and_time(1980, 1, 1, 0, 0, 0)
                    .expect("valid fixed DOS timestamp"),
            )
            .system(System::Unix)
            .unix_permissions(ZIP_UNIX_FILE_MODE);
        for (name, bytes) in files {
            writer
                .start_file(*name, options)
                .map_err(|error| format!("failed to start zip entry {name}: {error}"))?;
            writer
                .write_all(bytes)
                .map_err(|error| format!("failed to write zip entry {name}: {error}"))?;
        }
        writer
            .finish()
            .map_err(|error| format!("failed to finalize zip archive: {error}"))?;
    }
    Ok(cursor.into_inner())
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut hex = String::with_capacity(64);
    for byte in digest {
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

fn create_unique_staging_dir(parent: &Path) -> Result<PathBuf, String> {
    for _ in 0..10_000 {
        let seq = STAGE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(".dist-stage-{}-{seq}", std::process::id()));
        match fs::create_dir(&candidate) {
            Ok(()) => return Ok(candidate),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(format!(
                    "failed to create staging directory {}: {error}",
                    candidate.display()
                ));
            }
        }
    }
    Err("failed to allocate a unique staging directory".to_string())
}

fn allocate_unique_sibling_path(parent: &Path, prefix: &str) -> PathBuf {
    loop {
        let seq = STAGE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!("{prefix}-{}-{seq}", std::process::id()));
        if !candidate.exists() {
            return candidate;
        }
    }
}

fn acquire_publish_lock(root: &Path) -> Result<File, String> {
    let lock_path = root.join(".dist-build.lock");
    let lock_file = fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(|error| {
            format!(
                "failed to open publish lock {}: {error}",
                lock_path.display()
            )
        })?;
    lock_file
        .lock()
        .map_err(|error| format!("failed to lock {}: {error}", lock_path.display()))?;
    Ok(lock_file)
}

fn commit_staging_dir(root: &Path, stage_dir: &Path) -> Result<(), String> {
    let _publish_lock = acquire_publish_lock(root)?;
    let dist_dir = root.join("dist");
    fs::create_dir_all(&dist_dir)
        .map_err(|error| format!("failed to create {}: {error}", dist_dir.display()))?;

    let packages_dir = dist_dir.join("packages");
    let stage_packages = stage_dir.join("packages");
    let index_path = dist_dir.join("index.json");
    let stage_index = stage_dir.join("index.json");

    let had_packages = match fs::symlink_metadata(&packages_dir) {
        Ok(meta) => {
            if !meta.is_dir() {
                return Err(format!(
                    "{} exists but is not a directory",
                    packages_dir.display()
                ));
            }
            true
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => {
            return Err(format!(
                "failed to inspect {}: {error}",
                packages_dir.display()
            ));
        }
    };
    let had_index = match fs::symlink_metadata(&index_path) {
        Ok(meta) => {
            if !meta.is_file() {
                return Err(format!(
                    "{} exists but is not a regular file",
                    index_path.display()
                ));
            }
            true
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => {
            return Err(format!(
                "failed to inspect {}: {error}",
                index_path.display()
            ));
        }
    };

    // Keep backups inside `dist/` so renames stay on the destination filesystem
    // even when `dist/` is a mount point or Windows junction.
    let packages_backup = allocate_unique_sibling_path(&dist_dir, ".packages-backup");
    let index_backup = allocate_unique_sibling_path(&dist_dir, ".index-backup");

    if had_packages {
        fs::rename(&packages_dir, &packages_backup)
            .map_err(|error| format!("failed to back up existing dist/packages/: {error}"))?;
    }
    if let Err(error) = fs::rename(&stage_packages, &packages_dir) {
        if had_packages {
            let _ = fs::rename(&packages_backup, &packages_dir);
        }
        return Err(format!("failed to commit staged dist/packages/: {error}"));
    }

    if had_index {
        if let Err(error) = fs::rename(&index_path, &index_backup) {
            let _ = fs::remove_dir_all(&packages_dir);
            if had_packages {
                let _ = fs::rename(&packages_backup, &packages_dir);
            }
            return Err(format!(
                "failed to back up existing dist/index.json: {error}"
            ));
        }
    }
    if let Err(error) = fs::rename(&stage_index, &index_path) {
        if had_index {
            let _ = fs::rename(&index_backup, &index_path);
        }
        let _ = fs::remove_dir_all(&packages_dir);
        if had_packages {
            let _ = fs::rename(&packages_backup, &packages_dir);
        }
        return Err(format!("failed to commit staged dist/index.json: {error}"));
    }

    let _ = fs::remove_dir_all(stage_dir);
    if had_packages {
        if let Err(error) = fs::remove_dir_all(&packages_backup) {
            return Err(format!(
                "committed dist/ but failed to remove packages backup {}: {error}",
                packages_backup.display()
            ));
        }
    }
    if had_index {
        if let Err(error) = fs::remove_file(&index_backup) {
            return Err(format!(
                "committed dist/ but failed to remove index backup {}: {error}",
                index_backup.display()
            ));
        }
    }
    Ok(())
}

fn write_file_0644(path: &Path, bytes: &[u8]) -> Result<(), String> {
    fs::write(path, bytes)
        .map_err(|error| format!("failed to write {}: {error}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o644))
            .map_err(|error| format!("failed to set mode on {}: {error}", path.display()))?;
    }
    Ok(())
}

pub fn check_dist(root: &Path) -> Result<(), String> {
    let output = Command::new("git")
        .args([
            "status",
            "--porcelain=v1",
            "--untracked-files=all",
            "--",
            "dist/",
        ])
        .current_dir(root)
        .output()
        .map_err(|error| format!("failed to run git status: {error}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("git status failed: {}", stderr.trim()));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    if !stdout.is_empty() {
        return Err(format!(
            "dist/ contains uncommitted generated files:\n{}",
            stdout.trim_end()
        ));
    }
    Ok(())
}
