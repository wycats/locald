---
title: Backend Services
description: Running APIs, background workers, health checks, and service wiring with locald.
---

`locald` supervises your backend processes directly on the host, allocating ports, injecting environment variables, and ordering startup around real readiness checks.

## Bind to `$PORT`

Every HTTP service managed by `locald` receives a free loopback port in the `PORT` environment variable. Listening on `$PORT` allows multiple projects and Git worktrees to run simultaneously without port collisions.

**Node.js (Express / HTTP):**

```javascript
const port = Number(process.env.PORT || 3000);
app.listen(port, "127.0.0.1", () => {
  console.log(`Server running on port ${port}`);
});
```

**Rust (Axum):**

```rust
let port = std::env::var("PORT").unwrap_or_else(|_| "3000".to_string());
let listener = tokio::net::TcpListener::bind(format!("127.0.0.1:{port}")).await?;
```

**Python (FastAPI / Uvicorn):**

```toml
[services.api]
command = "uvicorn main:app --port $PORT"
```

**Go:**

```go
port := os.Getenv("PORT")
if port == "" {
    port = "8080"
}
http.ListenAndServe("127.0.0.1:"+port, nil)
```

## Environment and Service Interpolation

Inject static environment variables and reference sibling services in `[services.<name>.env]`:

```toml
[services.api]
command = "cargo run"
depends_on = ["db"]

[services.api.env]
RUST_LOG = "debug"
DATABASE_URL = "${services.db.url}"
AUTH_ORIGIN = "${services.auth.origin}"
```

`${services.<name>.url}` resolves to the internal loopback URL (or Postgres connection string), while `${services.<name>.origin}` resolves to the service's public HTTPS origin for the current checkout (including linked worktrees).

## Health Checks

`locald` uses health checks to determine when a service is ready to receive traffic and when dependent services (`depends_on`) may start.

**HTTP check:**

```toml
[services.api]
command = "pnpm dev --port $PORT"
health_check = { type = "http", path = "/healthz" }
```

**TCP check:**

```toml
[services.api]
command = "pnpm dev --port $PORT"
health_check = { type = "tcp" }
```

**Command check:**

```toml
[services.api]
command = "pnpm dev --port $PORT"
health_check = "curl -fsS http://127.0.0.1:$PORT/ready"
```

See [Health Checks Reference](/reference/health-checks/) for timeouts and defaults.

## Background Workers

Processes that do not bind an HTTP port—such as job consumers, schedulers, or file watchers—should use `type = "worker"`. Workers do not receive a `$PORT` or proxy route, and `locald` supervises their process groups alongside your web services:

```toml
[services.worker]
type = "worker"
command = "pnpm --filter worker dev"
depends_on = ["db"]
```

## Logs and File Watchers

`locald` captures `stdout` and `stderr` in memory and exposes them through both the CLI and the dashboard (`https://locald.localhost`):

- Bounded snapshot: `locald logs api --lines 100` (add `--json` for scripts and agents)
- Live stream: `locald logs api --follow` (`Ctrl+C` stops following without stopping the service)

For code reload on save, run your language's normal watcher inside `command` (such as `tsx --watch`, `cargo watch -x run`, `air`, or `uvicorn --reload --port $PORT`). Changes to `locald.toml` itself are detected and reloaded by `locald` automatically.
