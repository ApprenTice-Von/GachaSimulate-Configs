# GachaSimulate-Configs

简体中文 | [English](README.en.md)

这里是 [GachaSimulate](https://github.com/ApprenTice-Von/GachaSimulate) 的官方配置仓库。

配置遵循 [YAML v3 语法](https://github.com/ApprenTice-Von/GachaSimulate/blob/616c669c2ecde0e50370db83a73530e547955ccc/docs/YAML_CONFIG_SYNTAX.md)，仅在 `config.yaml` 中声明 `schema_version: 3`。目录名与清单中的包 ID 一致，包 ID 和终止文件名使用短横线分词。

## 构建配置包

新增或修改配置时，请编辑 `configs/` 下的源文件，然后在仓库根目录运行以下命令。

```bash
cargo run --locked -- build
```

打包器会校验配置，在 `dist/packages/` 下生成 ZIP 包，并更新索引 `dist/index.json`。请将生成的文件与配置源文件一起提交。

`Cargo.toml` 和 `Cargo.lock` 将 Rust 配置编译器 `gachasimulate-config` 和仓库格式定义锁定到主仓库的同一提交。

## 推送前检查

提交后运行以下命令。CI 会重新构建配置包，如果 `dist/` 下有未提交的改动或未跟踪的文件，检查就会失败。

```bash
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test --locked
cargo run --locked -- build
test -z "$(git status --porcelain=v1 --untracked-files=all -- dist/)"
```
