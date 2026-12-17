---
title: "Architecture: Security"
description: Privilege separation, the Leaf Node Axiom, platform helper authentication, IPC peer verification, descriptor isolation, and dashboard CSRF defense.
---

`locald` runs its daemon (`locald-server`) and every user service unprivileged as the invoking user. Only narrowly scoped, platform-specific privileged companions hold root authority, and every trust boundary—privileged helpers, Unix IPC sockets, descriptor passing, filesystem mutations, and the local HTTP API—fails closed.

## 1. The Leaf Node Axiom

Both privileged companions—`com.locald.helper` on macOS and `locald-shim` on Linux—are strict **leaf nodes**:

- **Zero elevation of `locald` itself**: `locald` never runs as root in steady state, never receives file capabilities on the main binary, and never launches inside a privileged wrapper.
- **No recursion or arbitrary execution**: Privileged companions perform a fixed, typed set of operations and immediately return or exit. `locald-shim` has no subcommand that executes `locald`, enforced by `crates/locald-shim/tests/architecture_compliance.rs`; `locald-helper` exposes only three XPC commands (`probe`, `bind` for ports `80`/`443`, and `sync_hosts`).
- **On-demand, bounded operations**: The daemon asks the platform companion only for specific privileged resources (bound listener file descriptors for ports `80`/`443` and atomic `/etc/hosts` section updates).

## 2. Platform Trust Boundaries

### macOS: Authenticated XPC `LaunchDaemon` (`com.locald.helper`)

On macOS (`crates/locald-helper/`, `crates/locald-helper-protocol/` v2), privileged operations are served over Mach/XPC by the `com.locald.helper` `LaunchDaemon` (`/Library/PrivilegedHelperTools/com.locald.helper`):

- **Per-request code-signing verification**: On connection accept and on **every** incoming XPC dictionary, `locald-helper` reloads `/Library/Application Support/locald/helper-authority.json` (root-owned `0600`, max 64 KiB) and verifies the peer's Mach audit token against the recorded Security.framework `designated_requirement`. Release binaries are Developer ID signed and notarized under stable identifiers (`com.locald.locald`, `com.locald.agent`, `com.locald.helper`), preserving authority and TCC grants across upgrades.
- **Console-user & non-root enforcement**: Mutating commands (`bind`, `sync_hosts`) require the audit token's effective UID to equal `authority.console_user_uid` **and** match the current owner UID of `/dev/console`. Requests from UID `0` are explicitly denied for `bind` (`root_bind_denied`) and `sync_hosts` (`root_hosts_mutation_denied`)—only `probe` accepts root (for `admin setup` postflight).
- **Strict input bounds**: `bind` accepts only ports `80` and `443` (bound to `127.0.0.1`), and `sync_hosts` validates canonical sorted hostnames bounded to `4,096` domains / `256 KiB` before calling `locald_hosts::replace_hosts_file`.

### Linux: Setuid-Root Sibling `locald-shim`

On Linux (`crates/locald-shim/`, `crates/locald-utils/src/{shim,privileged}.rs`), privileged operations use a root-owned `4755` setuid sibling binary:

- **Strict discovery**: `locald_utils::shim::find` and `find_privileged` inspect only `<exe_dir>/locald-shim` (and `<exe_dir>/../locald-shim` for `cargo test` binaries under `deps/`). There is no environment-variable override and no `PATH` lookup.
- **Exact byte integrity & usability**: `locald doctor` and `admin setup` verify on-disk bytes against the embedded `SHIM_BYTES` payload (falling back to `--shim-version` only when raw bytes are not supplied) and run `locald-shim admin self-check` to catch `nosuid` mounts or MAC policy denials.
- **No self-update**: `locald-shim` never updates itself; `sudo` or `pkexec` (`admin setup`) is the trust anchor for installing or replacing it. Every invocation strips `LD_LIBRARY_PATH` and verifies `geteuid() == 0`.
- **Nightly-only container surface**: `bundle run` (`libcontainer` with user-namespace UID mapping) and `admin cleanup` (requiring an absolute path containing a `.locald` segment) are reachable only when nightly container/CNB features are enabled.

## 3. IPC Socket and Peer Authentication

`locald` isolates its Unix domain sockets by responsibility and enforces kernel-backed peer identity on each plane:

