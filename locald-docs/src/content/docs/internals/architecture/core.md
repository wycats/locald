---
title: "Architecture: Core"
description: Daemon and CLI runtime boundaries, the three Unix domain socket planes, port allocation, service controllers, routing resolution, and in-memory logging.
---

This page covers the core runtime machinery shared across `locald-server`, `locald-core`, and `locald-utils`: IPC transport planes, port allocation, polymorphic service supervision, proxy resolution, logging, and build-version detection. For durable storage, launch supervision, and startup isolation, see [State & Lifecycle](/internals/architecture/state-and-lifecycle/).

## 1. Three Unix Domain Socket Planes

`locald` deliberately separates everyday application traffic, early daemon lifecycle control, and external endpoint publication onto three distinct Unix domain sockets (`AF_UNIX`, `SOCK_STREAM`):

| Plane | Socket Path | Protocol & Auth | Purpose |
| --- | --- | --- | --- |
| **Application IPC** | `/tmp/locald.sock` (standard) or `$LOCALD_SOCKET` (sandbox) | One JSON `IpcRequest` per connection (`MAX_IPC_REQUEST_BYTES` = 64 KiB); single JSON `IpcResponse` or NDJSON stream (`BootEvent`, `LogEntry`, `Event`). Peer UID/PID verified via kernel `peer_cred()`. | Project lifecycle (`EnsureProject`, `TryProject`, `SaveDraft`, `DiscardDraft`, `PauseProject`, `SetAlwaysOn`), status, logs, `GetServiceEnv`, `GetDaemonIdentity`, VS Code editor sessions, and publisher transport discovery. |
| **Early Lifecycle Control** | `<data_dir>/daemon/control.sock` (`0600`) | Line-oriented commands (`status`, `stop <instance>`) returning JSON `daemon::Status`. Authenticated against daemon UID (`getpeereid` on macOS, `SO_PEERCRED` on Linux). | Exists **before** Tokio runtime startup, installation checks, and app IPC. Allows `locald debug identity` and `locald server shutdown` to inspect or stop a starting, stalled, or upgrading daemon without depending on `locald.sock`. |
| **External Publisher Transport** | `<data_dir>/run/publisher-v1.sock` (`0600` inside `0700` `run/`) | Binary-framed v1 protocol (`locald-publisher-protocol`) with descriptor prelude + `SCM_RIGHTS` listener transfer. Kernel peer-UID + macOS audit token / Linux `SO_PEERPIDFD` verification. | Authenticated external runtimes (e.g. `guest-sandbox`) acquire, renew, wait for readiness on, and release IPv4 loopback listener leases for `type = "published"` services. |

### IPC Safety Invariants

- **Sandbox socket guard (`locald_utils::ipc::socket_path`):** Setting `LOCALD_SOCKET` without `LOCALD_SANDBOX_ACTIVE` is rejected with `IpcError::SocketEnvNotAllowed`. Standard-mode invocations always target `/tmp/locald.sock`.
- **Absolute-deadline nonblocking I/O (`connect_before`, `write_before`, `read_before`):** Control and probe clients drive nonblocking sockets with `poll` against a single monotonic deadline so slow peers or a full Unix listen backlog (which macOS surfaces as `ECONNREFUSED`) cannot stall shutdown or status checks. Descriptor acquisition takes `ProcessSpawnBarrier` on macOS so sockets receive `FD_CLOEXEC` before any concurrent child spawn.
- **Peer provenance checks (`crates/locald-server/src/ipc/auth.rs`):** Generic `EnsureProject` IPC accepts only ownerless demands (`ManualCli`, `StoppedPageResume`) and requires a kernel-authenticated peer PID before persisting `launch_path`. Owner-bearing VS Code requests (`EditorEnsureProject`/`Renew`/`Release`) verify that the peer UID matches the daemon and that the declared `host_pid` is the peer or its direct parent running a supported VS Code/Insiders/VSCodium extension-host binary.

## 2. Dual-Stack Port Allocation (`PortAllocator` & `PortGuard`)

`PortAllocator` (`crates/locald-server/src/port_allocator.rs`) eliminates parallel-start port races and IPv4/IPv6 loopback conflicts:

