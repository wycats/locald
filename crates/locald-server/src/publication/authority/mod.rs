mod operations;
mod wake;

use super::registry::{InstanceConfigurationState, PublicationRegistry};
use super::types::{
    AcquisitionAttemptHandle, AttemptState, AuthorityToken, BeginAcquisitionAttempt,
    BeginCandidatePreparation, BeginRebind, BeginRebindCandidate, CandidatePreparationFence,
    IoActivityCoordinator, LeaseGrant, OperationPermit, PublicationEffects, PublicationOutcome,
    PublicationRegistryError, PublishedRouteSelection, PublisherPreparationDeadline,
    PublisherPrincipal, RetainedListenerCapability, RetainedRouteGuard, SystemPublicationClock,
    TerminalAttemptFailure,
};
use locald_core::ipc::PublicationState;
use locald_core::{
    CatalogPresence, ProjectInstanceId, PublishedHttpHealthPolicy, PublishedServiceDeclaration,
    Registry, SemanticOrigin, ServiceKey,
};
#[cfg(target_os = "linux")]
use locald_publisher_client::ExplicitSandboxWakeMonitor;
use locald_publisher_client::{
    SystemWakeMonitor, WakeError, WakeMonitor, WakeRegistration, WakeSink,
};
use locald_publisher_protocol as protocol;
use std::collections::{BTreeSet, HashMap};
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;
use tokio::sync::{Mutex, mpsc, watch};

/// Daemon-owned publication authority exposed by the dedicated publisher
/// transport. Durable declarations remain in the catalog; this value owns only
/// daemon-lifetime handles, leases, listener guards, and change observation.
#[derive(Clone)]
pub(crate) struct PublisherAuthority {
    pub(super) inner: Arc<PublisherAuthorityInner>,
}

#[derive(Debug)]
pub(super) enum PublisherWakeObservation {
    Inactive,
    Registering { suspending: bool, resumed: bool },
    Active(Box<dyn WakeRegistration>),
    Sleeping(Box<dyn WakeRegistration>),
    BarrierPending(Box<dyn WakeRegistration>),
    Failed(WakeError),
}

#[derive(Debug, Clone, Copy)]
pub(super) enum PublisherWakeSignal {
    Resumed,
    Failed,
}

#[cfg(test)]
#[derive(Clone)]
pub(super) struct WaitReadyCaptureHook {
    pub(super) reached: Arc<tokio::sync::Notify>,
    pub(super) resume: Arc<tokio::sync::Notify>,
}

pub(super) struct PublisherAuthorityInner {
    pub(super) registry: Arc<Mutex<PublicationRegistry>>,
    pub(super) changes: watch::Sender<u64>,
    pub(super) preparation_waiters: std::sync::Mutex<HashMap<AuthorityToken, PreparationSender>>,
    pub(super) wake_activation: std::sync::Mutex<()>,
    pub(super) wake_barrier_gate: std::sync::RwLock<()>,
    pub(super) wake_observation: std::sync::Mutex<PublisherWakeObservation>,
    pub(super) wake_signals: mpsc::UnboundedSender<PublisherWakeSignal>,
    pub(super) wake_receiver:
        std::sync::Mutex<Option<mpsc::UnboundedReceiver<PublisherWakeSignal>>>,
    pub(super) deadline_driver_started: AtomicBool,
    pub(super) shutdown: AtomicBool,
    pub(super) io_activity: Arc<IoActivityCoordinator>,
    #[cfg(test)]
    pub(super) wait_ready_capture_hook: std::sync::Mutex<Option<WaitReadyCaptureHook>>,
}

pub(crate) type PreparationCompletion =
    Result<protocol::BeginAcquisitionResult, protocol::ProtocolError>;
pub(super) type PreparationSender = watch::Sender<Option<PreparationCompletion>>;

/// Outcome of reserving authority for an exact validated catalog candidate.
#[derive(Debug)]
pub(crate) enum PublisherCandidateAcquisitionPreparation {
    /// The caller owns the candidate's journaled hosts/catalog convergence.
    Required(Box<PublisherCandidatePreparationPermit>),
    /// Another exact request already owns convergence; observe its result.
    Joined(PublisherPreparationWaiter),
}

#[derive(Debug, Clone)]
pub(crate) struct PublisherPreparationWaiter {
    pub(super) receiver: watch::Receiver<Option<PreparationCompletion>>,
}

