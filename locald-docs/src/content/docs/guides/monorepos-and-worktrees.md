---
title: Monorepos, Worktrees & Parallel Agents
description: Run multi-service monorepos, parallel Git worktrees, and coding agents together without port collisions, cookie bleed, or orphaned dev servers.
---

When a repository has multiple services, or when you open a second Git worktree alongside a coding agent, ad-hoc port numbers stop scaling. Services hardcode each other's URLs, worktrees fight over the same defaults, and agents lose track of which processes belong to which checkout.

This guide walks through how `locald` models multi-service repositories, linked Git worktrees, coding agents, and external `published` services on one machine.

## 1. Multi-Service Monorepo With Clean Subdomains

Declare each service in one `locald.toml` at the repository root. `locald` assigns free ports automatically, injects `$PORT`, wires `depends_on` ordering around real readiness checks, and routes traffic over HTTPS with HTTP/2 ALPN (avoiding Chromium's 6-connection HTTP/1.1 limit on SSE streams and unbundled dev modules):

```toml
[project]
name = "acme"
domain = "acme.localhost"

[services.db]
type = "postgres"
version = "16"

[services.api]
command = "pnpm --filter @acme/api dev --port $PORT"
depends_on = ["db"]
domains = ["api"]
health_check = { type = "http", path = "/healthz" }

[services.web]
command = "pnpm --filter @acme/web dev --port $PORT"
depends_on = ["api"]
domains = ["@", "*"]
env = { NEXT_PUBLIC_API_URL = "${services.api.origin}" }

[services.worker]
type = "worker"
command = "pnpm --filter @acme/worker dev"
depends_on = ["db"]
```

With this configuration:

- `https://acme.localhost` and wildcard tenant/app subdomains (`https://*.acme.localhost`, via `"*"`) route to `web`.
- `https://api.acme.localhost` routes to `api`, and `${services.api.origin}` automatically resolves to the active checkout's API origin (including in linked Git worktrees).
- `db` runs an isolated, managed Postgres instance (`postgresql_embedded`) with no Docker container required.
- `worker` runs alongside the web stack under the same lifecycle and log viewer without claiming a port.

Start or resume the full stack from the repo root:

```sh
locald up
```

Validate any `locald.toml` edit offline before starting services:

```sh
locald config check --json
```

## 2. Parallel Git Worktrees Without Port Collisions

Git worktrees isolate your files, not your ports or cookies. When you spin up a linked worktree for a feature branch or PR review:

```sh
git worktree add ../acme-wt-billing feat/billing-v2
cd ../acme-wt-billing
locald up
```

`locald` automatically assigns the linked worktree its own persistent domain namespace (preferring the branch's final segment, such as `billing-v2` for `feat/billing-v2`; existing persisted allocations or slug collisions can adjust the final slug, and `locald status` always prints the exact URLs):

- Main checkout: `https://acme.localhost`, `https://api.acme.localhost`
- Linked worktree: `https://billing-v2.on.acme.localhost`, `https://api.billing-v2.on.acme.localhost`

Each worktree gets:

- **Isolated origins & storage:** `billing-v2.on.acme.localhost` gets its own browser origin for `localStorage`, IndexedDB, and host-only cookies, and `${services.api.origin}` keeps the worktree frontend talking to `https://api.billing-v2.on.acme.localhost`. *(Note: if your app sets cross-subdomain cookies with an explicit `Domain=`, scope that `Domain` to the active checkout rather than hardcoding the parent `acme.localhost` domain so worktree sessions stay separate from the main checkout.)*
- **Independent lifecycle & logs:** Pause one worktree with `locald stop` while keeping another active, and inspect each checkout's logs separately in `https://locald.localhost`.
- **Clean teardown:** Removing a worktree never leaves orphaned dev servers holding ports behind—`locald` tracks every process group it spawns by process birth identity.

## 3. Running Coding Agents Safely Across Worktrees

When Claude Code, Codex, Copilot, or Antigravity work across parallel checkouts, two failure modes show up repeatedly: agents guessing/colliding on port `3000`, and agents running unscoped `pkill` commands that kill a sibling project's dev server.

Install `locald`'s user-level agent skills (and optionally register `locald mcp` for sandboxed shells such as Codex):

```sh
locald ai install --mcp
```

Agents then interact with the same running stack you see in the dashboard:

- **Deterministic ensure:** `locald up --json` returns exact URLs and classifies failures as **project** vs. **machine** (so an agent fixes broken app code instead of debugging your OS setup).
- **Bounded log inspection:** `locald logs web --lines 50 --json` returns a fixed tail snapshot instead of streaming unbounded logs into context.
- **Zero-guesswork restarts:** `locald restart api` cleanly restarts only the targeted service without touching sibling worktrees.
- **Sandboxed MCP boundary:** `locald mcp` exposes separate read-only (`locald_read`) and lifecycle (`locald_action`) tools requiring an explicit `project_path`, while unconditionally rejecting `admin`, `server`, `try`, `run`, and `--sandbox`.

See [Coding Agents](/guides/coding-agents/) for full host setup details.

## 4. Composing External or Isolated Services (`type = "published"`)

Some workloads genuinely belong outside host execution—for example, a containerized dependency, an isolated microVM sandbox, or a companion tool that manages its own process lifecycle.

Instead of moving your entire frontend and API into Docker, declare that boundary explicitly with `type = "published"`:

```toml
[project]
name = "acme"
domain = "acme.localhost"

[services.sandbox]
type = "published"
```

External publishers connect over `locald`'s `locald-publisher-protocol` Unix socket to bind an ephemeral loopback endpoint to `https://sandbox.acme.localhost` with health-gated routing, trusted HTTPS, HTTP/2, and dashboard status—keeping the rest of your stack fast and native on the host.

## Known Caveats to Plan Around

- **Third-party OAuth providers:** Some providers (notably Google OAuth) reject `.localhost` subdomains as redirect URIs. Keep a note of your provider's callback allowlist policy when wiring local OAuth flows.
- **Database breadth today:** `locald` ships built-in managed **Postgres** (`type = "postgres"`). If your monorepo also requires Redis, MySQL, or queues, run them as host `exec`/`worker` services, in a lightweight container, or behind `type = "published"`.
