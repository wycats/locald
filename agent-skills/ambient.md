## Local development (locald)

This project's dev services run under locald, a daemon that keeps them running
and serves each at a stable HTTPS URL on `*.localhost`. They are usually already
up.

- `locald up` ensures everything is ready and prints the URLs. Run it whenever
  you would otherwise start a dev server; it is safe to repeat.
- Use the returned URLs for browsing, tests, and config you write.
- `locald logs <service> --lines 100` and `locald restart [service]` inspect
  recent output or bounce a service after a change.
- Externally published services belong to their owning workflow; follow the
  publication state and next-step guidance returned by locald.
- If `locald up` reports a machine setup problem with locald itself, pass its
  fix line to the user and continue with work that does not need the running
  app.
