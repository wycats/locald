---
title: Architecture Overview
description: High-level map of the single-binary locald system, platform helpers, durable state stores, and subsystem pages.
---

`locald` is a single-binary, host-first local development platform split logically into an ephemeral CLI client (`locald-cli`) and a long-running background daemon (`locald-server`). The daemon supervises host services, routes trusted `*.localhost` HTTPS traffic, and exposes an authenticated seam for external endpoint publishers.

## High-Level Topology

```mermaid
graph TD
    CLI["locald CLI (locald-cli)"] -- "locald.sock (JSON / NDJSON)" --> Daemon["locald Daemon (locald-server)"]
    CLI -- "daemon/control.sock" --> Supervisor["Launch Supervisor / Daemon Control"]
    Editor["VS Code & AI Agents"] -- "locald.sock / MCP" --> Daemon
    Publisher["External Publisher (e.g. guest-sandbox)"] -- "run/publisher-v1.sock (SCM_RIGHTS)" --> Daemon
    Daemon -- "macOS: XPC (locald-helper) / Linux: setuid (locald-shim)" --> Priv["Ports 80/443, /etc/hosts, OS CA Trust"]
    Agent["macOS locald-agent.app (launchd)"] -- "Supervises / Status" --> Daemon
    Daemon -- "Spawns & monitors (PTY / process groups)" --> HostSvcs["Host Services (exec, worker, postgres, site)"]
    Browser["Browser / Clients"] -- "HTTPS :443 / HTTP :80" --> Daemon
    Daemon -- "Host-based Proxy" --> HostSvcs
    Daemon -- "Retained Listener Capability" --> Publisher
```

## Core Components

### Single Binary (`locald`)

One `locald` executable embeds both client and server crates, plus platform companions and (when built with the `ui` feature) the Svelte dashboard and Astro documentation assets:

- **Client (`locald-cli`)**: Ephemeral command interface (`locald up`, `locald try`, `locald logs`, `locald mcp`, etc.). Ensures a daemon is running via the launch supervisor, sends requests over IPC, and renders structured output.
- **Daemon (`locald-server`)**: The runtime authority for service supervision, dual-stack port allocation, Host-header HTTP/HTTPS proxying, on-the-fly TLS certificate issuance, configuration hot reload, and durable state publication.
- **Shared Core (`locald-core` & `locald-utils`)**: Configuration schema (`LocaldConfig`), channel capability gating (`CompiledCapabilities`), durable store types (`ProjectCatalog`, `AvailabilityStore`), atomic file primitives, launch supervision, and cross-platform OS helpers.

### Platform Privilege Boundary

`locald` runs its daemon and every user service unprivileged under the user's UID, delegating only narrow privileged operations to platform-native companions:

- **macOS (`locald-agent.app` + `locald-helper`)**: A signed `launchd` menu-bar agent (`locald-agent.app`) supervises the user daemon, while a signed root `LaunchDaemon` (`com.locald.helper`, communicated with over XPC) binds ports 80/443, updates the managed `/etc/hosts` block, and installs/verifies System Keychain CA trust.
- **Linux (`locald-shim`)**: A version- and byte-verified setuid root leaf executable (`locald-shim`, embedded in `locald` and installed via `locald admin setup`) binds ports 80/443 and passes file descriptors back over `SCM_RIGHTS`, synchronizes `/etc/hosts`, and injects CA trust.

### Durable Stores vs. Ephemeral Runtime

`locald` separates durable user intent from transient process state inside its platform data directory (`~/Library/Application Support/com.locald.locald` on macOS, `$XDG_DATA_HOME/locald` or `~/.local/share/locald` on Linux; isolated under `~/.local/share/locald/sandboxes/<name>/` in `--sandbox` mode):

| Store | Role |
| --- | --- |
| `catalog.json` (v6) | Durable repository, worktree, project, and `ProjectInstanceId` records; domain ownership (`DomainIndex`); agent bindings; published-service declarations. Protected by `catalog.writer.lock`. |
| `instances/<id>/availability.json` | Per-instance desired availability: `Always On` policy, renewable `DemandLease` records, `Pause` generation barrier, 2-minute shutdown cooldown, and `trusted_launch_path`. |
| `state.json` | Minimal runtime ownership ledger (`service_key`, `pid`, OS birth identity + PGID, `container_id`, `status`) used strictly for birth-verified cleanup after daemon restarts — never config or port snapshots. |
| `drafts/<sha256>.json` | Unsaved `locald try` declarations bound to checkout `(device, inode)` until explicitly saved to `locald.toml` or discarded. |
| `catalog-publication.json` & `lifecycle-transaction.json` | Replayable crash-recovery journals keeping catalog, availability, and `/etc/hosts` projections consistent. |

### Host-First Services & External Publisher Seam

