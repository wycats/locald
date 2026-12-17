---
stage: idea
---

# Guest-Sandbox Composition via Publisher Protocol

## Summary

Define the clean composition boundary between `locald` and `guest-sandbox` over `locald-publisher-protocol` (`RFC 0155`), enabling isolated microVM and OCI container workloads to receive stable `.localhost` domains, trusted HTTPS, and dashboard visibility without embedding VMM or container-engine machinery inside `locald`.

## Motivation

`locald` is focused on host-first local development orchestration (`exec`, `worker`, `postgres`, `site`, `published`), while isolated VM/container execution has moved into `guest-sandbox`. `locald` already provides the exact seam needed: `type = "published"` declarations plus the `locald-publisher-protocol` v1 Unix-socket lease contract (`acquire`, `rebind`, `renew`, `release`).

Meanwhile, `guest-sandbox` routes guest ports to `127.0.0.1:<ephemeral>` and exposes a local control surface. Composing the two keeps `guest-sandbox` zero-`sudo` (reusing `locald`'s privileged front door, CA trust, and hosts management) and avoids duplicating networking/TLS infrastructure in both tools. Neither tool should require `npm` for general native installation.

## Scope & Open Questions

1. **Publisher client integration:** How `guest-sandbox` links `locald-publisher-client` (or speaks `publisher-v1.sock`) to publish guest-forwarded loopback endpoints and attach them to a project's `type = "published"` declaration.
2. **Lifecycle & sleep/wake handoff:** Mapping `guest-sandbox` VM pause/resume and ephemeral port rebinding onto `RFC 0155`'s renew/rebind fences and health-gated routing.
3. **Diagnostics & UX:** How `locald status`, `locald doctor`, and the dashboard surface a `guest-sandbox`-backed published service (including actionable errors when the sandbox is stopped vs. unhealthy).
4. **Native distribution boundary:** Ensuring native `install.sh` + GitHub Release installation works cleanly for both `locald` and `guest-sandbox` with zero `npm` requirement outside `@vercel/sandbox` users.
