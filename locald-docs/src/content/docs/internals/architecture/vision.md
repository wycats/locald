---
title: Architecture Vision
description: The architectural intent behind locald's host-first workflow, trusted networking, observability, and external runtime seam.
---

> **Core focus**: The core loop is `locald up` (or `locald try`) `→ trusted HTTPS → monitor`. Everything else supports that loop.

This page summarizes the architectural intent behind `locald` so subsystem changes stay aligned with the everyday developer workflow.

## Host-First Execution Pipeline

- **Zero-friction start**: Start a checkout immediately with `locald try`, inherit an existing `Procfile`, or version services in `locald.toml` for `locald up`.
- **Single-binary daemon supervisor**: `locald-server` reconciles desired availability (`Always On`, renewable demand leases, explicit `Pause`) against running host services (`exec`, `worker`, managed `postgres`, and static `site`).
- **Environment and wiring**: Each service receives dual-stack loopback `$PORT`, optional private named listeners, `${services.*}` interpolation, and xattr-verified generated JSON/JSONC runtime configs without cluttering the repository.

## Trusted Networking & HTTPS

- **Stable semantic origins**: Every project checkout — including sibling Git worktrees (`<slug>.on.<project-domain>`) — gets a deterministic `*.localhost` domain.
- **HTTPS by default**: A pure-Rust TLS stack (`rcgen` + `rustls`) issues SNI-authorized leaf certificates on the fly and serves standard ports 80/443 without external CA tools.

## Platform-Native Privilege Boundary

- **Unprivileged daemon and workloads**: Both `locald-server` and user services run under the user's UID.
- **Narrow privileged companions**: Only privileged port binding (80/443), managed `/etc/hosts` synchronization, and OS CA trust touch elevated privileges — via signed XPC `locald-helper` (+ `locald-agent.app`) on macOS and the embedded setuid leaf `locald-shim` on Linux.

## Observability & Control

- **Unified live streams**: Service logs and daemon System Plane diagnostics stream in real time to the embedded Svelte dashboard and CLI (`locald logs`).
- **Authoritative readiness**: Health and dependency ordering rely on explicit `health_check` contracts and service-type TCP/controller readiness checks rather than guessing from process birth alone.
- **Independent recovery**: Per-project `Verifying` isolation and birth-verified process cleanup ensure one unavailable checkout never stalls unrelated projects.

## Live Config Watching & Hot Reload

- **Minimal, predictable watchers**: Per-project `notify` watchers debounce edits to `locald.toml`, `Procfile`, `.env`, and generated-file sources (500 ms) and selectively restart only affected services and their dependents.

## External Runtimes & Nightly Experiments

- **External publisher seam (stable)**: Isolated runtimes such as microVMs or external sandboxes integrate through `type = "published"` services over `run/publisher-v1.sock` — keeping process ownership outside `locald` while sharing trusted HTTPS origins and dashboard visibility.
- **Nightly-gated experiments (`features.toml`)**: WASM plan-transform plugins (`plugins`), Cloud Native Buildpacks (`cnb`), and OCI container services (`containers`) stay strictly quarantined behind nightly Cargo features so they never burden the stable host-first workflow.
