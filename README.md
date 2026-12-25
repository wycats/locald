# locald

`locald` treats the local machine as a development platform: a background daemon that supervises your project services (host processes, managed Postgres, static sites, and externally published endpoints), gives every checkout and Git worktree a stable `https://*.localhost` origin with HTTP/2, and serves an embedded dashboard at `https://locald.localhost`.

Documentation: [`https://locald.wycats.dev`](https://locald.wycats.dev) (also embedded offline at `https://docs.locald.localhost`).

## Installation

### Quick Install (macOS & Linux)

```bash
curl -fsSL https://raw.githubusercontent.com/wycats/locald/main/install.sh | sh
```

After installation, run the one-time setup to configure privileged operations:

```bash
sudo ~/.local/bin/locald admin setup
```

To upgrade an existing installation in place on macOS or Linux, run `locald selfupgrade`.

### Requirements

- **macOS** (Apple Silicon `aarch64` or Intel `x86_64` — Developer ID signed and Apple-notarized) or **Linux** (`x86_64` or `aarch64`)
- **sudo access** for one-time privileged setup (HTTPS certificates, port binding, helper/shim installation)

### Alternative: Build from Source

See the [Contributing Guide](CONTRIBUTING.md) for building from source.

This repo is a Rust workspace with a small privileged helper (`locald-shim`) and several supporting packages (dashboard, docs, e2e harness).

Contributing guide: see `CONTRIBUTING.md`.

## Start with your command

The everyday locald experience starts with `try`: bring in the command you
already use and keep working on your project. Save the setup when putting it
in the repo becomes useful. You can keep using the locally stored setup without
saving it.

After privileged setup, `locald try 'pnpm dev --port "$PORT"'` keeps
the app available until explicit Pause, including across locald restarts. Its **draft setup** is stored by locald
until you choose to write it to `locald.toml` with `locald save`. Availability and
recovery work the same before and after saving; Save makes the setup available
for review and sharing in the repo. See [the first-project guide](locald-docs/src/content/docs/getting-started/index.mdx)
and [the accepted design](docs/per/managed-try.md).

## Start here

- **CLI (user entrypoint):** `crates/locald-cli/`
- **Daemon / orchestration:** `crates/locald-server/`
- **Core config + types:** `crates/locald-core/`
- **Privileged shim (Linux, setuid root):** `crates/locald-shim/` (security-critical)
- **macOS LaunchAgent & privileged helper:** `crates/locald-agent/`, `crates/locald-helper/`
- **Utilities:** `crates/locald-utils/`
- **Dashboard (Svelte):** `locald-dashboard/`
- **Docs site:** `locald-docs/`
- **E2E harness:** `e2e/rust/locald-e2e/`

Design/architecture references:

- `locald-docs/src/content/docs/` — living Reference and Subsystem Architecture canon
- `docs/design/` — product vision and design axioms (synced into `locald-docs/`)
- `docs/rfcs/` — staged architectural decision records (`/rfc-flow`)
- `docs/per/` — tactical execution records and accepted feature designs (including `docs/per/managed-try.md`)

## Validate like CI

CI is the contract. These commands mirror what GitHub Actions runs (see `.github/workflows/ci.yml`).

### Rust

Fast, developer-friendly (no sudo, no `locald-e2e`):

- `cargo xtask check`
- `cargo test --locked -p xtask`

CI-like full check (includes privileged setup + `locald-e2e`; requires sudo on Linux):

- `cargo xtask check --full`

### Web (Dashboard + Docs)

- `pnpm -C locald-dashboard install --frozen-lockfile && pnpm -C locald-dashboard build`
- `pnpm -C locald-docs install --frozen-lockfile && pnpm -C locald-docs build`

## Privileged setup notes

Privileged operations (HTTPS root trust, ports 80/443, and `/etc/hosts` convergence) use narrow platform companions (`locald-agent.app` and `locald-helper` on macOS; `locald-shim` on Linux), while the `locald` daemon and your project services run unprivileged as your user:

- Install/repair: `sudo ~/.local/bin/locald admin setup`
- Diagnose readiness: `locald doctor`
- Remove on macOS: `sudo ~/.local/bin/locald admin teardown`

These companions are internal protocol surfaces; `locald` will instruct you when an installed companion needs updating.
