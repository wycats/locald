# `locald` RFCs

`locald` tracks durable architectural and user-facing decisions in staged RFCs following `/rfc-flow`.

- **Canon (everyday descriptive truth):** [`locald-docs/src/content/docs/`](../../locald-docs/src/content/docs/) (`reference/` and `internals/architecture/`)
- **Full stage-grouped listing:** [`INDEX.md`](INDEX.md) (generated)
- **Template:** [`0000-template.md`](0000-template.md)
- **Stage 0 ideas:** [`ideas/`](ideas/) (unnumbered slugs; WIP cap: 8–10)
- **Numbered RFCs:** flat permanent paths `docs/rfcs/XXXX-slug.md`, with YAML frontmatter `stage: proposal | accepted | available | recommended | withdrawn`.

## Current Epic

**`v0.2.0` Release Readiness & Post-`0.2.0` Nightly Channel**

- Finalize `v0.2.0` release verification (`install.sh`, signed/notarized macOS binaries, `locald selfupgrade`, and stable embedded docs).
- Immediately after `v0.2.0`, add the automated nightly release matrix (nightly binaries + `nightly.docs` publishing) driven by `features.toml`.

## Next Epic

**Linux Parity & `guest-sandbox` Composition**

- Bring Linux lifecycle parity closer to macOS (`admin teardown`, transactional `selfupgrade`, minimal non-container `locald-shim`).
- Explore thin composition with `guest-sandbox` via `locald-publisher-protocol` for isolated microVM/OCI workloads rather than maintaining container/VMM machinery inside `locald`.

## Architecture Map

- **Daemon, IPC & CLI:** `0004-architecture-daemon-cli.md`, `0005-ipc-unix-domain-sockets.md`, `0025-single-binary.md`, `0086-cli-surface-overhaul.md`
- **Routing, TLS & Privilege Separation:** `0010-privileged-ports.md`, `0023-ssl-strategy.md`, `0024-default-domain-localhost.md`, `0104-macos-platform-support.md`, `0110-privileged-capability-acquisition.md`, `0157-macos-distribution-signing-and-selfupgrade.md`
- **Services, Lifecycle & External Publishers:** `0013-process-recovery.md`, `0019-health-checks-hierarchy.md`, `0027-managed-postgres.md`, `0090-managed-site-service.md`, `0155-published-services-and-renewable-endpoint-leases.md`
- **Diagnostics & UX:** `0015-cli-interactive-init.md`, `0073-dashboard-self-representation.md`, `0125-respectful-doctor-output.md`
