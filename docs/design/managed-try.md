# Managed `locald try`

Approved design, December 2, 2026. Yehuda selected availability until explicit
Pause, including across locald restarts, with saving independent of availability.
The bounded implementation is present in this source branch. Verification and
remaining rollout gates are recorded below; this is not an installed-release claim.

## Purpose

The everyday locald experience starts with `try`: bring in the command already
used for a project, get a trusted local URL and useful dashboard, and work on
the project. Postponing Save is central to that experience. A developer can keep
using the setup stored by locald and save it when putting it in the repository
becomes useful for review and sharing. There is no expected deadline or eventual
requirement to save.

The previously shipped `try` implementation starts an attached shell child, waits for it,
then offers to save. It has no managed URL or daemon-owned service. This proposal
replaces that path for the supported first-use workflow.

## What Draft means

**Draft describes the setup’s save state.** Locald already manages the project;
the setup is stored in locald rather than in the repository’s `locald.toml`.
Availability, supervision, recovery and restart behavior are the same before
and after saving. Save puts the setup in the repo for review and sharing.

Use **Draft setup** in the interface and explain where the setup is stored.
Present project health and keep-available policy separately. Saving is optional
for everyday use; it is not a graduation step for a temporary project.

## The experience

After the normal privileged setup, in a checkout without `locald.toml`:

```sh
locald try 'pnpm dev --port "$PORT"'
```

The daemon stores one draft setup for this physical checkout, starts its web
command through the normal managed-service machinery, and waits for readiness.
The shell quoting above leaves `$PORT` for locald's command environment; the
invoking shell must not substitute its own value. The command text and argument
boundaries must survive execution and saving without a lossy join.

Illustrative successful output:

```text
Ready: https://my-app.localhost
Project: /path/to/my-app

Keep this project available: On
Runs until you pause it; resumes when locald starts again.
Draft setup: stored by locald, not saved to locald.toml.
Availability and recovery stay the same before and after saving.

Dashboard: https://locald.localhost/…
Pause:     locald stop
Save:      locald save
Logs:      locald logs
```

`locald save` and `locald discard` are new commands in this implementation.
These examples require the managed-try build; they do not describe older installed
releases.

The CLI returns after readiness; logs are available in the dashboard or through
the existing log command. Closing a log follower or pressing Ctrl+C in it stops
following logs. It does not pause the project. The terminal is an observer once
the start request has completed.

The dashboard shows the checkout and its service in the existing hierarchy,
with a small **Draft setup** label explained as “Not saved to locald.toml.”
The project view states that locald manages the project with the same
availability and recovery before and after the setup is saved.
It offers the existing Open, logs, Pause, Resume and keep-available controls,
plus **Save to project**. A missing executable or readiness failure shows the
actual failed state and output; a live process alone is not a Ready result.

## Lifetime: until explicitly paused

Start a project with a draft setup and **Keep this project available** On, and
show that choice in both the CLI result and dashboard. There is no fixed
four-hour expiry and no browser-idle countdown. Saving is not required to keep
the project available.

This uses the existing explicit availability policy. It must not create an
indefinite Runtime attachment, fabricate an editor owner, or keep renewing a
manual activity lease in the background. The July rejection of Runtime holds
still applies. Existing projects' policies are unchanged.

| Event | Behavior |
| --- | --- |
| Terminal, browser or editor closes | An unpaused project with Keep available On stays available. |
| Four hours pass without requests | No expiry while that setting is On. |
| Locald restarts, or the user logs in after reboot | An unpaused project is restored under the same policy and trusted URL, subject to setup and runtime readiness. |
| Machine sleeps | It cannot serve while asleep; availability resumes after wake as locald recovers. |
| Dashboard Pause or `locald stop` | Stop the project's managed process tree and retain its definition and logs. Keep-available remains the saved preference, suppressed by Pause. |
| Locald restarts after Pause | The project remains paused. |
| Viewing logs, opening the paused URL, or saving | Does not cross the pause boundary. The paused page may offer explicit Resume. |
| Dashboard Resume or repeating the same `try` command | Explicitly resumes the project. |
| Keep available is turned Off | Existing Automatic availability rules apply, including the currently documented lack of browser renewal. This proposal does not redesign those rules. |
| Discard draft | Stop its processes and remove its draft registration and routing claims. Do not delete project files or other registrations. The dashboard entry and its live log buffer are removed; export logs before discarding if they are needed. |