Stable `locald` focuses on host-native execution through `ServiceController` (`exec`, `worker`, managed `postgres`, and static `site` services) without requiring container runtimes. Isolated or externally supervised runtimes integrate through `type = "published"` services over the dedicated `run/publisher-v1.sock` transport (`locald-publisher-protocol`): the external runtime owns its own process lifecycle while `locald` owns the stable semantic HTTPS origin, health probing, and routing.

## Key Runtime Flows

### Project Startup (`locald up` / `locald try`)

1. The CLI resolves the nearest project root (or canonical checkout for `locald try`) and ensures a daemon is owned via the forked launch supervisor (`daemon/owner.lock` + `daemon/control.sock`).
2. The CLI sends `EnsureProject` (or `TryProject`) with a semantic demand and `trusted_launch_path` over `locald.sock`.
3. The daemon loads and merges configuration layers (`config.toml` → parent `.locald.toml`/`locald.workspace.toml` → `.env` → `locald.toml`/`Procfile` or `DraftStore`), validates `CompiledCapabilities`, and resolves the checkout to a stable `ProjectInstanceId`.
4. After topologically sorting services via Kahn's algorithm, the daemon stages dual-stack loopback ports (`PortAllocator`/`PortGuard`), materializes any declared generated JSON/JSONC files, injects `PORT` and `${services.*}` variables, spawns host controllers in isolated process groups, and waits for each service's authoritative `ReadinessRequirement`.
5. Durable catalog, domain, hosts, and availability changes commit through `PublicationStore` journals, and `state.json` records OS process birth identities.

### Request Routing

1. A client requests `https://<domain>` on port 443 (or HTTP on port 80, which redirects to HTTPS for owned domains).
2. During the TLS handshake, `CertManager` (`rustls` + `rcgen`) authorizes the SNI hostname against `DomainIndex` and signs an in-memory leaf certificate with the trusted `locald` Root CA.
3. The proxy resolves the `Host` header through `ServiceResolver`: ready managed services proxy to their assigned loopback port; ready `published` services proxy through a retained, cancellable `PublishedRoute` capability; starting or unavailable owned projects render an offline-safe status/loading response rather than falling through.

## Subsystem Map

- [Core](/internals/architecture/core/): Three UDS planes, IPC framing & peer auth, dual-stack `PortAllocator`, `ServiceController`/`ServiceFactory`, `ServiceResolver`, in-memory `LogHub`, System Plane `BroadcastLayer`, and `LOCALD_BUILD_VERSION`.
- [State & Lifecycle](/internals/architecture/state-and-lifecycle/): Launch supervisor, `daemon/owner.lock`, atomic `control.sock` handoff, in-place `execve` restart, durable stores, `PublicationStore` journals, birth-verified `RecoveryGroup` cleanup, per-project `Verifying` isolation, 9-state project lifecycle, and sandbox storage rules.
- [Configuration](/internals/architecture/configuration/): `locald.toml` and `Procfile` discovery, upstream layer cascade and provenance, `features.toml`/`CompiledCapabilities` gating, `${services.*}` interpolation, Kahn's topological sort, debounced hot reload, and xattr-verified generated JSON/JSONC files.
- [Networking](/internals/architecture/networking/): Front-door HTTP/HTTPS listeners, `DomainIndex` Host-only routing, `/etc/hosts` auto-sync, and pure-Rust on-the-fly TLS.
- [Health Checks](/internals/architecture/health/): Authoritative `ReadinessRequirement` precedence, external `published` probes, Linux-only non-authoritative `sd_notify`, and port-mismatch monitoring.
- [Security](/internals/architecture/security/): Leaf Node Axiom, macOS XPC / Linux setuid boundaries, socket peer-credential auth, `ProcessSpawnBarrier`, and dashboard CSRF protections.
- [Privilege & Platform Helpers](/internals/architecture/privilege-and-platform-helpers/): Embedded companion binaries, macOS `locald-agent.app` + `locald-helper` lifecycle and `selfupgrade`, and Linux `locald-shim` discovery, byte integrity, and `doctor`.
- [Publishers](/internals/architecture/publishers/): External publisher protocol (`run/publisher-v1.sock`), Process Ownership Axiom, `SCM_RIGHTS` listener leases, wake barriers, and the `guest-sandbox` seam.
- [Dashboard](/internals/architecture/dashboard/): Embedded Svelte 5 workspace, `/api/state` and SSE `/api/events`, Rack/Stream/Deck surfaces, and log rendering.
- [CLI & Agents](/internals/architecture/cli/): `miette` error reporting and crash logs, preflight checks, CLI manifest surface contract, `locald ai` skills, and `locald mcp`.
- [Editor & Availability](/internals/architecture/editor-and-availability/): Demand-based availability, Git worktree `<slug>.on.<project-domain>` identity, and `locald-vscode` integration.
- [Architecture Vision](/internals/architecture/vision/): Guiding design intent behind the core `locald up → HTTPS → monitor` loop.
