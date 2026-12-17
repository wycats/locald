---
title: "Architecture: External Publishers"
description: The locald-publisher-protocol v1 contract for externally owned services, listener capability transfer, six authority fences, wake safety, and guest-sandbox composition.
---

`type = "published"` lets an external, same-user local runtime fulfill a declared `locald` service identity while `locald` owns the stable `.localhost` HTTPS origin, trusted TLS, reverse routing, continuous health observation, and privacy-safe status. The contract spans `crates/locald-publisher-protocol/`, `crates/locald-publisher-client/`, and `crates/locald-server/src/{publication/,publisher_transport/,publisher_dispatch.rs,proxy/published.rs}`.

## 1. Ownership Boundary (Process Ownership Axiom)

`locald` owns the child processes it spawns and never masquerades as a process manager for processes it did not create:

- **What `locald` owns**: Instance-scoped `ServiceKey` (`ProjectInstanceId + ServiceName`), persistent worktree slug and domain claims, trusted TLS, canonical HTTPS routing, renewable endpoint leases, continuous HTTP health probing, atomic upstream rebinding, and unavailable/paused HTML surfaces.
- **What the external publisher owns**: Process creation, logs, crash recovery, application authorization, mutable state, and binding the private `127.0.0.1:<port>` listener.
- **Provider-activated lifecycle**: `published` services are excluded from `ServiceController` (`ExecFactory::can_handle` returns `false`), cannot participate in `depends_on` edges in either direction, and never block generic `locald up`. Service-level `start`, `stop`, `restart`, and `reset` report that the service is externally managed without touching external processes or data. Project-level **Pause** and **Resume** remain authoritative over routing: Pause cancels the active traffic scope immediately without signaling the external process, and Resume restores routing only after a post-Resume HTTP health probe passes.

## 2. Discovery, `InstallationRecord` v1, and Platform Gate

External publishers discover `locald` in two steps without guessing socket paths:

1. **Installation probe (`locald_publisher_client::probe_installation`)**: Reads `<standard-data-dir>/publisher-installation-v1.json` (real user-owned parent dir `0700`, regular non-symlink file `0600`, ≤ 4,096 bytes) containing `{ "schema_version": 1, "publisher_protocol_version": 1, "command_socket": "/tmp/locald.sock" }`. Any malformed or wrongly owned record is treated as `installed-invalid`, never absent; explicit sandboxes use a caller-supplied `SandboxPublisherContext` instead of ambient discovery.
2. **Authenticated daemon handshake**: Sends `PublishedEndpointProtocolInfo` over the authenticated ordinary command socket. When active, the daemon returns `protocol_version = 1`, its random 128-bit `daemon_epoch`, the dedicated socket path `<data-dir>/run/publisher-v1.sock`, and the fixed v1 timing policy:

| Policy constant | Value |
| --- | ---: |
| `preparation_timeout_ms` | `60,000` (60 s) |
| `attempt_ttl_ms` | `15,000` (15 s) |
| `lease_ttl_ms` | `30,000` (30 s) |
| `renew_target_ms` | `10,000` (10 s) |
| `wait_timeout_ms` | `30,000` (30 s) |
| `frame_timeout_ms` | `5,000` (5 s) |

**Platform activation gate (`crates/locald-server/src/boot/policy.rs`)**: Publisher transport activates in standard and sandbox modes on **macOS**, and in **sandbox mode only on Linux** until Linux `admin setup`/`admin teardown` own an atomic `InstallationRecord` lifecycle. On Linux, activation also proves `SO_PEERPIDFD` (Linux 6.5+) and procfs mapping before binding `publisher-v1.sock`.

## 3. Transport, Peer Authentication, and Listener Capability Transfer

`publisher-v1.sock` (dir `0700`, socket `0600`, locked via `publisher-v1.sock.owner`) is a Unix `SOCK_STREAM` socket handling one request and one response per connection (max 64 concurrent connections, 5 s framing deadline, max 65,536-byte JSON body, strict `deny_unknown_fields`):