/// Single-use candidate authority fenced by declaration, principal, token,
/// replacement request, daemon epoch, and suspend-inclusive deadline.
#[derive(Debug)]
pub(crate) struct PublisherCandidatePreparationPermit {
    pub(super) permit: OperationPermit<CandidatePreparationFence>,
    pub(super) waiter: PublisherPreparationWaiter,
}

impl PublisherCandidatePreparationPermit {
    #[must_use]
    pub(crate) fn completion_waiter(&self) -> PublisherPreparationWaiter {
        self.waiter.clone()
    }

    /// Whether this exact candidate generation was retired by expiry,
    /// catalog reconciliation, wake fencing, or shutdown.
    #[must_use]
    pub(crate) fn is_cancelled(&self) -> bool {
        self.permit.cancellation.is_cancelled()
    }

    /// Wait until this exact candidate generation is no longer authorized to
    /// continue cold convergence.
    pub(crate) async fn cancelled(&mut self) {
        self.permit.cancellation.cancelled().await;
    }
}

impl fmt::Debug for PublisherAuthority {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PublisherAuthority")
            .field("registry", &"<redacted authority registry>")
            .finish_non_exhaustive()
    }
}

impl PublisherAuthority {
    pub(crate) fn new(catalog: &Registry) -> Result<Self, protocol::ProtocolError> {
        let mut registry = PublicationRegistry::new(Arc::new(SystemPublicationClock));
        Self::registry_outcome(Self::reconcile_catalog_locked(&mut registry, catalog))?;
        let (changes, _) = watch::channel(0_u64);
        let (wake_signals, wake_receiver) = mpsc::unbounded_channel();
        Ok(Self {
            inner: Arc::new(PublisherAuthorityInner {
                registry: Arc::new(Mutex::new(registry)),
                changes,
                preparation_waiters: std::sync::Mutex::new(HashMap::new()),
                wake_activation: std::sync::Mutex::new(()),
                wake_barrier_gate: std::sync::RwLock::new(()),
                wake_observation: std::sync::Mutex::new(PublisherWakeObservation::Inactive),
                wake_signals,
                wake_receiver: std::sync::Mutex::new(Some(wake_receiver)),
                deadline_driver_started: AtomicBool::new(false),
                shutdown: AtomicBool::new(false),
                io_activity: Arc::new(IoActivityCoordinator::default()),
                #[cfg(test)]
                wait_ready_capture_hook: std::sync::Mutex::new(None),
            }),
        })
    }

    /// Establish production wake observation before publisher discovery is
    /// advertised. A registration failure leaves ordinary locald service and
    /// status behavior available, but the publisher socket must remain
    /// undiscoverable for this daemon lifetime.
    pub(crate) fn subscribe_changes(&self) -> watch::Receiver<u64> {
        self.inner.changes.subscribe()
    }

    pub(crate) async fn protocol_info(
        &self,
        publisher_socket: protocol::AbsolutePath,
    ) -> protocol::PublishedEndpointProtocolInfo {
        let epoch = self.inner.registry.lock().await.epoch();
        protocol::PublishedEndpointProtocolInfo::v1(
            protocol::DaemonEpoch::from_bytes(epoch.0),
            publisher_socket,
        )
    }

    pub(crate) async fn epoch(&self) -> protocol::DaemonEpoch {
        let epoch = self.inner.registry.lock().await.epoch();
        protocol::DaemonEpoch::from_bytes(epoch.0)
    }

    pub(crate) async fn shutdown(&self) {
        if self.inner.shutdown.swap(true, Ordering::AcqRel) {
            return;
        }
        let mut registry = self.inner.registry.lock().await;
        let wake_barrier = self
            .inner
            .wake_barrier_gate
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let registration = {
            let mut observation = self
                .inner
                .wake_observation
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            std::mem::replace(&mut *observation, PublisherWakeObservation::Inactive)
        };
        let effects = registry.shutdown();
        drop(effects);
        drop(wake_barrier);
        drop(registry);
        drop(registration);
        self.finish_all_preparations(&Err(Self::inactive_error()));
        self.notify_change();
    }

