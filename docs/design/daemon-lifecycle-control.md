# A daemon exists before it is ready

A connection failure says that locald cannot answer a request. It does not say
that its daemon is absent. During the December 2 managed-try upgrade, one daemon
held the project catalog lock while still starting. The menu-bar agent attempted
another launch after Ping failed, and rollback could not stop the existing
daemon because ordinary IPC had not started.

## Ownership and control

CLI and menu-bar launchers reserve a lifetime lease and a control listener before
forking a launch supervisor. The supervisor stays in the existing executable
image, forks the candidate itself, and owns that exact child before its exec.
It keeps answering lifecycle requests if the initiating CLI times out or exits.
A held lease suppresses another launch even when ordinary IPC cannot respond.
A busy legacy catalog lock also suppresses a launch. Neither missing socket
files nor observed PIDs grant permission to start or terminate a process.

Before daemon control takes over, Stop terminates only the supervisor's own
child, escalates if necessary, and waits for that child to be reaped. A process
whose exit the operating system has not completed stays visibly owned; a timeout
does not become a successful stop. A candidate that took the legacy catalog lock
without the control handoff is not safe to terminate this way: it might already
have apps running. Its authenticated legacy shutdown must do the cleanup.

The daemon constructs its runtime while the supervisor still controls it, then
binds an authenticated, same-user local control socket before installation checks,
helper requests, trust checks or catalog recovery. The daemon first proves its
control worker can answer on a private socket. Only then does handoff replace
the public endpoint and acknowledge the transfer of termination
authority before any app can start. It reports the process identity, initialization stage, time spent
there and retained launch-log path. `locald debug identity` can inspect startup
without running installation checks. `locald server shutdown` can request Stop
without the project API. Root setup may also use that authenticated control
channel; no PID file or process-name scan grants signal authority.

Control connections and partial reads/writes have an absolute deadline. Each
Stop targets the observed process instance, so retrying a lost response cannot
stop an unrelated successor. A Stop accepted before activation prevents later
activation. The activation boundary precedes HTTP and publisher request handling
as well as ordinary IPC and project restoration. After activation, Stop uses
managed service shutdown. A blocked native startup worker cannot indefinitely
hold up pre-activation process exit.

In-place exec preserves the launch identity, lifetime ownership and launch log.
After managed shutdown, the daemon gives control back to the retained supervisor
before replacing its image. The supervisor also retains the catalog writer lock;
the replacement does not inherit that descriptor. Catalog access becomes
available only after the replacement takes lifecycle control. An older image
that does not understand this handoff cannot restore apps while the supervisor
still has authority to terminate it. Downgrading to that image requires a full
Stop and a fresh launch rather than an in-place restart.

The supervisor can therefore stop a replacement
stuck before its own control endpoint, just as on first launch. Diagnostic
invocation IDs distinguish images within that launch. Descriptor inheritance is
protected against concurrent service spawns, and an accepted Stop overrides a
pending restart. A failed exec restores close-on-exec flags.
Legacy shutdown acknowledgements are followed by a bounded wait for catalog
ownership and ordinary IPC to end before reporting completed shutdown or
replacing the executable.

Shutdown closes admission for ad hoc container commands, including requests
accepted before the IPC listener stopped, and drains admitted work alongside
managed services. Failed or unconfirmed cleanup retains daemon and catalog
ownership. Another explicit Stop retries cleanup; an acknowledgement alone
never permits restart. The current container runtime cannot establish container
exit after every error or cancelled wait, so those cases remain blocked rather
than being treated as successful cleanup. This is a conservative limit, not a
complete container recovery interface.

Publisher startup also retains a file lock and records its socket identity.
On macOS, a full Unix-socket backlog produces the same connection refusal as a
dead listener. Refusal alone therefore cannot authorize removing its socket.
A new daemon can recover its own recorded endpoint after ownership releases;
an unknown leftover endpoint from an older build is preserved for inspection.
A normal graceful upgrade removes that older endpoint through its owner.

Launch logs live at `<locald data directory>/daemon/launch-<id>.log`. A retry
creates a new file rather than truncating the previous attempt. The log and
lifecycle status record startup stages independently of application readiness.
A bound ordinary IPC listener is not a claim that every app has recovered.

### Locating an unfinished startup operation

Startup timing records pair an entry with its return using an invocation ID and
operation ID. An in-place exec has a new invocation ID even though it retains
the same PID and launch log. Each invocation records a wall-clock anchor;
durations use a monotonic clock. A return distinguishes success, an error, and
leaving a measured scope early. A permanently blocked operation leaves only its
entry, including after an external owner terminates the process. That absence
does not by itself distinguish blocking from process death; use it with the
owner's exit record and a bounded process sample.

