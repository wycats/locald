---
name: locald
description: >-
  Use in a project with a locald.toml or Procfile whenever you need its app or
  services running: before starting a dev server, opening or testing the app,
  reading server output, or restarting a service after a change. Gives the
  commands and the stable HTTPS URLs to use.
---

# Working in a locald project

`locald` is a daemon that runs this project's services and serves each one at a
stable HTTPS URL on `*.localhost` with a trusted local CA. The services are
usually running when you arrive and keep running after you leave. Your job is to
use them, and every command here is safe to repeat.

## Everyday loop

1. **Ensure readiness:** Run `locald up --json` (or `locald up`) whenever you
   would otherwise start a dev server. Wait for it to return and use the URLs it
   prints.
2. **Use the returned URLs:** Point browsers, Playwright/e2e tests, and HTTP
   checks at those `*.localhost` origins. The URL stays stable across restarts;
   the backend port can change.
3. **Inspect passively:** Use `locald status --json --no-start` to observe
   current state without starting an idle daemon or waking a paused project.
4. **Read recent output:** Use `locald logs <service> --lines 100` (or add
   `--json`) to inspect bounded recent logs.
5. **Restart deliberately:** After a change that needs a fresh process, run
   `locald restart <service>` or `locald restart` for the whole project.

## When `locald up` reports a problem

- **Project failure** (`class: "project"`): A service exited or failed its health
  check. Read its logs (`locald logs <service> --lines 100`), fix the code or
  command, and run `locald up` again.
- **Superseded ensure:** Another action paused or changed the project while you
  were waiting. Respect the reported state rather than retrying blindly.
- **Machine setup failure** (`class: "machine"`): locald itself cannot serve on
  this machine; the project's code is not involved. Pass the reported fix line
  to the user and continue with work that does not need the running app. Do not
  start a fallback dev server on a random port.

## Externally published services

Some services are started by another tool, with locald providing only the stable
URL and health projection. `locald up` and `locald status --json` name them and
include their publication state and next-step guidance; follow that owning
workflow instead of trying to restart them through locald.
