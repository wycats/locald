---
title: "Architecture: CLI"
description: "Command structure, miette diagnostics and crash logs, terminal UI conventions, preflight gating, CLI surface manifest, and agent integrations."
---

`locald-cli` (`crates/locald-cli/`) is the single user-facing executable for `locald`. It parses commands with `clap`, validates host readiness before touching the daemon, communicates with `locald-server` over Unix domain sockets, and hosts the offline authoring, coding-agent (`locald ai`), and sandboxed MCP (`locald mcp`) entry points.

## 1. Command Organization & Channel Gating

Root `--help` uses a hand-curated template (`ROOT_HELP_TEMPLATE` in `crates/locald-cli/src/cli.rs`) that groups user-facing commands into three everyday buckets rather than a flat alphabetical list:

- **Everyday:** `up`, `status`, `logs`, `restart`, `stop`, `run` (alias `exec`), `dashboard`, `monitor`.
- **Project setup:** `init`, `try`, `save`, `discard`, `add`, `service`, `config`, `pin`, `unpin`, `serve`.
- **This machine & integrations:** `doctor`, `admin`, `server`, `tray`, `ai`, `mcp`, `capabilities`, `selfupgrade`, `trust`.

Nightly-only commands (`build`, `container`, `plugin`, `distribution`) compile only behind `experimental-*` Cargo features (`features.toml`) and appear under an **Experimental (nightly)** help group only on nightly builds. Internal plumbing subcommands (`ping`, `debug`, `registry`, `project`, `__verify-project`, `__postgres-setup`, `__surface`) are marked `#[command(hide = true)]` so they stay off everyday help while remaining parseable by extensions, tests, and daemon child spawns.

## 2. Error Handling (`miette`) & Black Box Crash Logs

Error reporting separates expected operational outcomes from unexpected failures (`crates/locald-cli/src/main.rs`, `error.rs`, `crash.rs`):

- **Structured diagnostics (`CliError`):** `CliError` derives `miette::Diagnostic` and wraps `DaemonError` (six stable codes `locald::daemon::{not_running,connection_refused,permission_denied,connection_failed,socket_env_not_allowed,error}` with actionable help text), `ConfigError`, `Other`, and `Expected`.
- **`Expected` vs. unexpected crash reports:** `main()` installs a fancy `miette` hook (respecting color detection) and a `std::panic` hook. When `run_main()` returns `CliError::Expected` (for example, a superseded `up`, incomplete host setup, or rejected editor session action), `main()` writes the error to stderr (ignoring broken pipes) and exits `1` without writing a crash report. Any panic or unexpected `CliError` routes through `crash::handle_crash()`, which prints the diagnostic and writes a timestamped **Black Box** report (`crash-YYYYMMDD-HHMMSS.log`, pruned to the 50 newest files, containing version, argv, filtered environment variables `LOCALD_*`/`PATH`/`SHELL`/`TERM`, and debug error details) to `<project_state>/crashes` when `locald.toml` is present in CWD, `<sandbox_data>/crashes` in sandbox mode, or `<data_local_dir>/locald/crashes` globally (falling back to `/tmp/locald-crashes`).
- **Read-only child isolation:** The hidden `__verify-project` subcommand executes and exits before installing either the `miette` hook or the crash reporter so read-only checkout inspection can never mutate project or global state on panic.

## 3. Terminal Output, TUI & Legacy History

`locald-cli` uses a pragmatic mix of output layers matched to command shape:

- **Color & TTY hygiene (`style.rs`):** `style::configure_colors()` disables ANSI colors whenever `NO_COLOR` is set or stdout is not a TTY, and provides Unicode/ASCII fallback glyphs via `console::Emoji`.
- **Interactive flows & progress:** Long-running TTY operations (`locald up`, `locald admin setup`/`teardown`, `ProgressRenderer` over streamed `BootEvent`s) use `cliclack` intros, spinners, and outros. `locald doctor` installs a scoped `DoctorCompactTheme` on color TTYs to avoid excessive spacer lines and wraps long clauses cleanly. Interactive prompts (`locald init`, `locald save`/`discard`, first-run Linux setup) use `dialoguer::{Confirm, Input}`.
- **Machine-readable `--json`:** Automation-facing commands (`up`, `status`, `logs`, `restart`, `stop`, `config check`, `capabilities`, `doctor`, `ai status`, `debug identity`, `project *`) support `--json`. When `--json` is active, interactive chrome is suppressed and stdout contains only JSON (`locald up --json` emits structured `project` / `machine` / `no_project` failure classes on error; `locald logs --json` emits a JSON array in snapshot mode and NDJSON with `--follow`).
- **Lightweight status TUI (`monitor.rs`):** `locald monitor` is a compact `ratatui` + `crossterm` full-screen list that polls `IpcRequest::Status` every 500ms, color-codes managed and published service states (including publication guidance and port-mismatch warnings), and exits on `q`. It is intentionally a read-only status list rather than a split-pane log multiplexer.
- **Legacy history (`history.rs`):** `locald add last` reads the final line from `${XDG_DATA_HOME:-$HOME/.local/share}/locald/history` for compatibility with older attached-try history; current managed drafts use `locald save` instead.

## 4. Fail-Closed Preflight & Passive Bypass List

Before dispatching most commands, `run_main()` runs `utils::verify_shim()` (`check_installation()` in `crates/locald-cli/src/utils.rs`):

