---
title: WASM Plugins (Nightly)
description: Experimental WebAssembly component plugins for transforming locald service plans.
feature: plugins
---

> **Experimental (Nightly)**: WASM plugins are gated behind `experimental-plugins` in `features.toml` and are rejected on stable builds. Expect API and IR changes during the planned plugins distillation pass.

`locald` supports WebAssembly component plugins that inspect a service specification and produce a normalized plan IR describing operations to perform.

## Where It Lives

- **Host runtime, Plan IR & validation**: `crates/locald-server/src/plugins/`
- **CLI commands**: `crates/locald-cli/src/plugin.rs` and `crates/locald-cli/src/distribution.rs`
- **Design RFCs (Stage 3 Available)**: `docs/rfcs/0038-extensibility.md` and `docs/rfcs/0129-wasm-plugins-as-plan-transforms.md`

## Plugin Lifecycle

A plugin is a WASM component implementing two entrypoints:

1. **`detect`** — Optional capability detection and reporting.
2. **`apply`** — Produces a Plan IR (or diagnostics) from a service spec.

On nightly builds, the CLI resolves a plugin by name or path, executes `detect` and `apply`, validates the returned plan against explicitly granted capabilities, and prints normalized JSON for inspection.

## Installing & Inspecting Plugins (Nightly)

- Project-local install directory: `./.locald/plugins/`
- User-local install directory: `$XDG_DATA_HOME/locald/plugins/`

Nightly CLI subcommands (`--features experimental-plugins`):

- `locald plugin install <source> [--project | --user] [--force]`
- `locald plugin inspect <plugin> --kind <kind> [--grant <cap>]`
- `locald plugin validate <plugin> --kind <kind> [--grant <cap>]`
- `locald plugin create <dir> [--output <path>] [--dry-run] [--force]`

## Packaging Format (`.locald-package`)

A `.locald-package` is a gzip-compressed tar archive containing `manifest.toml`, `plugin.wasm`, and an optional `assets/` directory.

```toml
[package]
name = "redis-plugin"
version = "1.0.0"
description = "Redis service support"
license = "MIT"

[plugin]
component = "plugin.wasm"
service_kinds = ["redis"]

[compatibility]
locald_min = "0.2.0"
ir_version = 1

[capabilities]
required = ["oci_pull"]
optional = ["cache_dir"]
```

## Distribution Archives (`.locald-distribution`)

A `.locald-distribution` archive bundles a `distribution.toml`, starter `locald.toml` template, optional bundled `.locald-package` archives under `packages/`, and optional `scaffold/` files for bootstrapping a team project on nightly builds (`locald distribution create` and `locald init --from-distribution <source>`).

```toml
[distribution]
name = "redis-stack"
version = "1.0.0"
description = "Redis development stack"
license = "MIT"

[compatibility]
locald_min = "0.2.0"

[plugins]
bundled = ["redis-plugin-1.0.0.locald-package"]

[scaffold]
templates = ["README.md.template"]
files = [".gitignore"]

[scaffold.variables]
project_name = { prompt = "Project name", default = "my-project" }
database_name = { prompt = "Database name", default = "app_development" }
```