1. **Dual-stack reservation:** `reserve_loopback_port` binds `127.0.0.1:<port>` (or `:0`) and then binds `[::1]:<port>` on the same port. Only explicit IPv6 stack unavailability (`EAFNOSUPPORT`, `EPROTONOSUPPORT`, `EADDRNOTAVAIL`) allows an IPv4-only reservation; an occupied IPv6 port rejects the candidate and drops the IPv4 listener immediately.
2. **RAII `PortGuard` + pending set:** Allocated ports stay in a mutex-guarded `pending: HashSet<u16>` while `PortGuard` holds the `TcpListener` sockets. Immediately before spawning the child, the manager calls `release_listener()` to free the OS socket while keeping the port in `pending` until the service binds or the guard is dropped.
3. **Allocation priority (`stage_service_runtime`):**
   - Services that do not require a primary port (e.g. `worker` without `port`, `published`) skip primary allocation.
   - Explicit `port = N` reserves that exact port via `try_allocate_specific(N)` (failing if occupied).
   - Dynamic services attempt to reuse their previous `sticky_port` within the daemon's lifetime before calling `allocate()`.
   - Declared private `listeners` (`exec`/`worker` only) allocate additional `PortGuard`s exposed only to their owning service as `${services.<name>.listeners.<l>.port}` without implying proxy routing.
4. **Port-mismatch detection:** After launch, `HealthMonitor` runs a background monitor (`locald_utils::discovery::find_listening_ports`) that records a `ServiceStatus.warnings` entry if a process binds a port other than its injected `PORT`.

## 3. Polymorphic Service Supervision

`ProcessManager` (`crates/locald-server/src/manager.rs`) indexes all live services by `ServiceKey(ProjectInstanceId, ServiceName)` rather than display strings so identically named projects or sibling Git worktrees never collide. Each `ServiceKey` derives a deterministic UUIDv5 `resource_id()` for per-service data directories and runtime artifacts.

Managed services implement `ServiceController` (`crates/locald-core/src/service.rs`) with a uniform `prepare() → start() → stop()` lifecycle, `read_state()`, PTY input/resize hooks, `logs()`, `metrics()`, and `execute_command(ServiceCommand::Reset)`. `ProcessManager` constructs controllers via ordered `ServiceFactory` registrations:

| Factory | Handled `TypedServiceConfig` Variants | Runtime Mechanism |
| --- | --- | --- |
| `PostgresFactory` | `postgres` | Managed PostgreSQL via `postgresql_embedded`; data lives under `<data_dir>/instances/<instance_id>/postgres/<resource_id>`, wiped on `locald service reset`. |
| `SiteFactory` | `site` | Optional host build step plus embedded static HTTP file server (`static_server.rs`) on an allocated loopback port. |
| `ExecFactory` | `exec`, `worker` *(and nightly `container`)* | Spawns host commands inside a PTY (`portable-pty`) and isolated process group (`setsid`), capturing immutable OS process birth identity (`PersistedProcessIdentity`) and PGID before returning. Graceful shutdown sends the configured `stop_signal` (default `SIGTERM`) to the process group, waits, and escalates to `SIGKILL`. |

`type = "published"` services intentionally sit **outside** `ServiceController` — `locald` never spawns, restarts, or signals externally owned publisher processes.

### Ad-Hoc Task Execution (`locald run`) vs. Draft Services (`locald try`)

- **`locald run <service> <cmd...>`** (`crates/locald-cli/src/run.rs`): Requests `IpcRequest::GetServiceEnv` for the resolved service and executes `<cmd...>` directly via `Command::new(program).args(args)` (no `sh -c` concatenation, preserving exact argument quoting) in the caller's terminal.
- **`locald try <cmd>`** (`crates/locald-cli/src/try_cmd.rs`): Sends `IpcRequest::TryProject` to the daemon, creating a managed draft service with full supervision, trusted HTTPS routing, and `Always On` availability (see [State & Lifecycle](/internals/architecture/state-and-lifecycle/)).

## 4. Proxy Decoupling (`ServiceResolver`)

