mod error;
mod lease;
#[cfg(test)]
mod tests;
mod typestate;

pub use error::{ClientError, Reacquisition, ReacquisitionReason, WaitOutcome};
pub(crate) use error::{authority_loss_reason, mutation_outcome_is_uncertain};
pub use lease::Lease;
pub(crate) use typestate::RebindReplacementAuthority;
pub use typestate::{
    InstalledOrigin, OriginInstallError, PreparedPublication, PreparedRebind,
    RebindInstalledOrigin, TerminalPreparedPublication, TerminalPreparedRebind,
};

use error::exact_replay_failure;
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use locald_publisher_protocol::{
    AbsolutePath, AcquisitionAttemptHandle, BeginAcquisitionArguments, BeginAcquisitionResult,
    DaemonEpoch, DescriptorPrelude, LeaseHandle, ProjectInstanceId, PublishedEndpointProtocolInfo,
    PublisherRequest, ReleaseArguments, ReleaseResult, RequestEnvelope, ResponseEnvelope,
    ServiceName, StableErrorCode, decode_response_frame, encode_request_frame,
};
use nix::unistd::Uid;

use crate::backend::{
    AuthenticatedDaemonDiscovery, DeliveryCertainty, PublisherTransport,
    UnixCommandSocketDiscovery, UnixPublisherTransport,
};
use crate::clock::{
    ClockError, RenewalSchedule, SuspendAwareClock, SuspendInstant, SystemSuspendAwareClock,
};
use crate::installation::InstalledPublisher;
use crate::supervisor::{SessionFence, SharedSession};
#[cfg(target_os = "linux")]
use crate::wake::ExplicitSandboxWakeMonitor;
use crate::wake::{SystemWakeMonitor, WakeMonitor};

const EXACT_MUTATION_ATTEMPTS: u32 = 2;
const WAKE_BARRIER_REQUEST_ATTEMPTS: u32 = 2;
const WAKE_BARRIER_RETRY_DELAY: Duration = Duration::from_millis(10);
const SUPERVISOR_TIMEOUT_MARGIN: Duration = Duration::from_secs(1);

/// Supported publisher client.
#[derive(Clone)]
pub struct PublisherClient {
    pub(super) inner: Arc<ClientInner>,
    discovery: Arc<dyn AuthenticatedDaemonDiscovery>,
}

pub(super) struct ClientInner {
    transport: Arc<dyn PublisherTransport>,
    pub(super) clock: Arc<dyn SuspendAwareClock>,
    pub(super) wake_monitor: Arc<dyn WakeMonitor>,
    wake_monitor_source: WakeMonitorSource,
    expected_uid: u32,
    discovery_gate: Mutex<()>,
    clock_state: Mutex<ClockState>,
    active_epoch: Mutex<Option<DaemonEpoch>>,
    session: Arc<SharedSession>,
}

#[derive(Debug, Default)]
struct ClockState {
    last_observed: Option<SuspendInstant>,
    failure: Option<ClockError>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WakeMonitorSource {
    Production,
    Injected,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProjectWakePolicy {
    ConfiguredMonitor,
    #[cfg(target_os = "linux")]
    ExplicitSandboxSystemOrNoHostSuspend,
}

impl fmt::Debug for ClientInner {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ClientInner")
            .field("transport", &self.transport)
            .field("clock", &self.clock)
            .field("wake_monitor", &self.wake_monitor)
            .field("wake_monitor_source", &self.wake_monitor_source)
            .field("expected_uid", &self.expected_uid)
            .finish_non_exhaustive()
    }
}

impl ClientInner {
    fn now(&self) -> Result<SuspendInstant, ClockError> {
        let mut state = self
            .clock_state
            .lock()
            .map_err(|_| ClockError::Unavailable)?;
        if let Some(error) = state.failure {
            return Err(error);
        }
        let observed = self.clock.now();
        let result = match observed {
            Ok(now) if state.last_observed.is_some_and(|last| now < last) => {
                Err(ClockError::Regressed)
            }
            Ok(now) => {
                state.last_observed = Some(now);
                Ok(now)
            }
            Err(error) => Err(error),
        };
        if let Err(error) = result {
            state.failure = Some(error);
            drop(state);
            self.session.fail_uncertain();
        }
        result
    }

