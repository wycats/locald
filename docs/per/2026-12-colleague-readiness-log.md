# Ready for colleagues

## Direction

Turn on locald, then work on the project rather than managing its dev servers.
The next milestone is one dependable workflow a Vercel colleague can try on a
real project. Prioritize a coherent supported experience over completing every
historical feature or the entire release roadmap.

The everyday experience starts with `locald try`: after one explicit privileged
setup, bring an existing command into locald and work on the project with trusted
URLs, managed availability and useful logs. Postponing Save is central to this
workflow. Save when putting the setup in the repo becomes useful for review and
sharing; there is no requirement to do so to keep using locald.

A draft is the setup stored by locald before it is saved to the
repo. Locald already manages the project; availability, supervision, recovery
and restart behavior are the same before and after Save. Saving writes
`locald.toml` for review and sharing, with `locald up` for subsequent starts.

This is the intended first-use path; the installed release still starts an
attached shell child. The managed replacement merged in PR #158 and passed isolated qualification.
The first everyday upgrade was rolled back; the restored release still has the
attached-shell behavior. See the daemon startup checkpoint below.

This guide carries forward the preserved local project guide and the
[recorded launch-review answers](research/review/questions.md). The original
local planning file and archived conversations remain historical evidence.
Exosuit owns operational task state; this is a direction and evidence guide,
not a replacement task database.

## Recovery investigation — December 3, 2026

The later #161 upgrade also rolled back. The candidate reached lifecycle-policy
recovery but did not return from it. Rollback began at the agreed 60-second
deadline; independent Stop reaped the candidate in 0.700 seconds, and all seven
previously working apps recovered 43.552 seconds after rollback began. The
previous installation remains in use; managed `try` has not reached everyday use.