- **Framing and descriptor prelude**: Every request starts with a 1-byte `DescriptorPrelude` (`0` = no FD, `1` = exactly one `SCM_RIGHTS` listener FD attached to the first byte, required by `acquire` and `rebind` and forbidden on all other ops), followed on Linux by `[u32 be len][JSON]`, and on macOS by `[32-byte TASK_AUDIT_TOKEN][u32 be len][JSON]`. Responses are `[u32 be len][JSON]` and never carry FDs.
- **Peer principal `{uid, pid, birth}`**:
  - **Linux**: Reads `SO_PEERCRED` (`uid == daemon_uid`) and `SO_PEERPIDFD`, resolves the PID in the daemon's procfs namespace via `/proc/self/fdinfo/<fd>`, captures `/proc/sys/kernel/random/boot_id` + `/proc/<pid>/stat` start ticks, and re-verifies the open `pidfd` afterward.
  - **macOS**: Verifies the 32-byte transport proof against `LOCAL_PEERTOKEN`, `LOCAL_PEERPID`, and `getpeereid`, extracts `pidversion` via `libbsm`, and re-checks socket credentials and `LOCAL_PEERTOKEN` after request EOF before dispatch. Descriptor receipt enters the process-global `ProcessSpawnBarrier` around `recvmsg` through `F_SETFD(FD_CLOEXEC)` (Linux uses atomic `MSG_CMSG_CLOEXEC`).
- **Listener capability validation (`listener_validation.rs`)**: Rejects raw port numbers. Accepts only one `AF_INET` `SOCK_STREAM` socket with `SO_ACCEPTCONN` enabled, `SO_REUSEPORT` disabled, bound strictly to `127.0.0.1:<nonzero>` and not colliding with any HTTP/HTTPS front-door port. Captures kernel socket identity (`SO_COOKIE` + matching daemon `SO_NETNS_COOKIE` on Linux; `PROC_PIDFDSOCKETINFO` `insi_gencnt` on macOS). `locald` retains its duplicate listener FD for the binding's lifetime (never calling `accept`) to prevent loopback port takeover if the publisher's server exits.

## 4. Seven Operations and Six Authority Fences

Each declared published `ServiceKey` owns a single constant-space registry slot in `PublicationRegistry` (`crates/locald-server/src/publication/registry/`). The v1 wire protocol exposes seven operations:

| Operation | Listener FD | Role |
| --- | :---: | --- |
| `begin_acquisition` | no | Validates `expected_project_instance_id` + locator, converges hosts/catalog (60 s budget), and issues an acquisition attempt (15 s TTL) plus exact primary semantic origin. |
| `acquire` | **yes** | Echoes `acknowledged_origin`, transfers the listener capability, installs the lease (`binding_revision = 1`, 30 s TTL) in a `probe_only` scope, and starts HTTP probing. |
| `renew` | no | Extends the live lease deadline (`now + 30 s`) and returns updated `renew_after_ms` / `expires_in_ms` without mutating pause state or health. |
| `begin_rebind` | no | Issues a rebind attempt (15 s TTL) scoped to the lease and `expected_binding_revision` (CAS). |
| `rebind` | **yes** | Probes the candidate listener in an isolated `probe_only` scope; on success, atomically swaps the binding revision, cancels the old traffic scope, and retains the old listener guard until active I/O quiesces. Failed candidates preserve the existing healthy upstream. |
| `wait_ready` | no | Bounded (30 s), cancelable wait for one exact `(lease_handle, expected_binding_revision)` to attain route authorization. |
| `release` | no | Explicitly retires the exact current lease and withdraws routing. |

`locald-publisher-client` enforces origin ordering via Rust typestates (`PreparedPublication` → caller installs origin → `InstalledOrigin` → `acquire` → `Lease`), ensuring the publisher configures application origin authorization before `locald` probes or routes the candidate.

