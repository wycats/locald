---
title: Ad-Hoc Execution
description: Running one-off commands and ephemeral containers.
---

Locald manages long-running services with either a draft setup or `locald.toml`. Development also requires one-off tasks: database migrations, REPLs, or testing tools. `locald` provides first-class support for these "Ad-Hoc" tasks.

## Trying a web service

Use `locald try 'pnpm dev --port "$PORT"'` to start a managed web service in an
unconfigured checkout. Locald stores a **draft setup**, meaning it hasn’t been
saved to the repo yet. With Keep available On by default, the project stays
available until explicit Pause, including across locald restarts. Once Ready,
it uses the same recovery before and after Save. Save writes `locald.toml` for
review and sharing; Pause stops the project. There is no save-on-exit prompt. See [Your first project](/getting-started/).

Use your test runner directly for a finite test command. A command that finishes before becoming Ready is retained for inspection and
waits for an explicit retry.

## The `run` Command

Use `run` to execute a one-off command in the context of an existing service. This is useful for administrative actions that need the same environment as a running service.

Note: `locald exec` currently exists as an alias for `locald run`, but it is reserved for a future workflow where `exec` _attaches_ to an existing runner for debugging.

```bash
# Run a migration using the 'api' service's environment
locald run api npm run migrate
```

## Ephemeral Containers

> **Experimental**: Ephemeral containers are available only in nightly builds. See [Ephemeral Containers (Experimental)](/experimental/ephemeral-containers/).

You can run OCI containers (like Docker images) directly with `locald`, without needing a separate Docker daemon running.

```bash
locald container run alpine echo "Hello World"
```

This pulls the image, unpacks it, generates an OCI runtime spec, and executes it via the `locald-shim`.

`locald-shim` executes the OCI bundle using an embedded container runtime.

### Interactive Mode

You can run interactive containers (like a shell) using the `-i` flag:

```bash
locald container run -i alpine /bin/sh
```

### Background Services

`locald` discourages running ad-hoc containers in the background ("detached mode"). If a container needs to run persistently (like a database or queue), it belongs in your `locald.toml` as a managed service.

To add a containerized service to your workspace:

```bash
locald service add container redis:7 --name redis
```

This ensures the service is:

1.  **Documented**: Visible in `locald.toml`.
2.  **Managed**: Automatically restarted if it crashes.
3.  **Observable**: Logs are captured in the dashboard.
