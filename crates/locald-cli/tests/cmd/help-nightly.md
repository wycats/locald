# locald --help (nightly)

```console
$ locald --help
Local development proxy and process manager

Usage: locald [OPTIONS] <COMMAND>

Everyday:
  up            Ensure the current project is ready and print its URLs
  status        Explain desired and actual project availability
  logs          Stream or inspect recent logs from services
  restart       Restart the current project, or a single named service
  stop          Pause the current project, or stop a single named service
  run           Run a one-off task with a service's environment
  dashboard     Open the dashboard in the default browser
  monitor       Monitor running services (TUI)

Project setup:
  init          Initialize a new locald project (or import a Procfile)
  try           Try a daemon-managed web command without writing locald.toml
  save          Save this checkout's draft setup to locald.toml
  discard       Stop and discard this checkout's unsaved draft setup
  add           Add a service to locald.toml
  service       Manage services
  config        Show, validate, or print the JSON Schema for locald.toml
  pin           Enable Always On for a project
  unpin         Return a project to automatic demand-based availability
  serve         Serve a directory via HTTP

This machine & integrations:
  doctor        Diagnose host readiness for running locald
  admin         Privileged host setup, teardown, and hosts sync
  server        Start, stop, or restart the locald daemon
  tray          Manage the menu bar agent
  ai            Install and manage coding-agent skills and project guidance
  mcp           Run the allow-listed stdio MCP server for sandboxed coding agents
  capabilities  Report compiled build channel, feature capabilities, and schema digest
  selfupgrade   Upgrade locald to a newer version
  trust         Install the locald Root CA into the system trust store

Experimental (nightly):
  build         Build a project using Cloud Native Buildpacks (nightly only)
  container     Container management commands (nightly only)
  plugin        Manage WASM plugins (nightly only)
  distribution  Manage distributions (nightly only)

Options:
      --sandbox <SANDBOX>        Run in a sandbox environment
      --sandbox-no-host-suspend  Assert that this sandbox's host cannot suspend while locald is running
  -h, --help                     Print help
  -V, --version                  Print version
Run `locald <command> --help` for details on any command.

```
