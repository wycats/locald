# Validation (CI-Aligned)

> **Core focus**: Validation safeguards the core user flow and minimal setup.

This repo uses a tiered local validation contract backed by GitHub CI.

## Tiers

- **`pre-commit` (`lefthook`)**: Formatting (`cargo fmt --all`), dashboard lint/check, and manifesto doc sync on staged files.
- **`pre-push` (`lefthook`)**: Path-scoped lanes via `cargo xtask check`:
  - Rust: `cargo xtask check --rust --tripwire --pre-push` (untested-change tripwire, `rustfmt`, Clippy including macOS crates on macOS, workspace unit tests including in-process CLI surface manifest parity, plus stable CLI snapshot tests when `locald-cli` changes). On `main`, or when `--pre-push` is omitted, the full Rust lane runs. Non-host-platform-only Rust diffs defer to CI.
  - Dashboard: `cargo xtask check --dashboard`
  - Docs: `cargo xtask check --docs`
  - VS Code extension: `cargo xtask check --vscode`
- **Full local CI parity**: `cargo xtask check` (runs dashboard, docs, and the full Rust lane including integration tests, IPC ping verification, and `--all-features` CLI tests).
- **Full privileged / E2E parity (Linux)**: `cargo xtask check --full` (adds VS Code checks, `sudo locald admin setup`, and `locald-e2e`).

## Composable `xtask check` lanes

- `cargo xtask check` — dashboard + docs + full Rust lane
- `cargo xtask check --rust` — full Rust lane (`fmt`, `clippy`, workspace tests, IPC ping, narrowed `--all-features` CLI tests)
- `cargo xtask check --rust --tripwire --pre-push` — fast PR-branch pre-push gate
- `cargo xtask check --dashboard` — dashboard lint, typecheck, and build
- `cargo xtask check --docs` — docs verification and Astro build
- `cargo xtask check --vscode` — VS Code extension tests and generated output check
- `cargo xtask check --full` — everything above plus Linux privileged shim + E2E tests

## Direct commands

Rust:

- `cargo fmt --all -- --check`
- `cargo clippy --workspace -- -D warnings`
- `cargo test --locked -p xtask`

Web (dashboard + docs):

- `pnpm --filter locald-dashboard install --frozen-lockfile && pnpm --filter locald-dashboard build`
- `pnpm --filter locald-docs install --frozen-lockfile && pnpm --filter locald-docs build`
