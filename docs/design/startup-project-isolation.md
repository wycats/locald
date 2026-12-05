# Recover projects independently

Status: implemented in `wycats/project-isolation-20261203`, based on merged
PR #161. Disposable recovery and final artifact checks pass, as recorded below.
The running installation is unchanged. This is not a finding that a checkout caused the observed
lifecycle-recovery stall; that incident remains unresolved.

Locald should become usable once its shared infrastructure is safe. A project
whose checkout, preparation or previous process cannot yet be verified should
wait visibly without delaying unrelated projects. Saved and unsaved setups have
the same recovery contract; repository Save does not confer reliability.

## Coupling found in the previous implementation

Startup awaits `ProcessManager::recover_and_migrate_lifecycle_state` before
binding request listeners or allowing service activation. The routine covers
several different responsibilities under one startup operation. Even when its
migration marker already exists, it acquires global attachment/publication locks,
validates every availability record, synchronously calls
`Registry::reconcile_missing`, and synchronizes the hosts projection.

Presence reconciliation checks every current and historical locator. Git
identity inspection canonicalizes paths, opens repository metadata and reads
identity markers. A synchronous wait in any one of those operations can hold the
entire startup task and its global locks. The existing records show that the
whole lifecycle operation stalled; they do not show which sub-operation did so.

There is a second coupling after request service starts. Restoration invokes the
availability sweep serially. Configuration application holds
`runtime_projection_lock` across checkout discovery, configuration/plugin
preparation and readiness; it also repeats physical discovery while holding
`lifecycle_publication_lock`. Moving only the initial sweep into a background
thread would leave these barriers in place.

## Shared gates before any project can activate

| Gate | Why it is shared |
| --- | --- |
| Exclusive daemon/catalog ownership and independent Stop | Prevent duplicate daemons or an uncontrolled launch |
| Decode catalog and resolve incomplete global lifecycle/publication transactions | Establish one authoritative catalog, domain allocation and hosts projection; do not act on an uncertain base/target |
| Required installed helper, trusted HTTPS and promised listeners | Preserve the standard privileged product contract; no silent high-port fallback |
| Validate durable published origins against listeners | Do not advertise or route an origin that this daemon cannot serve |
| Decode and classify the previous runtime ownership ledger | Establish which saved processes may conflict before permitting replacements |

The current durable transaction machinery can touch multiple projects. An
unresolved global transaction remains a global stop until its authority is
established. This proposal does not skip journal recovery or discard conflicting
records to make startup look successful.

Runtime evidence must be decoded and its ownership relationships classified
globally before replacement admission. Once those relationships are established,
cleanup can be scoped to the projects/process groups it actually affects. A
shared or ambiguous process group must block every affected project. A saved
Running field is neither current liveness nor permission to start a replacement.
Today's implementation verifies and stops old processes; it does not adopt them.

## Gates belonging to one project

Checkout existence and identity, configuration and environment reads, plugin or
toolchain preparation, builds, readiness, and watcher setup can be checked for
that project. Its own durable availability policy must be read before activation
or routing: unknown policy is not permission to run, and Pause must remain
effective while preparation is pending. Likewise, its previous owned process
must be confirmed gone before a replacement can start.

A slow or unavailable check should leave that project unverified. It must not
be interpreted as Missing, forgotten, paused, successfully cleaned up, or
permission to use a different checkout at the same path. Preserve its identity,
availability intent, saved evidence and reserved domain claims while other
verified projects proceed. Do not route an unverified project's old endpoint.

## Implementation boundary

1. Split durable shared recovery from the routine completed-migration presence
   sweep. Add an explicit daemon-lifetime per-project verification state. All
   projects begin unverified; shared catalog records retain their authority.
2. Prepare each project's identity, policy and runtime evidence outside global
   catalog/publication/runtime locks. Use bounded scheduling so a stuck native
   filesystem call cannot consume all workers. A timeout of an async future does
   not cancel a synchronous native call; retain ownership of timed-out work and
   do not accumulate retries. Process isolation may be needed for hard bounds.
3. Commit completed results through the existing transactional publication
   boundary, rechecking catalog generation, project identity and current Pause
   policy. Keep global publication critical sections about shared state changes,
   not waiting for checkout I/O, builds or readiness. Preserve the existing final
   policy/identity check immediately before process start.
