use locald_core::ipc::PublicationState;
use locald_core::{
    PublishedHttpHealthPolicy, PublishedServiceDeclaration, SemanticOrigin, ServiceKey,
};
use locald_publisher_client::{SuspendAwareClock, SystemSuspendAwareClock};
#[cfg(target_os = "linux")]
use locald_publisher_client::{WakeError, WakeMonitor, WakeRegistration, WakeSink};
use locald_publisher_protocol as protocol;
use rand::{RngCore as _, rngs::OsRng};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::Arc;
#[cfg(test)]
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use thiserror::Error;
use tokio::sync::watch;

pub(super) const LEASE_TTL: Duration = Duration::from_millis(protocol::LEASE_TTL_MS);
pub(super) const RENEW_AFTER: Duration = Duration::from_millis(protocol::RENEW_TARGET_MS);
pub(super) const ACQUISITION_ATTEMPT_TTL: Duration =
    Duration::from_millis(protocol::ATTEMPT_TTL_MS);
pub(super) const REBIND_ATTEMPT_TTL: Duration = Duration::from_millis(protocol::ATTEMPT_TTL_MS);
pub(super) const WAIT_READY_TTL: Duration = Duration::from_millis(protocol::WAIT_TIMEOUT_MS);
pub(super) const PREPARATION_TTL: Duration =
    Duration::from_millis(protocol::PREPARATION_TIMEOUT_MS);

/// No-op half of the explicit Linux-sandbox no-host-suspend guarantee.
///
/// This private monitor observes nothing. It is reachable only after the
/// composite monitor has found system wake observation unavailable and the
/// daemon has authenticated the dedicated no-host-suspend marker.
#[cfg(target_os = "linux")]
#[derive(Debug)]
pub(super) struct LinuxSandboxNoHostSuspendWakeMonitor;

#[cfg(target_os = "linux")]
#[derive(Debug)]
pub(super) struct LinuxSandboxNoHostSuspendWakeRegistration;

#[cfg(target_os = "linux")]
impl WakeRegistration for LinuxSandboxNoHostSuspendWakeRegistration {}

#[cfg(target_os = "linux")]
impl WakeMonitor for LinuxSandboxNoHostSuspendWakeMonitor {
    fn register(&self, _sink: Arc<dyn WakeSink>) -> Result<Box<dyn WakeRegistration>, WakeError> {
        Ok(Box::new(LinuxSandboxNoHostSuspendWakeRegistration))
    }
}

/// Prefer real Linux wake observation, falling back only when an explicitly
/// guaranteed sandbox has no system wake service.
#[cfg(target_os = "linux")]
#[derive(Debug)]
pub(super) struct LinuxSandboxExplicitNoHostSuspendWakeMonitor<System, Fallback> {
    pub(super) system: System,
    pub(super) fallback: Fallback,
}

#[cfg(target_os = "linux")]
impl<System, Fallback> WakeMonitor
    for LinuxSandboxExplicitNoHostSuspendWakeMonitor<System, Fallback>
where
    System: WakeMonitor,
    Fallback: WakeMonitor,
{
    pub(super) fn register(
        &self,
        sink: Arc<dyn WakeSink>,
    ) -> Result<Box<dyn WakeRegistration>, WakeError> {
        match self.system.register(Arc::clone(&sink)) {
            Ok(registration) => Ok(registration),
            Err(WakeError::Unavailable) => self.fallback.register(sink),
            Err(error @ WakeError::Failed(_)) => Err(error),
        }
    }
}

/// One daemon-lifetime, suspend-inclusive monotonic clock reading.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct PublicationInstant(pub(super) Duration);

#[derive(Clone, Copy)]
pub(super) struct ReadinessWaitFence {
    pub(super) deadline: PublicationInstant,
    pub(super) pause_generation: u64,
    pub(super) paused_at_capture: bool,
}

impl PublicationInstant {
    pub(super) fn checked_add(self, duration: Duration) -> Result<Self, PublicationRegistryError> {
        self.0
            .checked_add(duration)
            .map(Self)
            .ok_or(PublicationRegistryError::ClockOverflow)
    }

    pub(super) fn duration_since(self, earlier: Self) -> Option<Duration> {
        self.0.checked_sub(earlier.0)
    }
}

