# `locald` Positioning & Messaging Dossier (`v0.2.1` Docs & Evangelism)

**Date:** 2026-12-24  
**Baseline:** `wycats/locald` `v0.2.0` (`de233460`)  
**Audience:** Primary public OSS developers; secondary polished case study for Vercel-style monorepo, microfrontend, worktree, and coding-agent workflows.  
**Evidence base:** Public GitHub repositories & issues (`vercel-labs/portless`, `FiloSottile/mkcert`, `F1bonacc1/process-compose`, `vercel/vercel`, `anthropics/claude-code`, `openai/codex`), public Hacker News discussions (`2019`–`2026`), and anonymized structural themes observed across internal developer workflows (all private/internal specifics stripped).

---

## 1. Executive Thesis — The Real Wedge (and the Trap We Avoided)

### The Trap: Do NOT Pitch `locald` as "Named `.localhost` URLs"
As of December 2026, **`vercel-labs/portless`** (13k+ GitHub stars, Apache-2.0) already owns the *"replace `localhost:3000` with `https://myapp.localhost`"* headline—and it already ships HTTPS on port 443 with auto-trusted local CA, HTTP/2 + RFC 8441 WebSockets, worktree hostnames (`fix-ui.myapp.localhost`), monorepo `portless.json`, `portless mcp`, `portless/sdk`, and **Windows + macOS + Linux** support via `npm install -g portless`.

Pitching `locald` primarily as *"named `.localhost` URLs + HTTPS so you stop memorizing ports"* would pit `locald` head-on against a wildly popular zero-footprint CLI wrapper where `portless` is lighter to install and already supports Windows.

### The True Wedge: **Stop Babysitting Dev Terminals. Turn Your Local Machine Into a Dependable Platform.**
Developers outgrow command-wrapper proxies (`portless`), terminal multiplexers (`overmind`, `mprocs`, `turbo dev`), and heavy container stacks (`Docker Desktop` + `compose`) at the **exact same boundary**: when a project is more than one foreground Node server, or when multiple projects, Git worktrees, databases, and coding agents are alive on one machine at the same time.

**`locald` is a single-binary, daemon-first local development platform**:
1. **Always-there lifecycle, not fragile terminal tabs:** Run `locald try 'pnpm dev --port "$PORT"'` (or `locald up`) once, close the terminal, and your project stays reachable at `https://<project>.localhost` until you explicitly **Pause**—surviving daemon restarts, waking cleanly from `503` loading/paused pages with one-click **Resume**, and tracking editor demand (`locald-vscode`). No terminal babysitting, no `Ctrl-C` signal-forwarding glitches, no dead app when a pane closes.
2. **Whole host-native stacks without Docker Desktop overhead:** Run polyglot services (`exec`, `worker`, `site`, managed `postgres` via `postgresql_embedded`, `depends_on` ordering, real health checks, `Procfile` fallback, and `type = "published"` external leases) at native macOS/Linux speed with zero VM RAM tax or bind-mount lag—and zero Node.js runtime dependency.
3. **Built-in observability & deterministic process safety—for humans and coding agents:** One embedded dashboard (`https://locald.localhost`) with searchable/foldable inline logs, read-only `ghostty-web` terminals, and birth-verified process-group ownership (`locald` owns every process tree it starts and kills cleanly). Agents get structured `locald up --json` (classifying project failures vs. machine setup), bounded `locald logs --lines N --json`, offline `locald config schema`/`check`, `locald ai install`, and allow-listed `locald mcp`—eliminating the real-world failure modes where agents run unscoped `pkill -f` across sibling checkouts or leave invisible orphaned dev servers.
4. **Worktree-native isolation for full stacks, not just one port:** Each Git worktree gets its own persistent `<slug>.on.<project>.localhost` identity, isolated state, and managed services—solving *"worktrees isolate code, not the environment."*

---

## 2. Competitive Landscape & Empirical Breakpoints

