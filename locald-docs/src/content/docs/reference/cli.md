---
title: CLI Reference
description: Everyday, project setup, and host commands for locald.
---

Run `locald --help` for the grouped command summary, or `locald <command> --help` for full flags.

## Everyday

### `locald up [path]`

Ensures the project's managed services are ready and prints their stable HTTPS URLs. Safe to repeat; if the project is already ready, it returns immediately.

- `--follow` — stream project logs after readiness (`Ctrl+C` stops following without pausing the project).
- `--verbose` — stream startup progress events.
- `--json` — print machine-readable JSON (`EnsureProjectResult` on readiness, `EnsureProjectSuperseded` on supersession, or a classified `project` / `machine` / `no_project` error).

```bash
locald up
locald up --json
```

### `locald status [path]`

Explains desired vs. actual availability, service health, and active URLs for the current project.

- `--all` — list all known projects instead of the current checkout.
- `--no-start` — observe passively without starting an idle daemon.
- `--json` — print machine-readable JSON.

```bash
locald status
locald status --json --no-start
```

### `locald logs [service]`

Reads recent logs for the current project (or one named service).

- `-f, --follow` — stream live logs.
- `-n, --lines <N>` — return at most the last `N` lines in snapshot mode.
- `--no-start` — read passively without starting an idle daemon.
- `--json` — print a JSON array in snapshot mode or NDJSON when following.

```bash
locald logs web --lines 100
locald logs -f
```

### `locald restart [name]`

Restarts the current project when called with no arguments, or restarts a single named service. Supports `--json`.

### `locald stop [name]`

Without a service name, pauses the current project (including a draft setup). Pause persists across `locald` restarts and overrides **Always On**. With a service name, stops only that service. Supports `--json`.

### `locald run <service> <command...>`

Runs a one-off host command with the named service's injected environment variables. Arguments are passed directly to the target executable without shell re-quoting.

```bash
locald run web -- rails db:migrate
```

### `locald dashboard` & `locald monitor`

- `locald dashboard` opens the web dashboard (`https://locald.localhost`) in your default browser.
- `locald monitor` opens the terminal UI (TUI).

## Project Setup

### `locald try [--name <name>] <command...>`

Starts a daemon-managed web command in an unconfigured checkout without writing `locald.toml`. **Always On** defaults to enabled, keeping the project available until an explicit `locald stop`.

```bash
locald try 'pnpm dev --port "$PORT"'
locald try --name preview 'python3 -m http.server "$PORT"'
```

### `locald save [--yes]` & `locald discard [--yes]`

- `locald save` writes the current checkout's draft setup to `locald.toml` without restarting running services.
- `locald discard` stops the project and removes its unsaved draft setup while leaving project files intact.

### `locald init [--name <name>] [--yes]`

Initializes a `locald.toml` in the current directory. When a `Procfile` is present, offers one-step import (`--yes` imports non-interactively).

### `locald config <show|schema|check>`

Offline configuration inspection and validation (no daemon required):

- `locald config show [--provenance]` — display effective global configuration and optional provenance.
- `locald config schema` — print the channel-accurate JSON Schema for `locald.toml`.
- `locald config check [path] [--json]` — validate the project's effective configuration (including upstream workspace layers, `Procfile` fallback, and channel feature gates) without starting services.

### `locald add` & `locald service add`

Adds a service (`exec`, `postgres`, or `site` on stable builds) to `locald.toml` and ensures the project. Refuses to silently shadow an existing `Procfile`-only project; run `locald init` first to import it.

### `locald pin [path]` & `locald unpin [path]`

- `locald pin` enables **Always On** for a project so it stays available across restarts without an active demand.
- `locald unpin` returns a project to automatic demand-based availability.

### `locald registry <list|clean|forget>`

Inspect or prune durable catalog entries while preserving project data under `<data_dir>/instances/`:

- `locald registry list` — list catalogued project locators and pin state.
- `locald registry clean` — reconcile filesystem presence and forget missing non-**Always On** records while preserving project data.
- `locald registry forget <instance-id>` — forget one specific catalogued project instance by its exact `ProjectInstanceId` UUID (including an **Always On** or identity-mismatched `Verifying` entry whose former path now holds a different or `git init`-converted checkout). Stops any running or birth-verified previous workloads for that instance, releases its domain claims, preserves its on-disk data, and never mutates any replacement directory at its former path.

## This Machine & Integrations

### `locald doctor [--json] [--verbose]`

Diagnoses host readiness (privileged helper/shim, Root CA trust, LaunchAgent/cgroups). Exits `0` when all critical checks pass (`Ready (N checks passed).`) and `1` when critical checks fail.

### `sudo locald admin setup` & `sudo locald admin teardown`

- `sudo locald admin setup` performs one-time privileged setup (helper/shim, Root CA trust, port 80/443 binding). On macOS, if the daemon was already running before setup quiesced it, setup automatically restarts it as your user.
- `sudo locald admin teardown` cleanly removes the macOS privileged installation.

### `locald ai <install|setup|status|remove>` & `locald mcp`

- `locald ai install [--host claude|codex|antigravity|copilot|pi] [--mcp] [--dry-run]` installs the canonical `locald`, `locald-config`, and explicit-only `locald-doctor` skills at user level (and with `--mcp`, registers `locald mcp` for Codex and Claude Code).
- `locald ai setup [path] [--dry-run]` adds or updates a marked ambient guidance block in a repository's `AGENTS.md` (opt-in for solo or committed-locald repos).
- `locald ai status [--json]` and `locald ai remove [--host ...]` inspect or remove user-level skill installations.
- `locald mcp` runs the allow-listed stdio MCP server (`locald_read` and `locald_action`) for coding agents whose shell sandbox blocks `/tmp/locald.sock`.

### `locald capabilities [--json]`

Reports the binary's build version, release channel, compiled feature IDs, and `locald.toml` schema SHA-256 digest offline.

### `locald server <start|restart|shutdown>`, `locald tray`, `locald selfupgrade`, `locald trust`

- `locald server` starts, restarts, or shuts down the background daemon directly.
- `locald tray` manages the macOS menu bar agent.
- `locald selfupgrade [--check] [--version <v>]` checks for or installs a release upgrade.
- `locald trust` installs the local Root CA into the system trust store.
