use std::{
    collections::BTreeMap,
    fs,
    io::{Cursor, Read},
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicU64, Ordering},
};

use gachasimulate_configs::{
    build_repository, build_repository_with, check_dist, sha256_hex, ConfigManifest,
    ConfigPackageBytes, ConfigRepositoryIndex, ConfigTermination, RepositoryLimits,
    RepositoryValidator, TerminationSource,
};
use zip::ZipArchive;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "gachasimulate-configs-{prefix}-{}-{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("configs")).unwrap();
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[derive(Default)]
struct StubValidator {
    reject_package: Option<String>,
    reject_files: Option<Vec<String>>,
    reject_index: Option<String>,
}

impl RepositoryValidator for StubValidator {
    fn validate_package(
        &self,
        directory_id: &str,
        files: &[ConfigPackageBytes],
    ) -> Result<ConfigManifest, String> {
        if let Some(error) = &self.reject_package {
            return Err(error.clone());
        }
        let terminations = files
            .iter()
            .filter(|file| file.path.starts_with("termination"))
            .map(|file| ConfigTermination {
                file: file.path.clone(),
                name: format!("Term {}", file.path),
            })
            .collect();
        Ok(ConfigManifest {
            id: directory_id.to_string(),
            name: format!("Name {directory_id}"),
            description: format!("Description {directory_id}"),
            terminations,
            metadata: None,
        })
    }

    fn validate_config_files(
        &self,
        _config_yaml: &str,
        _terminations: &[TerminationSource],
    ) -> Result<(), Vec<String>> {
        if let Some(failed) = &self.reject_files {
            return Err(failed.clone());
        }
        Ok(())
    }

    fn validate_index(&self, index_json: &str) -> Result<(), String> {
        if let Some(error) = &self.reject_index {
            return Err(error.clone());
        }
        serde_json::from_str::<ConfigRepositoryIndex>(index_json)
            .map(|_| ())
            .map_err(|error| error.to_string())
    }
}

fn write_config(root: &Path, id: &str) {
    let dir = root.join("configs").join(id);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("manifest.yaml"), format!("id: {id}\n")).unwrap();
    fs::write(dir.join("config.yaml"), format!("config: {id}\n")).unwrap();
    fs::write(dir.join("termination.yaml"), format!("termination: {id}\n")).unwrap();
}

fn unzip_all(bytes: &[u8]) -> BTreeMap<String, Vec<u8>> {
    let mut archive = ZipArchive::new(Cursor::new(bytes)).unwrap();
    let mut out = BTreeMap::new();
    for i in 0..archive.len() {
        let mut file = archive.by_index(i).unwrap();
        let mut contents = Vec::new();
        file.read_to_end(&mut contents).unwrap();
        out.insert(file.name().unwrap().into_owned(), contents);
    }
    out
}

#[test]
fn builds_deterministic_archives_index_entries_and_hashes() {
    let temp = TempDir::new("deterministic");
    let root = temp.path();
    write_config(root, "zeta");
    write_config(root, "alpha");
    fs::create_dir_all(root.join("dist").join("packages")).unwrap();
    fs::write(
        root.join("dist").join("packages").join("stale.zip"),
        b"stale",
    )
    .unwrap();

    let validator = StubValidator::default();
    build_repository_with(root, &validator, RepositoryLimits::default()).unwrap();

    assert!(!root
        .join("dist")
        .join("packages")
        .join("stale.zip")
        .exists());
    let first_index = fs::read(root.join("dist").join("index.json")).unwrap();
    let parsed: ConfigRepositoryIndex = serde_json::from_slice(&first_index).unwrap();
    assert_eq!(
        parsed
            .configs
            .iter()
            .map(|c| c.id.as_str())
            .collect::<Vec<_>>(),
        ["alpha", "zeta"]
    );

    let mut first_archives = BTreeMap::new();
    for entry in &parsed.configs {
        assert_eq!(entry.download_url, format!("packages/{}.zip", entry.id));
        let archive = fs::read(root.join("dist").join(&entry.download_url)).unwrap();
        assert_eq!(entry.sha256, sha256_hex(&archive));
        let files = unzip_all(&archive);
        assert_eq!(
            files.keys().map(String::as_str).collect::<Vec<_>>(),
            ["config.yaml", "manifest.yaml", "termination.yaml"]
        );
        for (name, bytes) in &files {
            assert_eq!(
                bytes,
                &fs::read(root.join("configs").join(&entry.id).join(name)).unwrap()
            );
        }
        first_archives.insert(entry.id.clone(), archive);
    }

    // Rebuilding produces byte-for-byte identical output.
    build_repository_with(root, &validator, RepositoryLimits::default()).unwrap();
    assert_eq!(
        fs::read(root.join("dist").join("index.json")).unwrap(),
        first_index
    );
    for (id, archive) in &first_archives {
        assert_eq!(
            &fs::read(root.join("dist").join("packages").join(format!("{id}.zip"))).unwrap(),
            archive
        );
    }
}