| Category & Key Tools | What Developers Genuinely Love | Where They Break Down (Observed Evidence) | How `locald` Compares Honestly |
| --- | --- | --- | --- |
| **Command-Wrapper Proxies** (`portless` ★13k, `localias`, `roxy`) | Instant `npm i -g portless` or `portless run next dev`; zero config for single JS apps; `portless` supports macOS/Linux/Windows, HTTP/2, worktree hostnames, `portless/sdk`, and `--no-tls`. | Still **terminal-scoped**: app dies when terminal dies; wrapper signal handling (`SIGINT`/Turbo double-Ctrl-C) and startup-race false crash errors (`portless#684`, `#661`); no managed Postgres or multi-service dependency supervisor; no built-in logs/dashboard (spawning 3 separate community companions: `portless-manager`, `portless-studio`, `PortlessBar`); requires Node 24+ (breaking Bun-only / Rust / Go setups, `portless#688`). | **Choose `portless`** if you want a lightweight Node CLI wrapper for one foreground web app or need Windows today. **Choose `locald`** when you want a persistent daemon supervising polyglot services + Postgres + dashboard + deterministic process/agent lifecycle without Node. |
| **Local HTTPS & Reverse Proxies** (`mkcert` ★60k, `Caddy` ★80k) | `mkcert` is dead-simple for generating certs; `Caddy` unlocks HTTP/2 multiplexing so local SSE/long-polling doesn't hit Chromium's 6-connection HTTP/1.1 wall (HN `43070612`). | Pure DIY plumbing: you still hand-write `Caddyfile`s, manage ports, wire process supervision, and chase browser trust stores (e.g. Chromium M146 NSS path churn, `mkcert#671`, `#683`). | `locald` bundles pure-Rust `rcgen`+`rustls` TLS, HTTP/2 ALPN, SNI authorization, and `/etc/hosts` convergence automatically with zero `openssl`/`mkcert`/Caddyfile config. |
| **Docker Compose / OrbStack / DDEV** (`ddev` ★4k, OrbStack) | **Production parity** and **arbitrary stateful services** (Redis, MySQL, Kafka, Elastic) with zero host pollution; OrbStack fixes much of Docker Desktop's worst macOS VM sluggishness. | Heavy RAM/battery overhead, VirtioFS bind-mount lag on large `node_modules`/Rust builds, container rebuild loops, VM crashes/suspend freezes, and commercial licensing friction on macOS teams (internal & HN discussions). | **Keep Docker/Compose (or `guest-sandbox` via `type = "published"`)** when you need Linux container parity or non-Postgres stateful services. **Use `locald`** to run host-native app servers + managed Postgres at native speed while composing published endpoints cleanly. |
| **Host Process Managers** (`overmind` ★3.8k, `process-compose` ★3k, `mprocs`/`dekit` ★2.9k, `turbo dev`) | Zero `sudo`, lives in `Procfile`/`package.json`, familiar terminal workflow, fast startup. | Zero routing, zero HTTPS, manual port assignment across projects/worktrees, interleaved or ephemeral logs, and no cross-project awareness or persistent availability after closing the terminal. | `locald` reads existing `Procfile`s out of the box (`locald up` / `locald init`), adding automatic `$PORT` allocation, trusted HTTPS, worktree domains, and a persistent dashboard. |
| **Opinionated Local Platforms** (`Laravel Valet` ★2.6k / `Herd`, `.NET Aspire` ★6.5k, `vercel dev`) | Developers *rave* about Valet/Herd's *"install once, drop a folder in, visit `https://app.test` forever"* magic and Aspire's unified structured dashboard + service orchestration. | Locked to PHP (Valet/Herd) or .NET/Docker (Aspire). `vercel dev` adds per-request proxy latency (`vercel/vercel#10852`), lacks built-in HTTPS (`#12806`), leaks/stalls dev servers (`#17672`, `#17692`), and only models Vercel functions rather than full polyglot local stacks. | `locald` brings the **Valet/Herd "dial tone" magic** and **Aspire-grade observability** to *any* language or framework on the host (`Node`, `Rust`, `Go`, `Python`, `Postgres`, static sites). |

---

## 3. Unprompted Pain Points From Real Developers (Humans & Agents)