    pub(super) async fn with_registry_transition<T>(
        &self,
        f: impl FnOnce(&mut PublicationRegistry) -> Result<T, protocol::ProtocolError>,
    ) -> Result<T, protocol::ProtocolError> {
        let mut changes = self.subscribe_changes();
        loop {
            let mut registry = self.inner.registry.lock().await;
            self.ensure_active()?;
            let Some(wake_barrier) = self.try_enter_registry_transition() else {
                drop(registry);
                changes
                    .changed()
                    .await
                    .map_err(|_| Self::inactive_error())?;
                continue;
            };
            let result = f(&mut registry);
            drop(registry);
            drop(wake_barrier);
            return result;
        }
    }

    pub(crate) async fn reconcile_catalog(
        &self,
        catalog: &Registry,
    ) -> Result<(), protocol::ProtocolError> {
        self.ensure_deadline_driver();
        let result = self
            .with_registry_transition(|registry| {
                self.outcome_with_preparation_error(
                    Self::reconcile_catalog_locked(registry, catalog),
                    &Self::operation_canceled(),
                )
            })
            .await;
        self.notify_change();
        result
    }

    /// Close only this instance's publication gate while its startup checks run.
    /// Existing attempts and route capabilities cannot survive reverification.
    pub(crate) async fn set_project_verification_pending(
        &self,
        instance: ProjectInstanceId,
    ) -> Result<(), protocol::ProtocolError> {
        let result = self
            .with_registry_transition(|registry| {
                self.outcome_with_preparation_error(
                    registry.set_verification_pending(instance),
                    &Self::operation_canceled(),
                )
            })
            .await;
        self.notify_change();
        result
    }

    pub(crate) async fn project_policy_revision(&self, instance: ProjectInstanceId) -> u64 {
        self.inner
            .registry
            .lock()
            .await
            .policy_revisions
            .get(&instance)
            .copied()
            .unwrap_or_default()
    }

    /// Finish hydration without replacing a Pause/Resume published while the
    /// manager read the durable policy outside the shared publication lock.
    pub(crate) async fn hydrate_project_policy(
        &self,
        instance: ProjectInstanceId,
        captured_revision: u64,
        paused: bool,
    ) -> Result<(), protocol::ProtocolError> {
        self.with_registry_transition(|registry| {
            if registry
                .policy_revisions
                .get(&instance)
                .copied()
                .unwrap_or_default()
                == captured_revision
            {
                self.outcome(registry.set_paused(instance, paused))?;
            }
            Ok(())
        })
        .await?;
        self.notify_change();
        Ok(())
    }

    /// Open admission only after the manager commits the verified catalog and
    /// previous-runtime identity. Policy hydration alone is not that commit.
    pub(crate) async fn finish_project_verification(
        &self,
        instance: ProjectInstanceId,
    ) -> Result<(), protocol::ProtocolError> {
        self.with_registry_transition(|registry| {
            if !registry.policy_revisions.contains_key(&instance) {
                return Err(Self::internal("project policy has not been verified"));
            }
            registry.verification_pending_instances.remove(&instance);
            Ok(())
        })
        .await?;
        self.notify_change();
        Ok(())
    }

    /// Publish one project's durable availability pause policy into the
    /// daemon-lifetime endpoint authority.
    ///
    /// The manager calls this only while it owns the lifecycle/publication
    /// serialization boundary. Keeping the policy in the authority as well as
    /// the durable availability store makes acquisition, renewal, and
    /// readiness observation agree with ordinary locald lifecycle state.
    pub(crate) async fn set_project_paused(
        &self,
        instance: ProjectInstanceId,
        paused: bool,
    ) -> Result<(), protocol::ProtocolError> {
        self.with_registry_transition(|registry| {
            self.outcome(registry.set_paused(instance, paused))
        })
        .await
    }