- **macOS:** Collects the privileged installation report via `macos::collect_preflight_report(daemon_running)` and fails closed with `CliError::Expected` if any critical check fails (directing the user to `sudo locald admin setup`). When the daemon is already alive and answers `Ping` with `Pong`, steady-state CLI preflight skips only the `/usr/bin/security`-spawning `macos.ca.trust` probe (marking it `Skip`) while still running all 10 local companion-binary, LaunchAgent, CA-material, and XPC helper-authorization checks so upgraded or mismatched binaries fail closed before touching the running daemon. Cold starts, stopped daemons, `locald server start` (`check_installation()` inside `run_with_preflight`), and `locald doctor` always run the full 11-check report including the live system trust-store probe; run `locald doctor` to detect a manually untrusted Root CA while the daemon remains running.
- **Linux:** Rejects running inside a container (`is_probably_container()`), locates the setuid sibling `locald-shim` via `locald_utils::shim::find_privileged()`, and verifies exact byte equality against the embedded `SHIM_BYTES` (offering interactive first-run setup on a TTY when absent, or opt-in auto-fix when `LOCALD_SHIM_AUTO_FIX=1`).
- **Sandbox bypass:** Active `--sandbox` runs (setting `LOCALD_SANDBOX_ACTIVE=1`, rewriting `XDG_*` directories and `LOCALD_SOCKET` under `~/.local/share/locald/sandboxes/<name>/`) skip host privileged preflight so tests and CI run unprivileged.
- **Passive, offline, and repair bypass (`skip_verify` in `main.rs`):** Commands that must work before setup completes or without mutating host state bypass `verify_shim()`: `admin setup|teardown`, `doctor`, `server start|restart|shutdown`, `debug identity`, `trust`, `__surface`, `init`, `ai`, `mcp`, `status --no-start`, `logs --no-start`, `config`, `capabilities`, `selfupgrade` (plus nightly `plugin create|install` and `distribution create`). `server start` runs `check_installation()` inside `locald_server::run_with_preflight` *after* lifecycle control and launch logging are established so startup failures remain observable and stoppable.

## 5. Machine-Checked CLI Surface Manifest

`locald __surface cli-manifest` (`crates/locald-cli/src/surface_manifest.rs`) walks the live `clap::Command` tree and emits a deterministic JSON inventory (`schema_version: 1`) of every subcommand, alias, hidden flag, and argument.

Two CI checks lock documentation to the compiled binary:

1. A unit test in `surface_manifest.rs` compares the compiled stable `Cli::command()` output against the committed `docs/surface/cli-manifest.json`.
2. `cargo xtask verify docs` (`crates/xtask/src/docs.rs`) parses every `locald ...` invocation inside shell code blocks across `README.md` and `locald-docs/src/content/docs/` and validates every subcommand and flag against `docs/surface/cli-manifest.json`.

## 6. Coding Agents (`locald ai`) & MCP Security Boundary (`locald mcp`)

`locald` embeds its agent integration assets directly into the binary (`crates/locald-cli/src/ai.rs` and `mcp.rs`):

- **Embedded skills (`agent-skills/`):** `locald ai install` writes three skills via `include_str!`—contextual `locald` and `locald-config`, plus explicit-only `locald-doctor`—into user-level skill directories for detected hosts (`claude`, `codex`, `antigravity`, `copilot`, `pi`). For Codex, `locald-doctor` also receives an `agents/openai.yaml` sidecar setting `policy.allow_implicit_invocation: false`. Passing `--mcp` registers `locald mcp` with Codex and Claude Code using their native CLI commands.
- **Opt-in `AGENTS.md` marker hygiene:** `locald ai setup` idempotently upserts `agent-skills/ambient.md` inside `<!-- locald:start -->` … `<!-- locald:end -->` markers without touching surrounding text. Ambient cues stay strictly focused on the everyday loop (`locald up`, `logs`, `restart`) and deliberately omit `doctor` and `--sandbox` so agents do not wander into machine troubleshooting or test sandboxes during ordinary work.
- **Allow-listed stdio MCP server (`locald mcp`):** Built for hosts whose default shell sandbox (such as Codex's macOS Seatbelt profile) blocks `/tmp/locald.sock`. It speaks newline-delimited JSON-RPC 2.0 on stdout (diagnostics on stderr) and exposes two narrow tools so hosts can separate read-only vs. lifecycle approvals:
  - **`locald_read` (`readOnlyHint: true`):** Allows only `status`, `logs [service] [--lines N]`, `capabilities`, `config schema`, `config check`, and `help`. Always injects `--no-start` and `--json`, clamps log snapshots to `1..=500` lines (default `100`), rejects `--follow`, and requires an existing absolute `project_path` directory for project-scoped verbs (`status`, `logs`, `config check`).
  - **`locald_action` (`readOnlyHint: false`):** Allows only `up`, `restart [service]`, and `stop [service]`, always requires an existing absolute `project_path` (so a long-lived stdio server never guesses CWD across Git worktrees), and forces `--json`.
- **Execution guardrails:** Every tool call is parsed with non-exiting Clap structs (`try_parse_from`), bounded to `MAX_ARGV_LEN = 16` tokens, dispatched directly via `std::process::Command::new(current_exe)` with no shell interpolation, and output-capped at `256 KiB`. Privileged, daemon-control, ad-hoc shell, and sandbox verbs (`admin`, `server`, `try`, `run`, `selfupgrade`, `--sandbox`) are unconditionally rejected.
