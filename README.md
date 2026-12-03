# locald

`locald` is a local development platform: it runs and orchestrates your project services (processes and containers), provides stable local domains + HTTPS, and exposes a dashboard for observability.

## Installation

### Quick Install (Linux)

```bash
curl -fsSL https://raw.githubusercontent.com/wycats/locald/main/install.sh | sh
```

After installation, run the setup to configure privileged operations:

```bash
sudo locald admin setup
```

### Requirements

- **Linux** (x86_64 or aarch64) — macOS support coming soon
- **sudo access** for privileged setup (HTTPS certificates, port binding)

### Alternative: Build from Source

See the [Contributing Guide](CONTRIBUTING.md) for building from source.

This repo is a Rust workspace with a small privileged helper (`locald-shim`) and several supporting packages (dashboard, docs, e2e harness).

Contributing guide: see `CONTRIBUTING.md`.

## Start with your command

The everyday locald experience starts with `try`: bring in the command you
already use and keep working on your project. Save the setup when putting it
in the repo becomes useful. You can keep using the locally stored setup without
saving it.

This source revision introduces managed try; older releases use an attached
command. After privileged setup, `locald try 'pnpm dev --port "$PORT"'` keeps
the app available until explicit Pause, including across locald restarts. Its **draft setup** is stored by locald
until you choose to write it to `locald.toml` with `locald save`. Availability and
recovery work the same before and after saving; Save makes the setup available
for review and sharing in the repo. See [the first-project guide](locald-docs/src/content/docs/getting-started/index.mdx)
and [the accepted design](docs/design/managed-try.md).

## Start here

- **CLI (user entrypoint):** `crates/locald-cli/`
- **Daemon / orchestration:** `crates/locald-server/`
- **Core config + types:** `crates/locald-core/`
- **Privileged shim (setuid root):** `crates/locald-shim/` (security-critical)
- **Utilities:** `crates/locald-utils/`
- **Dashboard (Svelte):** `locald-dashboard/`
- **Docs site:** `locald-docs/`
- **E2E harness:** `e2e/rust/locald-e2e/`

Design/architecture references:

- `docs/PROJECT.md` — current direction, delivery evidence, and colleague-readiness work
- `docs/design/` (axioms, vision, architecture)
- `docs/rfcs/` (decision history)

## Validate like CI

CI is the contract. These commands are intended to mirror what GitHub Actions runs (see `.github/workflows/ci.yml`).

### Rust

Fast, developer-friendly (no sudo, no `locald-e2e`):

- `./scripts/ci-rust-checks-local.sh`

CI-like (includes installing the privileged shim + running `locald-e2e`; requires sudo):

- `LOCALD_PREPUSH_FULL=1 ./scripts/ci-rust-checks-local.sh`

### Web (Dashboard + Docs)

- `pnpm -C locald-dashboard install --frozen-lockfile && pnpm -C locald-dashboard build`
- `pnpm -C locald-docs install --frozen-lockfile && pnpm -C locald-docs build`

### Convenience

- `./scripts/check` runs a fast sanity pass (Rust build + clippy, docs checks/build, and a basic IPC ping via a sandboxed daemon).

## Privileged shim notes

Some features require a privileged shim installed with setuid root permissions.

- Install/repair: `sudo locald admin setup`
- Diagnose readiness: `locald doctor`

The shim is treated as an internal protocol surface; `locald` will instruct you when the installed shim is outdated.
