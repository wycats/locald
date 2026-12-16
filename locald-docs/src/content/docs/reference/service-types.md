---
title: Process Types & Start Commands
description: How locald resolves project declarations and service start commands.
---

`locald` resolves a project's services and start commands in the following order:

1. **`locald.toml`** — Explicit service definitions in `[services.*]` (takes precedence when present).
2. **`Procfile`** — Standard Heroku-style `Procfile` in the project root when no `locald.toml` exists.

## 1. Explicit `locald.toml`

Define services directly in `locald.toml`:

```toml
[project]
name = "my-app"

[services.web]
command = "npm run dev"
```

## 2. `Procfile`

If a project has a `Procfile` and no `locald.toml`, `locald up` parses it automatically and runs each declared process:

```text
web: npm start
worker: npm run worker
```

To convert a `Procfile` into an editable `locald.toml`, run `locald init` (or `locald init --yes`). `locald add` will refuse to create a bare `locald.toml` that would silently shadow an existing `Procfile`.

> **Nightly builds**: When built with `--features experimental-cnb`, Cloud Native Buildpack metadata (`io.buildpacks.build.metadata`) can also supply a default process command when neither `command` nor a `Procfile` is present.
