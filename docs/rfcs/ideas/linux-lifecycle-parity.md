---
stage: idea
---

# Linux Lifecycle Parity & Minimal Stable Shim

## Summary

Bring Linux installation, lifecycle management, and privilege separation up to parity with macOS (`RFC 0157`), while trimming the stable Linux `locald-shim` down to the minimal host-service surface (ports 80/443 binding, hosts sync, and cleanup) without requiring cgroups or `libcontainer` for ordinary host services.

## Motivation

macOS now has transactional `sudo locald admin setup` / `admin teardown`, signed companion embedding, `UpgradePlatform`-backed `locald selfupgrade`, and atomic `InstallationRecord` v1 activation for `locald-publisher-protocol` (`RFC 0155`). Linux still lags behind in several concrete ways:

- `locald admin teardown` is not at parity with macOS.
- `locald selfupgrade` lacks a transactional Linux `UpgradePlatform` implementation.
- Stable Linux `admin setup` and `doctor` still assume cgroup v2 setup, and `locald-shim` unconditionally links `libcontainer` even though host `exec`/`worker` services do not run inside containers or cgroups.
- `locald-publisher-protocol` (`RFC 0155`) needs standard-mode atomic `InstallationRecord` activation on Linux.
- Remaining direct `shim::find_privileged()` call sites should be sealed behind `Privileged::acquire` (`RFC 0110`).

## Scope & Open Questions

1. **Minimal stable `locald-shim`:** Feature-gate `libcontainer` / cgroup-only subcommands behind `experimental-containers` so stable Linux builds ship a tiny, auditable leaf helper for `bind`, `sync-hosts`, and process cleanup.
2. **Lifecycle & upgrade parity:** Define `LinuxUpgradePlatform` and `sudo locald admin teardown` semantics (including clean handling of `/usr/local/bin` vs `~/.local/bin` and setuid helper replacement).
3. **Standard-mode `RFC 0155` activation:** Finalize Linux `InstallationRecord` atomic installation and peer-credential / `pidfd` verification on standard Linux hosts.
4. **CI verification:** Establish a practical privileged Linux E2E lane covering setup, teardown, upgrade, and publisher transport.
