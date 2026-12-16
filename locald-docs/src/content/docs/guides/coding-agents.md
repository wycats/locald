---
title: Coding Agents
description: Give coding agents fast, accurate access to locald across Claude Code, Codex, Antigravity, VS Code Copilot, and Pi.
---

`locald` ships first-class skills, machine-readable CLI primitives, and an optional allow-listed MCP server so coding agents can inspect and use your running app instead of spawning duplicate dev servers on random ports.

## Quick Setup (User-Level)

Install the three canonical skills for all detected coding-agent hosts on your machine:

```bash
locald ai install
```

This installs:

- **`locald`** (contextual): Everyday loop (`locald up --json`, returned `*.localhost` URLs, passive `locald status --json --no-start`, bounded `locald logs --lines 100`, `locald restart`, and project-vs.-machine failure routing).
- **`locald-config`** (contextual): Authoring workflow that queries `locald capabilities --json`, `locald config schema`, and `locald config check --json` offline so generated configs always match your installed channel.
- **`locald-doctor`** (explicit-only): Host troubleshooting (`locald doctor --json`, helper/CA repair) quarantined out of everyday contextual skill listings so agents stay focused on your project.

Check or remove installations at any time:

```bash
locald ai status
locald ai remove
```

## Sandboxed Hosts (`locald mcp`)

Some coding agents run shell commands inside a sandbox (such as Codex's default macOS Seatbelt profile) that blocks direct Unix socket connections to `/tmp/locald.sock`.

Pass `--mcp` to also register `locald mcp` with Codex and Claude Code:

```bash
locald ai install --mcp
```

`locald mcp` exposes two allow-listed stdio tools so hosts can enforce separate read-only vs. lifecycle approval policies:

- **`locald_read`** (`readOnlyHint: true`): `status`, `logs` (clamped to `1..=500` lines), `capabilities`, `config schema`, `config check`, and `help` (always `--no-start --json`).
- **`locald_action`** (`readOnlyHint: false`): `up`, `restart`, and `stop` with an explicit `project_path` so a long-lived server never guesses CWD across git worktrees. Privileged/admin/shell verbs (`admin`, `server`, `try`, `run`, `--sandbox`) are rejected.

## Solo / Committed Repositories (`locald ai setup`)

User-level installation (`locald ai install`) is the default so you never dirty shared team repositories where teammates may not use `locald`.

For solo repositories (or team repositories where `locald` is a repo standard), you can also add an idempotent marked ambient cue block (`<!-- locald:start -->` ... `<!-- locald:end -->`) to `AGENTS.md`:

```bash
locald ai setup
```

## VS Code Copilot

When the `locald` VS Code extension is installed, Copilot uses the extension's five native `languageModelTools` (`locald_ensure`, `locald_services`, `locald_restart`, `locald_logs`, `locald_open`) with window-backed demand and integrated browser support.