    pub(super) fn reconcile_catalog_locked(
        registry: &mut PublicationRegistry,
        catalog: &Registry,
    ) -> PublicationOutcome<()> {
        let mut effects = PublicationEffects::default();
        let active_instances = catalog.instances.keys().copied().collect::<BTreeSet<_>>();
        let known_instances = registry
            .configuration_states
            .keys()
            .copied()
            .collect::<Vec<_>>();
        for instance in known_instances {
            if !active_instances.contains(&instance) {
                if let Err(error) = Self::accumulate_registry_outcome(
                    &mut effects,
                    registry.retire_instance(instance),
                ) {
                    return PublicationOutcome::err(error, effects);
                }
            }
        }

        for (instance, record) in &catalog.instances {
            if record.configuration_revision == 0 {
                continue;
            }
            let declarations = catalog
                .published_declarations_for_instance(*instance)
                .into_iter()
                .flat_map(|declarations| declarations.values().cloned())
                .collect::<Vec<_>>();
            let outcome = if matches!(
                registry.configuration_states.get(instance),
                Some(InstanceConfigurationState::Retired(_))
            ) {
                registry.reconcile_admitted_reregistration(
                    *instance,
                    record.configuration_revision,
                    declarations,
                )
            } else {
                registry.reconcile_declarations(
                    *instance,
                    record.configuration_revision,
                    declarations,
                )
            };
            if let Err(error) = Self::accumulate_registry_outcome(&mut effects, outcome) {
                return PublicationOutcome::err(error, effects);
            }
            if let Err(error) = Self::accumulate_registry_outcome(
                &mut effects,
                registry.set_missing(*instance, record.presence == CatalogPresence::Missing),
            ) {
                return PublicationOutcome::err(error, effects);
            }
        }

        for (instance, revision) in catalog.retired_configuration_revisions() {
            if registry.configuration_states.contains_key(&instance) || revision == 0 {
                continue;
            }
            if let Err(error) = Self::accumulate_registry_outcome(
                &mut effects,
                registry.reconcile_declarations(instance, revision, []),
            ) {
                return PublicationOutcome::err(error, effects);
            }
            if let Err(error) =
                Self::accumulate_registry_outcome(&mut effects, registry.retire_instance(instance))
            {
                return PublicationOutcome::err(error, effects);
            }
        }
        PublicationOutcome::ok((), effects)
    }

    /// Reserve an exact, fully validated catalog candidate before its
    /// journaled hosts/catalog transition begins. The current published slot
    /// remains untouched until `reconcile_catalog` commits that candidate.
    pub(crate) async fn sweep_deadlines(&self) -> Result<(), protocol::ProtocolError> {
        let mut registry = self.inner.registry.lock().await;
        self.ensure_active()?;
        let _wake_barrier = self.enter_registry_transition()?;
        let result = self.outcome_with_preparation_error(
            registry.sweep_deadlines(),
            &Self::preparation_timed_out(),
        );
        drop(registry);
        self.notify_change();
        result
    }

    #[cfg(test)]
    pub(crate) async fn timeout_candidate_preparation_for_test(
        &self,
        key: &ServiceKey,
    ) -> Result<bool, protocol::ProtocolError> {
        let mut registry = self.inner.registry.lock().await;
        self.ensure_active()?;
        let _wake_barrier = self.enter_registry_transition()?;
        let timed_out = self.outcome(registry.timeout_candidate_preparation(key))?;
        drop(registry);
        self.notify_change();
        Ok(timed_out)
    }

    #[cfg(test)]
    pub(crate) fn timeout_candidate_preparation_deadline_for_test(
        &self,
        deadline: &PublisherPreparationDeadline,
    ) {
        deadline.forced_expired.store(true, Ordering::Release);
        self.notify_change();
    }

    pub(super) fn notify_change(&self) {
        self.inner.changes.send_modify(|revision| {
            *revision = revision.wrapping_add(1);
        });
    }

    pub(super) fn ensure_active(&self) -> Result<(), protocol::ProtocolError> {
        if self.inner.shutdown.load(Ordering::Acquire) {
            Err(Self::inactive_error())
        } else {
            Ok(())
        }
    }

    pub(super) fn ensure_wake_trustworthy(&self) -> Result<(), protocol::ProtocolError> {
        let observation = self
            .inner
            .wake_observation
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match &*observation {
            PublisherWakeObservation::Failed(error) => Err(Self::wake_unavailable(error)),
            PublisherWakeObservation::Registering { .. }
            | PublisherWakeObservation::Sleeping(_)
            | PublisherWakeObservation::BarrierPending(_) => Err(Self::wake_barrier_pending()),
            PublisherWakeObservation::Inactive | PublisherWakeObservation::Active(_) => Ok(()),
        }
    }

