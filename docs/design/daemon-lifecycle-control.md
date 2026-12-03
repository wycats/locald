# A daemon exists before it is ready

A connection failure says that locald cannot answer a request. It does not say
that its daemon is absent. During the December 2 managed-try upgrade, one daemon
held the project catalog lock while still starting. The menu-bar agent attempted
another launch after Ping failed, and rollback could not stop the existing
daemon because ordinary IPC had not started.

## Ownership and control

Launchers reserve a process lifetime lease before spawning. They pass the open
lease to the child, which adopts it before installation checks, helper requests,
trust checks or catalog recovery. Launchers retain their child handle; a held
lease suppresses another launch even when neither control endpoint nor ordinary
IPC responds. A busy legacy catalog lock also suppresses a launch. Missing or
stale socket files do not establish ownership. If the child has not yet entered
its own control boundary (for example, OS executable validation is delayed),
ownership still suppresses a duplicate, but a separate Stop caller reports
unavailable control after its deadline. It does not guess a PID to terminate.
The original launcher retains its actual child handle.

The daemon binds an authenticated, same-user local control socket before slow
startup work. It reports the process identity, initialization stage, time spent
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

In-place exec preserves lifetime ownership and the launch log. Descriptor
inheritance is protected against concurrent service spawns, and an accepted
Stop overrides a pending restart. A failed exec restores close-on-exec flags.
Legacy shutdown acknowledgements are followed by a bounded wait for catalog
ownership and ordinary IPC to end before reporting completed shutdown or
replacing the executable.

Launch logs live at `<locald data directory>/daemon/launch-<id>.log`. A retry
creates a new file rather than truncating the previous attempt. The log and
lifecycle status record startup stages independently of application readiness.
A bound ordinary IPC listener is not a claim that every app has recovered.

## Startup delay investigation

The incident's root cause remains unproved. Both the candidate and restored
build took unusually long to start. The candidate's held catalog lock proves
it had entered daemon code; it was not solely a delay before process entry.
Ad-hoc signing warnings also occurred during successful recovery and do not
establish a cause or justify changing trust settings.

A concrete defect exists in the native helper dependency: the ten-second
response timeout is followed by an unbounded cancellation wait in `XpcClient`
destruction. Connection creation and sending also precede that response timeout.
An outer async timeout does not stop a blocked native worker. Replacing the
cancellation wait with a timeout without auditing callback ownership would risk
a late callback panic or unsafe release.

Helper diagnostics now distinguish connection, send, response-runtime creation,
response wait and client cleanup, with elapsed times and request identity. They
log neither request payloads nor domain lists. Installation preflight uses this
same helper code and now runs after lifecycle control and logging are established.
These changes make another delay observable and stoppable; they do not repair
the dependency's cancellation protocol or identify the original stalled phase.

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