#[test]
fn failed_build_preserves_existing_dist() {
    let temp = TempDir::new("preserve-dist");
    let root = temp.path();
    write_config(root, "alpha");
    build_repository_with(root, &StubValidator::default(), RepositoryLimits::default()).unwrap();
    let original_index = fs::read(root.join("dist").join("index.json")).unwrap();

    let failing = StubValidator {
        reject_files: Some(vec!["config.yaml".to_string()]),
        ..Default::default()
    };
    let error = build_repository_with(root, &failing, RepositoryLimits::default()).unwrap_err();
    assert!(error.contains("compiler rejected config.yaml"));
    assert_eq!(
        fs::read(root.join("dist").join("index.json")).unwrap(),
        original_index
    );
}

#[test]
fn rejects_invalid_repository_inputs_and_validator_failures() {
    // Nested paths
    {
        let temp = TempDir::new("nested");
        write_config(temp.path(), "example");
        fs::create_dir_all(temp.path().join("configs/example/nested")).unwrap();
        let error = build_repository_with(
            temp.path(),
            &StubValidator::default(),
            RepositoryLimits::default(),
        )
        .unwrap_err();
        assert!(error.contains("nested paths are not allowed"));
    }

    // Missing manifest
    {
        let temp = TempDir::new("missing-manifest");
        let dir = temp.path().join("configs/example");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("config.yaml"), "config: example\n").unwrap();
        let error = build_repository_with(
            temp.path(),
            &StubValidator::default(),
            RepositoryLimits::default(),
        )
        .unwrap_err();
        assert!(error.contains("manifest.yaml"));
    }

    // Missing config
    {
        let temp = TempDir::new("missing-config");
        let dir = temp.path().join("configs/example");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("manifest.yaml"), "id: example\n").unwrap();
        let error = build_repository_with(
            temp.path(),
            &StubValidator::default(),
            RepositoryLimits::default(),
        )
        .unwrap_err();
        assert!(error.contains("config.yaml"));
    }

    // Invalid UTF-8
    {
        let temp = TempDir::new("invalid-utf8");
        write_config(temp.path(), "example");
        fs::write(temp.path().join("configs/example/manifest.yaml"), [0xff]).unwrap();
        assert!(build_repository_with(
            temp.path(),
            &StubValidator::default(),
            RepositoryLimits::default(),
        )
        .is_err());
    }

    // Contract rejection
    {
        let temp = TempDir::new("contract-reject");
        write_config(temp.path(), "example");
        let validator = StubValidator {
            reject_package: Some("contract rejected package".to_string()),
            ..Default::default()
        };
        let error = build_repository_with(temp.path(), &validator, RepositoryLimits::default())
            .unwrap_err();
        assert!(error.contains("contract rejected package"));
    }
}