- **Ordinary command socket** (`/tmp/locald.sock` in standard mode, or sandbox-isolated path): `crates/locald-server/src/ipc/auth.rs` verifies `peer_cred().uid() == geteuid()` on connections. Editor-availability operations additionally verify the peer/parent PID chain against known VS Code / Insiders / VSCodium extension-host binaries, and trusted launch `PATH` propagation is accepted only for authenticated `ManualCli` demands.
- **Dedicated publisher socket** (`<data-dir>/run/publisher-v1.sock`, real non-symlink parent dir `0700`, socket `0600`, lockfile `publisher-v1.sock.owner`): Binds every publisher handle to a kernel-observed `{uid, pid, birth}` principal (`crates/locald-server/src/publisher_transport/peer_auth.rs`):
  - **Linux**: Requires Linux 6.5+ `SO_PEERPIDFD`, resolves the peer PID in the daemon's procfs namespace via `/proc/self/fdinfo/<fd>`, reads `/proc/sys/kernel/random/boot_id` + `/proc/<pid>/stat` start ticks, and re-verifies the `pidfd` afterward. Transferred listener capabilities are verified with `SO_COOKIE` and exact `SO_NETNS_COOKIE` equality with the daemon's network namespace.
  - **macOS**: Requires a 32-byte `TASK_AUDIT_TOKEN` transport proof immediately following the descriptor prelude, verified against `LOCAL_PEERTOKEN`, `LOCAL_PEERPID`, and `getpeereid` both on arrival and again after request EOF, binding `pidversion` as process-birth identity. Listener capabilities are identified via `PROC_PIDFDSOCKETINFO` (`insi_gencnt`).

## 4. Descriptor Isolation (`ProcessSpawnBarrier` and `FD_CLOEXEC`)

File descriptors transferred into the daemon (`SCM_RIGHTS` from `locald-shim` or external publishers, and XPC listener FDs from `locald-helper`) must never leak into spawned child services:

- Every received descriptor is immediately marked `FD_CLOEXEC` before use. On Linux, publisher `recvmsg` calls pass `MSG_CMSG_CLOEXEC` atomically.
- Because macOS lacks an atomic `MSG_CMSG_CLOEXEC` flag for `SCM_RIGHTS` (and atomic close-on-exec socket creation), `crates/locald-utils/src/process_spawn.rs` provides a process-global **`ProcessSpawnBarrier`**. Every process-spawning path acquires a shared `ProcessSpawnPermit` around `Command::spawn`, while macOS descriptor receipt takes an exclusive, fail-closed `DescriptorAcquisitionGuard` from before `recvmsg` until `F_SETFD(FD_CLOEXEC)` completes. No child process can fork while an uncloaked descriptor exists in the process.

## 5. Filesystem and Secret Hygiene

Security-sensitive host files are written atomically with directory-descriptor anchoring (`dirfd`), `O_NOFOLLOW`, `fsync`, and explicit ownership/mode checks:

- `/etc/hosts`: `crates/locald-hosts` rejects symlinks, non-regular files, and rename-blocking inode flags, and uses CAS inode verification to avoid overwriting concurrent external writers.
- Root CA (`certs/` `0700`, `rootCA-key.pem` `0600`, `rootCA.pem` `0644`), macOS `helper-authority.json` (`0600`, `root:wheel`), `publisher-installation-v1.json` (`0600`, user-owned), and `locald-agent.app` bundle swaps (`renamex_np` `RENAME_SWAP`).
- Opaque publisher daemon epochs (128-bit) and attempt/lease handles (256-bit) are generated from `OsRng`, kept strictly in daemon memory, and redacted in `Debug` output and public status projections.

## 6. Same-Origin Dashboard CSRF Protection

The daemon's HTTP API (`crates/locald-server/src/api.rs`), mounted under `/api` on dashboard hosts and `/api/projects/resume-domain` on unavailable project hosts, wraps all mutating endpoints (`POST` and any method other than `GET`/`HEAD`/`OPTIONS`) in `require_same_origin_for_mutations`:

- If a `Sec-Fetch-Site` header is present, it must equal `same-origin`.
- Both `Origin` and `Host` headers must be present, and the `Origin` URI authority must match `Host` (case-insensitive). Cross-origin requests from arbitrary web pages are rejected with `403 Forbidden`.