This default has a real cost: an abandoned, unpaused project consumes resources
and can start again at login. The visible policy, Draft setup label, Pause and Discard
actions are essential to the proposal, not optional polish. The recommendation
favors dependable availability while someone works over guessing when someone
has finished with it. Yehuda selected this explicit lifetime. A hidden timeout would repeat the
problem exposed by the planning page.

The guarantee concerns intended availability, not immunity from failures. Use
a bounded trial attempt and expose failures instead
of claiming health. A command that finishes successfully is Finished and is not
repeated just to manufacture a running service. A launch that never becomes a
usable web service must not become an endless crash loop. Those terminal cases
must suppress automatic relaunch until explicit retry and retain the draft for
inspection or saving. Once a project has become Ready, it uses ordinary managed
service recovery if its process later fails. Saving does not switch recovery
on: that behavior is the same before and after Save.
An explicit retry permits one new attempt. If that attempt also fails or
finishes before Ready, automatic relaunch remains suppressed, whether or not
the setup has been saved.

## Stopping and saving answer different questions

**Pause** stops work now. It does not erase the command. **Save** puts the command
in the project so it can be reviewed, shared and used by `locald up`. **Discard**
removes an unwanted local draft. No save prompt is required merely to stop.

Use `locald save` from the draft's checkout and **Save to project** in its
dashboard. Both select that exact checkout's draft. The CLI shows the proposed
`locald.toml` and asks for confirmation (`--yes` is available for non-interactive
use). Choose the service name at creation with `try --name`, defaulting to `web`.
Save retains that name so service identity does not have to change under a live
process. It must not pick the last
command from another directory through the existing global history file.

Saving writes the project and service declaration, including the command with
its `$PORT` reference and the established semantic domain. It does not write
the current numeric port, transient logs, captured shell environment, or private
availability policy into the repository. Command text is shown for review;
locald cannot assume a command contains no embedded secret.

For a running project, adopt the existing service without a second spawn. Preserve
its PID, trusted URL, logs, checkout identity and availability setting. For a
paused, failed or finished project, preserve that state. Saving must not call the
current `add_exec` path unchanged: that path writes configuration and immediately
starts the project.

The write and adoption need recoverable state transitions. If the file cannot
be written, keep the locally stored setup usable. If the daemon exits after writing but before
acknowledging adoption, recover one saved service without a duplicate launch.
If a configuration file has appeared or changed concurrently, report the
conflict rather than overwriting it or starting both definitions. Save also
compares the current draft with the exact configuration reviewed by the caller;
a stale review cannot save a replacement command.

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

Repeating the same command for a running project with a draft setup returns its existing status and
URLs. A different command must not silently replace a running project's command; require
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
  stop an unpaused project with Keep available On. No fabricated owner or silent
  renewal supplies that result.
- Daemon restart restores an active project and preserves a paused project as paused,
  including when its setup is a draft.
  Explicit Pause wins over recovery, log viewing, requests and saving.
- Saving a running project's setup preserves its process, URL and logs; saving
  a paused project's setup leaves it paused. Concurrent writes, save failures and interruptions
  never lose the draft, overwrite unrelated configuration or duplicate service
  execution.
- Identical retries reuse an accepted draft. Different commands, existing
  projects, duplicate directory names and concurrent callers have explicit,
  safe outcomes. Argument spaces and literal/dynamic `$PORT` survive round trips.
- Finite commands finish once; failed starts retain diagnostics and stop retrying
  under the documented recovery rules. Discard affects only its selected draft.
- The refreshed tutorial and CLI help are followed without unpublished author
  knowledge. Existing project policies, processes and raw log data are preserved.

