---
title: "Architecture: Dashboard"
description: "Embedded Svelte 5 dashboard, HTTP/SSE contract, URL-driven navigation, worktree grouping, and log viewers."
---

The `locald` dashboard is a static Svelte 5 web application embedded into the daemon binary and served at `locald.localhost` (and `localhost` when no project claims that host). It gives developers an everyday view of their checkouts, service status, and captured logs, plus a separate multi-service monitoring deck and daemon System Plane.

## 1. Embedded UI Feature vs. Headless Builds

Dashboard and documentation asset embedding is controlled by the default Cargo `ui` feature on `locald-cli` and `locald-server` (`crates/locald-server/Cargo.toml`, `crates/locald-server/build.rs`, `crates/locald-server/src/assets.rs`):

- **Default (`ui` enabled):** `locald-server/build.rs` verifies that `locald-dashboard/build` (SvelteKit `@sveltejs/adapter-static` output) and `locald-docs/dist` exist and are newer than their sources, invokes `pnpm --filter <pkg> build` when stale, copies both trees into `$OUT_DIR/assets`, and embeds them via `include_dir!("$OUT_DIR/assets")`. The docs build channel (`stable` vs. `nightly`, tracked in `.locald-docs-channel`) follows the compiled `experimental-*` Cargo features, and `build.rs` pins `LOCALD_DOCS_SITE=https://docs.locald.localhost` (tracked in `.locald-docs-site`) so hosted Vercel builds using `VERCEL_PROJECT_PRODUCTION_URL` / `VERCEL_URL` cannot leak public canonical URLs into embedded binaries.
- **Headless (`--no-default-features`):** `build.rs` skips Node/pnpm completely and does not embed static assets. Requests to `locald.localhost`, `docs.locald.localhost`, or `docs.localhost` return `503 Service Unavailable` with a short HTML message explaining that the binary was compiled without `ui`, while `/api/*` continues to serve normally.
- **Dev UI proxy:** In debug builds (or when `LOCALD_DEV_UI` is enabled), `dev.locald.localhost` proxies to the local Vite dev server (`LOCALD_DASHBOARD_DEV_PORT`, default `5173`) with WebSocket upgrade support for HMR, while `/api/*` still routes directly to the daemon API router.

## 2. Frontend Stack & Layout

The frontend lives in `locald-dashboard/` and combines four focused layers:

- **Svelte 5 + SvelteKit static adapter:** Reactive state uses Svelte 5 runes (`$state`, `$derived`, `$effect`) alongside Svelte stores (`services`, `projects`, `logs`, `connection`, `toasts`). Wire contracts (`ProjectListEntry`, `ServiceStatus`, `ProjectAvailabilityStatus`, `LogEntry`, etc.) are generated from `locald-core`'s `schemars::JsonSchema` definitions into `locald-dashboard/src/lib/generated/wire-types.ts` via `cargo xtask wire-types`.
- **Layout primitives (`@design-axioms/layout`):** Surfaces such as `ProjectView.svelte` and `DaemonControlCenter.svelte` compose `<axiomatic-layout>` containers (`Stack`, `Cluster`, `Switcher`, `Grid`) with `rem`-based typography so panels stay readable and refuse to clip across narrow viewports.
- **Readable inline logs (`ProjectLogs.svelte` + `ansi-to-html`):** Checkout logs render as regular DOM inside `ProjectView.svelte` so text selection, folding, and copy work naturally. `recordLines()` (`src/lib/project-logs.ts`) strips terminal cursor/erase escapes while preserving ANSI SGR color sequences (`ansi-to-html` with `escapeXML: true`). `readableLogBlocks()` folds **3 or more consecutive blank lines** and **2 or more consecutive identical records** (`×N` with timestamp span) into `<details>` blocks, keyed by stable object-identity `WeakMap` IDs so open folds survive live appends and eviction. Recent history and live output stay in separate sections; a **Raw output** toggle shows verbatim entries, **Download JSON** exports the captured records, and scrolling up pauses auto-follow until **Jump to latest** is pressed.
- **Read-only terminal surfaces (`ghostty-web`):** `Terminal.svelte` loads `ghostty-web` (`FitAddon`, `convertEol: true`, `disableStdin: true`) for the global `Stream.svelte` view, `Deck.svelte` monitoring tiles, and `DaemonControlCenter.svelte` activity pane. Terminals are strictly read-only output viewers (`terminalContainer.inert = true` during initial open so `ghostty-web` cannot steal keyboard focus).

## 3. HTTP API, SSE Transport & CSRF Boundary

