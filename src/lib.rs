use std::{
    collections::HashMap,
    fmt::Write as _,
    fs::{self, File},
    io::{Cursor, ErrorKind, Read, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

pub use gachasimulate_config::ConfigRepositoryIndex;
use gachasimulate_config::{
    read_repository_index, validate_config_files, validate_config_package, ConfigPackageBytes,
    ConfigRepositoryEntry, TerminationSource, CONFIG_FILE, CONFIG_PACKAGE_FILE_LIMIT,
    CONFIG_PACKAGE_FILE_SIZE_LIMIT, CONFIG_REPOSITORY_FORMAT_VERSION, MANIFEST_FILE,
    REPOSITORY_CONFIG_LIMIT,
};
use sha2::{Digest, Sha256};
use zip::{write::SimpleFileOptions, CompressionMethod, DateTime, System, ZipWriter};

pub const CONFIG_PACKAGE_ARCHIVE_LIMIT: usize = 8 * 1024 * 1024;
const ZIP_UNIX_FILE_MODE: u32 = 0o100644;

static STAGE_COUNTER: AtomicU64 = AtomicU64::new(0);

pub fn build_repository(root: &Path) -> Result<ConfigRepositoryIndex, String> {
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
    if config_ids.len() > REPOSITORY_CONFIG_LIMIT {
        return Err("too many configurations".to_string());
    }

    let stage_dir = create_unique_staging_dir(root)?;

    let build_result = (|| -> Result<ConfigRepositoryIndex, String> {
        let stage_packages_dir = stage_dir.join("packages");
        fs::create_dir(&stage_packages_dir)
            .map_err(|error| format!("failed to create staging packages directory: {error}"))?;
        let mut entries = Vec::with_capacity(config_ids.len());

        for id in &config_ids {
            let dir = configs_dir.join(id);
            let snapshot_files = read_directory_snapshot(root, id, &dir)?;
            let manifest = validate_config_package(id, &snapshot_files)
                .map_err(|error| format!("{id}: {error}"))?;

            let by_name: HashMap<&str, &[u8]> = snapshot_files
                .iter()
                .map(|file| (file.path.as_str(), file.bytes.as_slice()))
                .collect();

            // Package validation guarantees that every required file is present.
            let config_bytes = by_name[CONFIG_FILE];
            let config_text = decode_utf8(id, CONFIG_FILE, config_bytes)?;
            let mut ordered_files = Vec::with_capacity(2 + manifest.terminations.len());
            ordered_files.push((MANIFEST_FILE, by_name[MANIFEST_FILE]));
            ordered_files.push((CONFIG_FILE, config_bytes));

            let mut termination_sources = Vec::with_capacity(manifest.terminations.len());
            for termination in &manifest.terminations {
                let name = termination.file.as_str();
                let bytes = by_name[name];
                let content = decode_utf8(id, name, bytes)?;
                termination_sources.push(TerminationSource {
                    file: termination.file.clone(),
                    content: content.to_string(),
                });
                ordered_files.push((name, bytes));
            }

            if let Err(error) = validate_config_files(config_text, &termination_sources) {
                let mut message = format!("{id}: compiler rejected configuration");
                for (file, diagnostic) in error.failed_files.iter().zip(&error.diagnostics) {
                    let _ = write!(message, "\n  {file}: {diagnostic}");
                }
                return Err(message);
            }

            let archive = build_reproducible_zip(&ordered_files)?;
            if archive.len() > CONFIG_PACKAGE_ARCHIVE_LIMIT {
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

        let index = ConfigRepositoryIndex {
            format_version: CONFIG_REPOSITORY_FORMAT_VERSION,
            configs: entries,
        };
        let mut index_json = serde_json::to_string_pretty(&index)
            .map_err(|error| format!("failed to serialize index.json: {error}"))?;
        index_json.push('\n');

        read_repository_index(&index_json)
            .map_err(|error| format!("invalid generated index.json: {error}"))?;

        write_file_0644(&stage_dir.join("index.json"), index_json.as_bytes())?;
        commit_staging_dir(root, &stage_dir)?;
        Ok(index)
    })();

    build_result.map_err(|mut message| {
        if let Err(error) = fs::remove_dir_all(&stage_dir) {
            let _ = write!(
                message,
                "\nfailed to remove staging directory {}: {error}",
                stage_dir.display()
            );
        }
        message
    })
}

fn read_directory_snapshot(
    root: &Path,
    id: &str,
    dir: &Path,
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

    if entries.len() > CONFIG_PACKAGE_FILE_LIMIT {
        return Err(format!("{id}: package limit exceeded"));
    }

    let mut files = Vec::with_capacity(entries.len());
    for (name, path) in entries {
        let bytes = read_bounded_file(root, &path, CONFIG_PACKAGE_FILE_SIZE_LIMIT)?;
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
            Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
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

fn allocate_backup_path(root: &Path) -> Result<PathBuf, String> {
    loop {
        let seq = STAGE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate = root.join(format!(".dist-backup-{}-{seq}", std::process::id()));
        match fs::symlink_metadata(&candidate) {
            Ok(_) => continue,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(candidate),
            Err(error) => {
                return Err(format!(
                    "failed to inspect backup path {}: {error}",
                    candidate.display()
                ));
            }
        }
    }
}

fn commit_staging_dir(root: &Path, stage_dir: &Path) -> Result<(), String> {
    let dist_dir = root.join("dist");
    let backup = match fs::symlink_metadata(&dist_dir) {
        Ok(metadata) if metadata.is_dir() => {
            let backup = allocate_backup_path(root)?;
            fs::rename(&dist_dir, &backup).map_err(|error| {
                format!(
                    "failed to back up {} to {}: {error}",
                    dist_dir.display(),
                    backup.display()
                )
            })?;
            Some(backup)
        }
        Ok(_) => {
            return Err(format!(
                "{} exists but is not a directory",
                dist_dir.display()
            ));
        }
        Err(error) if error.kind() == ErrorKind::NotFound => None,
        Err(error) => {
            return Err(format!("failed to inspect {}: {error}", dist_dir.display()));
        }
    };

    if let Err(error) = fs::rename(stage_dir, &dist_dir) {
        let mut message = format!("failed to commit staged {}: {error}", dist_dir.display());
        if let Some(backup) = backup {
            if let Err(error) = fs::rename(&backup, &dist_dir) {
                let _ = write!(
                    message,
                    "\nfailed to restore {} from {}: {error}",
                    dist_dir.display(),
                    backup.display()
                );
            }
        }
        return Err(message);
    }

    if let Some(backup) = backup {
        if let Err(error) = fs::remove_dir_all(&backup) {
            eprintln!(
                "warning: committed dist/ but failed to remove backup {}: {error}",
                backup.display()
            );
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restores_dist_if_staged_rename_fails() {
        let root = create_unique_staging_dir(&std::env::temp_dir()).unwrap();
        let dist = root.join("dist");
        fs::create_dir(&dist).unwrap();
        fs::write(dist.join("marker.txt"), b"original").unwrap();

        let error = commit_staging_dir(&root, &root.join("missing-stage")).unwrap_err();
        assert!(error.contains("failed to commit staged"), "{error}");
        assert_eq!(fs::read(dist.join("marker.txt")).unwrap(), b"original");

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn read_bounded_file_enforces_size_limit() {
        let dir = std::env::temp_dir().join(format!(
            "gachasimulate-configs-bounded-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("sample.yaml");
        fs::write(&file, b"abcd").unwrap();

        assert_eq!(read_bounded_file(&dir, &file, 4).unwrap(), b"abcd");
        let err = read_bounded_file(&dir, &file, 3).unwrap_err();
        assert!(err.contains("exceeds 1 MiB"), "unexpected error: {err}");

        let _ = fs::remove_dir_all(&dir);
    }
}
