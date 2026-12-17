---
title: "Architecture: Container Runtime"
description: Nightly-only Linux OCI and Cloud Native Buildpacks (CNB) container internals via locald-shim and embedded libcontainer.
feature: containers
---

> **Nightly-only Linux internals**: Embedded OCI container and Cloud Native Buildpacks (CNB) execution (`experimental-containers` and `experimental-cnb` in `features.toml`) is **retired from stable `locald` builds** and gated exclusively to nightly Linux builds. On stable builds, `CompiledCapabilities` rejects `type = "container"` and `[services.*.build]` at configuration load time. Future isolated container and microVM execution is being re-evaluated via external runtimes such as `guest-sandbox` composing over `locald-publisher-protocol` (see [Architecture: External Publishers](/internals/architecture/publishers/)).

This document summarizes the nightly-only Linux container engine implemented across `crates/locald-oci/`, `crates/cnb-client/`, `crates/locald-builder/`, and `crates/locald-shim/`.

## 1. The "Rootless" Contract

Nightly container execution runs without a persistent root container daemon (there is no Docker or `bollard` integration in `locald`), using **User Namespaces** orchestrated by the privileged leaf binary `locald-shim`:

- **No root daemon**: The `locald-server` daemon stays unprivileged. `locald-shim` (setuid root on Linux) sets up namespaces, mounts, and cgroups for each bundle via an embedded `libcontainer` runtime and pivots into the configured user namespace.
- **Host-to-container UID mapping**: The invoking host user (e.g., `uid=1000`) is mapped to container UID `0` (`root`), so container processes have root semantics inside the namespace while files written on the host remain owned by the unprivileged user.

## 2. Three-Crate Layering

Nightly container and buildpack support is split across three internal crates:

- **`crates/locald-oci/`**: OCI image fetching (`ImageFetcher`), OCI image layout extraction, and OCI Runtime Spec (`config.json`) generation (`runtime_spec.rs`), including standard mounts (`/proc`, `/dev`, `/dev/pts`, `/tmp`, and conditional `/sys`).
- **`crates/cnb-client/`**: Cloud Native Buildpacks lifecycle orchestration (`CNB_PLATFORM_API=0.12`), split-lifecycle workspace snapshots (reflink/copy into a build directory), and build log filtering (`===>` lines).
- **`crates/locald-builder/`**: Bundle assembly (`BundleSource`, `LocalLayoutBundleSource`), rootfs synthesis, and image preparation.

### Rootfs Provisioning

Because `locald` unpacks OCI layers directly rather than delegating to a Moby daemon, `locald-builder` synthesizes minimal POSIX identity files when missing from a base image:

- **`/etc/passwd` and `/etc/group`**: Ensures UID `0` (`root`) and UID `1000` (`cnb`) resolve to names for shells, language runtimes, and the CNB lifecycle.
- **`/etc/resolv.conf`**: Provides fallback DNS configuration inside the unpacked rootfs.

## 3. Execution and Cleanup Through `locald-shim`

1. **Prepare**: `locald-server` prepares the OCI bundle (`rootfs/` + `config.json`) and, when a Linux cgroup v2 root is ready, computes the service's cgroup path (`/locald.slice/locald-<sandbox>.slice/service-<id>.scope` under `systemd`, or `/locald/locald-<sandbox>/service-<id>` directly).
2. **Invoke**: `locald-server` spawns `locald-shim bundle run --bundle <path> --id <id>`.
3. **Execute**: `locald-shim` runs the bundle directly through embedded `libcontainer` (no external `runc` binary), storing ephemeral runtime state inside `<bundle>/.locald-shim-state`, forwarding termination signals (`SIGTERM`, `SIGINT`, `SIGQUIT`, `SIGHUP`) to the container init PID, and propagating its exit code.
4. **Teardown & Cleanup**: Stopping a bundle invokes `locald-shim admin cgroup kill --path <cgroupsPath>` to terminate and prune the cgroup tree. Removing root-owned files created inside `.locald` bundle directories uses `locald-shim admin cleanup <abs-path>` (which rejects any path that is not absolute or lacks a `.locald` path segment).

## 4. Standard CNB Filesystem Layout

Nightly CNB builds and runs follow the Cloud Native Buildpacks layout:

- **`/workspace`**: Application source directory and container working directory (snapshot copy during build; bind-mounted project directory at run time).
- **`/layers`**: Buildpack layers and dependency cache.
- **`/cnb`**: Upstream CNB lifecycle binaries and buildpack metadata.
