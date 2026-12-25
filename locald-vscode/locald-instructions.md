This project's dev services run under **locald**, a daemon that keeps them running and serves each at a trusted HTTPS URL on `*.localhost` (usable directly in the integrated browser without certificate warnings). They are usually already up.

- Before browsing or testing work that needs a live service, call `locald_ensure` (instead of starting a second dev server) to ensure managed services are ready and receive semantic URLs plus publication state. In multi-project or multi-worktree windows, pass `project_path` explicitly when targeting a specific checkout.
- Use `locald_open` when the next action is visual verification in the integrated browser.
- Use `locald_services`, `locald_logs`, and `locald_restart` to inspect availability/output or bounce a managed service after a change. Reading status or logs is observational and never starts a paused project or stopped daemon.
- Externally published services keep their process lifecycle in their owning workflow; follow the publication state and next-step guidance returned by locald instead of restarting them through locald.
- If `locald_ensure` reports a machine setup problem with locald itself, pass its fix line to the user and continue with work that does not need the running app.
