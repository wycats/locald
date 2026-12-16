---
title: Configuration Reference
description: Complete specification for locald.toml.
---

`locald.toml` is the source of truth for a configured project. Run `locald config schema` for the exact JSON Schema supported by your installed binary, and `locald config check --json` to validate edits offline before running `locald up`.

> **Tip**: If your project already has a `Procfile`, `locald up` works out of the box without a `locald.toml`, or you can import it with `locald init --yes`.

## `[project]` Section

Defines project identity and routing defaults.

| Key      | Type   | Required | Description                                                                                          |
| :------- | :----- | :------- | :--------------------------------------------------------------------------------------------------- |
| `name`   | String | **Yes**  | Unique identifier for the project. Used for namespacing logs and services.                           |
| `domain` | String | No       | Local domain (e.g., `app.localhost`) to route to this project. Defaults to `<name>.localhost`.       |

## `[services]` Section

Defines the services to run. Keys are service names (e.g., `web`, `api`, `db`, `worker`).

### Common Options

These options apply to locald-managed services:

| Key            | Type         | Default   | Description                                                                                                              |
| :------------- | :----------- | :-------- | :----------------------------------------------------------------------------------------------------------------------- |
| `port`         | Integer      | Auto      | Port the service listens on. If omitted, `locald` assigns a free port and injects it via `$PORT`.                        |
| `open_path`    | String       | `/`       | Optional path (starting with `/`) opened by the dashboard's Open / Copy URL actions without changing routing or health.  |
| `domains`      | List<String> | Auto      | Relative domain claims (`@` for the project root, plain names, or `*.` single-label wildcards).                          |
| `env`          | Table        | `{}`      | Key-value environment variables injected into the service process.                                                       |
| `depends_on`   | List<String> | `[]`      | Service names that must become healthy before this service starts.                                                       |
| `health_check` | Table/String | Auto      | Readiness probe configuration. See [Health Checks](#health-checks).                                                      |
| `stop_signal`  | String       | `SIGTERM` | Signal sent to stop the service.                                                                                         |

### Service Types

#### `exec` (Default)

Runs a host command. Omitting `type` defaults to `exec`.

| Key       | Type   | Required | Description                                                                    |
| :-------- | :----- | :------- | :----------------------------------------------------------------------------- |
| `command` | String | **Yes**  | Shell command to execute.                                                      |
| `workdir` | String | No       | Working directory relative to `locald.toml`. Defaults to the project root.     |

```toml
[services.web]
command = "pnpm dev --port $PORT"
workdir = "./frontend"
open_path = "/dashboard"
```

#### `postgres`

Runs an embedded, managed Postgres instance (`locald` handles binary setup, data directory initialization, and lifecycle).

| Key       | Type   | Default    | Description                   |
| :-------- | :----- | :--------- | :---------------------------- |
| `version` | String | `"stable"` | Postgres version to run.      |

```toml
[services.db]
type = "postgres"
version = "15"
```

#### `worker`

Runs a background host process that does not bind an HTTP port.

| Key       | Type   | Required | Description            |
| :-------- | :----- | :------- | :--------------------- |
| `command` | String | **Yes**  | Command to run.        |
| `workdir` | String | No       | Working directory.     |

```toml
[services.worker]
type = "worker"
command = "bundle exec sidekiq"
```

#### `site`

Serves a static directory (with an optional build command) behind a stable `.localhost` origin.

| Key     | Type   | Required | Description                                      |
| :------ | :----- | :------- | :----------------------------------------------- |
| `path`  | String | **Yes**  | Directory of static files to serve.              |
| `build` | String | No       | Optional host build command run before serving.  |

```toml
[services.docs]
type = "site"
path = "./dist"
build = "pnpm build"
```

#### `published`

Declares a stable `.localhost` domain and health projection for a service whose process is owned by an external workflow (connected via `locald-publisher-protocol`).

```toml
[services.preview]
type = "published"
```

### Generated JSON and JSONC Files

Host `exec` and `worker` services can render a private runtime file from a project JSON or JSONC source, replacing existing JSON Pointers with allocated ports:

```toml
[services.web.generated.microfrontends]
source = "chat/microfrontends.jsonc"
project_path = "chat/.microfrontends.locald.json"

[services.web.generated.microfrontends.replace]
"/options/localProxyPort" = "${services.web.port}"
```

`project_path` is supported on macOS and Linux (relative `.json`/`.jsonc` path under an existing parent directory, mode `0600`, cleaned up on stop only when ownership checks pass).

### Health Checks

| Key        | Type    | Default | Description                                     |
| :--------- | :------ | :------ | :---------------------------------------------- |
| `type`     | String  | -       | Check kind: `http`, `tcp`, or `command`.        |
| `path`     | String  | `/`     | Path to probe (for `http`).                     |
| `interval` | Integer | `1`     | Seconds between probes.                         |
| `timeout`  | Integer | `1`     | Seconds to wait for a response.                 |
| `command`  | String  | -       | Shell command to run (for `command`).           |

```toml
health_check = { type = "http", path = "/healthz" }
```

A bare string is shorthand for a `command` check:

```toml
health_check = "curl -f http://localhost:$PORT/health"
```

## Injected Environment Variables

- `PORT`: Dynamically assigned free TCP port for HTTP services.
- `NOTIFY_SOCKET`: Unix socket path for `sd_notify` readiness notifications.
- `PATH`: Inherited from your user's trusted shell path.

> **Nightly-only keys**: `[plugins]`, `type = "container"`, and `[services.*.build]` (CNB) are rejected at config load time on stable builds. Run `locald config schema` to see the exact keys supported by your binary.