    fn activate_epoch(&self, epoch: &DaemonEpoch) -> SessionFence {
        let mut active_epoch = self
            .active_epoch
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if active_epoch.as_ref().is_some_and(|active| active != epoch) {
            self.session.invalidate();
        }
        *active_epoch = Some(epoch.clone());
        drop(active_epoch);
        self.session.fence()
    }
}

impl fmt::Debug for PublisherClient {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PublisherClient")
            .field("expected_uid", &self.inner.expected_uid)
            .field("discovery", &self.discovery)
            .field("transport", &self.inner.transport)
            .field("clock", &self.inner.clock)
            .field("wake_monitor", &self.inner.wake_monitor)
            .finish()
    }
}

impl PublisherClient {
    /// Construct the supported production client with authenticated ordinary
    /// discovery, the dedicated Unix publisher transport, a
    /// suspend-inclusive clock, and platform wake observation.
    #[must_use]
    pub fn production() -> Self {
        Self::with_wake_monitor_source(
            Arc::new(UnixCommandSocketDiscovery),
            Arc::new(UnixPublisherTransport),
            Arc::new(SystemSuspendAwareClock),
            Arc::new(SystemWakeMonitor),
            WakeMonitorSource::Production,
        )
    }

    /// Construct a client with an explicit suspend-inclusive clock and wake
    /// monitor. Both are mandatory inputs to client-owned lease supervision.
    #[must_use]
    pub fn with_wake_monitor(
        discovery: Arc<dyn AuthenticatedDaemonDiscovery>,
        transport: Arc<dyn PublisherTransport>,
        clock: Arc<dyn SuspendAwareClock>,
        wake_monitor: Arc<dyn WakeMonitor>,
    ) -> Self {
        Self::with_wake_monitor_source(
            discovery,
            transport,
            clock,
            wake_monitor,
            WakeMonitorSource::Injected,
        )
    }

    fn with_wake_monitor_source(
        discovery: Arc<dyn AuthenticatedDaemonDiscovery>,
        transport: Arc<dyn PublisherTransport>,
        clock: Arc<dyn SuspendAwareClock>,
        wake_monitor: Arc<dyn WakeMonitor>,
        wake_monitor_source: WakeMonitorSource,
    ) -> Self {
        Self {
            inner: Arc::new(ClientInner {
                transport,
                clock,
                wake_monitor,
                wake_monitor_source,
                expected_uid: Uid::effective().as_raw(),
                discovery_gate: Mutex::new(()),
                clock_state: Mutex::new(ClockState::default()),
                active_epoch: Mutex::new(None),
                session: SharedSession::new(),
            }),
            discovery,
        }
    }

    /// Resolve the daemon-observed project instance through authenticated
    /// ordinary IPC. The supplied path remains only a locator.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError`] when installation validation, authenticated
    /// project resolution, or peer-identity verification fails.
    pub fn for_project(
        &self,
        installation: &InstalledPublisher,
        project_locator: AbsolutePath,
    ) -> Result<ProjectPublisher, ClientError> {
        self.validate_installed(installation)?;
        // Serialize the live discovery observation with epoch activation. A
        // clone holding an older installation snapshot must not be able to
        // race a newer observation and roll the shared session backward.
        let _discovery_guard = self
            .inner
            .discovery_gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let resolved = self
            .discovery
            .resolve_project(installation.command_socket(), &project_locator)
            .map_err(ClientError::Backend)?;
        self.validate_peer_uid(resolved.peer_uid)?;
        let protocol_info = self
            .discovery
            .protocol_info(installation.command_socket())
            .map_err(ClientError::Backend)?;
        self.validate_peer_uid(protocol_info.peer_uid)?;
        protocol_info.value.validate().map_err(|error| {
            ClientError::InvalidDiscovery(format!(
                "daemon returned invalid publisher protocol info: {error}"
            ))
        })?;
        if protocol_info.value.publisher_socket() != installation.protocol_info().publisher_socket()
        {
            return Err(ClientError::InvalidDiscovery(
                "daemon publisher socket differs from the verified installation".to_owned(),
            ));
        }
        let protocol_info = protocol_info.value;
        let fence = self.inner.activate_epoch(protocol_info.daemon_epoch());
        let wake_monitor = self.project_wake_monitor(installation);
        Ok(ProjectPublisher {
            inner: Arc::clone(&self.inner),
            wake_monitor,
            protocol_info,
            project_locator,
            project_instance_id: resolved.value,
            fence,
        })
    }

