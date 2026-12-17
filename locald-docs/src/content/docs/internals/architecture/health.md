---
title: "Architecture: Health Checks"
description: How locald derives authoritative ReadinessRequirement contracts, runs continuous probes for published services, handles sd_notify, and detects port mismatches.
---

`locald` separates managed-service startup readiness from external published-service health, enforcing a single authoritative contract per service rather than accepting whichever signal arrives first. Implementation lives in `crates/locald-server/src/health.rs`, `crates/locald-server/src/manager/service_runtime.rs`, `crates/locald-server/src/publication/health_probe.rs`, and `crates/locald-utils/src/{probe,discovery,notify}.rs`.

## 1. Authoritative Managed Readiness (`ReadinessRequirement`)

For every `locald`-managed service, `ReadinessRequirement::for_service` (`health.rs`) derives exactly one readiness contract from the service's configuration and assigned port. A service is marked `HealthStatus::Healthy`—unblocking `depends_on` dependents and dropping its `PortGuard`—only when that exact requirement passes for the active `(ProjectInstanceId, controller_generation)`.

Precedence is strictly: **explicit `health_check` first, then service-type default**:

1. **Explicit `health_check` (highest precedence)**:
   - `ExplicitHttp` (`type = "http"`): `GET http://localhost:<port><path>` (default path `/`) via `locald_utils::probe::check_loopback_http`. Probes `localhost` so either IPv4 or IPv6 loopback listeners satisfy readiness, bypasses ambient proxy variables (`no_proxy()`), sets `Host: 127.0.0.1:<port>`, and requires a `2xx` response.
   - `ExplicitTcp` (`type = "tcp"`): TCP connect to `localhost:<port>` via `check_tcp` (dual-stack loopback).
   - `ExplicitCommand` (`type = "command"` or bare string shorthand): Executes `/bin/sh -c <command>` in the service's working directory with the service's resolved environment (`check_command_with_env`, guarded by `ProcessSpawnBarrier`) and requires exit status `0`.
   - Defaults for explicit probes: `interval = 1` second (`DEFAULT_HEALTH_CHECK_INTERVAL_SECS`), `timeout = 5` seconds (`DEFAULT_HEALTH_CHECK_TIMEOUT_SECS`).
2. **Service-type defaults (when `health_check` is omitted)**:
   - **`exec` and `postgres`**: `AssignedPortTcp { port }` — dual-stack TCP probe to `localhost:<port>` (1 s interval, 5 s timeout).
   - **`worker` without `port`**: `ProcessRunning` — satisfied once the controller reports `ServiceState::Running` with an owned PID (`HealthSource::Explicit`). A `worker` that declares an explicit `port` or an explicit `http`/`tcp` probe instead receives an assigned port and uses `AssignedPortTcp` (or the explicit probe).
   - **`site` (and nightly `container`)**: `ControllerAndAssignedPortTcp { port }` — requires **both** a successful TCP probe on `localhost:<port>` and the controller's `read_state().health_status == HealthStatus::Healthy`.

`HealthMonitor::spawn_readiness_monitor` waits 50 ms after launch, polls on the configured interval while the service remains in `HealthStatus::Starting` under the matching `ControllerIdentity`, and publishes `Event::ServiceUpdate` upon transition to `Healthy`.

## 2. Published Services (`type = "published"`)

Published services sit outside `ServiceController` and `ReadinessRequirement` (`ReadinessRequirement::for_service` explicitly rejects them). Instead, `PublisherAuthority` (`crates/locald-server/src/publication/health_probe.rs`) runs a continuous, daemon-observed HTTP `GET` probe against the retained `127.0.0.1:<port>` listener capability:

- **HTTP-only policy**: Only `type = "http"` is accepted (default `path = "/"`, `interval = 1` s in `1..=60`, `timeout = 5` s in `1..=10`). TCP probes are disallowed because `locald`'s retained listener descriptor can complete TCP handshakes even if the external server stopped accepting; command probes are disallowed because `locald` does not own the external process environment.
- **Strict request semantics**: Uses `no_proxy()`, disables redirects (`Policy::none()` — `3xx` responses are unhealthy), sends the canonical semantic `Host` authority plus `Forwarded` and `X-Forwarded-*` headers, and requires `2xx`.
- **Fenced, continuous monitoring**: Every probe runs under a `HealthFence` (`lease`, `binding_revision`, `traffic_scope_revision`, `health_policy_revision`). Unlike managed services' startup probe, published probes continue at `interval` after becoming `Ready`: the first failed probe immediately cancels the `routable` traffic scope, withdraws routing, and transitions the service to `endpoint_unhealthy` while continuing to retry in a `probe_only` scope.

## 3. `sd_notify` Compatibility (`NotifyServer`)

On Linux, `locald` runs `locald_utils::notify::NotifyServer` (`crates/locald-utils/src/notify.rs`) on a Unix datagram socket (`NOTIFY_SOCKET`), authenticating the sender PID via `SO_PEERCRED` and forwarding `READY=1` datagrams to `ProcessManager::handle_notify`.

`handle_notify` logs the signal as observable compatibility input and **explicitly ignores it for readiness transitions**: `READY=1` cannot short-circuit or replace a service's authoritative `ReadinessRequirement`. On macOS, `NotifyServer` is not started at all.

## 4. Port-Mismatch Detection

Whenever a managed service has both an owned PID and an assigned port, `HealthMonitor::spawn_port_mismatch_monitor` runs alongside readiness monitoring:

- After a 2-second grace period, it polls every **5 seconds** across platforms using `locald_utils::discovery::find_listening_ports(pid)` (`sysinfo` process-tree BFS + `listeners::get_all()`, with no shell-outs).
- If the process tree is listening on one or more TCP ports that do not include the expected `$PORT`, the monitor populates `ServiceStatus.warnings` with the detected ports and emits `Event::ServiceUpdate`. When the expected port appears (or the mismatch clears), the warning is cleared.

## 5. Dependency Ordering

`depends_on` is enforced on managed services using the authoritative readiness state: `locald` topologically orders startup and waits for each dependency's `ReadinessRequirement` to be satisfied before starting dependents. Published services are provider-activated and cannot participate in `depends_on` edges in either direction.
