use std::{
    collections::BTreeMap,
    fs,
    io::{Cursor, Read},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use gachasimulate_configs::{build_repository, sha256_hex, ConfigRepositoryIndex};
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

fn write_valid_config(root: &Path, id: &str, terminations: &[(&str, &str)]) {
    let dir = root.join("configs").join(id);
    fs::create_dir_all(&dir).unwrap();
    let mut manifest =
        format!("id: {id}\nname: Name {id}\ndescription: Desc {id}\nterminations:\n");
    for (file, name) in terminations {
        manifest.push_str(&format!("  - file: {file}\n    name: {name}\n"));
    }
    fs::write(dir.join("manifest.yaml"), manifest).unwrap();
    fs::write(
        dir.join("config.yaml"),
        "schema_version: 2\nitems:\n  - draw_count: Draws\n  - target: Target\npools:\n  - main:\n      - probability: 1\n        actions: target += 1\nevery_draw: draw_count += 1\n",
    )
    .unwrap();
    let term = "retained_items: []\ntermination_rule:\n  condition:\n    check: target >= 1\n    actions: terminate done\n";
    for (file, _) in terminations {
        fs::write(dir.join(file), term).unwrap();
    }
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
fn builds_sorted_reproducible_archives_index_entries_and_diagnostics() {
    let temp = TempDir::new("real-validator");
    let root = temp.path();
    write_valid_config(root, "zeta", &[("term_b.yaml", "B"), ("term_a.yaml", "A")]);
    write_valid_config(root, "alpha", &[("term.yaml", "Default")]);

    let first_index = build_repository(root).unwrap();
    assert_eq!(
        first_index
            .configs
            .iter()
            .map(|c| c.id.as_str())
            .collect::<Vec<_>>(),
        ["alpha", "zeta"]
    );

    let first_index_bytes = fs::read(root.join("dist/index.json")).unwrap();
    let parsed: ConfigRepositoryIndex = serde_json::from_slice(&first_index_bytes).unwrap();
    assert_eq!(parsed.configs.len(), 2);

    let mut first_archives = BTreeMap::new();
    for entry in &parsed.configs {
        assert_eq!(entry.download_url, format!("packages/{}.zip", entry.id));
        let archive = fs::read(root.join("dist").join(&entry.download_url)).unwrap();
        assert_eq!(entry.sha256, sha256_hex(&archive));
        let files = unzip_all(&archive);
        for (name, bytes) in &files {
            assert_eq!(
                bytes,
                &fs::read(root.join("configs").join(&entry.id).join(name)).unwrap()
            );
        }
        first_archives.insert(entry.id.clone(), archive);
    }

    // Verify fixed entry order, DOS timestamp 1980-01-01 00:00:00, and 0100644 unix mode.
    let zeta_zip = &first_archives["zeta"];
    let mut archive = ZipArchive::new(Cursor::new(zeta_zip)).unwrap();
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

    // Rebuilding replaces the entire output directory with byte-identical artifacts.
    let stale_package = root.join("dist/packages/stale.zip");
    let stale_file = root.join("dist/stale.txt");
    fs::write(&stale_package, b"stale").unwrap();
    fs::write(&stale_file, b"stale").unwrap();
    build_repository(root).unwrap();
    assert!(!stale_package.exists());
    assert!(!stale_file.exists());
    assert_eq!(
        fs::read(root.join("dist/index.json")).unwrap(),
        first_index_bytes
    );
    for (id, expected_zip) in &first_archives {
        assert_eq!(
            &fs::read(root.join("dist/packages").join(format!("{id}.zip"))).unwrap(),
            expected_zip
        );
    }

    // Real compiler rejects broken termination YAML with diagnostic detail and preserves dist/.
    fs::write(
        root.join("configs/zeta/term_a.yaml"),
        "retained_items: []\ntermination_rule:\n  condition:\n    check: missing >= 1\n    actions: terminate done\n",
    )
    .unwrap();
    let error = build_repository(root).unwrap_err();
    assert!(error.contains("term_a.yaml"), "unexpected error: {error}");
    assert!(
        error.contains("missing"),
        "diagnostic detail omitted: {error}"
    );
    assert_eq!(
        fs::read(root.join("dist/index.json")).unwrap(),
        first_index_bytes
    );
    assert_eq!(
        &fs::read(root.join("dist/packages/zeta.zip")).unwrap(),
        zeta_zip
    );
}

#[test]
fn rejects_invalid_repository_inputs() {
    // Nested paths
    {
        let temp = TempDir::new("nested");
        write_valid_config(temp.path(), "example", &[("term.yaml", "Default")]);
        fs::create_dir_all(temp.path().join("configs/example/nested")).unwrap();
        let error = build_repository(temp.path()).unwrap_err();
        assert!(error.contains("nested paths are not allowed"));
        assert!(!temp.path().join("dist").exists());
    }

    // Missing manifest
    {
        let temp = TempDir::new("missing-manifest");
        let dir = temp.path().join("configs/example");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("config.yaml"), "schema_version: 2\n").unwrap();
        let error = build_repository(temp.path()).unwrap_err();
        assert!(error.contains("manifest.yaml"));
    }

    // Missing config
    {
        let temp = TempDir::new("missing-config");
        let dir = temp.path().join("configs/example");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("manifest.yaml"),
            "id: example\nname: Ex\ndescription: D\nterminations:\n  - file: term.yaml\n    name: T\n",
        )
        .unwrap();
        let error = build_repository(temp.path()).unwrap_err();
        assert!(error.contains("config.yaml"));
    }

    // Invalid UTF-8
    {
        let temp = TempDir::new("invalid-utf8");
        write_valid_config(temp.path(), "example", &[("term.yaml", "Default")]);
        fs::write(temp.path().join("configs/example/manifest.yaml"), [0xff]).unwrap();
        assert!(build_repository(temp.path()).is_err());
    }
}

#[test]
fn rejects_dist_as_a_file_without_destroying_it() {
    let temp = TempDir::new("bad-output-type");
    let root = temp.path();
    write_valid_config(root, "alpha", &[("term.yaml", "Default")]);
    let dist_path = root.join("dist");
    fs::write(&dist_path, b"stay").unwrap();

    let err = build_repository(root).unwrap_err();
    assert!(err.contains("not a directory"), "unexpected error: {err}");
    assert_eq!(fs::read(&dist_path).unwrap(), b"stay");
}