Every asynchronous transition validates one of **six authority fences**:

1. **Acquisition fence**: server-issued attempt, principal, listener identity, acquisition snapshot, acknowledged origin, and attempt deadline.
2. **Lease identity fence**: random `daemon_epoch`, per-service lease generation, 256-bit handle token, and exact publisher principal.
3. **Binding fence**: lease identity fence + `binding_revision` identifying one retained listener capability.
4. **Origin-authorization fence**: binding fence + exact primary semantic origin and acknowledging attempt.
5. **Health fence**: origin-authorization fence + declaration authority, `health_policy_revision`, and `traffic_scope_revision`.
6. **Expiry fence**: lease identity fence + `renewal_revision` and monotonic deadline.

## 5. Suspend-Inclusive Clock and Serialized Wake Barrier

All attempt and lease deadlines run on a daemon-lifetime **suspend-inclusive monotonic clock** (`mach_continuous_time` on macOS; `CLOCK_BOOTTIME` on Linux), never wall-clock `SystemTime`.

- **Wake coordination (`publication/authority/wake.rs`)**: Subscribes to macOS I/O power notifications or Linux `logind` `PrepareForSleep` (with delay inhibitor). On sleep entry, `locald` acquires the write side of `wake_barrier_gate`, cancels and quiesces all active upstream I/O (`IoActivityCoordinator`), and rejects incoming publisher transitions with `wake_barrier_pending`. On resume, a serialized wake barrier evaluates elapsed suspend time, expires elapsed attempts and leases, cancels pre-suspend traffic scopes, and demotes surviving bindings to `probe_only` until a fresh HTTP health check succeeds.
- **Fail-closed clock/wake loss**: If the platform clock regresses/fails or wake observation becomes untrustworthy, `locald` immediately retires all pending attempts, live leases, scopes, and route authorizations rather than preserving authority with an unknowable deadline.
- **Linux sandbox exception**: Only when a Linux daemon is launched in explicit sandbox mode with `--sandbox-no-host-suspend` (`LOCALD_SANDBOX_NO_HOST_SUSPEND=1`)—asserting an external supervisor guarantee that the host will not suspend—may initial `WakeError::Unavailable` fall back to `ExplicitSandboxWakeMonitor`.

## 6. Canonical Redirects, Proxy Hygiene, and Privacy-Safe Projections

- **Canonical origin only**: Only the primary semantic HTTPS origin routes to the published upstream. Plaintext HTTP requests and requests to any non-primary exact or wildcard alias receive `308 Permanent Redirect` to the canonical HTTPS origin (preserving path and query).
- **Header canonicalization & cancellation**: `proxy/published.rs` replaces caller-supplied `Forwarded`, `X-Forwarded-*`, and `X-Real-IP` headers with daemon-authored values for the canonical origin, disables idle pooling (`pool_max_idle_per_host(0)`), and cancels active response streams and WebSocket bridges as soon as the traffic scope is revoked.
- **Privacy-safe `PublicationState` vocabulary**: Dashboard, CLI, and agent surfaces project only the six public states (`waiting_for_publisher`, `checking_endpoint`, `endpoint_unhealthy`, `ready`, `route_paused`, `instance_missing`) plus the semantic origin—never private loopback ports, PIDs, or handle tokens.

## 7. Composition Seam for `guest-sandbox`

`locald-publisher-protocol` is the architectural boundary for composing isolated runtimes—starting with Exo's lane workbench and extending to external microVM / OCI sandboxes such as `guest-sandbox`. Instead of embedding VMMs, guest kernels, or container runtimes inside `locald`'s stable core, an isolated runtime owns its sandbox lifecycle and guest networking, exposes a private loopback endpoint to the host, and publishes it through `locald-publisher-protocol` to inherit `locald`'s worktree naming, trusted `.localhost` TLS, routing, and observability.
