---
title: "Architecture: Testing Strategy"
description: Targeted boundary fakes, property tests, sandboxed E2E, Glass Box dashboard tests, and investigation discipline.
---

`locald` tests prioritize real workflows, real OS boundaries, and deterministic recovery paths rather than mock-heavy unit tests.

## Philosophy: Targeted Boundary Fakes Over Mocks

- **No mocking frameworks (`mockall` is not used).** Instead of hijacking call sites, we introduce narrow boundary traits only where OS or timing boundaries genuinely require substitution — for example `UpgradePlatform`, `SetupPlatform`, `FakeClock`, and `FakeDiscovery`.
- **Real temporary filesystems (`tempfile`):** We use real temp directories on disk rather than a synthetic `FakeFileSystem`, because permissions, `flock`, xattrs, atomic renames, and `O_NOFOLLOW` behavior matter to `locald`'s safety invariants.
- **Pure helpers for host probes:** Extract pure mapping and consolidation logic out of OS-probing code so invariants can be tested exhaustively without root privileges.

## Test Layers

### 1. Unit & Integration Tests

- Live alongside crate code (`src/` and `tests/`).
- **Property tests (`proptest`, RFC 0111):** Verify soundness and normalization invariants over large input spaces (for example, `DoctorReport` fix consolidation never invents advice, and canonical remediation commands cannot drift).
- **CLI snapshots (`trycmd`):** Lock down help output and user-facing command contracts in `crates/locald-cli/tests/cli.rs` alongside in-process parity checks against `docs/surface/cli-manifest.json`.
- **Documentation contracts:** `cargo xtask verify docs` validates RFC frontmatter and `INDEX.md`, screenshot references, sidebar links, fenced TOML blocks (`LocaldConfig` parsing), and shell CLI invocations against `docs/surface/cli-manifest.json`.

### 2. Sandboxed Rust E2E (`e2e/rust/locald-e2e/`)

- Exercises the compiled `locald` binary against real OS processes, Unix sockets, and loopback ports.
- Always passes `--sandbox=<name>` so test state, XDG directories, and sockets are isolated from the developer's live daemon.
- Never uses fragile shell lifecycle scripts (`server start &`, `sleep`, `kill $PID`); tests rely on `locald`'s own readiness and `server shutdown` commands.

### 3. Dashboard E2E (`e2e/node/locald-dashboard-e2e/`, RFC 0083)

Playwright tests verify the dashboard using the **Glass Box** strategy:

- **Hybrid assertions:** Trigger an action in the UI, assert DOM state via semantic `data-testid` anchors (and SSE readiness via `data-sse-connected`), and cross-check backend truth via CLI/API rather than trusting pixels alone.
- **Two-lane screenshots:** Lane A Playwright baselines are reviewed and synced to `locald-docs/public/screenshots/`; ad-hoc Lane B debugging captures are never referenced by docs.
- **Triage order:** Assert DOM/state invariants first, debug state transitions second, and inspect pixel diffs last.

## Systematic Investigation Protocol (RFC 0066)

When diagnosing a non-obvious failure:

1. **Observation:** Record exact command, output, exit code, and environment.
2. **Source of truth:** Check code and relevant specs rather than guessing from memory.
3. **The split:** Run a check that eliminates half the search space (for example, CLI vs. daemon vs. helper).
4. **Falsification:** State what an experiment would prove or disprove before running it.