### A. Multi-Worktree & Coding-Agent Failure Modes (2025–2026 Surge)
Parallel Git worktrees with Claude Code, Codex, and Cursor have turned local dev infrastructure from a minor annoyance into a daily failure mode:
1. **"Worktrees isolate code, not the environment"** (HN `47121950`, `47238340`): Running 3–8 parallel worktrees immediately collides on ports `3000`/`5173`/`5432`, leaks cookies across checkouts, and breaks once a project has both a backend (Rust/Go/Python), a frontend (Vite/Next), and a database.
2. **Agents killing sibling projects' dev servers:** Real open issues on `anthropics/claude-code` document agents binding an occupied default port without scanning and running unscoped `pkill -f "next-server"` that wipes out sibling projects (`#90070`), or killing whatever process listens on the app's default port without verifying ownership (`#114483`).
3. **Invisible orphaned background servers & signal leaks:** Users file requests on `openai/codex` (`#42244`) just to *see* what dev servers an agent left running, and on `claude-code` (`#118419`) where nested `pnpm` process trees outlive `TaskStop`.
4. **Agent sandbox confinement breaking dev servers:** Sandboxed shells (e.g. Codex macOS Seatbelt, `openai/codex#50945`) fail with `EPERM` when child processes try to bind ports or talk to local sockets—which `locald mcp` (running outside shell confinement with strict allow-listed `locald_read` / `locald_action` tools) solves structurally.
5. **Deterministic browser QA URLs:** Agents verifying UI changes in Chrome/Playwright constantly guess wrong ports or hit ephemeral ports (`localhost:42340`); stable `<slug>.on.<project>.localhost` URLs plus `locald up --json` and `locald logs --lines N --json` make agent verification reliable and cheap in tokens.

### B. Multi-Service & Monorepo Local Dev Pain (Including Anonymized Internal Themes)
Observed across large monorepos, microfrontends, and full-stack teams:
- **Port roulette & custom wrapper drift:** Teams resort to ad-hoc `.zshrc` URL-switching functions, custom `ws` worktree wrapper scripts, or hardcoding port maps across 20+ microfrontend apps (`microfrontends.jsonc`) just to run concurrent local checkouts without collisions.
- **HTTP/1.1 6-connection browser stalls:** Modern apps with SSE streams, live-reloading dashboards, or video/range requests silently deadlock Chromium at 6 connections per origin unless fronted by TLS + HTTP/2 (`locald` v0.2.0 now negotiates HTTP/2 ALPN + coalesces split RFC 9113 `Cookie` headers).
- **OAuth / cookie / CSP friction:** Sharing `localhost:3000` leaks auth cookies across apps and breaks `Secure`/SameSite testing; meanwhile `.localhost` subdomains still have known third-party quirks (e.g. Google OAuth rejecting `.localhost` redirect URIs, `portless#58`) that docs should address honestly upfront instead of letting developers discover them by surprise.

---

## 4. Anti-Confirmation Bias — Why Developers Stick With Simpler Tools & Real Objections to `locald`

If `locald`'s landing page ignores these objections, skeptical senior engineers (HN, Reddit, internal DX teams) will bounce in 15 seconds:

### A. Why People Happily Stick With `pnpm dev`, `portless`, or `docker compose`
1. **Zero-install, zero-commitment adoption:** `pnpm dev` and `turbo dev` require nothing outside `package.json`, and `npx portless` / `npm i -g portless` feels disposable. Asking a whole team to install a Rust daemon + run `sudo` has a real adoption threshold—which is why **`locald try` (zero repo changes required!)** and **`Procfile` support** must lead the story so an individual developer can adopt `locald` unilaterally without convincing their teammates.
2. **Database & service breadth:** Docker Compose gives you Redis, MySQL, ClickHouse, MinIO, and exact prod Linux images in 5 lines of YAML. Today, `locald` ships built-in managed **Postgres** only (other stateful services run via host binaries, `exec`, or external `type = "published"`). We must state this plainly and position `locald` as *complementary* to containers/sandboxes when you need them, not an ideological ban on Docker.
3. **Platform gaps today (`v0.2.0`):**
   - **macOS (`aarch64`/`x86_64`):** First-class, Developer ID signed & Apple-notarized, transactional `admin setup`/`teardown`/`selfupgrade`, menu bar agent.
   - **Linux (`x86_64`/`aarch64`):** Supported and tested in CI, but currently lacks `admin teardown`, transactional `LinuxUpgradePlatform`, and minimal non-container `locald-shim` (tracked as the first post-`v0.2.1` epic).
   - **Windows / WSL2:** Not supported yet (tracked right behind Linux parity).
   Being **explicit and transparent** about platform status builds credibility; hiding it causes immediate backlash.