Pre-tracing supervisor records use explicit milestones where an entry/return
pair would be misleading: `launch.reserve` reports completed reservation once
its log exists, and `launch.candidate_exec` reports an attempt. A successful exec
does not return; the replacement image's `daemon.entry` is its acknowledgement.
The supervisor separately records the candidate's exit and reap.

The trust path separates CA reads and parsing, probe-leaf generation, temporary
inputs, the descriptor guard, operating-system process creation, child wait and
cleanup. Full installation trust inspection is distinct from the effective
HTTPS check. Catalogue records distinguish journals, registry/attachment loads,
manager construction, publication recovery, migration and availability loading.
Operation names are static and records omit certificate material, command
arguments and error payloads. Timings add observations; they do not extend a
deadline or make synchronous OS work cancellable.

Diagnostic events remain structured in the retained launch log; they are not
flattened into dashboard log messages. Fallible operations record returned
errors separately from dropped futures or unwinding. Listener binding is
separate from app recovery, and successful timing records establish only the
completion of their named operations.

## Startup delay investigation

The incident's root cause remains unproved. Both the candidate and restored
build took unusually long to start. The candidate's held catalog lock proves
it had entered daemon code; it was not solely a delay before process entry.
Ad-hoc signing warnings also occurred during successful recovery and do not
establish a cause or justify changing trust settings.

The `startup-trust-probe` server example exercises only effective HTTPS
verification against an explicitly supplied existing CA. It does not run setup,
contact the locald helper, or repair trust. On December 3, two externally bounded
read-only runs completed in 516 ms and 43 ms including process launch, with paired
successful records through CA reads, leaf preparation, OS spawn and verifier
completion. Effective verification itself took about 27 ms in each run; the
first-run difference occurred outside that measured operation. Certificate files
were unchanged. These are the first and second
runs of that experiment, not a cache-cleared cold-start comparison. They did
not reproduce the historical delay or measure the full installation preflight.

A concrete defect was found in the original native helper dependency: the ten-second
response timeout is followed by an unbounded cancellation wait in `XpcClient`
destruction. Connection creation and sending also precede that response timeout.
An outer async timeout does not stop a blocked native worker. Replacing the
cancellation wait with a timeout without auditing callback ownership would risk
a late callback panic or unsafe release.

Helper diagnostics now distinguish connection, send, response-runtime creation,
response wait and client cleanup, with elapsed times and request identity. They
log neither request payloads nor domain lists. Installation preflight uses this
same helper code and now runs after lifecycle control and logging are established.
The lifecycle change makes another delay observable and stoppable without
identifying the original stalled phase. The separate cleanup correction below
repairs the reproduced dependency defect.

### Helper cleanup investigation — December 3, 2026

An isolated reproduction now establishes a specific lost-notification defect
in the pinned `xpc-connection` revision
`cd4fb3d05edb4292ccb9566ae27cdeb874222d2a`. A nonexistent test-specific Mach
service causes the native handler to receive final connection invalidation.
When Rust consumes that event, client destruction finishes. When the event
remains unread, the client's `event_handler_is_running` flag remains true.
Destruction replaces the handler, cancels an already-invalid connection, and
waits for a second notification that does not arrive. The externally bounded
Rust fixture was sampled in `XpcClient::drop` →
`cancel_and_wait_for_event_handler` → `Receiver::recv`. Its owner then terminated
and reaped only that disposable process. Both adjacent consumed-event controls
completed normally.

Independent native fixtures confirm the ordering. Ordinary response followed
by cancellation completes; deliberately holding an executing handler delays
cleanup until the handler returns. Cancelling the anonymous peer or listener
after a response produces `CONNECTION_INTERRUPTED`, after which client
cancellation completes. It does not reproduce final `CONNECTION_INVALID` after
a successful reply. The real helper's normal request loop stays open after
replies. Therefore this defect is established, but it is **not established as
the cause of the December 2 startup delay**. The lost incident prefix prevents assigning
that delay to client cleanup.

The correction should keep one native event handler and record final invalidation
independently of Rust stream polling. A native prototype of that arrangement
passes the already-invalid, ordinary-response and held-handler cases. Caller
waiting must also be bounded without abandoning an unlimited number of worker
threads or freeing callback state prematurely. Notifications must not panic if
the caller has stopped waiting. The shared listener cleanup needs the same
audit; successful bind replies must retain ownership of their file descriptors
even if later cleanup reports an error. These requirements guided the separate
dependency correction below; no production rollout has occurred.

