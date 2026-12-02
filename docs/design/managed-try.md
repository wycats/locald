# Managed `locald try`

Proposal for discussion, December 2, 2026. The user has selected managed `try`
as the next increment. The lifetime, saving behavior, and command additions
below are recommendations awaiting approval, not implemented behavior.

## Purpose

A developer should be able to try locald with the command they already use,
get a trusted local URL and useful dashboard, and decide afterward whether to
put that command in the repository. Configuration should follow demonstrated
value. The first experience should demonstrate locald managing the service.

The current `try` implementation starts an attached shell child, waits for it,
then offers to save. It has no managed URL or daemon-owned service. This proposal
replaces that path for the supported first-use workflow.

## The proposed experience

After the normal privileged setup, in a checkout without `locald.toml`:

```sh
locald try 'pnpm dev --port "$PORT"'
```

The daemon creates one local draft for this physical checkout, starts its web
command through the normal managed-service machinery, and waits for readiness.
The shell quoting above leaves `$PORT` for locald's command environment; the
invoking shell must not substitute its own value. The command text and argument
boundaries must survive execution and saving without a lossy join.

Illustrative successful output:

```text
Ready: https://my-app.localhost
Draft: /path/to/my-app

Keep this project available: On
Runs until you pause it; resumes when locald starts again.
Not yet saved to locald.toml.

Dashboard: https://locald.localhost/…
Pause:     locald stop
Save:      locald save
Logs:      locald logs
```

`locald save` is proposed new syntax. The other examples describe their intended
behavior for a draft, not a claim that today's commands resolve drafts.

The CLI returns after readiness; logs are available in the dashboard or through
the existing log command. Closing a log follower or pressing Ctrl+C in it stops
following logs. It does not pause the project. The terminal is an observer once
the start request has completed.

The dashboard shows the checkout and its service in the existing hierarchy,
with a small **Draft** label explained as “Stored by locald; not in locald.toml.”
It offers the existing Open, logs, Pause, Resume and keep-available controls,
plus **Save to project**. A missing executable or readiness failure shows the
actual failed state and output; a live process alone is not a Ready result.

## Lifetime: until explicitly paused

Recommend creating a new draft with **Keep this project available** On, and
showing that choice in both the CLI result and dashboard. There is no fixed
four-hour expiry and no browser-idle countdown. Saving is not required to keep
the project available.

This uses the existing explicit availability policy. It must not create an
indefinite Runtime attachment, fabricate an editor owner, or keep renewing a
manual activity lease in the background. The July rejection of Runtime holds
still applies. Existing projects' policies are unchanged.

| Event | Proposed result |
| --- | --- |
| Terminal, browser or editor closes | An unpaused draft with Keep available On stays available. |
| Four hours pass without requests | No expiry while that setting is On. |
| Locald restarts, or the user logs in after reboot | An unpaused draft is restored under the same policy and trusted URL, subject to setup and runtime readiness. |
| Machine sleeps | It cannot serve while asleep; availability resumes after wake as locald recovers. |
| Dashboard Pause or `locald stop` | Stop the draft's managed process tree and retain its definition and logs. Keep-available remains the saved preference, suppressed by Pause. |
| Locald restarts after Pause | The draft remains paused. |
| Viewing logs, opening the paused URL, or saving | Does not cross the pause boundary. The paused page may offer explicit Resume. |
| Dashboard Resume or repeating the same `try` command | Explicitly resumes the draft. |
| Keep available is turned Off | Existing Automatic availability rules apply, including the currently documented lack of browser renewal. This proposal does not redesign those rules. |
| Discard draft | Stop its processes and remove its draft registration and routing claims. Do not delete project files or other registrations. Explain what retained log history remains under the normal log-retention policy. |

This default has a real cost: an abandoned, unpaused draft consumes resources
and can start again at login. The visible policy, Draft label, Pause and Discard
actions are essential to the proposal, not optional polish. The recommendation
favors dependable availability during an experiment over guessing when someone
has finished with it. If that cost is unacceptable, we should choose a different
explicit lifetime before implementation; a hidden timeout would repeat the
problem exposed by the planning page.

The guarantee concerns intended availability, not immunity from failures. Use
the existing bounded recovery behavior for crashes and expose failures instead
of claiming health. A command that finishes successfully is Finished and is not
repeated just to manufacture a running service. A launch that never becomes a
usable web service must not become an endless crash loop. Those terminal cases
must suppress automatic relaunch until explicit retry and retain the draft for
inspection or saving.

## Stopping and saving answer different questions

**Pause** stops work now. It does not erase the command. **Save** puts the command
in the project so it can be reviewed, shared and used by `locald up`. **Discard**
removes an unwanted local draft. No save prompt is required merely to stop.

Recommend `locald save` from the draft's checkout and **Save to project** in its
dashboard. Both select that exact checkout's draft. The CLI shows the proposed
`locald.toml` and asks for a service name, defaulting to `web`; an explicitly
named non-interactive form should be available. It must not pick the last
command from another directory through the existing global history file.

Saving writes the project and service declaration, including the command with
its `$PORT` reference and the established semantic domain. It does not write
the current numeric port, transient logs, captured shell environment, or private
availability policy into the repository. Command text is shown for review;
locald cannot assume a command contains no embedded secret.

For a running draft, adopt the existing service without a second spawn. Preserve
its PID, trusted URL, logs, checkout identity and availability setting. For a
paused, failed or finished draft, preserve that state. Saving must not call the
current `add_exec` path unchanged: that path writes configuration and immediately
starts the project.

