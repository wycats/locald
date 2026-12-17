---
title: Health Checks
description: How locald determines when your services are ready and how to configure explicit probes.
---

`locald` uses an authoritative readiness contract for every service so `depends_on` ordering, CLI startup output, and dashboard status reflect real availability instead of guessing.

## Readiness Precedence

For `locald`-managed services, readiness follows a strict two-level order:

1. **Explicit `health_check` in `locald.toml`** (always wins when configured): `http`, `tcp`, or `command`.
2. **Service-type default** (used when `health_check` is omitted):
   - **`exec` and `postgres`**: TCP probe on `localhost:$PORT` (accepts IPv4 or IPv6 loopback).
   - **`worker`**: Process liveness (`Running` with a live PID) when no port is configured; TCP probe on `localhost:$PORT` if the worker declares a `port`.
   - **`site`**: Controller health **and** TCP probe on `localhost:$PORT`.

`type = "published"` services are probed separately by `locald`'s publisher authority using an HTTP-only probe (see [Published Services](#published-services) below).

## Configuring Explicit Health Checks

Add `health_check` under any managed service in `locald.toml`. Structured probes support `interval` (default `1` second) and `timeout` (default `5` seconds).

### HTTP Probe

Sends `GET http://localhost:$PORT<path>` (bypassing ambient proxy variables) and waits for any `2xx` status code.

```toml
[project]
name = "my-app"

[services.api]
command = "pnpm dev --port $PORT"
health_check = { type = "http", path = "/healthz", interval = 1, timeout = 5 }
```

If `path` is omitted, it defaults to `/`.

### TCP Probe

Attempts a TCP connection to `localhost:$PORT` (succeeding if the service listens on either `127.0.0.1` or `::1`). This is already the default for `exec` and `postgres` services, but you can set it explicitly to customize `interval` or `timeout`, or to require a listening port on a `worker`:

```toml
[project]
name = "my-app"

[services.metrics-worker]
type = "worker"
command = "node worker.js"
health_check = { type = "tcp", interval = 2, timeout = 5 }
```

### Command Probe

Runs a shell command (`/bin/sh -c <command>`) in the service's working directory with the service's resolved environment (including `$PORT`). Exit code `0` marks the service healthy.

You can use either table syntax or a bare string shorthand:

```toml
[project]
name = "my-app"

[services.api]
command = "pnpm dev --port $PORT"
health_check = { type = "command", command = "curl -fsS http://localhost:$PORT/ready", interval = 2, timeout = 5 }

[services.worker]
type = "worker"
command = "bundle exec sidekiq"
health_check = "test -f tmp/worker.ready"
```

## Published Services

Services with `type = "published"` are fulfilled by an external process over `locald-publisher-protocol`. `locald` continuously probes their private loopback endpoint over HTTP (`GET`)—defaulting to `path = "/"`, `interval = 1` (1–60 s), and `timeout = 5` (1–10 s). Redirects are not followed; only `2xx` responses mark the route `ready`.

```toml
[project]
name = "my-app"

[services.workbench]
type = "published"

[services.workbench.health_check]
type = "http"
path = "/health"
interval = 1
timeout = 5
```

TCP and command health checks are not accepted on `published` services.

## Port-Mismatch Warnings

For managed services with an assigned `$PORT`, `locald` periodically inspects the service's process tree every 5 seconds. If your process listens on a different TCP port than the one `locald` assigned, `locald` surfaces a warning in `locald status` and the dashboard showing the actual listening port(s) alongside the expected port.

## `sd_notify` Note

On Linux, `locald` exposes `NOTIFY_SOCKET` and logs `READY=1` datagrams for compatibility, but `sd_notify` does **not** override or short-circuit a service's configured or inferred readiness check. On macOS, `NOTIFY_SOCKET` is not provided.

## Dependency Ordering (`depends_on`)

When Service B declares `depends_on = ["db"]`, `locald` starts `db` first and waits until `db`'s readiness check passes before starting Service B. Published services cannot be referenced by or declare `depends_on`.