    fn validate_installed(&self, installed: &InstalledPublisher) -> Result<(), ClientError> {
        if let Some(record) = installed.standard_record() {
            record.validate().map_err(|error| {
                ClientError::InvalidDiscovery(format!("invalid installation record: {error}"))
            })?;
        }
        installed.protocol_info().validate().map_err(|error| {
            ClientError::InvalidDiscovery(format!("invalid publisher protocol info: {error}"))
        })?;
        self.validate_peer_uid(installed.daemon_uid())
    }

    #[cfg(target_os = "linux")]
    fn project_wake_policy(&self, installed: &InstalledPublisher) -> ProjectWakePolicy {
        if self.inner.wake_monitor_source == WakeMonitorSource::Production
            && installed.has_no_host_suspend_guarantee()
        {
            return ProjectWakePolicy::ExplicitSandboxSystemOrNoHostSuspend;
        }

        ProjectWakePolicy::ConfiguredMonitor
    }

    #[cfg(not(target_os = "linux"))]
    const fn project_wake_policy(&self, installed: &InstalledPublisher) -> ProjectWakePolicy {
        let _ = (self, installed);
        ProjectWakePolicy::ConfiguredMonitor
    }

    fn project_wake_monitor(&self, installed: &InstalledPublisher) -> Arc<dyn WakeMonitor> {
        match self.project_wake_policy(installed) {
            ProjectWakePolicy::ConfiguredMonitor => Arc::clone(&self.inner.wake_monitor),
            #[cfg(target_os = "linux")]
            ProjectWakePolicy::ExplicitSandboxSystemOrNoHostSuspend => Arc::new(
                ExplicitSandboxWakeMonitor::new(Arc::clone(&self.inner.wake_monitor)),
            ),
        }
    }

    fn validate_peer_uid(&self, peer_uid: u32) -> Result<(), ClientError> {
        if peer_uid == self.inner.expected_uid {
            Ok(())
        } else {
            Err(ClientError::PeerUidMismatch {
                expected: self.inner.expected_uid,
                actual: peer_uid,
            })
        }
    }
}

/// Exact daemon-observed project context for one publisher workflow.
#[derive(Debug, Clone)]
pub struct ProjectPublisher {
    pub(super) inner: Arc<ClientInner>,
    pub(super) wake_monitor: Arc<dyn WakeMonitor>,
    protocol_info: PublishedEndpointProtocolInfo,
    project_locator: AbsolutePath,
    pub(super) project_instance_id: ProjectInstanceId,
    pub(super) fence: SessionFence,
}

impl ProjectPublisher {
    /// Daemon-observed stable project-instance identity carried by every begin.
    #[must_use]
    pub const fn project_instance_id(&self) -> ProjectInstanceId {
        self.project_instance_id
    }

    /// Begin one bounded acquisition preparation. A terminal result remains
    /// exact-replay authority; replacement is an explicit consuming typestate
    /// operation and never exposes its opaque handle.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError`] when the authenticated begin exchange fails or
    /// yields an invalid response.
    pub fn prepare(&self, service_name: ServiceName) -> Result<PreparedPublication, ClientError> {
        self.prepare_with_replacement(service_name, None)
    }

