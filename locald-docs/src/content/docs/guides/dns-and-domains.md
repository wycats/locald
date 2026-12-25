---
title: DNS and Domains
description: How locald assigns .localhost origins, terminates HTTPS with HTTP/2, and keeps /etc/hosts in sync.
---

`locald` gives every project checkout a stable `.localhost` origin and trusted HTTPS over ports `80` and `443`, so your local apps use standard origins without port numbers.

> **Platform note:** `locald` runs on macOS (primary target) and Linux. The OS running your browser must trust the `locald` Root CA (installed once by `sudo locald admin setup`). Native Windows and WSL2 support is planned next after Linux parity.

## Project and Service Domains

If you omit `domain` in `[project]`, `locald` defaults to `<project-name>.localhost`. You can override the project domain or claim explicit subdomains per service:

```toml
[project]
name = "my-app"
domain = "my-app.localhost"

[services.api]
command = "pnpm --filter api dev --port $PORT"
domains = ["api"]

[services.web]
command = "pnpm --filter web dev --port $PORT"
domains = ["@", "*"]
```

- `"@"` claims the project root (`https://my-app.localhost`).
- Plain labels like `"api"` claim `<label>.<project-domain>` (`https://api.my-app.localhost`).
- `"*"` claims single-label wildcards (`https://<tenant>.my-app.localhost`).
- Linked Git worktrees automatically receive a `<slug>.on.<project-domain>` namespace (for example, `https://billing-v2.on.my-app.localhost`) so parallel branches keep distinct origins.

## Trusted HTTPS and HTTP/2

`locald` generates a machine-local Root CA in pure Rust (`rcgen` and `rustls`, with no external `openssl` or `mkcert` dependency) and mints leaf certificates on demand only for hostnames currently owned in its domain index.

The HTTPS listener negotiates HTTP/2 ahead of HTTP/1.1 via ALPN, preventing Chromium's six-connection HTTP/1.1 limit from stalling streaming or SSE endpoints, while keeping HTTP/1.1 WebSocket upgrades working for HMR and live reload.

## One-Time Privileged Setup

Run the privileged setup once after installing `locald`:

```bash
sudo locald admin setup
```

This installs a narrow platform helper (`com.locald.helper` XPC `LaunchDaemon` on macOS; setuid leaf `locald-shim` on Linux) that:

1. **Binds ports `80` and `443`** and hands the listening descriptors back to the unprivileged `locald` daemon.
2. **Installs and verifies Root CA trust** in the system trust store. (You can also re-run trust repair directly with `locald trust`.)
3. **Converges `/etc/hosts` automatically** when needed. On macOS, `localhost` and `*.localhost` resolve natively without touching `/etc/hosts`, so `locald` only publishes custom non-`.localhost` claims. On Linux, `locald` keeps its `# BEGIN locald` / `# END locald` section updated automatically as catalog claims change.

Manual `sudo locald admin sync-hosts` is only a recovery command if `/etc/hosts` was edited externally—you do not need to run it after adding a domain.

Check `locald status` at any time to see the active URLs for your checkout, or `locald doctor` to verify host readiness. When a project is paused, its domain stays owned and renders an offline-safe status page with a **Resume project** action rather than a dead connection.

For platform details, see [Integrations & Platform Support](/reference/integrations/) and [Architecture: Networking](/internals/architecture/networking/).
