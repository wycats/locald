# locald init --help

```console
$ locald init --help
Initialize a new locald project

Usage: locald init [OPTIONS]

Options:
      --name <NAME>              Project name (overrides prompt/default)
      --sandbox <SANDBOX>        Run in a sandbox environment
      --sandbox-no-host-suspend  Assert that this sandbox's host cannot suspend while locald is running
  -y, --yes                      Accept all defaults without prompting
  -h, --help                     Print help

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
      --json                     Machine-readable JSON output
  -h, --help                     Print help

```

# locald down --help

```console
$ locald down --help
? 2
error: unrecognized subcommand 'down'

Usage: locald [OPTIONS] <COMMAND>

For more information, try '--help'.

```

# locald debug --help

```console
$ locald debug --help
Debugging tools

Usage: locald debug [OPTIONS] <COMMAND>

Commands:
  port      Check which process is listening on a port
  identity  Show CLI and daemon binary identity
  help      Print this message or the help of the given subcommand(s)

Options:
      --sandbox <SANDBOX>        Run in a sandbox environment
      --sandbox-no-host-suspend  Assert that this sandbox's host cannot suspend while locald is running
  -h, --help                     Print help

```

# locald debug identity --help

```console
$ locald debug identity --help
Show CLI and daemon binary identity

Usage: locald debug identity [OPTIONS]

Options:
      --json                     Machine-readable JSON output
      --sandbox <SANDBOX>        Run in a sandbox environment
      --sandbox-no-host-suspend  Assert that this sandbox's host cannot suspend while locald is running
  -h, --help                     Print help

```
