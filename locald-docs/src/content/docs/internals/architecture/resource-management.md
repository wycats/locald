---
title: "Architecture: Resource Management (Cgroups)"
description: Linux cgroup v2 hierarchy, component sanitization, and current host vs. container scope.
---

On Linux, `locald` defines a deterministic cgroup v2 hierarchy ("Tree of Life") for process isolation and reliable subtree cleanup when container/cgroup execution is engaged.

## Current Scope

- **Host `exec` and `worker` services** do **not** run inside cgroups today (`crates/locald-server/src/service/exec.rs`). They are supervised as user process groups with birth-verified `RecoveryGroup` cleanup.
- **Nightly OCI/CNB container services** (`experimental-containers` / `experimental-cnb`) attach their `libcontainer` runtime bundles to this cgroup hierarchy via `linux.cgroupsPath`, gated on the host cgroup root already being established.
- **Linux parity direction (`ideas/linux-lifecycle-parity.md`)**: stable Linux `locald-shim` is planned to become a minimal non-container helper that does not require cgroups or `libcontainer` for ordinary host services.

## Hierarchy & Name Sanitization

```text
/sys/fs/cgroup/
  └── locald.slice/                    # Global Root (systemd) or /sys/fs/cgroup/locald (direct)
        └── locald-<sandbox>.slice/    # Sandbox Root (e.g., "default", "test")
              └── service-<name>.scope/
                    └── cgroup.procs
```

`<sandbox>` and `<name>` are sanitized by `crates/locald-utils/src/cgroup.rs` into safe cgroup path components:

- Disallowed characters (including `:`) are sanitized to `-`.
- Empty components and parent traversal (`..`) are rejected.

## Anchor vs. Direct Strategies

1. **Systemd Anchor (`PID 1 == systemd`, checked via `/proc/1/comm`)**: `sudo locald admin setup` installs `/etc/systemd/system/locald.slice` with `Delegate=yes` so `locald` owns the subtree as a delegated tenant without conflicting with systemd.
2. **Direct Fallback (non-systemd PID 1)**: `locald` creates `/sys/fs/cgroup/locald` and enables available controllers from `cgroup.controllers` into `cgroup.subtree_control`.

## Teardown Semantics

When a container service has an assigned cgroup path, teardown sends `SIGTERM` to the main PID and then executes privileged cgroup cleanup through `locald-shim` (`cgroup.kill` when available, otherwise recursive `SIGKILL` of `cgroup.procs`), followed by pruning the empty leaf directory. When no cgroup root is configured, cleanup falls back to PID/process-group signaling.
