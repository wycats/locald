---
title: "Axiom 3: Managed Ports & DNS"
---


**The user should never have to manually manage ports or `/etc/hosts` for local development.**

## Rationale

"Port conflict hell" is a major friction point. "Which port was that service on again?" is a waste of mental energy. `localhost:3000` is meaningless; `my-app.localhost` is semantic.

## Implications

- **Dynamic Ports**: `locald` binds to a random available port and assigns it to the service via an environment variable (`PORT`). The service _must_ respect this variable.
- **Reverse Proxy**: `locald` runs a reverse proxy on ports 80 and 443 that maps `domain.localhost` -> `127.0.0.1:ASSIGNED_PORT` with trusted local HTTPS.
- **DNS/Hosts**: `locald` ensures that project domains resolve to `127.0.0.1` by automatically managing a delimited block in `/etc/hosts` (via `locald-hosts` and the platform helper; macOS relies on native `.localhost` resolution and only writes custom non-`.localhost` domains).
- **Privilege**: Binding to ports 80 and 443 requires privilege. Rather than running the daemon as root or applying broad capabilities to the main binary, `locald` acquires bound listener sockets from a narrow platform helper (`com.locald.helper` over XPC on macOS, or the setuid leaf `locald-shim bind` on Linux, configured once via `sudo locald admin setup`).