The HTTP/HTTPS proxy (`ProxyManager`) does not depend directly on `ProcessManager`'s internal tables. Instead, it holds `Arc<dyn ServiceResolver>` (`crates/locald-core/src/resolver.rs`), which maps a requested hostname to one of four `DomainResolution` outcomes:

- `Service { name, port, status, runtime_generation }` — a locald-managed service target (where `runtime_generation` distinguishes restarted controllers even when they reuse the same sticky port).
- `PublishedReady { name, publication, route }` — a healthy externally published endpoint carrying a `PublishedRoute` capability guard and monotonic cancellation channel.
- `PublishedUnavailable { name, publication }` — a declared published service with no admitted healthy lease; renders truthful availability guidance at its semantic origin.
- `OwnershipOnly` — a catalog-owned domain without loaded runtime context (e.g. `Verifying`, `Paused`, or `Stopped`), ensuring owned domains never fall through to an unclaimed-domain response or platform surface.

## 5. Logging & Observability (`LogHub` and System Plane)

Service output and daemon diagnostics follow two deliberately separate paths:

- **In-memory service logs (`LogHub`, `crates/locald-server/src/manager/log_hub.rs`):** Captured service `stdout`/`stderr` entries are stored strictly in per-`ServiceKey` in-memory `VecDeque<LogEntry>` ring buffers (`LOG_BUFFER_SIZE = 2000`). **Service logs are ephemeral per daemon lifetime and are not persisted to disk across full daemon restarts.** Saving a `locald try` draft preserves its in-memory buffer because the running process and daemon remain alive; discarding or retiring a project instance clears its buffer and emits `Event::LogInstanceRetired`.
- **Atomic snapshot-to-live streaming:** `LogHub::subscribe_events_with_snapshot()` acquires the buffer mutex, subscribes to the broadcast channel, and collects sorted recent entries under the same lock so SSE (`/api/events`) and CLI (`locald logs`) subscribers never miss or duplicate lines at the replay boundary.
- **System Plane (`BroadcastLayer`, `crates/locald-server/src/logging.rs`):** A custom `tracing_subscriber::Layer` sits behind a default `EnvFilter` (`info,mio=warn,hyper=warn,hyper_util=warn,rustls=warn`, overridable via `RUST_LOG`) and forwards ordinary daemon `tracing` events into the live log stream under the virtual service name `"locald"` (displayed as the System Plane in the dashboard). Events with `target == "locald_startup"` are explicitly filtered out so structured startup timing records stay in the per-launch file `<data_dir>/daemon/launch-<id>.log` (bounded to the 20 newest launch logs) rather than polluting application logs.
- **CLI crash logs (`crates/locald-cli/src/crash.rs`):** Unhandled CLI errors write a timestamped report (`crash-YYYYMMDD-HHMMSS.log`, bounded to the 50 newest reports) into `<state_dir>/crashes` (via `locald_utils::project::get_state_dir` when inside a project with `locald.toml`, or `<data_dir>/crashes` globally) rather than polluting the repository.

## 6. Build Version & Upgrade Detection (`LOCALD_BUILD_VERSION`)

`crates/locald-cli/build.rs` computes `LOCALD_CHANNEL` (`stable`, `beta`, `nightly`) and `LOCALD_BUILD_VERSION` at compile time:

- `stable` uses `CARGO_PKG_VERSION` (e.g. `0.2.0`); `beta` appends `-beta`.
- `nightly` uses `<version>-nightly.dev` locally for cache-friendly incremental builds, or `<version>-nightly.<unix-timestamp>` in CI / when `LOCALD_NIGHTLY_TIMESTAMP=1` (in which case `build.rs` emits `cargo:rerun-if-changed` directives for `src` and sibling `locald-{server,builder,core}/src` crates so any workspace edit bumps the version).

The daemon exposes `LOCALD_BUILD_VERSION`, its PID, and its executable path via `IpcRequest::GetVersion` and `IpcRequest::GetDaemonIdentity`, and polls its own executable `mtime` every 5 seconds (`watch_for_upgrade`) to trigger a clean in-place `execve` restart once active ephemeral tasks drain.
