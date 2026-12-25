---
title: Basic Configuration
description: Common locald.toml configuration patterns for everyday projects.
---

If you want to start without writing a config file, use `locald try '<command>'` (or `locald up` in a repository that already has a `Procfile`). When you are ready to commit configuration to the repository, run `locald save` or write a `locald.toml` directly.

Validate any edit offline before starting services with `locald config check --json`.

## Minimal Configuration

At minimum, `locald.toml` names the project and declares a service command:

```toml
[project]
name = "my-website"

[services.web]
command = "python3 -m http.server $PORT"
```

`locald` assigns a free loopback port to each network service and injects it via `$PORT`. Your server listens on `$PORT`, and `locald`'s proxy exposes it at `https://my-website.localhost`.

## Customizing the Project Domain

By default, the project domain is `<project-name>.localhost`. Set `domain` under `[project]` when you want a different hostname:

```toml
[project]
name = "my-website"
domain = "site.localhost"

[services.web]
command = "python3 -m http.server $PORT"
```

Run `locald up` (or let the file watcher reload while running). `locald` updates its routing table and TLS SNI automatically—no manual `/etc/hosts` edit is needed for `.localhost` domains.

## Environment Variables and Service Wiring

Declare service environment variables under `[services.<name>.env]`. Reference sibling services with `${services.<name>.url}` or `${services.<name>.origin}` instead of hardcoding localhost ports:

```toml
[project]
name = "backend-api"

[services.db]
type = "postgres"

[services.api]
command = "pnpm dev --port $PORT"
depends_on = ["db"]

[services.api.env]
NODE_ENV = "development"
DATABASE_URL = "${services.db.url}"
```

## Running in a Subdirectory

When `locald.toml` lives at the repository root and a service runs from a nested folder, set `workdir`:

```toml
[project]
name = "fullstack-app"

[services.api]
command = "pnpm dev --port $PORT"
workdir = "./backend"
```