impl fmt::Debug for PublicationInstant {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("PublicationInstant(<monotonic>)")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub(super) enum PublicationClockError {
    #[error("the suspend-inclusive publication clock is unavailable")]
    Unavailable,
}

pub(super) trait PublicationClock: Send + Sync + fmt::Debug {
    fn now(&self) -> Result<PublicationInstant, PublicationClockError>;
}

pub(super) type SharedPublicationClock = Arc<dyn PublicationClock>;

/// Production suspend-inclusive clock.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct SystemPublicationClock;

impl PublicationClock for SystemPublicationClock {
    fn now(&self) -> Result<PublicationInstant, PublicationClockError> {
        SystemSuspendAwareClock
            .now()
            .map(|instant| PublicationInstant(instant.as_duration()))
            .map_err(|_| PublicationClockError::Unavailable)
    }
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(super) struct AuthorityToken(pub(super) [u8; 32]);

impl AuthorityToken {
    pub(super) fn random() -> Self {
        let mut bytes = [0_u8; 32];
        OsRng.fill_bytes(&mut bytes);
        Self(bytes)
    }

    #[cfg(test)]
    pub(super) const fn from_byte(byte: u8) -> Self {
        Self([byte; 32])
    }
}

impl fmt::Debug for AuthorityToken {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("<redacted authority token>")
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) struct DaemonEpoch(pub(super) [u8; 16]);

impl DaemonEpoch {
    pub(super) fn random() -> Self {
        let mut bytes = [0_u8; 16];
        OsRng.fill_bytes(&mut bytes);
        Self(bytes)
    }

    #[cfg(test)]
    pub(super) const fn from_byte(byte: u8) -> Self {
        Self([byte; 16])
    }
}

impl fmt::Debug for DaemonEpoch {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("DaemonEpoch(<redacted>)")
    }
}

/// Kernel-observed process birth evidence. This is never persisted.
#[derive(Clone, PartialEq, Eq, Hash)]
pub(crate) enum PublisherProcessBirth {
    #[cfg(target_os = "macos")]
    MacOs { process_id_version: i32 },
    #[cfg(target_os = "linux")]
    Linux { boot_id: Box<str>, start_ticks: u64 },
    #[cfg(test)]
    Test(u64),
}

impl fmt::Debug for PublisherProcessBirth {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("PublisherProcessBirth(<redacted>)")
    }
}

/// Exact same-user publisher authority obtained from kernel credentials.
#[derive(Clone, PartialEq, Eq, Hash)]
pub(crate) struct PublisherPrincipal {
    pub(super) uid: u32,
    pub(super) pid: u32,
    pub(super) birth: PublisherProcessBirth,
}

impl PublisherPrincipal {
    pub(crate) fn new(uid: u32, pid: u32, birth: PublisherProcessBirth) -> Self {
        Self { uid, pid, birth }
    }

    #[cfg_attr(
        not(any(target_os = "macos", test)),
        allow(
            dead_code,
            reason = "macOS transport validates peer credentials via uid/pid accessors"
        )
    )]
    pub(crate) const fn uid(&self) -> u32 {
        self.uid
    }

    #[cfg_attr(
        not(target_os = "macos"),
        allow(
            dead_code,
            reason = "macOS transport validates peer credentials via uid/pid accessors"
        )
    )]
    pub(crate) const fn pid(&self) -> u32 {
        self.pid
    }

    #[cfg(test)]
    pub(crate) const fn birth(&self) -> &PublisherProcessBirth {
        &self.birth
    }
}

impl fmt::Debug for PublisherPrincipal {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("PublisherPrincipal(<redacted>)")
    }
}

/// Kernel identity of one retained listener capability.
#[derive(Clone, PartialEq, Eq, Hash)]
pub(crate) enum ListenerIdentity {
    #[cfg(any(target_os = "macos", test))]
    MacOsIpv4 {
        address: [u8; 4],
        port: u16,
        /// Darwin `in_sockinfo.insi_gencnt`, obtained with
        /// `PROC_PIDFDSOCKETINFO` from the received descriptor.
        pcb_generation: u64,
    },
    #[cfg(target_os = "linux")]
    LinuxIpv4 {
        address: [u8; 4],
        port: u16,
        socket_cookie: u64,
        network_namespace_cookie: u64,
    },
    #[cfg(test)]
    Test(u64),
}

