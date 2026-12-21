# AGENTS.md for cordis-rs

## プロジェクト概要

DSH（DeepSeek Harness）を GPUI/Rust で再実装するための Cordis 互換プラグインランタイム PoC
（Rust Edition 2024、MSRV `1.85`、`AGPL-3.0-or-later`）。

- コアランタイム・サービス・再利用 port は `src/`、統合テストは `tests/`、サンプルは `examples/` に配置する。
- 設計判断と進捗は `docs/ADR-*.md` と `docs/PROGRESS.md`、タスクは `todo.md` を正とする。

## グローバル設定との関係

- 共通規約はグローバル `~/.agents/AGENTS.md`（正本）を継承する。
- 本ファイルは本リポジトリ固有の差分のみを記述する。矛盾がある場合は本ファイルを優先する。

## プロジェクト固有の制約

- `unsafe` の使用は禁止（`scripts/check-no-unsafe.sh` および
  `-D clippy::undocumented_unsafe_blocks` で検査）。
- 呼び出し側は `plugin_ports::` / `core_services::` と名前空間を明示し、glob import を使わない。
- テスト件数・port 数・コアサービス数を変更した場合は `README.md`・`docs/PROGRESS.md`・
  `docs/ADR-001-cordis-runtime-reimplementation.md` を同期する（`scripts/check-doc-counts.sh` で検査）。
- すべての Markdown ファイルは `scripts/check-markdown.sh`（`.markdownlint.json`）を通すこと。

## 検証

```bash
# CI と同一順序のフルローカル検証（cargo-audit 未導入環境のみ AUDIT_SKIP=1 で明示スキップ可）
bash scripts/verify.sh

# 基本 Rust ゲート
cargo fmt --all --check
cargo check --all-targets --locked
cargo test --all-targets --locked
cargo clippy --all-targets --locked -- \
  -D warnings -A clippy::type_complexity -D clippy::undocumented_unsafe_blocks
```

ローカルフックは pre-commit 経由で有効化する（`pre-commit install` と
`pre-commit install --hook-type pre-push`）。`core.hooksPath=.githooks` は
pre-commit 管理と衝突しローカル秘密ゲートを無効化するため設定しない。

CI は `.github/workflows/ci.yml` から `Seduce0068/workflows`（`secret-gates.yml` /
`rust-gates.yml`）へ委譲している。