No installed helper was contacted by these fixtures. They used only anonymous
XPC connections and nonexistent test-specific service names. The dependency
cache, helper registration, signing, trust and everyday daemon were unchanged.
Raw fixture sources, logs, timing, process samples and result manifests are
retained locally under `.local/helper-cleanup-20261203/` in the investigation
worktree.

### Cleanup correction

The reviewed wrapper is vendored under `vendor/xpc-connection`, with its original
license and pinned-source provenance. The generated native bindings remain at
the original locked revision. Both client and listener retain one native handler
and record actual final invalidation independently of Rust stream polling.
`close(Duration)` waits for that recorded event within the caller's budget;
Drop cancels and releases the activated, unsuspended connection without waiting.
The native runtime retains the heap-copied callback, whose captures own their
sender and completion state. A callback can therefore finish after Rust drops
the client, without borrowing freed state or spawning a detached cleanup worker.
Close success records invalidation, not proof that the callback block has already
been deallocated; native finalization is tested separately.

Incoming duplicated descriptors are now owned values. Unread messages, failed
channel sends and discarded responses close them. Parsing a bind reply obtains
an owned duplicate before dropping the response, so a later cleanup failure also
releases the listener. Borrowed outbound descriptors keep their existing helper
transfer contract.

Locald allows two seconds for cleanup after its existing ten-second reply wait.
An incomplete close is logged and reported explicitly, preserving any original
request error. A privileged request is never silently retried because cleanup
timed out. This bounds the cleanup wait, not synchronous connection creation,
sending, file work or OS process creation; early daemon control remains necessary.

Nine isolated native regressions cover invalidation before/after polling, no
reply, normal response, interruption, held callbacks completing after timeout
and owner Drop, native finalization and unread/late descriptor disposal. Twelve
helper-client tests cover protocol responses and descriptor ownership, including
release after cleanup failure. No test contacts the installed helper.

### Separate historical-delay evidence

A later scoped read of retained macOS logs recovered both daemons' two initial
helper connections. Each second connection began native cancellation within
milliseconds of activation (3.277 ms for the candidate, 5.055 ms for rollback).
That cancellation occurs after the old response-wait/parse path, excluding that
reply wait from the subsequent long gap. Native invalidation logging does not
prove that the replacement handler ran or that Rust Drop returned.

The rollback process then had a 110.558-second gap before its next helper
connection. Its later port binds including cleanup completed in 5.919 and
4.387 ms; IPC followed the surviving startup checkpoint by 49.585 ms. The gap
therefore remains between second-request cleanup and later trust/catalogue work.
It does not match a configured timeout in that startup phase. The effective
trust probe has a ten-second post-spawn deadline, while its file preparation
and synchronous process creation precede that timer. The source-order mapping
of those first two requests is an inference, not captured request payloads.

These findings narrow the investigation without establishing its cause. A future
disposable standard-macOS rehearsal should retain timing for trust preparation,
process creation and completion alongside helper cleanup and catalogue phases.
No signing/trust repair or new everyday switch is justified by the evidence.

## Acceptance and remaining gate

Qualification uses separate daemon state, test ports and disposable apps. It
must cover simultaneous launchers; blocked native installation checks; Stop and
SIGTERM before IPC; stale and unsafe ownership files; slow or backlogged control
connections; legacy shutdown acknowledgement before lock release; service cleanup;
and real in-place exec with app recovery. Source review also checks that no
request handler can activate a service before the cleanup boundary.

The everyday installation remains unchanged. Sandbox results cannot establish
standard macOS helper/trust startup, login recovery or a fresh-machine install.
Before another switch, qualify the actual macOS launch path with retained logs,
resolve or bound any observed stall, and rehearse rollback through lifecycle
control within the user's recovery limit. No second switch is authorized by this
implementation work. Saving a draft remains independent of availability and
recovery; the managed-try recovery-delay and log-history follow-ups remain open.

### Source verification — December 2, 2026

On Apple silicon, the final source passed 63 utility tests (one existing ignored
test), 27 server startup tests, 119 CLI unit tests and 17 menu-bar agent tests.
The blocked-native-startup subprocess cases also passed five consecutive repeat
runs. Formatting and Clippy with warnings denied passed. The development build
includes the dashboard and embedded agent; it is not an installed release.

