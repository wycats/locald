---
title: Dashboard Workspace
description: How the locald dashboard organizes projects, checkouts, availability, logs, and monitoring.
---

The `locald` dashboard (served at `locald.localhost`) is an everyday workspace for identifying the checkout you are working in, opening its application, understanding whether it is available, and reading its captured output.

<div class="screenshot-wide">

[![Dashboard overview showing the Rack sidebar, project view, and log surfaces](/screenshots/dashboard-overview.png)](/screenshots/dashboard-overview.png)

</div>

## The Rack (Sidebar)

The left sidebar (“The Rack”) groups registered projects by their **current condition** rather than static project folders:

- **Needs attention**: projects with failed, degraded, or unhealthy services.
- **Running**: projects currently ready, starting, building, or cooling down.
- **Stopped**: paused and inactive projects (collapsed by default).
- **Checkout missing**: registrations preserved for checkouts no longer present on disk (collapsed by default).

Searching in **Find a project…** searches across every section, including collapsed ones. When multiple Git worktrees or checkouts share a project name within a section, the Rack groups them under one folder heading and labels each checkout with the shortest distinguishing path suffix. Single-service checkouts render as compact rows.

A single gutter marker identifies the selected checkout or service. Service icons communicate ownership and health at a glance: a terminal icon for `locald`-managed services (green when healthy, amber when starting or building, neutral when stopped), an application-window icon for app-managed (published) services, and a red alert icon for problems. You can navigate the Rack with `j`/`k` or arrow keys, and open the command palette with `Cmd+K` / `Ctrl+K`.

## Project View & Availability

Selecting a checkout opens its **Project View**, showing the full checkout path, a primary **Open** link when its app is ready, its services, and inline logs.

Current availability and saved policy answer two distinct questions:

- **Status** (`Ready`, `Starting`, `Paused`, `Stopped`, `Failed`, etc.) reports what the project is doing right now.
- **`Always On`** (inside **Details**, and indicated by the pin icon in the Rack) controls whether `locald` keeps the project's managed servers running even when your editor and browser are closed. When **Always On** is Off, **Details** explains which active source (editor window, CLI command, agent, or Resume) is keeping the project up. Browser visits do not renew availability.
- **Pause** is an explicit stop barrier that overrides **Always On** until you explicitly resume or start new activity (`locald up`, **Resume**, or focusing the project in VS Code). While a project is paused, the **Always On** switch stays visible with its saved value in a read-only state so changing the policy cannot unexpectedly resume it.

For unsaved `locald try` setups, the project header surfaces inline **Save** and **Discard** actions. When a managed service fails to start, a compact notice summarizes the issue (including a missing-executable hint when captured shell output identifies one) with the full diagnostic tucked behind a disclosure.

## Inline Logs, Stream & Monitoring (The Deck)

- **Scoped Project Logs:** Selecting a checkout shows readable DOM logs from all of its managed services; selecting a single service in the Rack narrows inline logs to that exact service instance without leaving the project context. Readable mode strips cursor/erase noise while keeping ANSI colors, folds three or more consecutive blank lines and consecutive repeated records (`×N`), separates **Recent history** from **Live** output, and offers **Raw output** and **Download JSON** (retaining up to 1,000 records per service). App-managed services explain where their owning application keeps logs.
- **All Project Logs (The Stream):** Clicking **All project logs** at the top of the Rack switches to a single, time-ordered, read-only `ghostty-web` stream across every managed service with live text filtering.
- **Monitoring (The Deck):** Clicking **Expand** from a project's Logs toolbar opens **Monitoring** with precisely the managed services currently in view, tiled as read-only terminal panes. Monitoring overlays the current URL (`?monitor=...`) while preserving `?project=` and `?service=`, so **Back** returns you to the same checkout and restores keyboard focus. Adding or removing monitored services changes only the view—never the running processes.

## The System Plane

The Rack footer displays the live SSE connection state (`Connected to locald`, `Connecting to locald…`, or `Connection lost`) and toggles the **Daemon Control Center** (`?monitor=locald`) inside Monitoring:

<div class="screenshot-wide">

[![System Plane view showing the Daemon Control Center and recent daemon activity](/screenshots/dashboard-system-plane.png)](/screenshots/dashboard-system-plane.png)

</div>

The System Plane shows connection health, workspace service counts (managed vs. app-managed, running, building, stopped), a **Restart Managed** button, and a read-only activity log stream—letting you inspect `locald` itself without switching back to a terminal.