#[test]
fn enforces_repository_and_package_limits() {
    // Config count
    {
        let temp = TempDir::new("limit-configs");
        write_config(temp.path(), "one");
        write_config(temp.path(), "two");
        let limits = RepositoryLimits {
            config_limit: 1,
            ..Default::default()
        };
        let error =
            build_repository_with(temp.path(), &StubValidator::default(), limits).unwrap_err();
        assert!(error.contains("too many configurations"));
    }

    // File size
    {
        let temp = TempDir::new("limit-file-size");
        write_config(temp.path(), "example");
        let limits = RepositoryLimits {
            package_file_size_limit: 1,
            ..Default::default()
        };
        let error =
            build_repository_with(temp.path(), &StubValidator::default(), limits).unwrap_err();
        assert!(error.contains("exceeds 1 MiB"));
    }

    // File count
    {
        let temp = TempDir::new("limit-file-count");
        write_config(temp.path(), "example");
        let limits = RepositoryLimits {
            package_file_limit: 2,
            ..Default::default()
        };
        let error =
            build_repository_with(temp.path(), &StubValidator::default(), limits).unwrap_err();
        assert!(error.contains("package limit exceeded"));
    }

    // Archive size
    {
        let temp = TempDir::new("limit-archive-size");
        write_config(temp.path(), "example");
        let limits = RepositoryLimits {
            package_archive_limit: 10,
            ..Default::default()
        };
        let error =
            build_repository_with(temp.path(), &StubValidator::default(), limits).unwrap_err();
        assert!(error.contains("package limit exceeded"));
    }

    // Index size
    {
        let temp = TempDir::new("limit-index-size");
        write_config(temp.path(), "example");
        let limits = RepositoryLimits {
            index_text_limit: 1,
            ..Default::default()
        };
        let error =
            build_repository_with(temp.path(), &StubValidator::default(), limits).unwrap_err();
        assert!(error.contains("index.json exceeds 1 MiB"));
    }
}

#[test]
fn check_dist_detects_untracked_staged_modified_and_deleted_dist_files() {
    for scenario in [
        "clean",
        "unrelated changes",
        "untracked package",
        "staged package",
        "modified index",
        "deleted package",
    ] {
        let temp = TempDir::new("check-dist");
        let root = temp.path();
        let git = |args: &[&str]| {
            let status = Command::new("git")
                .args(args)
                .current_dir(root)
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?} failed");
        };

        git(&["init"]);
        fs::create_dir_all(root.join("dist/packages")).unwrap();
        fs::write(root.join("dist/index.json"), "{}\n").unwrap();
        fs::write(root.join("dist/packages/existing.zip"), b"existing").unwrap();
        git(&["add", "dist/"]);
        git(&[
            "-c",
            "user.name=Test Author",
            "-c",
            "user.email=test@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-m",
            "baseline",
        ]);

        match scenario {
            "unrelated changes" => fs::write(root.join("notes.txt"), "unrelated").unwrap(),
            "untracked package" => {
                fs::write(root.join("dist/packages/new.zip"), b"new").unwrap();
            }
            "staged package" => {
                fs::write(root.join("dist/packages/new.zip"), b"new").unwrap();
                git(&["add", "dist/packages/new.zip"]);
            }
            "modified index" => {
                fs::write(root.join("dist/index.json"), "{\"changed\":true}\n").unwrap();
            }
            "deleted package" => {
                fs::remove_file(root.join("dist/packages/existing.zip")).unwrap();
            }
            _ => {}
        }

        let result = check_dist(root);
        let should_pass = matches!(scenario, "clean" | "unrelated changes");
        assert_eq!(
            result.is_ok(),
            should_pass,
            "scenario {scenario}: {result:?}"
        );
    }
}