    fn prepare_with_replacement(
        &self,
        service_name: ServiceName,
        replace_terminal_attempt_handle: Option<AcquisitionAttemptHandle>,
    ) -> Result<PreparedPublication, ClientError> {
        let response = self.exchange::<BeginAcquisitionResult>(
            PublisherRequest::BeginAcquisition(BeginAcquisitionArguments {
                expected_project_instance_id: self.project_instance_id,
                project_locator: self.project_locator.clone(),
                service_name: service_name.clone(),
                replace_terminal_attempt_handle,
            }),
            None,
            None,
        )?;
        if response.value.expected_project_instance_id() != self.project_instance_id {
            return Err(ClientError::ProjectInstanceMismatch {
                expected: self.project_instance_id,
                actual: response.value.expected_project_instance_id(),
            });
        }
        Ok(PreparedPublication {
            project: self.clone(),
            service_name,
            attempt_handle: response.value.acquisition_attempt_handle().clone(),
            origin: response.value.origin().clone(),
            attempt_state: response.value.attempt_state(),
        })
    }

    fn exchange<'a, R: serde::de::DeserializeOwned>(
        &'a self,
        request: PublisherRequest,
        listener: Option<std::os::fd::BorrowedFd<'_>>,
        authority_schedule: Option<RenewalSchedule>,
    ) -> Result<TimedResponse<'a, R>, ClientError> {
        if !self.fence.is_current() {
            return Err(ClientError::DaemonEpochChanged);
        }
        let (retry_not_sent, retry_outcome_unknown) = match &request {
            PublisherRequest::BeginAcquisition(arguments) => {
                (true, arguments.replace_terminal_attempt_handle.is_none())
            }
            PublisherRequest::BeginRebind(arguments) => {
                (true, arguments.replace_terminal_attempt_handle.is_none())
            }
            PublisherRequest::Acquire(_)
            | PublisherRequest::Renew(_)
            | PublisherRequest::Rebind(_)
            | PublisherRequest::Release(_) => (true, true),
            PublisherRequest::WaitReady(_) => (false, false),
        };
        let schedule_bearing = matches!(
            &request,
            PublisherRequest::Acquire(_) | PublisherRequest::Renew(_) | PublisherRequest::Rebind(_)
        );
        let envelope = RequestEnvelope::v1(self.protocol_info.daemon_epoch().clone(), request);
        let frame = encode_request_frame(&envelope).map_err(ClientError::Frame)?;
        let has_listener = listener.is_some();
        if (frame.descriptor() == DescriptorPrelude::Listener) != has_listener {
            return Err(ClientError::ListenerDescriptorMismatch);
        }
        let mut wake_barrier_retry_available = true;
        loop {
            if !self.fence.is_current() {
                return Err(ClientError::DaemonEpochChanged);
            }
            let request_started = if schedule_bearing || authority_schedule.is_some() {
                Some(self.inner.now().map_err(ClientError::Clock)?)
            } else {
                None
            };
            if let (Some(schedule), Some(request_started)) = (authority_schedule, request_started)
                && schedule.expired(request_started)
            {
                return Err(ClientError::LeaseExpired);
            }

            let reply = match self.inner.transport.exchange(
                self.protocol_info.publisher_socket(),
                &frame,
                listener,
            ) {
                Ok(reply) => reply,
                Err(first_failure)
                    if match first_failure.certainty {
                        DeliveryCertainty::NotSent => retry_not_sent,
                        DeliveryCertainty::OutcomeUnknown => retry_outcome_unknown,
                        DeliveryCertainty::Fatal => false,
                    } =>
                {
                    // These operations have a protocol-defined convergence rule:
                    // ordinary begins return the current attempt for the same
                    // exact authority, while compare-and-swap begin replacements
                    // enter only after definitively unsent delivery. Acquire and
                    // rebind replay their exact terminal request, renew repeats on
                    // the same live lease, and release converges on the exact
                    // handle. The encoded frame and borrowed listener are reused
                    // unchanged.
                    match self.inner.transport.exchange(
                        self.protocol_info.publisher_socket(),
                        &frame,
                        listener,
                    ) {
                        Ok(reply) => reply,
                        Err(second_failure) => {
                            return Err(ClientError::Transport(exact_replay_failure(
                                first_failure.certainty,
                                second_failure,
                            )));
                        }
                    }
                }
                Err(failure) => return Err(ClientError::Transport(failure)),
            };
            if reply.peer_uid != self.inner.expected_uid {
                return Err(ClientError::PeerUidMismatch {
                    expected: self.inner.expected_uid,
                    actual: reply.peer_uid,
                });
            }
            let response: ResponseEnvelope<R> =
                decode_response_frame(&reply.response_frame).map_err(ClientError::Frame)?;
            // A response is not authority until it is committed by its caller.
            // Serialize that commit with live discovery/epoch activation, then
            // retain the guard in TimedResponse through the caller's complete
            // typestate or lease-state transition.
            let epoch_guard = self
                .inner
                .discovery_gate
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !self.fence.is_current() {
                return Err(ClientError::DaemonEpochChanged);
            }
            if response.daemon_epoch() != self.protocol_info.daemon_epoch() {
                self.fence.invalidate();
                return Err(ClientError::DaemonEpochChanged);
            }
            let value = match response.into_result() {
                Ok(value) => value,
                Err(error) if error.code() == StableErrorCode::DaemonEpochChanged => {
                    self.fence.invalidate();
                    return Err(ClientError::DaemonEpochChanged);
                }
                Err(error)
                    if error.code() == StableErrorCode::WakeBarrierPending
                        && wake_barrier_retry_available =>
                {
                    wake_barrier_retry_available = false;
                    drop(epoch_guard);
                    #[allow(
                        clippy::disallowed_methods,
                        reason = "the synchronous publisher API owns no async runtime and its bounded exact retry must not busy-loop"
                    )]
                    std::thread::sleep(WAKE_BARRIER_RETRY_DELAY);
                    continue;
                }
                Err(error) => return Err(ClientError::Protocol(error)),
            };
            let timing = if schedule_bearing {
                request_started.map(|request_started| ResponseTiming {
                    request_started,
                    response_received: self.inner.now(),
                })
            } else {
                None
            };
            return Ok(TimedResponse {
                value,
                timing,
                _epoch_guard: epoch_guard,
            });
        }
    }

    const fn command_timeout(&self) -> Duration {
        // Each exact mutation attempt has an independently bounded request
        // phase, semantic attempt lifetime, and response-framing phase. The
        // supervisor must outlive both complete rebind exchanges, including
        // one exact transport replay and one definitive wake-barrier retry for
        // each, before it can classify the outcome as uncertain.
        Duration::from_millis(
            self.protocol_info
                .attempt_ttl_ms()
                .saturating_add(self.protocol_info.frame_timeout_ms().saturating_mul(2)),
        )
        .saturating_mul(EXACT_MUTATION_ATTEMPTS.saturating_mul(WAKE_BARRIER_REQUEST_ATTEMPTS))
        .saturating_add(SUPERVISOR_TIMEOUT_MARGIN)
    }

    pub(super) fn best_effort_release(&self, lease_handle: LeaseHandle) {
        drop(self.exchange::<ReleaseResult>(
            PublisherRequest::Release(ReleaseArguments { lease_handle }),
            None,
            None,
        ));
    }
}

pub(super) struct TimedResponse<'a, R> {
    pub(super) value: R,
    pub(super) timing: Option<ResponseTiming>,
    _epoch_guard: MutexGuard<'a, ()>,
}

#[derive(Clone, Copy)]
pub(super) struct ResponseTiming {
    request_started: SuspendInstant,
    response_received: Result<SuspendInstant, ClockError>,
}
