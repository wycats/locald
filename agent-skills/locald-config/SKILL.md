---
name: locald-config
description: >-
  Use when adding locald to a project or editing locald.toml: defining or
  renaming services, importing a Procfile or package.json dev script, or setting
  domains, ports, health checks, and dependencies.
---

# Authoring `locald.toml`

Let the installed `locald` binary be the authority for schema and validation so
your configuration always matches the user's compiled channel and features.

## Authoring loop

1. **Discover existing setup:** Check for `locald.toml`, `Procfile`, and
   `package.json` scripts (or workspace manifests). Do not silently overwrite or
   shadow an existing `Procfile` — import it with `locald init --yes` or
   preserve its services.
2. **Check compiled capabilities & schema on demand:**
   - `locald capabilities --json` reports the build channel and enabled
     features.
   - `locald config schema` prints the channel-accurate JSON Schema offline (no
     daemon required). Never guess or rely on experimental keys that are absent
     from this schema.
3. **Trial a command before committing (optional):** Use
   `locald try '<command>'` to test a daemon-managed web command as a draft
   setup, and `locald save --yes` once it is working.
4. **Validate before starting:** Run `locald config check --json` (offline,
   checks upstream workspace layers, `Procfile` fallback, and channel feature
   gates) after every edit. Fix any reported error before running `locald up`.
5. **Verify live if requested:** Once `locald config check` passes, run
   `locald up --json` and verify the returned URLs.
