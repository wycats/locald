# Everyday dashboard

The dashboard should let someone identify the checkout they are working in,
open its application, understand whether it is available, and read its output.
Selecting a service should keep that project context. Monitoring several
services is a separate view with a clear way back.

## Project and service selection

The sidebar groups projects by their current condition: Needs attention,
Running, Stopped, and Checkout missing. Stopped and missing-checkout groups
start collapsed. Search includes those groups, and missing registrations remain
available rather than disappearing from the dashboard. Duplicate project names
have the shortest distinguishing checkout suffix; the selected project shows
its full path.

One straight gutter marker identifies the selected project or service. When a
service is selected, its project remains readable as context without acquiring
a second marker. Selected and hovered rows have no background fill. Keyboard
focus has its own visible outline and moves independently of selection.

The service icon and name are one selection control. The icon's shape and color
describe the service's own report: a green terminal for a healthy managed
service, amber while starting or building, neutral when normally stopped, and a
red alert for an unhealthy service. Selection does not change that color.
App-managed services use an application icon and retain their ownership wording.
Failures, transitions and unknown health have visible status text; every state
also has text available to assistive technology.

## Availability and failure

Current availability and the saved setting answer different questions. Ready
means the project is available now. **Keep this project available** means locald
should keep its managed servers running even when the editor and browser are
closed. The underlying setting is still `always_on`; this UI does not change
the availability model. The sidebar pin identifies the same saved setting,
independently of selection and service health.

Details contains one On/Off switch and a short explanation. When Off, it names
the reported source keeping the project running and gives a clock time only
when that report supports one. Browser use does not renew availability. The
copy must not claim that nobody is using the project just because no tool has
requested that it keep running. Retry deadlines are not shutdown deadlines.

Pause remains a separate action. While paused, the switch shows its saved
value but is read-only, with an explanation to resume before changing it.
This avoids an unexpected resume: enabling the underlying `always_on` setting
counts as new activity and can cross the native pause boundary. This UI guard
does not change the native behavior of new activity or the explicit Resume
action. Pending or failed saves retain the stored value and keyboard focus;
unavailable status is never presented as an Off choice.

When a checkout includes app-managed services, Details explains that this setting
controls their local addresses. Their owning application still starts and stops
their servers.

The project view gives a ready application a primary Open action. Details
expands the setting and explanation inline. A failed project keeps a short
summary near its services, with the complete diagnostic behind a separate
disclosure. Neither disclosure covers the surrounding interface.

For a stopped managed service, the latest meaningful captured shell output can
identify a missing executable. The failure notice shows that executable and
explains that its installation or configured command needs repair. Resume
remains a secondary retry of the same command; it does not promise to repair a
missing runtime. The interpretation disappears after a different result or a
running status. It is a narrow reading of captured output, not a filesystem
inspection or a generic application-error classifier.

## Logs and monitoring

Selecting a project shows output from all of its managed services. Selecting
one service scopes the inline Logs section to that exact service instance.
The heading names the scope and can return to all project services. There is
no second source selector in Logs. An unavailable selection stays unavailable;
it never silently widens to another checkout or the global stream. App-managed
services explain where their owning application keeps output.

The readable log view folds three or more blank lines and consecutive identical
records. It removes terminal cursor/erase controls for display while retaining
colors and literal escape text. Folds remain stable when live records arrive or
older records leave the bounded buffer. Recent and live output remain separate.
Original output displays each captured message verbatim, including whitespace
and control characters. JSON downloads preserve the complete captured records,
including timestamps and service identity. The existing browser retention bound
remains 1,000 records per service.

Expand opens monitoring with precisely the managed sources currently shown.
The project and selected service remain in the URL while monitoring is open.
Back restores that context and returns keyboard focus to Expand, with a sidebar
fallback if the opener is no longer available. Adding or removing a monitored
service changes only the view, never the running process. Existing monitoring
links remain supported.

## Browser destinations and preserved contracts

An optional `open_path` identifies the useful application below a managed
service's origin root. It must be origin-relative and cannot replace the trusted
origin. Query strings and fragments are allowed. The dashboard uses the optional
`open_url` status field, falling back to the existing `url` field for older
daemons. Published services keep their publisher-owned destination.

Changing this destination updates browser metadata without replacing the
service controller or changing health probes, routing or runtime identity.
The [configuration reference](../../locald-docs/src/content/docs/reference/locald-toml.md#browser-destination)
defines the supported configuration.

Service actions retain exact instance identity and use the configured service
name. Published services have no locald process controls. Reset confirmation
describes its existing effect: restarting the service and deleting database
data managed by locald when applicable. This dashboard work does not change
lifecycle semantics, activity renewal, raw log storage, or publisher ownership.
Failed project-list refreshes preserve the last known checkout identities while
the connection UI identifies disconnected data.

## Verification and remaining scope

Unit and browser coverage exercises checkout isolation, state grouping, service
selection, monitoring and Back, keyboard focus, reconnects, diagnostic disclosure,
blank/repeat folds, raw exports, and exact service-action routing. Browser tests
run against an isolated fixture, so lifecycle controls do not affect a working
project. Native tests cover destination validation and reuse during metadata-only
reloads. Disposable runtime rehearsals separately exercise upgrade and rollback.

Automatic availability's treatment of browser use remains separate work. An
open page does not currently renew its activity demand. Always On is the
existing choice for a project that should remain available; the dashboard does
not silently change that choice. First-use installation, colleague distribution,
and published-service lifecycle acceptance remain separate from this UI change.