    pub(super) fn enter_publisher_transition(
        &self,
    ) -> Result<std::sync::RwLockReadGuard<'_, ()>, protocol::ProtocolError> {
        let barrier = self
            .inner
            .wake_barrier_gate
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.ensure_wake_trustworthy()?;
        Ok(barrier)
    }

    pub(super) fn enter_registry_transition(
        &self,
    ) -> Result<std::sync::RwLockReadGuard<'_, ()>, protocol::ProtocolError> {
        self.try_enter_registry_transition()
            .ok_or_else(Self::wake_barrier_pending)
    }

    pub(super) fn try_enter_registry_transition(
        &self,
    ) -> Option<std::sync::RwLockReadGuard<'_, ()>> {
        let barrier = self
            .inner
            .wake_barrier_gate
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let observation = self
            .inner
            .wake_observation
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if matches!(
            &*observation,
            PublisherWakeObservation::Registering { .. }
                | PublisherWakeObservation::Sleeping(_)
                | PublisherWakeObservation::BarrierPending(_)
        ) {
            return None;
        }
        drop(observation);
        Some(barrier)
    }

    pub(super) async fn wait_for_preparation(
        &self,
        mut receiver: watch::Receiver<Option<PreparationCompletion>>,
    ) -> PreparationCompletion {
        loop {
            let completion = receiver.borrow().clone();
            if let Some(result) = completion {
                return result;
            }
            if receiver.changed().await.is_err() {
                return Err(Self::operation_canceled());
            }
        }
    }

    pub(super) fn finish_preparation(
        &self,
        token: &AuthorityToken,
        completion: PreparationCompletion,
    ) {
        let sender = self
            .inner
            .preparation_waiters
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(token);
        if let Some(sender) = sender {
            sender.send_replace(Some(completion));
        }
    }

    pub(super) fn finish_all_preparations(&self, completion: &PreparationCompletion) {
        let senders = self
            .inner
            .preparation_waiters
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .drain()
            .map(|(_, sender)| sender)
            .collect::<Vec<_>>();
        for sender in senders {
            sender.send_replace(Some(completion.clone()));
        }
    }

    pub(super) fn begin_acquisition_result(
        handle: &AcquisitionAttemptHandle,
        state: AttemptState,
        origin: &SemanticOrigin,
        expires_in: Duration,
    ) -> Result<protocol::BeginAcquisitionResult, protocol::ProtocolError> {
        protocol::BeginAcquisitionResult::new(
            handle.wire(),
            protocol::ProjectInstanceId::parse(&handle.service.instance().to_string())
                .map_err(|error| Self::internal(error.to_string()))?,
            Self::wire_origin(origin)?,
            Self::duration_ms(expires_in)?,
            state,
        )
        .map_err(|error| Self::internal(error.to_string()))
    }

    pub(super) fn state_for(
        registry: &PublicationRegistry,
        key: &ServiceKey,
    ) -> Result<PublicationState, protocol::ProtocolError> {
        registry
            .projection(key)
            .map(|projection| projection.state)
            .ok_or_else(|| Self::error(&PublicationRegistryError::LeaseLost))
    }

    pub(super) fn duration_ms(duration: Duration) -> Result<u64, protocol::ProtocolError> {
        let milliseconds = duration.as_nanos().div_ceil(1_000_000);
        u64::try_from(milliseconds)
            .map_err(|_| Self::internal("publication duration exceeds the wire range"))
    }

    pub(super) fn wire_origin(
        origin: &SemanticOrigin,
    ) -> Result<protocol::SemanticOrigin, protocol::ProtocolError> {
        protocol::SemanticOrigin::parse(origin.as_str())
            .map_err(|error| Self::internal(error.to_string()))
    }

    pub(super) fn outcome<T>(
        &self,
        outcome: PublicationOutcome<T>,
    ) -> Result<T, protocol::ProtocolError> {
        self.outcome_with_preparation_error(outcome, &Self::operation_canceled())
    }

    pub(super) fn outcome_with_preparation_error<T>(
        &self,
        outcome: PublicationOutcome<T>,
        preparation_error: &protocol::ProtocolError,
    ) -> Result<T, protocol::ProtocolError> {
        let PublicationOutcome { result, effects } = outcome;
        let changed = effects.has_changes();
        let probes = effects.probe_required.iter().cloned().collect::<Vec<_>>();
        let retired_preparations = effects.retired_preparations.clone();
        let timed_out_preparations = effects.timed_out_preparations.clone();
        let result = result.map_err(|error| Self::error(&error));
        drop(effects);
        for token in retired_preparations {
            self.finish_preparation(&token, Err(preparation_error.clone()));
        }
        for token in timed_out_preparations {
            self.finish_preparation(&token, Err(Self::preparation_timed_out()));
        }
        if changed {
            self.notify_change();
        }
        for key in probes {
            self.schedule_probe(key);
        }
        result
    }

    pub(super) fn registry_outcome<T>(
        outcome: PublicationOutcome<T>,
    ) -> Result<T, protocol::ProtocolError> {
        outcome.result.map_err(|error| Self::error(&error))
    }

    pub(super) fn accumulate_registry_outcome<T>(
        effects: &mut PublicationEffects,
        outcome: PublicationOutcome<T>,
    ) -> Result<T, PublicationRegistryError> {
        let PublicationOutcome {
            result,
            effects: outcome_effects,
        } = outcome;
        effects.merge(outcome_effects);
        result
    }

    pub(super) fn terminal_error(failure: TerminalAttemptFailure) -> protocol::ProtocolError {
        match failure {
            TerminalAttemptFailure::EndpointUnhealthy => protocol::ProtocolError::new(
                protocol::StableErrorCode::EndpointUnhealthy,
                "the candidate endpoint did not satisfy its health policy",
                None,
            ),
        }
    }

    pub(super) fn internal(message: impl Into<String>) -> protocol::ProtocolError {
        protocol::ProtocolError::new(protocol::StableErrorCode::Internal, message, None)
    }

    pub(super) fn preparation_timed_out() -> protocol::ProtocolError {
        protocol::ProtocolError::new(
            protocol::StableErrorCode::PreparationTimedOut,
            "publisher preparation did not finish before its deadline",
            None,
        )
    }

    pub(super) fn operation_canceled() -> protocol::ProtocolError {
        protocol::ProtocolError::new(
            protocol::StableErrorCode::OperationCanceled,
            "publisher preparation was canceled",
            None,
        )
    }

    pub(super) fn inactive_error() -> protocol::ProtocolError {
        protocol::ProtocolError::new(
            protocol::StableErrorCode::OperationCanceled,
            "the publisher authority is shutting down",
            None,
        )
    }

    pub(super) fn wake_unavailable(error: &WakeError) -> protocol::ProtocolError {
        protocol::ProtocolError::new(
            protocol::StableErrorCode::Internal,
            format!("published endpoint wake safety is unavailable: {error}"),
            Some("restart locald before publishing this endpoint again".to_owned()),
        )
    }

    pub(super) fn wake_barrier_pending() -> protocol::ProtocolError {
        protocol::ProtocolError::new(
            protocol::StableErrorCode::WakeBarrierPending,
            "the publisher wake barrier is still being applied",
            None,
        )
    }

    pub(super) fn error(error: &PublicationRegistryError) -> protocol::ProtocolError {
        let code = match error {
            PublicationRegistryError::ServiceNotDeclared => {
                protocol::StableErrorCode::ServiceNotPublished
            }
            PublicationRegistryError::InstanceMissing => protocol::StableErrorCode::ProjectNotFound,
            PublicationRegistryError::InstanceVerificationPending => {
                protocol::StableErrorCode::Internal
            }
            PublicationRegistryError::AlreadyPublished => {
                protocol::StableErrorCode::AlreadyPublished
            }
            PublicationRegistryError::AcquisitionInProgress => {
                protocol::StableErrorCode::AcquisitionInProgress
            }
            PublicationRegistryError::RebindInProgress => {
                protocol::StableErrorCode::RebindInProgress
            }
            PublicationRegistryError::AttemptStale => protocol::StableErrorCode::AttemptStale,
            PublicationRegistryError::AttemptExpired => protocol::StableErrorCode::AttemptExpired,
            PublicationRegistryError::AttemptMismatch => protocol::StableErrorCode::AttemptMismatch,
            PublicationRegistryError::LeaseLost => protocol::StableErrorCode::LeaseLost,
            PublicationRegistryError::BindingReplaced => protocol::StableErrorCode::BindingReplaced,
            PublicationRegistryError::OriginMismatch => protocol::StableErrorCode::OriginMismatch,
            PublicationRegistryError::ClockUnavailable
            | PublicationRegistryError::ClockRegressed
            | PublicationRegistryError::ClockOverflow
            | PublicationRegistryError::DeclarationConflict
            | PublicationRegistryError::GenerationOverflow => protocol::StableErrorCode::Internal,
            PublicationRegistryError::WaitDeadlineElapsed => {
                protocol::StableErrorCode::WaitTimedOut
            }
        };
        protocol::ProtocolError::new(code, error.to_string(), None)
    }
}