impl ListenerIdentity {
    #[cfg(test)]
    pub(crate) const fn address(&self) -> [u8; 4] {
        match self {
            #[cfg(any(target_os = "macos", test))]
            Self::MacOsIpv4 { address, .. } => *address,
            #[cfg(target_os = "linux")]
            Self::LinuxIpv4 { address, .. } => *address,
            Self::Test(_) => [127, 0, 0, 1],
        }
    }

    #[cfg(test)]
    pub(crate) const fn port(&self) -> u16 {
        match self {
            #[cfg(any(target_os = "macos", test))]
            Self::MacOsIpv4 { port, .. } => *port,
            #[cfg(target_os = "linux")]
            Self::LinuxIpv4 { port, .. } => *port,
            Self::Test(_) => 0,
        }
    }
}

impl fmt::Debug for ListenerIdentity {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("ListenerIdentity(<redacted>)")
    }
}

/// Owned guard that preserves one validated listener's address authority.
pub(crate) struct RetainedListenerCapability {
    pub(super) identity: ListenerIdentity,
    pub(super) guard: Arc<dyn Send + Sync>,
}

/// Registry-owned cancellation for one currently executing operation.
///
/// The controller never leaves the registry. The worker receives only an
/// observer, so cancellation remains a consequence of serialized authority
/// transitions rather than a caller-controlled mutation.
pub(super) struct OperationCancellationController {
    pub(super) sender: watch::Sender<bool>,
}

impl OperationCancellationController {
    pub(super) fn pair() -> (Self, OperationCancellationObserver) {
        let (sender, receiver) = watch::channel(false);
        let observer_sender = sender.clone();
        (
            Self { sender },
            OperationCancellationObserver {
                identity: AuthorityToken::random(),
                sender: observer_sender,
                receiver,
            },
        )
    }

    pub(super) fn cancel(&self) {
        self.sender.send_replace(true);
    }
}

#[derive(Debug, Default)]
pub(super) struct IoActivityCoordinator {
    pub(super) state: std::sync::Mutex<IoActivityState>,
    pub(super) quiesced: std::sync::Condvar,
}

#[derive(Debug, Default)]
pub(super) struct IoActivityState {
    pub(super) active: BTreeMap<AuthorityToken, watch::Sender<bool>>,
}

impl IoActivityCoordinator {
    pub(super) fn begin(self: &Arc<Self>, cancellation: watch::Sender<bool>) -> IoActivityGuard {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut id = AuthorityToken::random();
        while state.active.contains_key(&id) {
            id = AuthorityToken::random();
        }
        state.active.insert(id.clone(), cancellation);
        IoActivityGuard {
            coordinator: Arc::clone(self),
            id,
        }
    }

    pub(super) fn cancel_and_quiesce(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for cancellation in state.active.values() {
            cancellation.send_replace(true);
        }
        while !state.active.is_empty() {
            state = self
                .quiesced
                .wait(state)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }
}

#[derive(Debug)]
pub(super) struct IoActivityGuard {
    pub(super) coordinator: Arc<IoActivityCoordinator>,
    pub(super) id: AuthorityToken,
}

impl Drop for IoActivityGuard {
    fn drop(&mut self) {
        let mut state = self
            .coordinator
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.active.remove(&self.id);
        self.coordinator.quiesced.notify_all();
    }
}

pub(super) struct RetainedRouteGuard {
    pub(super) _listener: Arc<dyn Send + Sync>,
    pub(super) _activity: IoActivityGuard,
}

impl fmt::Debug for RetainedRouteGuard {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("RetainedRouteGuard(<redacted>)")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TrafficScopeKind {
    ProbeOnly,
    Routable,
}

#[derive(Debug)]
pub(super) struct TrafficScope {
    pub(super) revision: u64,
    pub(super) kind: TrafficScopeKind,
    pub(super) cancellation: OperationCancellationController,
    pub(super) observer: OperationCancellationObserver,
}

impl TrafficScope {
    pub(super) fn new(revision: u64, kind: TrafficScopeKind) -> Self {
        let (cancellation, observer) = OperationCancellationController::pair();
        Self {
            revision,
            kind,
            cancellation,
            observer,
        }
    }