4. Use the existing per-instance runtime coordinators to recover independent
   projects without the serial sweep or global configuration critical section
   coupling them. A global pause in publication may still be required while a
   complete hosts replacement is unresolved; do not falsely claim every native
   dependency has become project-local.

Broader parallel build scheduling is not the initial goal. The useful result is
that a project waiting for verification does not prevent another verified app
from recovering, and the dashboard can explain what is waiting.

The implementation retains an explicit pending-verification gate for every
catalogued instance at daemon startup. Completed migration no longer inspects
every checkout or availability record. Shared journal recovery, attachment
authority validation, generated-file write-probe recovery, runtime-ledger
classification and required networking remain shared gates.

Checkout verification runs a read-only hidden child command. It reads existing
identity markers without creating them, has a five-second deadline, captures
bounded error diagnostics, and retains an inspection slot until the child is
reaped. Startup and maintenance prioritize active catalog entries ahead of
already-missing entries and queue cleanly across the eight-slot inspector pool
with a bounded wait so catalogs larger than eight projects verify without
spurious busy failures; permanently stuck slots still fail closed. Stop cancels
owned inspectors; cancelling a request does not abandon its child. Uncertain
termination retains capacity instead of admitting an unlimited sequence of
replacements. Later configuration discovery uses its own bounded eight-slot
native worker pool with bounded waiting so active startup verification cannot
reject foreground `locald try` / `locald up`: an uninterruptible native call
can still retain one of those eight slots until daemon exit. This is a known
limit, not evidence that such a call caused the original stall.

Existing configuration refreshes the exact known catalog locator in memory;
it does not scan unrelated historical aliases. Preparation and readiness occur
outside shared publication locks. Final publication rebases onto the current
catalog and rechecks its generation, identity and domain allocation. Service
start rechecks identity, availability and previous-process ownership.

An instance already recorded Missing in the catalog whose locator is confirmed
absent (`NotFound`) finishes startup verification without mutating the catalog,
clearing the pending gate so the dashboard presents normal Missing state and
saved availability settings instead of Needs attention. Idle and paused Missing
checkouts are not re-polled on maintenance ticks; a previously Missing instance
can still return at its exact last-known locator on startup, explicit `locald up`,
or low-priority non-starving Always On retries. Restoration uses the existing
lifecycle transaction and rejects another identity occupying that locator. A
replacement Git checkout is not a restoration, even if it has the same directory
name. An Active catalog entry whose checkout unexpectedly disappears remains
unverified rather than silently rewriting the catalog to Missing.

Runtime persistence retains each busy controller's last observed ownership
record, keyed by controller generation. A project starting a process must
persist its own fresh ownership evidence; it cannot use a stale cached record
to claim that start is durable. Unresolved previous records remain in the
ledger when another project saves its state. Shared PID, process-group and
container evidence forms one cleanup component, so ambiguity affects all
projects that actually share it.

Draft transactions serialize by checkout. Display reads do not repair Save,
inspect pending checkouts or wait for a busy controller. An unverified instance
retains its catalog identity and domain claims, receives no route, and reports
either the check in progress or the retained failure. These rules are shared
by repository configurations and unsaved managed-try declarations.

The dashboard presents a pending check as Checking, and a failed check as Needs
attention. It does not present the unverified availability setting as Off or
offer Resume as a repair. Pause remains available while verification is pending.
If an old process cannot safely be stopped, Pause is still persisted, and the
operation reports the unresolved ownership rather than claiming it stopped.

## Acceptance criteria

Use disposable projects and controlled inspection hooks, not a slow real checkout.

- Hold project A's identity inspection indefinitely. After shared safety gates
  pass, the dashboard/control endpoint responds and project B becomes healthy
  before A is released. Both begin with Keep available enabled.
- Pause A and replace its checkout with a different identity while its inspection
  is held. On release, stale preparation must not start either identity or claim
  the replacement's domain. A's explicit Pause and durable identity remain.
- Repeat with unresolved previous-process evidence for A. B recovers; A retains
  the evidence and cannot launch a duplicate. Shared ambiguous process groups
  block all projects actually affected by that ambiguity.
