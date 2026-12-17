---
title: "Architecture: Configuration"
description: Configuration discovery, Procfile fallback, layered inheritance with provenance, channel capability gating, service interpolation, hot reload, and xattr-verified generated files.
---

Project configuration is versioned with the repository in `locald.toml` (or inferred automatically from a `Procfile`) while user preferences, durable identity, and ephemeral build/crash artifacts live outside the repository under `<data_dir>` (see [State & Lifecycle](/internals/architecture/state-and-lifecycle/)).

## 1. Discovery, `Procfile` Fallback & `locald init`

- **Nearest project root:** CLI commands and `locald-vscode` walk upward from the working directory to find the nearest `locald.toml` (or `Procfile`).
- **Zero-config `Procfile` fallback (`ConfigLoader::read_project_config`):** When no `locald.toml` exists in a checkout, `ConfigLoader` parses `Procfile` automatically: an entry named `web` becomes `type = "exec"` (receiving a dynamically assigned `PORT` and HTTPS domain), and every other entry becomes `type = "worker"`.
- **`locald init`:** Detects an existing `Procfile` and offers to import its services into `locald.toml` (or writes a minimal `locald.toml` directly with `--yes`).
- **Draft context boundary (`locald try`):** Managed drafts require a checkout with no `locald.toml`, no `Procfile`, and no inherited upstream services (`ConfigLoader::validate_draft_context`).

## 2. Layered Hierarchy & Provenance

`ConfigLoader` (`crates/locald-server/src/config_loader.rs`) resolves environment variables and optional shared service definitions from lowest to highest precedence:

1. **Global**: `BaseDirs::config_dir()/locald/config.toml` (Linux: `~/.config/locald/config.toml`; macOS: `~/Library/Application Support/locald/config.toml`; sandbox: `<sandbox>/config/locald/config.toml`). Holds `GlobalConfig` (`[server].sandbox`, `[updates].auto_check`, plus legacy read-only compatibility for `[server].privileged_ports`) and optional `[env]` defaults.
2. **Context**: `.locald.toml` files found while walking parent directories above the project root (outermost first).
3. **Workspace**: `locald.workspace.toml` at the enclosing Git root or `$HOME` (where the parent walk stops).
4. **DotEnv**: `.env` inside the project root (overrides upstream `[env]` tables).
5. **Project**: `locald.toml` (or `Procfile` / `DraftStore` declaration).

### Merge Semantics & Provenance

- **Environment variables:** Merged key-by-key across layers (`EnvLayerKind::{Global, Context, Workspace, DotEnv}`), then overlaid with per-service `env`. `locald config show --provenance` reports which file contributed every resolved variable and service field (`EnvProvenanceReport`, `ServiceProvenanceReport`).
- **Service merging:** Upstream `[services.<name>]` entries merge into the project config. When both base and override are `exec` services, scalar fields override selectively, `env` and `generated` merge by key, and `depends_on` / `listeners` replace as whole lists. Non-`exec` overrides replace the base definition.
- **Note on scope:** Dashboard UI uses a flat `System > Project > Service` hierarchy without Constellation/Workspace grouping, though `ConfigLoader` continues to honor parent `.locald.toml` and `locald.workspace.toml` config inheritance.

## 3. Typed Schema & Channel Capability Gating

`ServiceConfig` (`crates/locald-core/src/config/mod.rs`) deserializes via `TypedServiceConfig` (`#[serde(tag = "type", rename_all = "lowercase")]`), with untyped shorthand defaulting to `exec` only when the `type` key is omitted (an invalid explicit `type` never falls back to `exec`):

- **Stable variants:** `exec`, `worker`, `postgres`, `site`, and `published`.
- **Compatibility fields:** `[worktrees].domain` remains parseable as a deprecated no-op (persistent worktree slugs are allocated automatically by the catalog).

### `features.toml` & `CompiledCapabilities`

`locald-core` parses the full grammar on every channel so stable binaries emit precise diagnostics rather than opaque parse errors. Channel admission and JSON Schema generation share one policy (`CompiledCapabilities`, matching `features.toml`):

