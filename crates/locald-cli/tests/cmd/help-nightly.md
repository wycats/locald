# locald --help (nightly)

```console
$ locald --help
Local development proxy and process manager

Usage: locald [OPTIONS] <COMMAND>

Commands:
  init          Initialize a new locald project
  build         Build a project using Cloud Native Buildpacks (nightly only)
  try           Try a daemon-managed web command without writing locald.toml
  save          Save this checkout's setup to locald.toml without restarting it
  discard       Stop this project and discard its unsaved setup; project files are preserved
  run           Run a one-off task in the context of a service (with injected environment)
  add           Add a service to locald.toml
  service       Manage services
  monitor       Monitor running services (TUI)
  ping          Ping the locald daemon
  trust         Install the locald Root CA into the system trust store
  server        Server management commands
  selfupgrade   Self-upgrade locald to a newer version
  up            Ensure the current project is ready and print its URLs
  dashboard     Open the dashboard in the default browser
  doctor        Diagnose host readiness for running locald
  stop          Pause the current project. With a name, stop only that service
  pin           Keep a project available even without an active demand
  unpin         Return a project to automatic demand-based availability
  restart       Restart the current project, or a single named service
  status        Explain desired and actual project availability
  logs          Stream logs from services
  admin         Administrative commands
  tray          Manage the menu bar agent
  ai            Install and manage coding-agent skills and project guidance
  mcp           Run the allow-listed stdio MCP server for sandboxed coding agents
  debug         Debugging tools
  config        Configuration management
  capabilities  Report compiled build channel, feature capabilities, and schema digest
  registry      Registry management commands
  project       Project lifecycle management (plumbing)
  container     Container management commands (nightly only)
  plugin        Manage WASM plugins (nightly only)
  distribution  Manage distributions (nightly only)
  serve         Serve a directory via HTTP
  help          Print this message or the help of the given subcommand(s)

Options:
      --sandbox <SANDBOX>        Run in a sandbox environment
      --sandbox-no-host-suspend  Assert that this sandbox's host cannot suspend while locald is running
  -h, --help                     Print help
  -V, --version                  Print version

```