- Repeat with an unsaved managed-try project; saving is not necessary for the
  same behavior. An already paused draft stays paused.
- Inject an incomplete or conflicting global publication transaction. Shared
  authority remains a real global activation gate, and its evidence is preserved.
- Exhaust the bounded inspection workers with held calls. Control stays usable,
  no unbounded retry queue grows, and Stop retains ownership of unfinished work.

The deliberately held checkout test establishes the dependency correction
independently of reproducing the historical startup stall. A fix
for that stall still requires its own evidence.

## Verification — December 3, 2026

Two integration tests exercise real disposable HTTP servers through the manager,
with both unsaved managed-try declarations and repository-saved configurations:

- `unrelated_app_recovers_while_checkout_verification_is_held_saved_and_unsaved`
  holds A before identity inspection. B returns HTTP successfully before A is
  released, retaining its instance ID and URL with a new process. B starts from
  a Missing catalog record; the recovery loader preserves that record until
  verification restores it. Project listing remains responsive. An existing
  Pause is preserved, and pausing A completes while inspection is held. Replacing
  A's Git checkout and releasing the check cannot transfer its identity or
  domain claims, start a process, or clear Pause.
- `unrelated_app_recovers_with_unresolved_process_ownership_saved_and_unsaved`
  retains a live test-owned PID without signal authority. B still recovers and
  serves HTTP; A cannot launch a replacement. B's persistence retains A's exact
  unresolved PID evidence. Pause records A's intent while reporting uncertain
  cleanup. The test-owned process remains alive through locald manager shutdown.

Focused regressions cover shared process-group ambiguity, returned/mismatched
locators, stale catalog and controller generations, preparation and persistence
independence, pending publisher admission, and inspector cancellation, timeout
and retained capacity. Existing lifecycle transaction and Pause tests remain
part of the full suite.

Validation on macOS:

- Full core/server library run: 298 core and 812 headless server tests passed.
  Three embedded dashboard/docs routing tests were explicitly excluded because
  this build has no UI assets. Their expected production behavior was not changed.
- After the final guard correction allowing Pause for a pending Missing instance,
  both real-HTTP recovery tests and all 33 Pause-filtered server tests passed.
- Dashboard: 167 unit/server-rendered tests passed; typecheck reported no errors
  or warnings; lint/format checks for changed files and production build passed.
- Clippy passed for core, server and CLI, with the headless build's existing
  unused-variable warnings suppressed. Upstream future-compatibility notices
  remain. Formatting and diff checks passed.
- The final headless Mac CLI built successfully. Its actual `__verify-project`
  entry point passed three confined checks: a canonical non-Git directory,
  markerless Git checkout, and noncanonical symlink. Filesystem writes and
  networking were denied; all fixture files remained identical and no Git
  identity marker was created. This is a diagnostic artifact, not a release
  prepared for installation.

These fixtures do not run a standard-mode daemon, install a helper or certificate,
or modify hosts. HTTP is tested directly on disposable app ports. UI checks use
unit/server-rendered tests, not a new interactive browser session. Linux CI and
a standard-mode Mac upgrade/rollback rehearsal remain separate rollout gates.

## Source map

- `crates/locald-server/src/lib.rs`: lifecycle recovery, runtime cleanup,
  listener/origin validation, activation boundary and background restoration.
- `crates/locald-server/src/manager.rs`: `recover_and_migrate_lifecycle_state_locked`,
  `reconcile_catalog_presence_locked`, `recover_catalog_publication_state_locked`,
  `hydrate_publisher_availability_state`, `restore_policy_owned_projects`,
  `converge_all_project_availability_with_prior_dispatch`,
  `apply_config_for_instance_with_options` and final service-start authorization.
- `crates/locald-core/src/catalog.rs`: `reconcile_missing` and locator matching.
- `crates/locald-core/src/identity.rs`: read-only identity inspection and layout
  resolution. The marker-creating resolver is not a read-only diagnostic API.

Independent source review and the owning investigation agreed on these gates.
Source verification, standard-mode Mac upgrade/rollback qualification, and
everyday rollout are separate checkpoints. No RFC promotion or rollout is
implied by this document.