| Feature ID (`features.toml`) | Cargo Feature | Gated Config Key | Channel |
| --- | --- | --- | --- |
| `plugins` | `experimental-plugins` | `[plugins]` | Nightly |
| `cnb` | `experimental-cnb` | `[services.<name>.build]` on `exec` *(distinct from stable `site.build`)* | Nightly |
| `containers` | `experimental-containers` | `type = "container"` | Nightly |

`ConfigLoader::validate_channel_features` validates the **effective merged** configuration so upstream layers cannot bypass channel checks. Machine consumers inspect the active build's exact contract via `locald capabilities --json` (including the SHA-256 `schema_digest`), `locald config schema`, and `locald config check --json`.

```toml
[project]
name = "example-app"
domain = "example-app.localhost"

[services.db]
type = "postgres"
version = "15"

[services.api]
command = "pnpm dev --port $PORT"
depends_on = ["db"]
env = { DATABASE_URL = "${services.db.url}" }
```

## 4. Interpolation & Dependency Ordering

`crates/locald-server/src/config_loader/interpolation.rs` resolves `${services.<service>.<field>}` references in service environment variables and generated-file replacements:

- **Cross-service fields:**
  - `host`, `port`, `url` — require `<service>` to appear in the consumer's `depends_on` (except self-references) because they depend on runtime allocation/startup.
  - `origin` — declarative semantic HTTPS origin (e.g. `https://api.example-app.localhost`); available without a `depends_on` edge and the **only** field supported on `type = "published"` services.
- **Private self-only fields (must reference the owning service):**
  - `listeners.<name>.port` — dynamically allocated private loopback port on `exec`/`worker` services.
  - `generated.<name>.path` — absolute path to a rendered runtime JSON file on host `exec`/`worker` services.
- **Topological sort:** `ConfigLoader::resolve_startup_order` runs Kahn's algorithm to compute startup order and reject cycles, unknown services, and any `depends_on` edge involving a `type = "published"` service.

## 5. Hot Reload & Selective Restart

`WatchAndCleanup` (`crates/locald-server/src/manager/watch_cleanup.rs`) attaches a `notify::RecommendedWatcher` per active project root and debounces filesystem events over a **500 ms** window:

- Watches `locald.toml`, `Procfile`, `.env`, and declared generated-file sources/projections.
- On reload, `prepublication_stop_plan` (`manager/service_reconcile.rs`) diffs the new configuration, effective environment, and generated-file fingerprints against running services and stops/restarts **only** removed services, changed services, and their transitive `depends_on` dependents. Unchanged services keep their running PIDs and sticky ports.
- Saving a `locald try` draft suppresses redundant watcher restarts when the freshly written `locald.toml` matches the adopted runtime.

## 6. Generated Runtime JSON/JSONC Files (`generated_files/`)

Host `exec` and `worker` services can declare `[services.<name>.generated.<id>]` templates (`source` JSON or JSONC file, JSON Pointer `replace` map substituting `${services.<self>.port}` or `${services.<self>.listeners.<l>.port}`, and optional `project_path`):

- **Private materialization:** Rendered JSON files are always written into a daemon-owned generation directory under `<data_dir>` and exposed via `${services.<name>.generated.<id>.path}`.
- **Safe `project_path` projection:** When a tool requires a config file inside the checkout, `locald` verifies same-filesystem hard-link capability via a crash-recoverable write probe (`write_probe.rs`), opens parent directories without following symlinks (`cap_std` + `O_NOFOLLOW`), binds a unique provenance extended attribute to the inode (`com.locald.projection-id` on macOS, `user.locald.projection-id` on Linux), and publishes atomically without overwriting user-owned files.
- **Verified cleanup:** On service stop or config change, `locald` removes a `project_path` file **only** after verifying `(device, inode)`, `O_NOFOLLOW`, provenance xattr, and bounded SHA-256 content digest. If the user modified or replaced the file, `locald` retains it rather than deleting user data; transient cleanup errors are deferred and retried with a visible warning.
