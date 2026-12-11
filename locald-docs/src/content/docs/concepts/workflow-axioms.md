---
title: "Workflow Axioms"
---


These principles guide _how_ we build `locald`, ensuring a high-velocity, high-quality development process.

## 1. Shift-Left Validation (Local First)

**"CI is for Compliance, not Debugging."**

Anything that _can_ go wrong in a local environment _must_ be caught in the local environment. We do not use CI as a remote runner for linting, formatting, or unit tests.

- **Mechanism**: We use tiered local validation:
  - `pre-commit` (`lefthook`): fast formatting and frontend lint/typecheck on staged files.
  - `pre-push` (`lefthook` → `cargo xtask check --rust --tripwire --pre-push` plus path-scoped dashboard/docs/vscode lanes): fail-fast tripwire, `rustfmt`, Clippy (including macOS crates on macOS), workspace unit tests (including in-process CLI surface manifest parity), and stable CLI snapshot tests when `locald-cli` changes. Non-host-platform-only diffs (for example, Linux-only `locald-shim`/`locald-vmm`/`locald-e2e` edits pushed from macOS) defer cleanly to CI.
  - `cargo xtask check`: full local CI parity (full integration test suite, IPC ping verification, narrowed `--all-features` CLI tests, dashboard, and docs).
- **Failure Mode**: If a PR fails in CI due to a lint error, formatting issue, or a broken unit test on the author's platform, it is considered a process failure, not just a code failure.
- **Role of CI**: CI is reserved for:
  - Compliance checks.
  - Full integration, `--all-features`, and end-to-end test matrices.
  - Security scans.
  - AI Code Review.
  - Visual Regression Testing.
  - Cross-platform verification (things you _can't_ easily run locally).

## 2. Regression Testing (The "Never Again" Rule)

**"If it broke once, write a test so it never breaks again."**

Every bug fix must be accompanied by a regression test that reproduces the failure (before the fix) and passes (after the fix).

- **Mechanism**:
  - **Unit Tests**: For logic errors within a single module.
  - **Integration Tests**: For interaction bugs (e.g., CLI commands, file system handling).
  - **Fixtures**: Create minimal reproduction cases in `tests/fixtures/` or `examples/` if necessary.
- **Verification**: The test must be run as part of the standard test suite (`cargo test` or `run-test.sh`).

## 3. Tooling Integrity

**"The tools work for us; we don't work for the tools."**

The development environment must be robust, self-correcting, and honest.

- **The "Universal Fix"**: If CI complains, `scripts/fix` must silence it. This script is the single entry point for all automated remediation (Rust `clippy`, Prettier, ESLint). A developer should never need to memorize which tool fixes which file type.
- **Single Source of Truth**: Build configurations (e.g., `lefthook.yml`) must not duplicate logic defined in scripts. If a script determines where files go, the CI config must derive from that reality, not hardcode a fragile copy.
- **Full-Stack Rigor**: We do not lower standards for non-Rust code. The dashboard and scripts are mission-critical engineering artifacts. They require strict typing, comprehensive linting, and zero warnings. "It's just a frontend" is not an excuse for `any`.

