# locald init --help

```console
$ locald init --help
Initialize a new locald project

Usage: locald init [OPTIONS]

Options:
      --from-distribution <FROM_DISTRIBUTION>
          Initialize from a distribution archive (local path or URL)
      --sandbox <SANDBOX>
          Run in a sandbox environment
      --name <NAME>
          Project name (overrides prompt/default when using --from-distribution)
      --sandbox-no-host-suspend
          Assert that this sandbox's host cannot suspend while locald is running
      --target <TARGET>
          Target directory (default: `./<project_name>`)
      --no-scaffold
          Skip scaffold files (only install plugins + locald.toml)
      --offline
          Use only bundled plugins, skip remote fetches
  -y, --yes
          Accept all defaults without prompting
  -v, --verbose
          Show detailed initialization steps
  -h, --help
          Print help

```

# locald up --help

```console
$ locald up --help
Ensure the current project is ready and print its URLs

Usage: locald up [OPTIONS] [PATH]

Arguments:
  [PATH]  Path to the service directory (defaults to current directory if locald.toml exists)

Options:
      --sandbox <SANDBOX>        Run in a sandbox environment
  -v, --verbose                  Show verbose output
      --follow                   Follow this project's logs after it becomes ready
      --sandbox-no-host-suspend  Assert that this sandbox's host cannot suspend while locald is running
  -h, --help                     Print help

```

# locald status --help

```console
$ locald status --help
Explain desired and actual project availability

Usage: locald status [OPTIONS] [PATH]

Arguments:
  [PATH]  Project path (defaults to the current directory)

Options:
      --all                      Show all known projects instead of the current project
      --sandbox <SANDBOX>        Run in a sandbox environment
      --json                     Machine-readable JSON output
      --sandbox-no-host-suspend  Assert that this sandbox's host cannot suspend while locald is running
  -h, --help                     Print help

```

# locald try --help

```console
$ locald try --help
Try a daemon-managed web command without writing locald.toml.

Returns after readiness. Keep available defaults On, including across daemon restarts, until you explicitly pause with `locald stop`. Pass one quoted shell command to preserve expansions such as '$PORT'.

Usage: locald try [OPTIONS] <COMMAND>...

Arguments:
  <COMMAND>...
          One quoted shell command, or an executable followed by literal arguments

Options:
      --name <NAME>
          Service name, retained when saving
          [..]
          [default: web]

      --sandbox <SANDBOX>
          Run in a sandbox environment

      --sandbox-no-host-suspend
          Assert that this sandbox's host cannot suspend while locald is running

  -h, --help
          Print help (see a summary with '-h')

```

# locald save --help

```console
$ locald save --help
Save this checkout's local draft to locald.toml without restarting it

Usage: locald save [OPTIONS]

Options:
      --sandbox <SANDBOX>        Run in a sandbox environment
  -y, --yes                      Save the displayed configuration without an interactive confirmation
      --sandbox-no-host-suspend  Assert that this sandbox's host cannot suspend while locald is running
  -h, --help                     Print help

```

# locald discard --help

```console
$ locald discard --help
Stop and remove this checkout's unsaved draft; project files are preserved

Usage: locald discard [OPTIONS]

Options:
      --sandbox <SANDBOX>        Run in a sandbox environment
  -y, --yes                      Confirm discarding the draft without an interactive confirmation
      --sandbox-no-host-suspend  Assert that this sandbox's host cannot suspend while locald is running
  -h, --help                     Print help

```
