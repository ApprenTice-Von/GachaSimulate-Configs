# GachaSimulate-Configs

[简体中文](README.md) | English

Official configuration source for [GachaSimulate](https://github.com/ApprenTice-Von/GachaSimulate).

Follow the [YAML v3 syntax](https://github.com/ApprenTice-Von/GachaSimulate/blob/616c669c2ecde0e50370db83a73530e547955ccc/docs/YAML_CONFIG_SYNTAX.md). Declare `schema_version: 3` only in `config.yaml`. Match the directory name to the manifest ID. Separate words in package IDs and termination filenames with hyphens.

`Cargo.toml` and `Cargo.lock` pin the `gachasimulate-config` Rust compiler and repository contract revision used to validate and package `configs/`. The generated `dist/` is committed and CI rejects uncommitted, stale, or untracked changes to it.

```bash
cargo run --locked -- build
```

Run the full verification suite before pushing:

```bash
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test --locked
cargo run --locked -- build
test -z "$(git status --porcelain=v1 --untracked-files=all -- dist/)"
```
