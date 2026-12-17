---
title: Development Setup & Contributor Workflow
description: Building, testing, validating, and maintaining surface contracts in locald.
---

## Prerequisites

- **Rust**: Latest stable toolchain (`rustup`).
- **Node.js & pnpm**: Required for building `locald-dashboard`, `locald-docs`, and `locald-vscode`.

## Workspace Layout

- `crates/locald-cli/` — Main `locald` binary (embeds dashboard, docs, and platform companions).
- `crates/locald-server/` — Daemon orchestration, HTTP/TLS proxy, service controllers, and API.
- `crates/locald-core/` — Leaf crate for config, catalog, availability, identity, and IPC types.
- `crates/locald-helper/`, `crates/locald-helper-protocol/`, `crates/locald-agent/` — macOS privileged XPC helper and menu bar agent.
- `crates/locald-shim/` — Linux setuid leaf helper.
- `crates/locald-hosts/` — Atomic `/etc/hosts` management.
- `crates/locald-publisher-protocol/`, `crates/locald-publisher-client/` — External publisher lease protocol (`RFC 0155`).
- `crates/locald-utils/` — Shared OS, process, daemon launch, cgroup, and privilege helpers.
- `crates/xtask/` — Local and CI validation, packaging, wire-type generation, and RFC index checks.
- `locald-dashboard/` — Svelte 5 web dashboard.
- `locald-docs/` — This Astro Starlight documentation site (the living canon).
- `locald-vscode/` — VS Code extension (direct UDS IPC + Copilot LM tools).
- `e2e/` — Rust (`locald-e2e`) and Playwright (`locald-dashboard-e2e`) E2E suites.

## Local Validation Tiers (`cargo xtask check`)

`lefthook` aligns local hooks with GitHub Actions (`.github/workflows/ci.yml`):

- **`pre-commit`**: `cargo fmt --all`, dashboard lint/typecheck, and `docs/design/` manifesto sync on staged files.
- **`pre-push`**: path-scoped `cargo xtask check` lanes (`--rust --tripwire --pre-push`, `--dashboard`, `--docs`, `--vscode`).
- **Full local CI parity**: `cargo xtask check` (dashboard, docs, and full Rust lane).
- **Full Linux privileged + E2E parity**: `cargo xtask check --full`.

Useful targeted commands:

```bash
cargo xtask check --rust
cargo xtask check --dashboard
cargo xtask check --docs
cargo xtask check --vscode
cargo xtask rfcs check
cargo xtask rfcs index
cargo xtask wire-types --check
cargo xtask deps update
```

## Build Performance

Workspace `dev` and `test` profiles enable `incremental = true`. For faster local Rust cycles (especially on Linux):

- Use `./scripts/fast-build` or `./scripts/fast-clippy` (auto-detects `sccache` and `mold`/`lld`).
- Or opt in manually with `RUSTC_WRAPPER=sccache` and `RUSTFLAGS='-C link-arg=-fuse-ld=mold'`.

## Working on Documentation & Surface Contracts

```bash
pnpm -C locald-docs install
pnpm -C locald-docs dev
```

- **Living canon**: `locald-docs/src/content/docs/` owns present-tense Reference and Subsystem Architecture docs.
- **Design doc sync**: `docs/design/{vision,personas,workflow-axioms,axioms.md,axioms/**}` are synced into `locald-docs/` by `locald-docs/scripts/sync-manifesto.mjs` during builds and `pre-commit`. Always edit the source under `docs/design/`.
- **RFC corpus**: `docs/rfcs/` follows `/rfc-flow`. Regenerate `docs/rfcs/INDEX.md` with `cargo xtask rfcs index` and verify with `cargo xtask rfcs check`.
- **Cross-surface checklist** when changing user-facing behavior:
  - CLI changes: regenerate/verify `docs/surface/cli-manifest.json` (`locald __surface cli-manifest`) and update `reference/cli.md` and `locald doctor` IDs if affected.
  - Config changes: update `reference/locald-toml.md` / `reference/service-types.md` (all fenced TOML blocks are validated by `cargo xtask verify docs`).
  - UI changes: keep semantic `data-testid` anchors stable, update Playwright Lane A baselines when layout changes intentionally, and keep vocabulary aligned (`Always On`, `Pause`, `Stream`, `Deck`).
  - Verify both stable and nightly docs builds via `cargo xtask check --docs`.

## Verified macOS CI Artifacts

The **macOS Build** job builds an Apple Silicon stable binary, runs version/help smoke checks, preserves those exact bytes, runs stable and all-feature test suites, and uploads `locald-macos-aarch64-<run-id>-<attempt>` containing:

- `locald-macos-aarch64.tar.gz` (`locald` + `manifest.json`),
- `artifact.json` (SHA-256 checksums, checked-out Git commit/tree, compiler/host, Mach-O architecture, channel, and run provenance), and
- `SHA256SUMS`.

These CI artifacts verify build/test integrity but are not public signed/notarized releases (which are cut from tagged runs of `.github/workflows/release.yml`).