The approved default lifetime is: **a visible
Keep available On policy for a local draft, lasting until explicit Pause or
Discard and restoring after locald restarts**. Saving remains independent of
that decision.


## Source verification — December 2, 2026

Implemented in the managed-try source branch; no everyday installation or
project was changed. The new draft record is stored in locald's data directory,
bound to the canonical checkout and its filesystem identity. CLI and dashboard
Save compare the reviewed declaration and publish `locald.toml` without replacing
an existing file. A running service keeps ordinary recovery before and after saving; a failed or
finished trial is not restarted merely because it was saved.

Verified locally:

- 17 storage and manager tests cover real disposable web processes, readiness,
  durable policy beyond 24 hours, manager restoration, persistent Pause, Save
  without changing PID/URL/logs, concurrent trials and saves, interrupted Save,
  conflicting configuration, stale review rejection, checkout replacement,
  domain collisions, damaged records, finite/failed trials, and Discard.
  An injected process failure recovers both before and after Save.
- 53 existing availability tests, 19 configuration-loader tests and 5 existing
  EnsureProject tests passed.
- CLI quoting tests passed with a real shell round trip. Stable CLI snapshots
  passed, including the updated try help and new save/discard help. The nightly
  help fixture was updated, but a full nightly-feature build was not run.
- 165 dashboard unit tests and 93 isolated Chromium browser tests passed. Five
  focused draft browser tests passed again after the final Discard copy change.
  The browser fixture checks exact Save payloads, no lifecycle mutation on Save,
  preservation of paused policy, conflicts, confirmation and Finished status.
- Dashboard type checking, ESLint and production build passed. Documentation
  production build produced 78 pages. Native CLI/server Clippy passed with
  `-D warnings -A unused-variables`: four pre-existing unused variables in the
  headless asset module are outside this change. Formatting and diff checks pass.

The initial manager restoration tests reopen isolated durable state and launch
real children, but substitute host synchronization and the advertised HTTPS
port. The following full-daemon rehearsal adds evidence beyond those tests.
Neither the browser fixture nor the rehearsal forwards to everyday services.
No new release was installed, and Linux CI remains deferred as requested.

### Full-daemon and trusted-URL rehearsal

The stable build with embedded dashboard and documentation was exercised on
macOS using disposable checkouts, separate durable state, and separate HTTP and
HTTPS ports. Filesystem and process restrictions protected everyday locald.
The daemon read the existing CA without changing its files or system trust.
Test clients mapped the disposable hostnames to loopback themselves; system
DNS/hosts synchronization was not exercised or changed.

Verified against real processes and proxy responses:

- `npm run dev -- --port "$PORT"` reached Ready without a repository config.
  The child reported the installed Node 25.8.2 executable, its npm CLI, checkout,
  and the assigned port. The CLI exited while the service remained available;
  repeating the command reused the process.
- macOS's normal HTTPS verifier accepted the app URL. Chromium, with certificate
  checks enabled, loaded the native dashboard and followed its actual Open link
  to that same app. No insecure-certificate flag or custom trust override was used.
- Both draft and saved setups recovered after child failure, full daemon
  shutdown/start, and abrupt daemon loss. In the abrupt-loss checks, the old child
  was gone when the replacement served the same URL. The daemon's own PATH excluded Node/npm;
  recovery used the persisted launch context.
- An explicitly paused draft stayed paused after restart and after Save.
  Opening its HTTPS page and viewing logs did not resume it.
- Save kept the PID, port, URL, availability policy and exact project log
  entries, including duplicate blank lines. The filesystem watcher did not
  restart the service when `locald.toml` appeared.
- A finite draft and a saved missing-executable failure did not execute again
  after daemon restart. Saving the failed setup did not retry it.
- Discard preserved project files while removing the registration and routing
  claim. A new TLS connection for that formerly valid name was rejected even
  after its certificate had been cached; an unowned name was also rejected.
- With CA reads denied only to the disposable daemon, `try` failed with an
  HTTPS-listener explanation and admitted no draft or misleading Ready result.
