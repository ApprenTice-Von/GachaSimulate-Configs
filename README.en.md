# GachaSimulate-Configs

[简体中文](README.md) | English

Official configuration source for [GachaSimulate](https://github.com/Apprentice-Geo/GachaSimulate).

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