An isolated real-app rehearsal verified two simultaneous CLI launches produce
one daemon and one retained log; managed `try` starts a disposable draft; the
real executable-change restart retains daemon PID and lease/log ownership while
restoring the app; and lifecycle Stop exits both daemon and app (577 ms in the
final run). A new client also identified the healthy legacy everyday daemon.
Before/after snapshots matched the installed binary, CA, project configurations,
registrations/policies and service PIDs. The whiteboard's trusted HTTPS URL was
rechecked successfully. No Linux run or standard-mode installation/rollback was
performed for this correction.

### Linux qualification — December 3, 2026

At the initial investigation checkpoint, no Linux runner was available locally:
Docker was unavailable, Lima had no instances, and the saved SSH host did not
answer within the connection deadline. The earlier successful full Linux run
for PR #158 covers the base, not this correction.

[PR #159](https://github.com/wycats/locald/pull/159) merged the helper-cleanup
correction and the earlier daemon lifecycle work. Its first Linux run passed workspace doctests and 753 server
tests, then exposed a portability error in the accept-backlog fixture: Linux
could admit more than its assumed 1024 clients. The fixture now explicitly sets
a backlog of one, requires a successful initial connection and a bounded
queue-full result, and rejects unrelated resource errors. Production connection
behavior was not changed by that test correction.

The corrected Linux run passed. Its macOS all-features run then exposed an
intermittent managed-draft finite-command outcome assertion. That CI assertion
did not retain the actual terminal text; the test now reports it. A separate,
deterministic reproduction showed that a command exiting before native process
identity capture lost its exit result when failed-adoption cleanup cleared the
child handle. The controller now retains an observed natural outcome only after
cleanup succeeds and clears it before a new attempt. Incomplete cleanup with an
unverified live process group cannot report a finished command. This preserves
the process-ownership checks; it does not make missing identity a successful
adoption. This reproduced race is distinct from the historical startup delay,
and the Mac CI failure's exact terminal remains unavailable.

The merged main-branch [run 47194314097](https://github.com/wycats/locald/actions/runs/47194314097)
at `1955266f48373b9c753c8ffa4753b71570d9e1e8` passed the complete Linux stable
and all-feature lanes, including privileged e2e and workspace doctests. Both
Mac lanes passed 767 server tests and nine native XPC regressions; packaging
and artifact upload also passed. These results cover merged #159. They do not
cover the later persistent-supervisor, catalog handoff and timing changes in
this worktree, which need their own Linux qualification before rollout.

### Persistent launch-control qualification — December 3, 2026

The later source passed 100 utility tests (one existing ignored), 788 server
tests with all features, 119 CLI tests, and 17 menu-bar agent tests. These include
living stalls before exec, before control-worker readiness and during runtime
construction; caller exit; simultaneous launchers; exact Stop and escalation;
catalog retention across exec into an uncooperative older image; and explicit
retry after incomplete cleanup. Utility/server all-feature library Clippy and
default CLI/agent Clippy passed with warnings denied. Formatting and the Mac
development build passed. A broader all-feature CLI lint attempt still reports
12 existing warnings in unchanged code; it is not a passing check.

The disposable full-daemon rehearsal used the development artifact, private
state and ports, and three real Node apps: an unsaved running setup, a saved
running setup, and a paused draft. Save preserved its live process. A successful
in-place exec preserved launch identity and log while recovering both running
apps and retaining Pause. A replacement whose constructor deliberately ignored
TERM and never reached main was then stopped through the retained supervisor.
The supervisor escalated to KILL and recorded the exact child's reap.

In the final run, Stop and reap took 1,301 ms; restoring the test executable
took 275 ms; relaunch and both apps' HTTP recovery took 3,382 ms: 4,958 ms total.
Final managed Stop exited the trial daemon and apps in 546 ms. An earlier run
completed the same recovery checks in 20,228 ms, then its wrapper incorrectly
reported a redundant Stop after confirmed shutdown as a cleanup failure. A
second wrapper run checked the second app before background recovery finished.
Both records are preserved; the corrected wrapper waits for both actual app
responses within a deadline and exits successfully. These measured runs are
not a bound on this host's security-service or filesystem latency.

The installed binary, CA, project configuration, policies and service PIDs
matched before and after the final rehearsal. The frozen timing-only artifact
was preserved. No helper, installation, trust or everyday process change was
made. This tests restoration of the development artifact after an injected
failure, not installation or downgrade to the older everyday release. The full
standard-Mac old/candidate/old transaction still requires its own isolated OS
or a separately agreed maintenance window; no such environment is qualified.

Fable's exact completed implementation and Neon's initial design review informed
this work. Neon's separate follow-up ended with an interruption marker and no
substantive verdict, so it is not counted as review acceptance. Original review
receipts and all failed/partial verification records remain in the local
`startup-control-20261203` evidence directory.