### B. The Three Sharpest Skeptical Objections (and How to Answer Them)

| Objection | Why Skeptics Raise It | Concrete Answer for Docs & Product |
| --- | --- | --- |
| **1. "Why do I have to run `sudo` for a dev tool?"** | Developers are burned by opaque installers that mutate system files, leave stray root daemons, or break uninstall. | Explain the exact **narrow privilege boundary**: `sudo locald admin setup` runs once to install a tiny, audited platform helper (`com.locald.helper` XPC LaunchDaemon on macOS; setuid leaf `locald-shim` on Linux) that *only* binds ports `80`/`443` and converges `/etc/hosts`—**your app code and the `locald` daemon always run unprivileged as your user**. Show `sudo locald admin teardown` right beside `admin setup` so reversibility is obvious. |
| **2. "Installing a local Root CA is a security hole!"** | Classic HN critique (`#18844520`, `portless#641`): an unconstrained Root CA whose private key sits on disk could sign `github.com` or banking sites if exfiltrated. | Lead with concrete facts: (a) pure-Rust locally generated CA unique to your machine (never shared), `0600` private key permissions, strict SNI authorization (`owned_server_name` refuses to mint certs for any domain not owned in `DomainIndex`), and complete removal via `admin teardown`; (b) **Product action item surfaced by recon:** consider adding X.509 **Name Constraints** (`permitted_subtrees` scoped to `.localhost` / configured local suffixes) to `crates/locald-utils/src/cert.rs` in a near-term security hardening PR so the OS trust store itself enforces the boundary even if `rootCA-key.pem` were ever exfiltrated. |
| **3. "I don't want another background daemon eating RAM or hiding my logs."** | Developers distrust black-box daemons that hide stdout or silently run abandoned projects forever. | Show the **everyday mental model**: `locald` is a single lightweight native Rust binary (zero JVM/Electron/Docker VM), defaults to **demand-based availability** (pause what you aren't using; `Always On` is explicit per checkout), surfaces clean searchable/foldable logs both in `locald logs` and at `https://locald.localhost`, and offers `--sandbox=<name>` for zero-privilege isolated runs in CI/automation. |

---

## 5. Messaging Architecture for the `v0.2.1` Docs Redesign

### A. Proposed Landing Page Structure (`locald-docs/src/content/docs/index.mdx`)
Replace the current Starlight Houston mascot + 4 persona cards with a **crisp, developer-first landing page**:

1. **Hero (Above the Fold):**
   - **Headline:** *"Run your local stack once. Keep working."* (or *"Your local machine, as a dependable development platform."*)
   - **Subhead:** *"A single Rust binary that runs your dev servers and Postgres in the background, gives every project and Git worktree a trusted `https://*.localhost` URL with HTTP/2, and keeps logs, health, and coding agents under one roof—no Docker VM, no terminal babysitting."*
   - **3-line Quickstart block directly in the hero:**
     ```bash
     curl -fsSL https://raw.githubusercontent.com/wycats/locald/main/install.sh | sh
     sudo ~/.local/bin/locald admin setup
     locald try 'pnpm dev --port "$PORT"'
     ```
   - **Primary / Secondary CTAs:** `Get Started` → `/getting-started/` · `How it compares` → `#why-locald` (or `/concepts/why-locald/`) · `Live Dashboard` screenshot right below.

2. **Four Concrete Value Pillars (No Abstract Jargon):**
   - **Try first, commit when ready:** `locald try` works on any repo with zero config changes (`Procfile` works automatically too). Run `locald save` only when you want to commit `locald.toml` for your team.
   - **Always there until you pause:** Close your terminal—your apps stay up across restarts, wake on demand with clean `503` loading/resume pages, and never leak orphan processes.
   - **Worktrees & polyglot stacks without Docker bloat:** Native `exec`, `worker`, `site`, and embedded `postgres` with deterministic `<slug>.on.<project>.localhost` URLs, HTTP/2 ALPN, and zero port collisions.
   - **Built for coding agents, safe by default:** `locald up --json`, bounded `locald logs --lines`, offline `config schema`/`check`, `locald ai install`, and allow-listed `locald mcp`—so Claude Code, Codex, and Copilot never `pkill` a sibling checkout or guess port numbers.

3. **Honest "How `locald` Compares" Table** (concise 4-row table vs. `portless`, `Docker Compose`, `Overmind`/`turbo dev`, and `Valet`/`Herd`—explicitly naming when to use the other tool).

4. **Security, `sudo`, & Platform Status Strip (Upfront Trust):**
   - Plain-English explanation of what `sudo locald admin setup` installs, what runs unprivileged, how `sudo locald admin teardown` removes everything cleanly, and an honest platform badge row (**macOS: Ready & Notarized** · **Linux: Supported, lifecycle parity next** · **Windows/WSL2: Planned**).

### B. Dedicated Case Study Page: **Monorepos, Microfrontends & Parallel Agents (Vercel-Style Workflows)**
Target path: `locald-docs/src/content/docs/guides/monorepos-and-worktrees.md` (linked from Everyday Guides and the landing page):
- **Scenario 1 — Multi-app monorepo + local proxy / microfrontends:** Running a frontend app, API backend, background worker, and embedded Postgres from one `locald.toml` with explicit `depends_on`, health checks, and clean `*.project.localhost` service subdomains (`bare '*' wildcard` from `#267`).
- **Scenario 2 — 4 parallel Git worktrees + coding agents:** Demonstrating `<slug>.on.<project>.localhost` isolation, `locald ai install --mcp` (handling sandboxed Codex shells and Claude Code cleanly), bounded `locald logs --lines 50 --json`, and Playwright/browser verification over HTTP/2 without 6-connection stalls or cookie bleed.
- **Scenario 3 — Composing external/isolated services (`type = "published"`):** Showing how a heavy or isolated workload (such as a sandboxed microVM or external container) plugs into `locald`'s trusted HTTPS front door without putting Docker in the critical path of everyday frontend/backend edits.

### C. Pitfalls & Copy Rules to Enforce During `v0.2.1` Redesign
- **Never** claim `locald` invented `.localhost` routing or ignore `portless`—frame `locald` as the step from *"a proxy wrapper around one terminal command"* to *"a persistent local platform for your whole machine."*
- **Never** hide `sudo` or Root CA trust—own the privilege boundary cleanly and show `admin teardown`.
- **Never** advertise nightly-only features (`containers`, `cnb`, `plugins`) on the stable landing page.
- **Always** note known external caveats accurately in guides (e.g. Google OAuth `.localhost` redirect behavior, macOS vs. Linux parity status).

---

## 6. Product Follow-Ups & Collaborative Interoperability Surfaced by This Recon (Non-Blocking for `v0.2.1`)

1. **`portless/sdk` & ecosystem interoperability:** Rather than positioning `locald` as a hostile fork/replacement for `vercel-labs/portless` (which is actively maintained and adopted across JS/Turbo workflows), explore interoperability along the `portless/sdk` (`registerRoute`) ↔ `locald-publisher-protocol` (`RFC 0155`) seam so projects can adopt `locald` smoothly without lock-in.
2. **Study & align with `portless` security/platform solutions (`X.509 Name Constraints`, Linux NSS, WSL2):**
   - **X.509 Name Constraints on `locald`'s Root CA (`crates/locald-utils/src/cert.rs`):** Constraining newly generated CAs to `.localhost` (plus configured local suffixes) addresses the sharpest security objection (`portless#641`, HN `#18844520`).
   - **Linux Chromium NSS (`~/.pki/nssdb` / Chromium M146 path) & WSL2 dual trust store:** Studying how `portless` handles Linux NSS (`#689`/`#690`) and Windows/WSL2 trust informs `locald`'s upcoming Platform Parity work—and creates opportunities to stay compatible or contribute upstream improvements.
3. **Linux Parity & Windows/WSL2 urgency confirmed:** `portless`'s #1 recurring issue class is Windows/WSL2 (`#15`, `#140`, `#181`, `#283`) and Linux NSS/distro trust (`#267`, `#680`). Our post-`v0.2.1` priority (**Linux Parity → Windows & WSL2 → `guest-sandbox` Composition**) matches real ecosystem demand cleanly.