    pub(super) fn cancel(&self) {
        self.cancellation.cancel();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ObservedEndpointHealth {
    Checking,
    Unhealthy,
    Healthy,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct HealthFence {
    pub(super) lease: LeaseHandle,
    pub(super) binding_revision: u64,
    pub(super) traffic_scope_revision: u64,
    pub(super) health_policy_revision: u64,
}

#[derive(Clone)]
pub(super) struct HealthProbePermit {
    pub(super) fence: HealthFence,
    pub(super) port: u16,
    pub(super) origin: SemanticOrigin,
    pub(super) policy: PublishedHttpHealthPolicy,
    pub(super) cancellation: OperationCancellationObserver,
    pub(super) capability_guard: Arc<dyn Send + Sync>,
}

impl fmt::Debug for OperationCancellationController {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("OperationCancellationController(<redacted>)")
    }
}

#[derive(Clone)]
pub(super) struct OperationCancellationObserver {
    pub(super) identity: AuthorityToken,
    pub(super) sender: watch::Sender<bool>,
    pub(super) receiver: watch::Receiver<bool>,
}

impl OperationCancellationObserver {
    pub(super) fn is_cancelled(&self) -> bool {
        *self.receiver.borrow()
    }

    pub(super) async fn cancelled(&mut self) {
        while !self.is_cancelled() {
            if self.receiver.changed().await.is_err() {
                std::future::pending::<()>().await;
            }
        }
    }

    pub(super) fn sender(&self) -> watch::Sender<bool> {
        self.sender.clone()
    }
}

impl PartialEq for OperationCancellationObserver {
    fn eq(&self, other: &Self) -> bool {
        self.identity == other.identity
    }
}

impl Eq for OperationCancellationObserver {}

impl fmt::Debug for OperationCancellationObserver {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("OperationCancellationObserver(<redacted>)")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct OperationPermit<F> {
    pub(super) fence: F,
    pub(super) cancellation: OperationCancellationObserver,
}

impl<F> std::ops::Deref for OperationPermit<F> {
    type Target = F;

    fn deref(&self) -> &Self::Target {
        &self.fence
    }
}

impl RetainedListenerCapability {
    pub(crate) fn new(identity: ListenerIdentity, guard: Arc<dyn Send + Sync>) -> Self {
        Self { identity, guard }
    }

    pub(crate) const fn identity(&self) -> &ListenerIdentity {
        &self.identity
    }

    pub(super) fn loopback_port(&self) -> Option<u16> {
        match &self.identity {
            #[cfg(any(target_os = "macos", test))]
            ListenerIdentity::MacOsIpv4 { address, port, .. } if *address == [127, 0, 0, 1] => {
                Some(*port)
            }
            #[cfg(any(target_os = "macos", test))]
            ListenerIdentity::MacOsIpv4 { .. } => None,
            #[cfg(target_os = "linux")]
            ListenerIdentity::LinuxIpv4 { address, port, .. } if *address == [127, 0, 0, 1] => {
                Some(*port)
            }
            #[cfg(target_os = "linux")]
            ListenerIdentity::LinuxIpv4 { .. } => None,
            #[cfg(test)]
            ListenerIdentity::Test(_) => None,
        }
    }

    pub(super) fn clone_guard(&self) -> Arc<dyn Send + Sync> {
        Arc::clone(&self.guard)
    }
}

impl fmt::Debug for RetainedListenerCapability {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let _ = &self.guard;
        formatter.write_str("RetainedListenerCapability(<redacted>)")
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) struct AcquisitionAttemptHandle {
    pub(super) epoch: DaemonEpoch,
    pub(super) service: ServiceKey,
    pub(super) generation: u64,
    pub(super) token: AuthorityToken,
}

impl AcquisitionAttemptHandle {
    pub(super) fn wire(&self) -> locald_publisher_protocol::AcquisitionAttemptHandle {
        locald_publisher_protocol::AcquisitionAttemptHandle::from_bytes(self.token.0)
    }
}

impl fmt::Debug for AcquisitionAttemptHandle {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("AcquisitionAttemptHandle(<redacted>)")
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) struct RebindAttemptHandle {
    pub(super) epoch: DaemonEpoch,
    pub(super) service: ServiceKey,
    pub(super) lease_generation: u64,
    pub(super) token: AuthorityToken,
}

impl RebindAttemptHandle {
    pub(super) fn wire(&self) -> locald_publisher_protocol::RebindAttemptHandle {
        locald_publisher_protocol::RebindAttemptHandle::from_bytes(self.token.0)
    }
}

impl fmt::Debug for RebindAttemptHandle {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("RebindAttemptHandle(<redacted>)")
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) struct LeaseHandle {
    pub(super) epoch: DaemonEpoch,
    pub(super) service: ServiceKey,
    pub(super) generation: u64,
    pub(super) token: AuthorityToken,
}

impl LeaseHandle {
    pub(super) fn wire(&self) -> locald_publisher_protocol::LeaseHandle {
        locald_publisher_protocol::LeaseHandle::from_bytes(self.token.0)
    }
}

impl fmt::Debug for LeaseHandle {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("LeaseHandle(<redacted>)")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AttemptState {
    Pending,
    InFlight,
    Terminal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TerminalAttemptFailure {
    EndpointUnhealthy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct LeaseSchedule {
    pub(super) renew_after: Duration,
    pub(super) expires_in: Duration,
}

/// Opaque authority clock fence minted when the manager admits a Begin
/// request. Candidate reservation must carry this exact value so cold config
/// loading and host convergence consume the same 60-second preparation
/// budget instead of starting a fresh clock after validation.
#[derive(Debug, Clone)]
pub(crate) struct PublisherPreparationDeadline {
    pub(super) epoch: DaemonEpoch,
    pub(super) deadline: PublicationInstant,
    #[cfg(test)]
    pub(super) forced_expired: Arc<AtomicBool>,
}

impl PublisherPreparationDeadline {
    pub(super) fn is_forced_expired(&self) -> bool {
        #[cfg(test)]
        {
            return self.forced_expired.load(Ordering::Acquire);
        }
        #[cfg(not(test))]
        {
            let _ = self;
            false
        }
    }
}

/// Authority reserved from a fully validated catalog candidate before that
/// candidate's hosts projection or durable catalog image is installed.
///
/// Candidate preparation deliberately lives outside `PublicationSlot`: the
/// currently published declaration must retain its lease/attempt authority
/// until the journaled catalog transition reaches its commit point.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct CandidatePreparationFence {
    pub(super) epoch: DaemonEpoch,
    pub(super) service: ServiceKey,
    pub(super) token: AuthorityToken,
    pub(super) principal: PublisherPrincipal,
    pub(super) declaration: DeclarationAuthority,
    pub(super) replacement: Option<locald_publisher_protocol::AcquisitionAttemptHandle>,
    pub(super) deadline: PublicationInstant,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct RebindFence {
    pub(super) handle: RebindAttemptHandle,
    pub(super) lease: LeaseHandle,
    pub(super) principal: PublisherPrincipal,
    pub(super) listener: ListenerIdentity,
    pub(super) acknowledged_origin: SemanticOrigin,
    pub(super) expected_binding_revision: u64,
    pub(super) configuration_revision: u64,
    pub(super) deadline: PublicationInstant,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum BeginAcquisitionAttempt {
    Started {
        handle: AcquisitionAttemptHandle,
        origin: SemanticOrigin,
        expires_in: Duration,
    },
    Existing {
        handle: AcquisitionAttemptHandle,
        origin: SemanticOrigin,
        expires_in: Duration,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum BeginCandidatePreparation {
    Started(OperationPermit<CandidatePreparationFence>),
    Joined(CandidatePreparationFence),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum BeginRebind {
    Started {
        handle: RebindAttemptHandle,
        origin: SemanticOrigin,
        expires_in: Duration,
    },
    Existing {
        handle: RebindAttemptHandle,
        state: AttemptState,
        origin: SemanticOrigin,
        expires_in: Duration,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum BeginRebindCandidate {
    Started(OperationPermit<RebindFence>),
    Joined(RebindFence),
    Terminal(TerminalAttemptFailure),
    Replay(LeaseGrant),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct LeaseGrant {
    pub(super) lease: LeaseHandle,
    pub(super) binding_revision: u64,
    pub(super) origin: SemanticOrigin,
    pub(super) schedule: LeaseSchedule,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PublicationProjection {
    pub(super) state: PublicationState,
    pub(super) origin: SemanticOrigin,
    pub(super) health_policy: PublishedHttpHealthPolicy,
}

#[derive(Clone)]
pub(super) struct PublishedRouteSelection {
    pub(super) port: u16,
    pub(super) binding_revision: u64,
    pub(super) traffic_scope_revision: u64,
    pub(super) semantic_origin: SemanticOrigin,
    pub(super) cancellation: OperationCancellationObserver,
    pub(super) capability_guard: Arc<dyn Send + Sync>,
}

#[derive(Debug, Default)]
pub(super) struct PublicationEffects {
    pub(super) projection_changed: BTreeSet<ServiceKey>,
    pub(super) probe_required: BTreeSet<ServiceKey>,
    pub(super) retired_capabilities: Vec<RetainedListenerCapability>,
    pub(super) retired_preparations: BTreeSet<AuthorityToken>,
    pub(super) timed_out_preparations: BTreeSet<AuthorityToken>,
}

impl PublicationEffects {
    pub(super) fn has_changes(&self) -> bool {
        !self.projection_changed.is_empty()
            || !self.probe_required.is_empty()
            || !self.retired_capabilities.is_empty()
            || !self.retired_preparations.is_empty()
            || !self.timed_out_preparations.is_empty()
    }

    pub(super) fn merge(&mut self, mut other: Self) {
        self.projection_changed
            .append(&mut other.projection_changed);
        self.probe_required.append(&mut other.probe_required);
        self.retired_capabilities
            .append(&mut other.retired_capabilities);
        self.retired_preparations
            .append(&mut other.retired_preparations);
        self.timed_out_preparations
            .append(&mut other.timed_out_preparations);
    }
}

#[derive(Debug)]
pub(super) struct PublicationOutcome<T> {
    pub(super) result: Result<T, PublicationRegistryError>,
    pub(super) effects: PublicationEffects,
}

impl<T> PublicationOutcome<T> {
    pub(super) fn ok(value: T, effects: PublicationEffects) -> Self {
        Self {
            result: Ok(value),
            effects,
        }
    }

    pub(super) fn err(error: PublicationRegistryError, effects: PublicationEffects) -> Self {
        Self {
            result: Err(error),
            effects,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub(super) enum PublicationRegistryError {
    #[error("the publication clock is unavailable")]
    ClockUnavailable,
    #[error("the publication clock regressed")]
    ClockRegressed,
    #[error("the publication clock overflowed")]
    ClockOverflow,
    #[error("published service is not declared")]
    ServiceNotDeclared,
    #[error("published service belongs to a missing project instance")]
    InstanceMissing,
    #[error(
        "locald is still checking this project's checkout, availability setting, and previous processes"
    )]
    InstanceVerificationPending,
    #[error("published service already has a live publisher")]
    AlreadyPublished,
    #[error("another publisher owns the current acquisition attempt")]
    AcquisitionInProgress,
    #[error("another publisher owns the current rebind attempt")]
    RebindInProgress,
    #[error("the publication attempt is stale")]
    AttemptStale,
    #[error("the publication attempt expired")]
    AttemptExpired,
    #[error("the publication attempt does not match this request")]
    AttemptMismatch,
    #[error("the publication lease was lost")]
    LeaseLost,
    #[error("the publication binding was replaced")]
    BindingReplaced,
    #[error("the acknowledged semantic origin does not match")]
    OriginMismatch,
    #[error("the configuration revision is stale or inconsistent")]
    DeclarationConflict,
    #[error("a publication generation or revision overflowed")]
    GenerationOverflow,
    #[error("the readiness wait reached its deadline")]
    WaitDeadlineElapsed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct DeclarationAuthority(pub(super) PublishedServiceDeclaration);

impl DeclarationAuthority {
    pub(super) fn key(&self) -> ServiceKey {
        ServiceKey::new(self.0.project_instance_id, self.0.service_name.clone())
    }

    pub(super) fn routing_equivalent(&self, other: &Self) -> bool {
        self.0.origin == other.0.origin
    }

    pub(super) fn health_equivalent(&self, other: &Self) -> bool {
        self.0.health_policy == other.0.health_policy
    }
}