- A command listening on a different port never became Ready. It reached Failed
  after the existing five-minute startup timeout. Its process remained running
  until explicit Pause, which stopped it and persisted through daemon restart.

The installed binary, CA certificate, everyday service PIDs/ports and project
configuration hashes matched before and after each completed rehearsal. No
Keychain, helper, host registration, launch agent or everyday lifecycle change
was made.

The rehearsal exposed existing limits that saving does not change. Ordinary
child recovery waits for the 30-second maintenance cycle; observed draft recovery
took about 21–32 seconds. Dashboard log buffers are in memory and do not survive
a full daemon restart. Save preserves project log bytes within that daemon's
lifetime. Transient daemon diagnostics generated by the log connection itself
are distinct from those buffered project entries. Faster recovery and durable
log history remain follow-ups, not guarantees of this increment. An unready but
live process can wait the full five-minute startup budget and needs explicit
Pause to stop; Failed describes readiness rather than process termination.

This qualifies existing macOS trust on separate test ports, not fresh trust
installation or privileged port acquisition. Standard-port rollout, actual OS
login/reboot, and a colleague's fresh machine remain unqualified. Package
selection and fresh-machine macOS qualification belong to preparing the
colleague invitation.

### PR-preparation correction

The final source review found a gap after saving a never-ready command and
explicitly retrying it: the attempt record was retired before readiness, so a
second failed attempt entered ordinary automatic recovery. A disposable native
daemon reproduced this: the initial attempt and explicit retry were followed by
two unrequested executions during the next 35 seconds. Everyday processes,
configuration, certificate and installed binary were unchanged.

The correction retires a saved attempt record only after the service has reached
Ready. The new regression covers failed and finite commands, before and after
Save: explicit retry, passive convergence, daemon-state restoration, repair,
and ordinary recovery once the service works.

Final qualification passed on source `65731ca`:

- 18 draft storage/manager tests, including the new four-case retry regression;
  53 availability tests and 5 project-start tests.
- Native CLI/server Clippy with the same pre-existing headless warning allowance,
  and a stable build with embedded dashboard and refreshed documentation. The
  documentation build produced 78 pages. The dashboard source is unchanged since
  the recorded browser pass above.
- A disposable native-daemon rehearsal of all four saved/unsaved and failed/finite
  cases. Each executed exactly once per explicit request and stayed stopped
  through a maintenance cycle, daemon restart and another maintenance cycle.
  After repair, all four served through normally verified HTTPS and recovered
  from a subsequent process failure. Explicit Pause survived another restart.
- The installed executable and CA hashes, everyday service PIDs/ports and project
  configuration hashes matched before and after the rehearsal. All disposable
  daemons exited. The retained internal build target was unchanged; compilation
  used the external APFS build volume.

The earlier passing browser and broader recovery records remain applicable to
the unchanged UI and surrounding behavior; this final rehearsal specifically
qualifies the saved-retry correction. Linux CI, the full feature matrix and the
rollout limits above remain separate checks. No running setup was upgraded.

## Retained follow-ups

These are shared reliability and observability improvements, separate from this
PR. Neither depends on whether a setup has been saved.

- **Recover working services sooner.** Ordinary child recovery currently waits
  for the 30-second maintenance cycle; the rehearsal observed about 21–32 seconds.
  Investigate recovery triggered by process exit, retaining bounded retry/backoff
  and explicit Pause. Acceptance should measure time from child exit to the
  trusted URL serving again for both saved and unsaved setups, and prove that
  Pause and never-ready/finished attempts do not start an automatic retry loop.
  Choose the recovery-time target from that work; this PR makes no faster-recovery
  promise.
- **Retain useful logs through daemon restart.** Dashboard log history is currently
  in memory. Save preserves exact buffered project entries, but a full daemon
  restart loses that buffer. Design bounded durable retention, with an explicit
  size/age policy and deletion behavior before implementation. Acceptance should
  cover graceful and abrupt daemon loss, preserve raw content and service/stream
  identity (including repeated and blank lines), and make truncation or gaps
  visible. Avoid presenting partial history as complete.
