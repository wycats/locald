---
title: Ad-Hoc Tasks
description: Try an unconfigured web command or run one-off tasks in a service's environment.
---

`locald` manages long-running services with either a draft setup or `locald.toml`. For unconfigured checkouts and one-off commands like database migrations or REPLs, use `locald try` and `locald run`.

## Trying a Web Service

Use `locald try 'pnpm dev --port "$PORT"'` to start a managed web service in an unconfigured checkout. `locald` stores a **draft setup** (meaning it has not been saved to `locald.toml` yet). With **Always On** enabled by default, the project stays available until explicit Pause, including across `locald` restarts, and uses the same recovery before and after saving. Run `locald save` when putting `locald.toml` in the repository becomes useful, or `locald stop` to pause it. See [Your First Project](/getting-started/).

For finite test commands, run your test runner directly. A `locald try` command that exits before becoming Ready retains its captured output and waits for an explicit retry.

## Running One-Off Commands (`locald run`)

Use `locald run` to execute a one-off command with the exact resolved environment (including interpolated `${services.*.url}` variables like `DATABASE_URL`) of an existing service:

```bash
# Run a migration using the 'api' service's resolved environment
locald run api pnpm run migrate
```

`locald exec` is currently an alias for `locald run`.
