---
title: CI Automation & Sandboxing
description: Running isolated locald instances safely in CI pipelines and automated tests.
---

`locald` supports explicit **Sandbox Mode** (`--sandbox=<name>`) so CI jobs, integration tests, and parallel automation can run completely isolated daemon instances without touching your primary daemon, privileged ports, or `/etc/hosts`.

## Sandbox Isolation Guarantees

Passing `--sandbox=<name>` (a global CLI flag accepted by every `locald` subcommand) isolates state under `~/.local/share/locald/sandboxes/<name>/` and sets scoped environment variables for the `locald` process and its children:

- **Isolated directories:** Rewrites `XDG_DATA_HOME`, `XDG_CONFIG_HOME`, and `XDG_STATE_HOME` to `<sandbox_root>/{data,config,state}`. Even on macOS—where standard mode uses `~/Library/Application Support`—explicit sandbox mode honors these XDG paths so sandboxes stay completely separate from everyday state.
- **Isolated IPC socket:** Sets `LOCALD_SOCKET=<sandbox_root>/locald.sock` and `LOCALD_SANDBOX_ACTIVE=1`. Setting `LOCALD_SOCKET` manually without `LOCALD_SANDBOX_ACTIVE` is rejected fail-closed so scripts cannot accidentally talk to the wrong daemon.
- **Unprivileged operation:** Sandbox mode skips privileged helper/shim preflight checks (`locald admin setup` is not required) and supports unprivileged proxy port overrides (`LOCALD_HTTP_PORT`, `LOCALD_HTTPS_PORT`, which are rejected outside sandbox mode).

For parallel jobs on the same runner, give each job a unique sandbox name (for example `--sandbox=ci-${GITHUB_RUN_ID}`).

## Preflight Checks (When Testing Standard Host Setup)

If a CI job tests standard-mode host readiness rather than an isolated sandbox, use `locald doctor --json` for machine-readable gating (exits `0` when all critical checks pass, `1` otherwise):

```bash
# Human-readable host readiness report
locald doctor

# Machine-readable JSON report for CI gating
locald doctor --json
```

## Scripting a Full Lifecycle

`locald up` automatically launches the sandboxed daemon under its lifecycle supervisor, waits until all managed services pass readiness checks, prints their URLs (or JSON with `--json`), and returns—no `&`, `sleep`, or `kill $PID` loops are needed. Always shut down the sandbox cleanly with `locald --sandbox=<name> server shutdown` so managed services exit gracefully and coverage/logs flush:

```bash
# Start the sandboxed daemon and wait until all services are ready
locald --sandbox=ci-test up --json

# Run tests with the service's injected environment (e.g. DATABASE_URL)
locald --sandbox=ci-test run web -- npm test

# Inspect recent logs passively if a test fails
locald --sandbox=ci-test logs --no-start --lines 200

# Shut down the sandbox cleanly (run inside an EXIT trap in CI scripts)
locald --sandbox=ci-test server shutdown
```

## GitHub Actions Example

Build the CLI from `crates/locald-cli` (pass `--no-default-features` in CI when you do not need the embedded web dashboard or Node/pnpm toolchain):

```yaml
steps:
  - uses: actions/checkout@v4

  - name: Install Rust
    uses: dtolnay/rust-toolchain@stable

  - name: Build locald (headless)
    run: cargo install --path crates/locald-cli --no-default-features

  - name: Start Services and Run Tests
    run: |
      set -euo pipefail
      SANDBOX="ci-${GITHUB_RUN_ID}"
      trap 'locald --sandbox="$SANDBOX" server shutdown || true' EXIT

      locald --sandbox="$SANDBOX" up --json
      locald --sandbox="$SANDBOX" run api -- npm test
```

> **Note on Linux publisher tests:** On Linux sandboxes running on hosts that cannot suspend during a short CI job, you can pass `--sandbox-no-host-suspend` alongside `--sandbox=<name>` to opt into the explicit no-suspend wake monitor for external publisher testing.