The write and adoption need recoverable state transitions. If the file cannot
be written, leave the draft usable. If the daemon exits after writing but before
acknowledging adoption, recover one saved service without a duplicate launch.
If a configuration file has appeared or changed concurrently, report the
conflict rather than overwriting it or starting both definitions.

After saving, `locald up` is the normal explicit start/resume entry point. The
current user's keep-available preference remains local. Someone else cloning
the repository receives the service declaration, not that user's Always On
choice.

## First implementation boundary

Start with one host web command per physical checkout that has no existing
`locald.toml` or conflicting registered project. Use normal checkout identity,
domain collision checks, trusted networking, readiness, raw logs and process
supervision. Store the unsaved declaration in locald-owned user state; do not
silently create a configuration file in the checkout or use a temporary
directory as the project's identity.

This deliberately addresses first use. Trying an additional command inside an
already configured project needs a separate design for service-level lifetime
and save conflicts; this increment must not turn on Keep available for existing
siblings. Detect that situation before mutation and explain the supported
boundary. Do not forget or replace an existing registration just because its
configuration file is missing.

Repeating the same command for a live draft returns its existing status and
URLs. A different command must not silently replace a running draft; require
an explicit stop/replacement decision and preserve the previous attempt's
diagnostics. Concurrent requests must not create duplicate processes or domain
claims. Failed or unfinished start requests need an exact draft identity so an
observer can inspect the accepted attempt instead of blindly launching again.

Setup failure is actionable and fatal to the promised networking path; no
silent high-port or untrusted-HTTPS fallback. Runtime selection must use the
existing trusted launch context with the actual executable reported on failure.
The first Node walkthrough must verify the selected Node and package manager.
This does not silently approve runtime installation or the full toolchain RFC.

No change to configured-project Automatic semantics, published-service process
ownership, container execution, or the installed everyday daemon belongs in
this increment. Trials and lifecycle testing use disposable projects and an
isolated daemon until a separately reviewed rollout.

## Documentation reconciliation

The recorded intent supports this direction, but current documentation is split:

| Source | What it currently tells a reader | Required treatment |
| --- | --- | --- |
| Preserved local `docs/PROJECT.md` | `try` is first use; `up` follows configuration. Its operational checkpoint predates the current dashboard. | Carry the direction and refreshed evidence into a maintained project guide; preserve the original local file. |
| [Recorded launch-review answers](../research/review/questions.md) and [RFC 116](../rfcs/stage-0/0116-minimum-awesome-product-map--scope-quarantine-and-enforcement.md) | `try` demonstrates trusted domains and managed service availability. | Retain as design history and distinguish proposed platform promises from tested delivery. |
| [Getting started](../../locald-docs/src/content/docs/getting-started/index.mdx) | Claims `try` is supervised today; uses the old repository/build path; introduces HTTPS setup after the trial; teaches unquoted `$PORT`. | Rewrite with the implemented setup → try → inspect/pause → save → up path, safe quoting and current dashboard. |
| [CLI reference](../../locald-docs/src/content/docs/reference/cli.md) | Places `try` under Advanced & Optional. | Make it a core entry point and explain the same lifetime as the CLI and dashboard. |
| [Ad-hoc guide](../../locald-docs/src/content/docs/guides/adhoc-tasks.md) | Mixes scratch commands, one-off tasks and containers. | Teach managed service drafting separately from tasks in existing services and experimental containers. |
| [RFC 32](../rfcs/stage-3/0032-adhoc-execution.md) | Records the implemented attached-child and save-on-exit behavior. | Preserve the historical decision; link a new accepted design when one exists. Do not rewrite it as though managed trials already shipped. |
| Generated agent-context completion records | Mark the older draft mode complete. | Reconcile through Exosuit after its write/commit destination is established, not by editing generated projections. |

CLI help, setup/doctor's “Next: run locald up” hint, README and the public guide
must agree when managed trials ship. Release-facing instructions must not teach
the proposed behavior as already available. macOS delivery and fresh-machine
qualification remain separate acceptance work for the colleague invitation.

## Acceptance

Use an isolated macOS environment for privileged networking proof and disposable
projects for every lifecycle test. Cover:

- No configuration file is needed to get a real Ready service, trusted URL and
  correctly identified dashboard entry. Missing setup/runtime and ignored PORT
  produce useful failures, never a false Ready result.
- CLI exit, browser closure and advancing beyond the old four-hour lease do not
  stop an unpaused draft with Keep available On. No fabricated owner or silent
  renewal supplies that result.
- Daemon restart restores an active draft and preserves a paused draft as paused.
  Explicit Pause wins over recovery, log viewing, requests and saving.
- Saving a running draft preserves its process, URL and logs; saving a paused
  draft leaves it paused. Concurrent writes, save failures and interruptions
  never lose the draft, overwrite unrelated configuration or duplicate service
  execution.
- Identical retries reuse an accepted draft. Different commands, existing
  projects, duplicate directory names and concurrent callers have explicit,
  safe outcomes. Argument spaces and literal/dynamic `$PORT` survive round trips.
- Finite commands finish once; failed starts retain diagnostics and stop retrying
  under the documented recovery rules. Discard affects only its selected draft.
- The refreshed tutorial and CLI help are followed without unpublished author
  knowledge. Existing project policies, processes and raw log data are preserved.

The decision needed before implementation is the default lifetime: **a visible
Keep available On policy for a local draft, lasting until explicit Pause or
Discard and restoring after locald restarts**. Saving remains independent of
that decision.