Replaying a disposable copy of the saved state has not reproduced that stall.
The subsequent standard-mode test on a disposable Mac with its own helper and
trust also passed: lifecycle recovery took 26.3 milliseconds on the first run
and 10.5 milliseconds on the repeat; independent Stop and process exit took
253 and 143 milliseconds. All 54 copied files remained unchanged. Checkout
identity markers were reconstructed without real source or full Git metadata,
and the test stopped before application activation. Successful native hosts
synchronization used an empty mapping set. These results establish a working
isolated path, not a behavioral fix or everyday upgrade acceptance. The lab
build must never be installed as an everyday release. The running setup stays
untouched while this remains unresolved. See the
[dated recovery investigation](design/daemon-lifecycle-control.md#saved-state-recovery-investigation--december-3-2026).

Follow-up inspection confirmed that earlier local fixtures already read the real
checkout metadata: their catalogs remained byte-identical and locator inspection
took about 7 milliseconds. This recovery stage checks locations and Git identity,
not app source or dependencies. A persistent malformed-checkout explanation is
therefore weaker; the next proposed investigation needs per-operation timings
and an independently captured process sample to distinguish an intermittent
filesystem/native wait from recovery scheduling or state I/O.

That bounded probe has now passed: real, copied and minimal checkout metadata
returned identical identities/presence; instrumented full recovery took 237 ms
and preserved all 54 copied state files. The live stall remains unreproduced.
The running installation and seven working apps remain unchanged. Separately,
source review confirmed that an all-checkout startup sweep and global project
preparation locks couple unrelated projects. The authorized
[project-isolation boundary](design/startup-project-isolation.md) keeps shared
authority and networking checks global while verifying each project before its
own activation. The local implementation in `wycats/project-isolation-20261203`
now passes disposable recovery tests for both saved and unsaved setups: another
app serves HTTP while one checkout is held or has uncertain previous-process
ownership. Pause, identity and unresolved ownership evidence remain preserved.
The dashboard distinguishes verification from an Off setting and permits Pause
while checking. Core/server tests, focused final Pause checks, dashboard tests,
typecheck, lint, dashboard build and a headless Mac CLI build passed; details and
qualification limits are in the linked design note. The running installation is
unchanged. The original stall remains unresolved. Linux CI and a standard-mode
Mac upgrade/rollback rehearsal remain before another switch and user decision.

## Earlier checkpoint — December 2, 2026

- [PR #156](https://github.com/wycats/locald/pull/156) delivered the accepted
  dashboard direction and simpler availability setting. Its macOS stable
  artifact is installed on the author's machine. Six running apps recovered
  during the approved switch; logs were preserved and no rollback was needed.
- Dashboard unit/browser tests, native tests and isolated upgrade/rollback
  rehearsals passed. The new installed dashboard has not received a fresh
  interactive browser check by this agent because permission is denied.
- [PR #157](https://github.com/wycats/locald/pull/157) merged the Linux e2e
  executable-path fix. Its PR startup regression and full post-merge Linux
  stable/all-feature test lanes, including privileged e2e, passed in
  [CI run 46934630696](https://github.com/wycats/locald/actions/runs/46934630696).
  Scheduled coverage is separate from that main-branch run.
- macOS CI retains a tested Apple-silicon archive, checksums and build provenance.
  These expiring CI artifacts are not yet a colleague distribution path. The
  public installer still rejects macOS. A fresh-machine installation, trust,
  upgrade and removal walkthrough remains necessary before invitation.

These results establish meaningful everyday progress on one machine. They do
not establish first-use success or equivalent readiness on every platform.

## Daemon startup and rollback checkpoint — December 2, 2026

[PR #158](https://github.com/wycats/locald/pull/158) merged at
`69fd5167bea71211e1424d9ce11d95e998cea473`. Its first everyday switch did not
meet the user's 60-second recovery limit. The candidate held the catalog lock
but had no request socket. The agent attempted another launch, while automatic
rollback could not stop the first one through that missing socket. The exact
candidate process was subsequently stopped and the previous installation
restored. All six working apps were reverified about 7 minutes 21 seconds after
the interruption; the initial sampler does not establish each app's recovery time.
The older build also started slowly, so the delay is not yet attributable to
managed `try`. Complete early startup output was lost when retries truncated the
shared log.

The next correction makes daemon ownership and control precede readiness.
[Daemon lifecycle control](design/daemon-lifecycle-control.md) records the
implementation, its verification and the remaining startup investigation.
It is isolated source work, not an installed update. The restored everyday
binary, project policies and running apps remain the baseline. A future switch
requires qualification of the standard macOS installation path and bounded
rollback; the first everyday managed-try walkthrough remains pending.

The December 3 isolated helper investigation reproduced a lost-invalidation
cleanup hang in the exact pinned XPC dependency. It supports tracking native
connection closure independently of whether Rust has consumed the event. Normal
reply cleanup worked; the original startup delay remains unexplained. The
correction now has bounded explicit close, nonblocking Drop, owned incoming
descriptors and isolated native regressions. No helper fix is installed.
[PR #159](https://github.com/wycats/locald/pull/159) merged at
`1955266f48373b9c753c8ffa4753b71570d9e1e8`. Its full post-merge Linux and macOS
workflow [passed](https://github.com/wycats/locald/actions/runs/47194314097),
including stable and all-feature test lanes. The retained Mac artifact has not
been installed. Retained system logs narrow the historical gap to cleanup or
later trust/catalogue work, without identifying the cause. See the lifecycle
design's dated investigation and qualification notes.

The isolated source correction now retains a launch supervisor before candidate
exec and through in-place restart, and records separate startup operation timings.
Its 1,024 targeted tests and disposable full-daemon rehearsal passed. The final
injected-stall recovery took 4,958 ms, including exact Stop/reap and HTTP recovery
of both saved and unsaved apps; a paused draft stayed paused. Failed cleanup
retains ownership, and an older replacement cannot acquire the catalog before
taking lifecycle control. This source is not installed. New Linux qualification
and the full standard-Mac upgrade/rollback transaction remain before another
switch. The historical delay remains unexplained. This does not change the
colleague direction; macOS distribution remains a decision for invitation preparation.

The launch-control changes merged in [PR #160](https://github.com/wycats/locald/pull/160)
at `0974989a1201024ea600fc8964d3d1905d287592`. Its post-merge Mac build and
stable/all-feature tests passed. The full Linux run exposed a service-shutdown
failure after privileged setup; test teardown had ignored the failed Stop and
then waited indefinitely. [PR #161](https://github.com/wycats/locald/pull/161)
makes that failure observable and bounds teardown. It also restricts cgroup
ownership to actual container/buildpack execution: ordinary host commands own
their process and process group, not a container they never entered. CI-fix PRs
now run the full stable/all-feature Linux suites before merge. These source and
CI changes do not update the everyday installation. Standard-Mac upgrade and
older-release rollback still need a disposable-OS rehearsal before another switch.

## Next increment: managed `try`

The user has selected managed `locald try` as the next work. The
[approved managed-try design](design/managed-try.md) records trying, lifetime,
Pause, saving and recovery. Yehuda approved a locally stored draft with Keep
available visibly On, lasting until explicit Pause and restoring across locald
restarts. Saving is separate and must preserve the current runtime and policy.
Implementation uses a stable service name chosen at `try` time; Save reviews the
exact file rather than renaming the running service. A project that has reached
Ready uses normal service recovery before and after Save; commands that never
become ready retain their failed/finished result until explicit retry.

The source acceptance record is in the [design document](design/managed-try.md#source-verification--december-2-2026).
An isolated full-daemon rehearsal now verifies a real Node/npm first use,
macOS- and browser-trusted HTTPS, recovery before and after Save, and persistent
Pause. It uses the existing certificate setup and separate test ports; the
installed daemon and running projects were unchanged. Standard-port rollout,
OS login/reboot and fresh-machine installation remain acceptance gates.

Two existing limitations remain visible: process recovery can wait for the
30-second maintenance cycle, and dashboard log history is held in memory across
the current daemon's lifetime. Save preserves the project's current logs, but a
full daemon restart loses that buffer. These apply before and after Save and
belong to the retained reliability/observability work.
Their [follow-up scope and acceptance criteria](design/managed-try.md#retained-follow-ups)
are recorded separately from this PR.

PR preparation also reproduced an unwanted automatic retry after saving and
explicitly retrying a never-ready command. The source correction retains attempt
tracking until Ready, preserving the same retry rule before and after Save.
The final correction passed 18 draft tests, 53 availability tests, 5 project-start
tests, native Clippy and a stable build. A real-daemon rehearsal confirmed that
saved and unsaved failed/finished commands stay stopped after an explicit retry,
through maintenance and restart. Repair restores trusted URLs and ordinary
recovery; explicit Pause persists. Build output now uses the external APFS build
volume. The retained internal target and everyday setup remain unchanged.

The first implementation supports one host web command in an unconfigured
checkout, using the existing dashboard and managed-service behavior. The
tutorial, CLI reference and setup hints now teach that same experience and
distinguish it from older releases. Lifecycle tests use disposable services;
existing projects and the installed everyday daemon remain outside this work.

Acceptance is a person following the supported instructions to start a useful
project, open its trusted app, understand availability, inspect a failure, stop
intentionally and save the setup for later. A configured-workspace demo is not
first-use evidence.

## Colleague invitation

Choose one colleague and real project before broadening support. A single Node
web app on Apple silicon is the current recommendation, not a selected pilot.
Check which Node and package manager the daemon actually uses. A concrete
runtime-selection failure can take priority over further onboarding polish;
it does not automatically require implementing the full toolchain RFC.

Prepare a versioned macOS delivery candidate and concise prerequisites,
setup, upgrade/rollback and removal instructions. Qualify the real download
and macOS trust/Gatekeeper experience before invitation. Decide which signing,
notarization and packaging work that invitation requires from that evidence.
The broader release commitments remain owned.

v0 remains a candidate demonstration rather than a prerequisite. Its held PR
must not enter team review without the user's decision and coordination with
its existing owner.

## Retained work

Automatic availability and browser activity remain a separate product decision;
the dashboard change did not redefine them. Repository-declared toolchains,
published-service and observability acceptance, RFC 0147 reconciliation, the
bounded v0 feasibility check, old PR dispositions, and release/docs/canon work
remain owned. The toolchain draft and other local planning material must be
preserved and reconciled without silently promoting RFCs or treating historical
task completion as current user acceptance.

Follow the July dossier's existing old-PR dispositions. Do not revive rejected
Runtime holds, adopt the Linux tray wholesale, or make checkout cleanup a gate
for the colleague workflow. Preserve stashes, local commits, project
registrations and original chat/profile evidence. Exosuit writes require first
establishing their Git commit behavior and target branch.