`crates/locald-server/src/api.rs` mounts the dashboard API at `/api` on `locald.localhost` (and allows `POST /api/projects/resume-domain` on stopped-project hosts so the proxy's paused-project page can trigger a same-origin resume):

- **State & project reads:** `GET /api/state` returns the current `ServiceStatus[]` list; `GET /api/projects` returns `ProjectListEntry[]` with `ProjectAvailabilityStatus` and optional `DraftInfo`. On failed refreshes, `projectList` retains the last known checkout identities while the connection banner/footer marks data stale.
- **Real-time event stream (`GET /api/events`):** Serves Server-Sent Events (`EventSource('/api/events')`). On connect it emits an initial `: connected` comment so browser `onopen` fires immediately on an idle daemon, replays the daemon's in-memory log snapshot wrapped in `LogReplayStarted` / `Log` / `LogReplayFinished`, and then streams live `Log`, `LogInstanceRetired`, `ServiceUpdate`, and `ServiceListChanged` events. If a slow client lags behind the broadcast channel, the server automatically resubscribes with a fresh replay snapshot and `ServiceListChanged`. The browser store caps retention at **1,000 records per service** (`MAX_LOGS`) and **5,000 records** in the combined stream (`MAX_STREAM_LOGS`). `api.ts` reflects connection state on `document.body[data-sse-connected]` and reconnects with exponential backoff (2s up to 30s).
- **Mutations & CSRF enforcement:** Lifecycle actions (`POST /api/projects/{resume,resume-domain,pause,always-on,remove,save-draft,discard-draft}`, `POST /api/services/{stop-all,restart-all}`, and instance-scoped `POST /api/instances/:instance_id/services/:name/{start,stop,restart,reset}`) pass through `require_same_origin_for_mutations`. Every non-`GET`/`HEAD`/`OPTIONS` request must present an `Origin` whose authority matches `Host`, and any present `Sec-Fetch-Site` header must equal `same-origin`.

## 4. Navigation, Rack Grouping & Everyday Vocabulary

All view state derives from URL query parameters (`src/lib/dashboard-navigation.ts`), written via `goto(..., { replaceState: true, keepFocus: true })`:

- **`?project=<path>`** selects a checkout and opens `ProjectView.svelte`.
- **`?project=<path>&service=<identity>`** narrows `ProjectLogs.svelte` to that service instance while keeping the checkout context in view; an unavailable service identity never silently widens to all services.
- **`?monitor=<id1>,<id2>`** overlays `Deck.svelte` on top of the active `project`/`service` selection. Leaving monitoring (`Back`) removes `monitor` and restores keyboard focus via `returnFocusOrder()` (opener → Expand button → sidebar row → All project logs).
- **No parameters** opens the global `Stream.svelte` view.

`Rack.svelte` and `src/lib/rack-projects.ts` organize the sidebar around current condition and checkout clarity:

- **Everyday condition sections:** Projects sort into `Needs attention` (`Attention`), `Running`, `Stopped`, and `Checkout missing` (`Missing`). `Stopped` and `Missing` start collapsed unless searched or currently selected.
- **Grouped worktree checkouts:** When multiple checkouts share a project name (such as Git worktrees), `checkoutLabel()` computes the shortest distinguishing path suffix and `groupRackCheckouts()` groups same-named checkouts within a section under one Folder heading (`CheckoutGroup`) so worktree names never fight for one row's width. Single-service checkouts render as compact singleton rows.
- **Selection & icons:** A single 2px gutter rule marks the active checkout or service; `j`/`k` and arrow keys traverse `[data-rack-nav]` rows, and `Cmd+K` / `Ctrl+K` opens `CommandPalette.svelte`. Service icons encode ownership and health (`Terminal` for managed services, `AppWindow` for app-managed/published services, `CircleAlert` for problems).
- **`Always On` vs. current state:** Current availability (`Ready`, `Starting`, `Paused`, etc.) is separate from the saved **`Always On`** policy (`KEEP_AVAILABLE_LABEL = 'Always On'` in `src/lib/availability.ts`, indicated by the sidebar pin icon). Inside `ProjectView.svelte`, **Details** exposes the inline `Always On` switch (`KeepAvailableSetting.svelte`); while a project is paused, the switch stays visible with its saved value but read-only (`aria-disabled="true"`) so toggling cannot unexpectedly cross the pause barrier. Failed managed services surface `StartupFailureNotice.svelte` (including a narrow missing-executable hint from captured output), and `DraftActions.svelte` exposes inline Save/Discard controls for `locald try` drafts.

## 5. System Plane (`DAEMON_MONITOR`)

Clicking the Rack footer (`Connected to locald` / `Connecting to locald…` / `Connection lost`) toggles the virtual identity `locald` (`DAEMON_MONITOR`) in `?monitor=locald`, rendering `DaemonControlCenter.svelte` inside `Deck.svelte`:

- **Daemon telemetry:** Displays live SSE connectivity, workspace counts (Projects, Managed, App-managed, Running, Building, Stopped), and a **Restart Managed** control.
- **Daemon log stream:** On the server, `BroadcastLayer` (`crates/locald-server/src/logging.rs`) forwards `tracing` events into the in-memory `LogHub` tagged as `service: "locald"` while excluding `locald_startup` structured timing records (which remain solely in `<data_dir>/daemon/launch-*.log`). `DaemonControlCenter.svelte` embeds a read-only `Terminal` over the combined stream so daemon diagnostics remain inspectable without leaving the browser.
