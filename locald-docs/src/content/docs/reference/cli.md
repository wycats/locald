---
title: CLI Reference
---

`locald` provides a powerful CLI for managing your development environment.

> **Core focus**: Start everyday development with `locald try` and work on the project. Save when putting the setup in the repo becomes useful; saving is optional. Use `locald up` for a configured project. Optional or experimental commands are secondary.

For the canonical taught vocabulary (verbs/nouns and stability rules), see RFC 0114 “Surface Contract v1”.

## Core Commands

For a complete list of commands and flags, run:

```bash
locald --help
```

### `locald try`

In this source revision, try one daemon-managed host web command in an
unconfigured checkout. Older releases used an attached terminal child.

```sh
locald try 'python3 -m http.server "$PORT"'
locald try --name preview 'pnpm dev --port "$PORT"'
```

One quoted argument is shell source; multiple arguments are literal executable
arguments. Use the quoted form when the command needs `$PORT` expansion.
Returns after readiness. Locald already manages the project. **Draft setup**
means its setup is stored by locald and hasn’t been saved to `locald.toml` yet.
**Keep available** starts On, keeping the project available across terminal closure and locald
restarts until explicit Pause.

Once the service is Ready, it uses the same supervision and recovery before
and after Save. Commands that finish or fail before becoming Ready retain
their output and wait for an explicit retry.

### `locald save [--yes]`

Review and write this checkout's setup to `locald.toml` for sharing with the repo.
Availability and recovery stay the same; Save preserves the current running,
paused or failed state. It preserves the service name chosen by `try` and
refuses to overwrite existing configuration. `--yes` confirms non-interactively.

### `locald discard [--yes]`

Stop this project and remove its unsaved setup from locald after confirmation.
Keeps project files and does not affect other projects. `--yes` confirms non-interactively.

### `locald init`

Initialize a new `locald` project by interactively generating a `locald.toml`.

### `locald up`

Starts the `locald` daemon and the services defined in your `locald.toml`.

It displays a dynamic progress UI that shows the status of builds and service startups.

- **Building**: Shows build progress for services that require it.
- **Starting**: Shows health check status.
- **Ready**: Indicates when services are fully up and running.

If a step fails, the UI will persist the error details for debugging.

### `locald stop`

Without a service name, pause the current project, including a project with a draft setup. Pause persists across locald restart and overrides Keep available. A named service stop remains a service-level operation.

### `locald server shutdown`

**Internal/advanced**: Shuts down the daemon directly. Most users should not need this.

Shutdown the running daemon.

### `locald status`

List running services.

### `locald logs`

Read captured logs. `--follow` continues observing output; Ctrl+C stops observation without pausing the project. From a checkout with a draft setup, output is scoped to that project.

### `locald restart`

Restart a running service.

### `locald monitor`

Open the terminal UI (TUI) to monitor running services.

### `locald dashboard`

Open the dashboard in your default browser.

## Diagnostics

### `locald doctor`

Diagnose whether your machine is ready to run `locald` (especially features that require the privileged `locald-shim` and cgroup-based cleanup).

Typical output includes:

- Whether a privileged shim is installed and usable
- Whether cgroup v2 is available and the locald cgroup root is established
- Suggested next steps (usually `sudo locald admin setup`)

`locald doctor` may also surface **integration availability** (for example, whether a legacy Docker daemon integration is reachable). For details, see [Integrations](/reference/integrations).

Exit code:

- `0` when critical checks pass
- non-zero when critical checks fail

Flags:

- `--json` prints a machine-readable report (useful in CI)
- `--verbose` includes additional evidence details

```bash
locald doctor

# CI-friendly
locald doctor --json
```

## Advanced & Optional Workflows

These commands are useful in specific situations but are not required for the core flow.

### `locald run`

Run a one-off task within the context of a defined service. This injects the service's environment variables (DB URL, etc.) and network context.

Note: `locald exec` currently exists as an alias for `locald run`, but is reserved for a future “attach to an existing runner” workflow. The docs teach `run` as the canonical spelling.

```bash
# Run a database migration using the 'web' service's environment
locald run web -- rails db:migrate
```

Note: This runs the command _locally_ on your machine (as a host process), but with the environment configuration of the service.

### `locald trust`

Install the local Certificate Authority into the system trust store so HTTPS works cleanly.

### `locald admin setup`

Perform one-time privileged setup (install/configure `locald-shim`, cgroups, etc.).
