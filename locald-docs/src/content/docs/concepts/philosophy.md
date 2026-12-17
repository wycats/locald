---
title: Philosophy
description: Core design principles and the 12-Factor mental model behind locald.
---

> **Optional background:** For the broader product thesis, see [Vision](/concepts/vision/). This page explains the day-to-day design principles that shape how `locald` behaves on your machine.

`locald` is built around four practical commitments: zero-friction start, host-first execution, a quiet background daemon, and respectful output.

## 1. Zero-Friction Start

Local development slows down when every repository requires hand-managed port tables, copy-pasted `.env` overrides, or bespoke wrapper scripts. `locald` treats starting a checkout as a single repeatable verb:

- **Configured checkouts:** Clone a repo with a `locald.toml` or `Procfile`, run `locald up`, and open the semantic HTTPS URL it prints (`https://my-app.localhost`). Repeating `locald up` is always safe.
- **Unconfigured checkouts:** Run `locald try '<command>'` to put an ad-hoc web server behind `*.localhost` immediately, and promote it with `locald save` only if you want to keep it.
- **Automatic worktree isolation:** Linked Git worktrees receive persistent `<slug>.on.<project-domain>` hostnames automatically, so parallel branches never fight over ports or domains.

## 2. Host-First Execution

Containers are useful when you genuinely need OS isolation, not as a tax on every keystroke. `locald` runs ordinary development services directly as native host processes so editors, language servers, debuggers, file watchers, and native toolchains work at full speed without volume mounts or duplicate runtimes.

At the same time, `locald` enforces strict separation between unprivileged everyday work and the small surface that requires elevated permissions (ports 80/443, `/etc/hosts`, Root CA trust)—delegating only narrow privileged operations to `locald-helper` on macOS or `locald-shim` on Linux.

## 3. A Quiet, Honest Daemon

You should not have to keep a wall of terminal tabs open to keep your services alive, nor should orphaned processes linger after you close a project:

- **Demand-based availability:** `locald` starts services when a CLI command, open VS Code window, or coding agent needs them, cools down after demands end, and lets you opt specific projects into **Always On** or stop them explicitly with **Pause**.
- **Captured observability:** Process stdout and stderr are captured in memory by the daemon and streamed to `locald logs` and the embedded dashboard (`locald.localhost`), so output stays inspectable without terminal-scrollback archaeology.
- **Process ownership honesty:** Services declared in `locald.toml` are owned and supervised by `locald`; externally published services remain owned by their launching tool, and `locald` routes traffic to them without pretending to manage their processes.

## 4. Respectful Output

Command-line tools share a terminal with humans, scripts, and coding agents:

- **Calm by default:** `locald` suppresses noisy ceremony, respects `NO_COLOR` and non-TTY streams, and groups `--help` around everyday intent rather than internal plumbing.
- **Actionable diagnostics:** Expected operational states (such as incomplete host setup or a paused project) report a concise fix line and exit cleanly without dumping crash stack traces; `locald doctor` consolidates related checks into minimal remediation steps.
- **Structured automation:** Everyday inspection and lifecycle commands expose `--json` and passive `--no-start` flags so scripts and agents never scrape ANSI prose or accidentally wake an idle daemon.

## 5. 12-Factor Mental Model

`locald` builds directly on the [12-Factor App](https://12factor.net/) conventions for **Port Binding (Factor VII)** and **Processes (Factor VIII)**:

- **Domains vs. ephemeral ports:** Your service listens on the `$PORT` environment variable assigned by `locald` (an ephemeral loopback port you rarely need to know). `locald`'s reverse proxy listens on standard ports 80 and 443 and routes by `Host` header to the right service port over trusted HTTPS (`https://my-app.localhost`).
- **Processes as first-class citizens:** Each managed service runs as a supervised process with an injected environment (including sibling service URLs and `DATABASE_URL` for managed Postgres), explicit readiness checks, and clean process-group teardown.
