---
title: Managed Services
description: Run embedded Postgres alongside your host services with automatic port allocation and connection string wiring.
---

Running a local database usually forces a choice between maintaining a single shared system install (fighting over port `5432` across projects and worktrees) or running a container VM just to get Postgres.

`locald` manages embedded Postgres instances directly on the host: it downloads the PostgreSQL binaries for your OS and architecture, initializes an isolated data directory per project instance, allocates a free loopback port, and injects the connection string into dependent services.

## Adding Managed Postgres

Add a `postgres` service with the CLI:

```bash
locald service add postgres db
```

Or declare it directly in `locald.toml`:

```toml
[services.db]
type = "postgres"
version = "16"
```

`version` is optional; omit it to use the default Postgres version.

## Connecting Your Application

Do not hardcode `localhost:5432`. Because `locald` assigns an ephemeral free port to every instance (including linked Git worktrees), wire your app with `${services.db.url}` and `depends_on`:

```toml
[services.api]
command = "pnpm dev --port $PORT"
depends_on = ["db"]

[services.api.env]
DATABASE_URL = "${services.db.url}"
```

At startup, `locald` waits for `db` to become ready and resolves `DATABASE_URL` to the assigned endpoint (for example, `postgres://postgres@localhost:45123/postgres`).

## Data Persistence and Worktree Isolation

Postgres data directories are stored under `locald`'s global data directory rather than inside your repository:

- **macOS:** `~/Library/Application Support/com.locald.locald/instances/<instance-id>/postgres/<service>/`
- **Linux:** `${XDG_DATA_HOME:-~/.local/share}/locald/instances/<instance-id>/postgres/<service>/`

Each project instance (including each linked Git worktree) gets its own isolated directory, so running migrations on a feature branch never mutates your main checkout's database, and nothing needs to be added to `.gitignore`.

## Resetting a Database

To wipe a managed Postgres instance and reinitialize it cleanly (for example, when testing migrations from scratch):

```bash
locald service reset db
```

This stops the service, deletes its data directory, and starts a fresh instance.

## Other Stateful Dependencies

In `v0.2.0`, **Postgres** (`type = "postgres"`) is the built-in managed database service. If your project also needs Redis, MySQL, object storage, or queues, you can run them as host `exec`/`worker` services in `locald.toml` or expose an externally managed service through `type = "published"`.
