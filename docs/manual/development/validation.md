# Validation (CI-Aligned)

> **Core focus**: Validation safeguards the core user flow and minimal setup.

This repo treats **CI as the contract**. If you’re validating a change for review, prefer running the same checks CI runs.

## One command (recommended)

- `cargo xtask check`

This runs the formatting, Clippy, workspace tests, and docs validation/build.

## Rust (CI parity)

- `cargo fmt --all -- --check`
- `cargo clippy --workspace -- -D warnings`
- `cargo test --locked -p xtask`
- `cargo xtask check` (fast mode)
- `cargo xtask check --full` (CI-like mode; includes sudo + e2e on Linux)

## Web (dashboard + docs)

Dashboard:

- `pnpm -C locald-dashboard install --frozen-lockfile`
- `pnpm -C locald-dashboard build`

Docs:

- `pnpm -C locald-docs install --frozen-lockfile`
- `pnpm -C locald-docs build`