#[test]
fn real_validator_builds_reproducible_zip_with_fixed_attributes_and_order() {
    let temp = TempDir::new("real-validator");
    let root = temp.path();
    let dir = root.join("configs/demo_pool");
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("manifest.yaml"),
        "id: demo_pool\nname: Demo Pool\ndescription: Test\nterminations:\n  - file: term_b.yaml\n    name: B\n  - file: term_a.yaml\n    name: A\n",
    )
    .unwrap();
    fs::write(
        dir.join("config.yaml"),
        "schema_version: 2\nitems:\n  - draw_count: Draws\n  - target: Target\npools:\n  - main:\n      - probability: 1\n        actions: target += 1\nevery_draw: draw_count += 1\n",
    )
    .unwrap();
    let term = "retained_items: []\ntermination_rule:\n  condition:\n    check: target >= 1\n    actions: terminate done\n";
    fs::write(dir.join("term_b.yaml"), term).unwrap();
    fs::write(dir.join("term_a.yaml"), term).unwrap();

    let first_index = build_repository(root).unwrap();
    assert_eq!(first_index.configs.len(), 1);
    let archive_path = root.join("dist/packages/demo_pool.zip");
    let first_zip = fs::read(&archive_path).unwrap();
    let first_index_bytes = fs::read(root.join("dist/index.json")).unwrap();

    // Verify fixed entry order, DOS timestamp 1980-01-01 00:00:00, and 0100644 unix mode.
    let mut archive = ZipArchive::new(Cursor::new(&first_zip)).unwrap();
    let mut names = Vec::new();
    for i in 0..archive.len() {
        let entry = archive.by_index(i).unwrap();
        names.push(entry.name().unwrap().into_owned());
        let dt = entry.last_modified().expect("fixed DOS timestamp");
        assert_eq!(
            (
                dt.year(),
                dt.month(),
                dt.day(),
                dt.hour(),
                dt.minute(),
                dt.second()
            ),
            (1980, 1, 1, 0, 0, 0)
        );
        assert_eq!(entry.unix_mode(), Some(0o100644));
    }
    assert_eq!(
        names,
        ["manifest.yaml", "config.yaml", "term_b.yaml", "term_a.yaml"]
    );

    // Consecutive rebuild is byte-identical.
    build_repository(root).unwrap();
    assert_eq!(fs::read(&archive_path).unwrap(), first_zip);
    assert_eq!(
        fs::read(root.join("dist/index.json")).unwrap(),
        first_index_bytes
    );

    // Real compiler rejects broken termination YAML and preserves dist/.
    fs::write(
        dir.join("term_a.yaml"),
        "retained_items: []\ntermination_rule:\n  condition:\n    check: missing >= 1\n    actions: terminate done\n",
    )
    .unwrap();
    let error = build_repository(root).unwrap_err();
    assert!(error.contains("term_a.yaml"));
    assert_eq!(fs::read(&archive_path).unwrap(), first_zip);
}

#[test]
fn build_preserves_unrelated_files_under_dist() {
    let temp = TempDir::new("preserve-unrelated");
    let root = temp.path();
    write_config(root, "alpha");
    fs::create_dir_all(root.join("dist/packages")).unwrap();
    let local_note = root.join("dist/local-notes.txt");
    fs::write(&local_note, b"keep me").unwrap();

    build_repository_with(root, &StubValidator::default(), RepositoryLimits::default()).unwrap();
    assert_eq!(fs::read(&local_note).unwrap(), b"keep me");
}

#[test]
fn rejects_unexpected_output_path_types_without_destroying_them() {
    let temp = TempDir::new("bad-output-type");
    let root = temp.path();
    write_config(root, "alpha");
    let bad_index_dir = root.join("dist/index.json");
    fs::create_dir_all(&bad_index_dir).unwrap();
    fs::write(bad_index_dir.join("marker.txt"), b"stay").unwrap();

    let err = build_repository_with(root, &StubValidator::default(), RepositoryLimits::default())
        .unwrap_err();
    assert!(
        err.contains("not a regular file"),
        "unexpected error: {err}"
    );
    assert!(bad_index_dir.is_dir());
    assert_eq!(fs::read(bad_index_dir.join("marker.txt")).unwrap(), b"stay");
}
