use super::registry::{InstanceConfigurationState, PublicationRegistry};
use super::types::{
    AcquisitionAttemptHandle, AttemptState, AuthorityToken, BeginAcquisitionAttempt,
    BeginCandidatePreparation, BeginRebind, BeginRebindCandidate, CandidatePreparationFence,
    IoActivityCoordinator, LeaseGrant, OperationPermit, PublicationEffects, PublicationOutcome,
    PublicationRegistryError, PublishedRouteSelection, PublisherPreparationDeadline,
    PublisherPrincipal, RetainedListenerCapability, RetainedRouteGuard, SystemPublicationClock,
    TerminalAttemptFailure,
};
#[cfg(target_os = "linux")]
use super::types::{
    LinuxSandboxExplicitNoHostSuspendWakeMonitor, LinuxSandboxNoHostSuspendWakeMonitor,
};
use locald_core::ipc::PublicationState;
use locald_core::{
    CatalogPresence, ProjectInstanceId, PublishedHttpHealthPolicy, PublishedServiceDeclaration,
    Registry, SemanticOrigin, ServiceKey,
};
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

#[derive(Debug)]
pub(super) struct PublisherAuthorityWakeSink {
    pub(super) inner: Weak<PublisherAuthorityInner>,
}

impl PublisherAuthorityWakeSink {
    pub(super) fn signal(&self, signal: PublisherWakeSignal) {
        let Some(inner) = self.inner.upgrade() else {
            return;
        };
        if inner.wake_signals.send(signal).is_err() {
            let _barrier = inner
                .wake_barrier_gate
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut observation = inner
                .wake_observation
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *observation = PublisherWakeObservation::Failed(WakeError::Failed(
                "server wake barrier is unavailable".to_owned(),
            ));
        }
        inner.changes.send_modify(|revision| {
            *revision = revision.wrapping_add(1);
        });
    }
}

impl WakeSink for PublisherAuthorityWakeSink {
    fn suspending(&self) {
        let Some(inner) = self.inner.upgrade() else {
            return;
        };
        let changed = {
            // Publisher transitions take this gate for their complete registry
            // mutation. Waiting for the write side here fences existing work
            // and prevents successors before the platform acknowledges sleep.
            let _barrier = inner
                .wake_barrier_gate
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            inner.io_activity.cancel_and_quiesce();
            let mut observation = inner
                .wake_observation
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let previous = std::mem::replace(&mut *observation, PublisherWakeObservation::Inactive);
            match previous {
                PublisherWakeObservation::Active(registration) => {
                    *observation = PublisherWakeObservation::Sleeping(registration);
                    true
                }
                PublisherWakeObservation::Registering { resumed, .. } => {
                    *observation = PublisherWakeObservation::Registering {
                        suspending: true,
                        resumed,
                    };
                    true
                }
                PublisherWakeObservation::Sleeping(registration) => {
                    *observation = PublisherWakeObservation::Sleeping(registration);
                    false
                }
                PublisherWakeObservation::BarrierPending(registration) => {
                    *observation = PublisherWakeObservation::BarrierPending(registration);
                    false
                }
                PublisherWakeObservation::Inactive => {
                    *observation = PublisherWakeObservation::Inactive;
                    false
                }
                PublisherWakeObservation::Failed(error) => {
                    *observation = PublisherWakeObservation::Failed(error);
                    false
                }
            }
        };
        if changed {
            inner.changes.send_modify(|revision| {
                *revision = revision.wrapping_add(1);
            });
        }
    }

    fn resumed(&self) {
        let Some(inner) = self.inner.upgrade() else {
            return;
        };
        let signal = {
            let _barrier = inner
                .wake_barrier_gate
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut observation = inner
                .wake_observation
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let previous = std::mem::replace(&mut *observation, PublisherWakeObservation::Inactive);
            match previous {
                PublisherWakeObservation::Active(registration) => {
                    *observation = PublisherWakeObservation::BarrierPending(registration);
                    true
                }
                PublisherWakeObservation::Sleeping(registration) => {
                    *observation = PublisherWakeObservation::BarrierPending(registration);
                    true
                }
                PublisherWakeObservation::BarrierPending(registration) => {
                    *observation = PublisherWakeObservation::BarrierPending(registration);
                    false
                }
                PublisherWakeObservation::Registering { suspending, .. } => {
                    *observation = PublisherWakeObservation::Registering {
                        suspending,
                        resumed: true,
                    };
                    false
                }
                PublisherWakeObservation::Inactive => {
                    *observation = PublisherWakeObservation::Inactive;
                    false
                }
                PublisherWakeObservation::Failed(error) => {
                    *observation = PublisherWakeObservation::Failed(error);
                    false
                }
            }
        };
        if signal {
            drop(inner);
            self.signal(PublisherWakeSignal::Resumed);
        }
    }

    fn failed(&self, error: WakeError) {
        let Some(inner) = self.inner.upgrade() else {
            return;
        };
        {
            let _barrier = inner
                .wake_barrier_gate
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut observation = inner
                .wake_observation
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *observation = PublisherWakeObservation::Failed(error);
        }
        drop(inner);
        self.signal(PublisherWakeSignal::Failed);
    }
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
    pub(crate) fn activate_system_wake_monitor(&self) -> Result<(), protocol::ProtocolError> {
        self.activate_wake_monitor(&SystemWakeMonitor)
    }

    /// Activate the explicit Linux-sandbox no-host-suspend guarantee.
    ///
    /// The caller must require both parsed sandbox mode and the dedicated
    /// no-host-suspend marker. Real system wake observation is preferred; the
    /// no-op fallback is used only when the system monitor is unavailable.
    #[cfg(target_os = "linux")]
    pub(super) fn activate_linux_sandbox_explicit_no_suspend_wake_monitor(
        &self,
    ) -> Result<(), protocol::ProtocolError> {
        self.activate_wake_monitor(&LinuxSandboxExplicitNoHostSuspendWakeMonitor {
            system: SystemWakeMonitor,
            fallback: LinuxSandboxNoHostSuspendWakeMonitor,
        })
    }

    pub(super) fn activate_wake_monitor(
        &self,
        monitor: &dyn WakeMonitor,
    ) -> Result<(), protocol::ProtocolError> {
        self.ensure_active()?;
        let _activation = self
            .inner
            .wake_activation
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        {
            let mut observation = self
                .inner
                .wake_observation
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match &*observation {
                PublisherWakeObservation::Active(_) => return Ok(()),
                PublisherWakeObservation::Registering { .. }
                | PublisherWakeObservation::Sleeping(_)
                | PublisherWakeObservation::BarrierPending(_) => {
                    return Err(Self::wake_barrier_pending());
                }
                PublisherWakeObservation::Failed(error) => {
                    return Err(Self::wake_unavailable(error));
                }
                PublisherWakeObservation::Inactive => {}
            }
            *observation = PublisherWakeObservation::Registering {
                suspending: false,
                resumed: false,
            };
        }
        let sink = Arc::new(PublisherAuthorityWakeSink {
            inner: Arc::downgrade(&self.inner),
        });
        let registration = match monitor.register(Arc::clone(&sink) as Arc<dyn WakeSink>) {
            Ok(registration) => registration,
            Err(error) => {
                let mut observation = self
                    .inner
                    .wake_observation
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if matches!(&*observation, PublisherWakeObservation::Registering { .. }) {
                    *observation = PublisherWakeObservation::Inactive;
                }
                return Err(match &*observation {
                    PublisherWakeObservation::Failed(observed) => Self::wake_unavailable(observed),
                    PublisherWakeObservation::Inactive
                    | PublisherWakeObservation::Registering { .. }
                    | PublisherWakeObservation::Active(_)
                    | PublisherWakeObservation::Sleeping(_)
                    | PublisherWakeObservation::BarrierPending(_) => Self::wake_unavailable(&error),
                });
            }
        };
        let mut signal_resume = false;
        let mut registration = Some(registration);
        let activation_result = {
            let mut observation = self
                .inner
                .wake_observation
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match &*observation {
                PublisherWakeObservation::Registering {
                    suspending,
                    resumed,
                } => {
                    signal_resume = *resumed;
                    let registration = registration.take().expect("wake registration present");
                    *observation = if signal_resume {
                        PublisherWakeObservation::BarrierPending(registration)
                    } else if *suspending {
                        PublisherWakeObservation::Sleeping(registration)
                    } else {
                        PublisherWakeObservation::Active(registration)
                    };
                    Ok(())
                }
                PublisherWakeObservation::Failed(error) => Err(Self::wake_unavailable(error)),
                PublisherWakeObservation::Inactive
                | PublisherWakeObservation::Active(_)
                | PublisherWakeObservation::Sleeping(_)
                | PublisherWakeObservation::BarrierPending(_) => Err(Self::internal(
                    "publisher wake registration changed state unexpectedly",
                )),
            }
        };
        drop(registration);
        activation_result?;
        // Release any registry transition that observed the synchronous
        // `Registering` fence while the platform monitor was being installed.
        // A resume edge publishes its own pending-barrier notification.
        self.notify_change();
        self.ensure_deadline_driver();
        if signal_resume {
            sink.signal(PublisherWakeSignal::Resumed);
        }
        Ok(())
    }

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
    pub(crate) async fn begin_candidate_preparation_deadline(
        &self,
    ) -> Result<PublisherPreparationDeadline, protocol::ProtocolError> {
        self.ensure_deadline_driver();
        let mut registry = self.inner.registry.lock().await;
        self.ensure_active()?;
        let wake_barrier = self.enter_publisher_transition()?;
        let deadline = self.outcome(registry.begin_candidate_preparation_deadline())?;
        drop(registry);
        drop(wake_barrier);
        self.notify_change();
        Ok(deadline)
    }

    /// Wait for the exact manager-admission deadline to expire or for daemon
    /// authority to become unusable. The deadline is intentionally not a
    /// replayable registry slot: the manager's bounded coordinator owns the
    /// provisional service name until declaration validation succeeds.
    pub(crate) async fn wait_for_candidate_preparation_deadline(
        &self,
        deadline: PublisherPreparationDeadline,
    ) -> protocol::ProtocolError {
        self.ensure_deadline_driver();
        let mut changes = self.subscribe_changes();
        loop {
            let remaining = loop {
                let mut registry = self.inner.registry.lock().await;
                if let Err(error) = self.ensure_active() {
                    return error;
                }
                let Some(wake_barrier) = self.try_enter_registry_transition() else {
                    drop(registry);
                    if changes.changed().await.is_err() {
                        return Self::inactive_error();
                    }
                    continue;
                };
                if let Err(error) = self.ensure_wake_trustworthy() {
                    drop(registry);
                    drop(wake_barrier);
                    return error;
                }
                let result =
                    self.outcome(registry.candidate_preparation_deadline_remaining(&deadline));
                drop(registry);
                drop(wake_barrier);
                break match result {
                    Ok(remaining) => remaining,
                    Err(error) if error.code() == protocol::StableErrorCode::AttemptExpired => {
                        return Self::preparation_timed_out();
                    }
                    Err(error) if error.code() == protocol::StableErrorCode::AttemptStale => {
                        return Self::operation_canceled();
                    }
                    Err(error) => return error,
                };
            };
            tokio::select! {
                () = tokio::time::sleep(remaining) => {}
                change = changes.changed() => {
                    if change.is_err() {
                        return Self::inactive_error();
                    }
                }
            }
        }
    }

    pub(crate) async fn reserve_candidate_acquisition(
        &self,
        admission_deadline: &PublisherPreparationDeadline,
        declaration: PublishedServiceDeclaration,
        principal: PublisherPrincipal,
        replacement: Option<&protocol::AcquisitionAttemptHandle>,
    ) -> Result<PublisherCandidateAcquisitionPreparation, protocol::ProtocolError> {
        self.ensure_deadline_driver();
        let mut registry = self.inner.registry.lock().await;
        self.ensure_active()?;
        let wake_barrier = self.enter_publisher_transition()?;
        let preparation = match self.outcome(registry.begin_candidate_preparation(
            admission_deadline,
            declaration,
            principal,
            replacement.cloned(),
        )) {
            Ok(preparation) => preparation,
            Err(error) if error.code() == protocol::StableErrorCode::AttemptExpired => {
                return Err(Self::preparation_timed_out());
            }
            Err(error) => return Err(error),
        };
        let result = match preparation {
            BeginCandidatePreparation::Started(permit) => {
                let (sender, receiver) = watch::channel(None);
                let previous = self
                    .inner
                    .preparation_waiters
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .insert(permit.fence.token.clone(), sender);
                if previous.is_some() {
                    return Err(Self::internal(
                        "publisher candidate preparation authority unexpectedly collided",
                    ));
                }
                PublisherCandidateAcquisitionPreparation::Required(Box::new(
                    PublisherCandidatePreparationPermit {
                        permit,
                        waiter: PublisherPreparationWaiter { receiver },
                    },
                ))
            }
            BeginCandidatePreparation::Joined(fence) => {
                let receiver = self
                    .inner
                    .preparation_waiters
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .get(&fence.token)
                    .map(watch::Sender::subscribe)
                    .ok_or_else(|| {
                        Self::internal(
                            "joined publisher candidate preparation has no completion channel",
                        )
                    })?;
                PublisherCandidateAcquisitionPreparation::Joined(PublisherPreparationWaiter {
                    receiver,
                })
            }
        };
        drop(registry);
        drop(wake_barrier);
        self.notify_change();
        Ok(result)
    }

    pub(crate) async fn complete_candidate_acquisition_preparation(
        &self,
        permit: PublisherCandidatePreparationPermit,
    ) -> Result<protocol::BeginAcquisitionResult, protocol::ProtocolError> {
        let token = permit.permit.fence.token.clone();
        let fence = permit.permit.fence;
        let mut registry = self.inner.registry.lock().await;
        if let Err(error) = self.ensure_active() {
            drop(registry);
            self.finish_preparation(&token, Err(error.clone()));
            return Err(error);
        }
        let wake_barrier = match self.enter_publisher_transition() {
            Ok(barrier) => barrier,
            Err(error) => {
                drop(registry);
                self.finish_preparation(&token, Err(error.clone()));
                return Err(error);
            }
        };
        if let Err(error) = self.outcome(registry.take_candidate_preparation(&fence)) {
            let error = if error.code() == protocol::StableErrorCode::AttemptExpired {
                Self::preparation_timed_out()
            } else {
                error
            };
            drop(registry);
            drop(wake_barrier);
            self.finish_preparation(&token, Err(error.clone()));
            return Err(error);
        }

        if fence.replacement.is_some() {
            // Acquisition commits synchronously without a terminal failure phase,
            // so no acquisition attempt can ever be replaced as terminal.
            let error = Self::error(&PublicationRegistryError::AttemptStale);
            drop(registry);
            drop(wake_barrier);
            self.finish_preparation(&token, Err(error.clone()));
            return Err(error);
        }

        let result = self
            .outcome(registry.begin_acquisition_attempt(&fence.service, fence.principal.clone()))
            .and_then(|begun| match begun {
                BeginAcquisitionAttempt::Started {
                    handle,
                    origin,
                    expires_in,
                }
                | BeginAcquisitionAttempt::Existing {
                    handle,
                    origin,
                    expires_in,
                } => Self::begin_acquisition_result(
                    &handle,
                    AttemptState::Pending,
                    &origin,
                    expires_in,
                ),
            });
        drop(registry);
        drop(wake_barrier);
        self.finish_preparation(&token, result.clone());
        self.notify_change();
        result
    }

    pub(crate) async fn fail_candidate_acquisition_preparation(
        &self,
        permit: PublisherCandidatePreparationPermit,
        error: protocol::ProtocolError,
    ) -> Result<(), protocol::ProtocolError> {
        let token = permit.permit.fence.token.clone();
        let mut registry = self.inner.registry.lock().await;
        let result = match self
            .ensure_active()
            .and_then(|()| self.enter_publisher_transition())
        {
            Ok(_wake_barrier) => {
                self.outcome(registry.fail_candidate_preparation(&permit.permit.fence))
            }
            Err(registry_error) => Err(registry_error),
        };
        drop(registry);
        let completion = match &result {
            Ok(()) => error,
            Err(registry_error) => registry_error.clone(),
        };
        self.finish_preparation(&token, Err(completion));
        self.notify_change();
        result
    }

    pub(crate) async fn wait_for_candidate_preparation(
        &self,
        waiter: PublisherPreparationWaiter,
    ) -> PreparationCompletion {
        self.wait_for_preparation(waiter.receiver).await
    }

    #[cfg(test)]
    pub(crate) async fn begin_acquisition_for_test(
        &self,
        key: ServiceKey,
        principal: PublisherPrincipal,
    ) -> Result<protocol::BeginAcquisitionResult, protocol::ProtocolError> {
        self.ensure_deadline_driver();
        let mut registry = self.inner.registry.lock().await;
        self.ensure_active()?;
        let _wake_barrier = self.enter_publisher_transition()?;
        let result = match self.outcome(registry.begin_acquisition_attempt(&key, principal))? {
            BeginAcquisitionAttempt::Started {
                handle,
                origin,
                expires_in,
            }
            | BeginAcquisitionAttempt::Existing {
                handle,
                origin,
                expires_in,
            } => {
                Self::begin_acquisition_result(&handle, AttemptState::Pending, &origin, expires_in)
            }
        };
        drop(registry);
        self.notify_change();
        result
    }

    pub(crate) async fn acquire(
        &self,
        handle: &protocol::AcquisitionAttemptHandle,
        principal: &PublisherPrincipal,
        acknowledged_origin: &protocol::SemanticOrigin,
        capability: RetainedListenerCapability,
    ) -> Result<protocol::AcquireResult, protocol::ProtocolError> {
        self.ensure_deadline_driver();
        let mut registry = self.inner.registry.lock().await;
        self.ensure_active()?;
        let _wake_barrier = self.enter_publisher_transition()?;
        let handle = registry
            .acquisition_handle_for_wire(handle)
            .ok_or_else(|| Self::error(&PublicationRegistryError::AttemptStale))?;
        let origin = SemanticOrigin::parse(acknowledged_origin.as_str())
            .map_err(|error| Self::internal(error.to_string()))?;
        let grant = self.outcome(registry.acquire(&handle, principal, &origin, capability))?;
        let state = Self::state_for(&registry, &grant.lease.service)?;
        let result = protocol::AcquireResult::new(
            grant.lease.wire(),
            protocol::BindingRevision::new(grant.binding_revision)
                .map_err(|error| Self::internal(error.to_string()))?,
            Self::wire_origin(&grant.origin)?,
            Self::duration_ms(grant.schedule.renew_after)?,
            Self::duration_ms(grant.schedule.expires_in)?,
            Self::wire_publication_state(state),
        )
        .map_err(|error| Self::internal(error.to_string()))?;
        drop(registry);
        self.notify_change();
        Ok(result)
    }

    pub(crate) async fn renew(
        &self,
        handle: &protocol::LeaseHandle,
        principal: &PublisherPrincipal,
    ) -> Result<protocol::RenewResult, protocol::ProtocolError> {
        self.ensure_deadline_driver();
        let mut registry = self.inner.registry.lock().await;
        self.ensure_active()?;
        let _wake_barrier = self.enter_publisher_transition()?;
        let handle = registry
            .lease_handle_for_wire(handle)
            .ok_or_else(|| Self::error(&PublicationRegistryError::LeaseLost))?;
        let grant = self.outcome(registry.renew(&handle, principal))?;
        let state = Self::state_for(&registry, &grant.lease.service)?;
        let result = protocol::RenewResult::new(
            protocol::BindingRevision::new(grant.binding_revision)
                .map_err(|error| Self::internal(error.to_string()))?,
            Self::duration_ms(grant.schedule.renew_after)?,
            Self::duration_ms(grant.schedule.expires_in)?,
            Self::wire_publication_state(state),
        )
        .map_err(|error| Self::internal(error.to_string()))?;
        drop(registry);
        self.notify_change();
        Ok(result)
    }

    pub(crate) async fn begin_rebind(
        &self,
        lease: &protocol::LeaseHandle,
        principal: &PublisherPrincipal,
        expected_binding_revision: protocol::BindingRevision,
        replacement: Option<&protocol::RebindAttemptHandle>,
    ) -> Result<protocol::BeginRebindResult, protocol::ProtocolError> {
        self.ensure_deadline_driver();
        let mut registry = self.inner.registry.lock().await;
        self.ensure_active()?;
        let _wake_barrier = self.enter_publisher_transition()?;
        let lease = registry
            .lease_handle_for_wire(lease)
            .ok_or_else(|| Self::error(&PublicationRegistryError::LeaseLost))?;
        if let Some(replacement) = replacement {
            let current = registry
                .rebind_handle_for_wire(replacement)
                .ok_or_else(|| Self::error(&PublicationRegistryError::AttemptStale))?;
            self.outcome(registry.replace_terminal_rebind(
                &lease,
                principal,
                &current,
                expected_binding_revision.get(),
            ))?;
        }
        let begin = self.outcome(registry.begin_rebind(
            &lease,
            principal,
            expected_binding_revision.get(),
        ))?;
        let (handle, state, origin, expires_in) = match begin {
            BeginRebind::Started {
                handle,
                origin,
                expires_in,
            } => (handle, AttemptState::Pending, origin, expires_in),
            BeginRebind::Existing {
                handle,
                state,
                origin,
                expires_in,
            } => (handle, state, origin, expires_in),
        };
        let result = protocol::BeginRebindResult::new(
            handle.wire(),
            Self::wire_origin(&origin)?,
            Self::duration_ms(expires_in)?,
            Self::wire_attempt_state(state),
        )
        .map_err(|error| Self::internal(error.to_string()))?;
        drop(registry);
        self.notify_change();
        Ok(result)
    }

    pub(crate) async fn rebind(
        &self,
        handle: &protocol::RebindAttemptHandle,
        principal: &PublisherPrincipal,
        acknowledged_origin: &protocol::SemanticOrigin,
        capability: RetainedListenerCapability,
    ) -> Result<protocol::RebindResult, protocol::ProtocolError> {
        self.ensure_deadline_driver();
        let origin = SemanticOrigin::parse(acknowledged_origin.as_str())
            .map_err(|error| Self::internal(error.to_string()))?;
        let listener = capability.identity().clone();
        let mut capability = Some(capability);
        let mut changes = self.subscribe_changes();
        loop {
            let mut registry = self.inner.registry.lock().await;
            self.ensure_active()?;
            let wake_barrier = self.enter_publisher_transition()?;
            let resolved = registry
                .rebind_handle_for_wire(handle)
                .ok_or_else(|| Self::error(&PublicationRegistryError::AttemptStale))?;
            let begin = self.outcome(
                registry.begin_rebind_candidate(&resolved, principal, &origin, &listener),
            )?;
            match begin {
                BeginRebindCandidate::Started(permit) => {
                    let policy = registry
                        .slots
                        .get(&permit.fence.handle.service)
                        .map(|slot| slot.declaration.0.health_policy.clone())
                        .ok_or_else(|| {
                            Self::error(&PublicationRegistryError::ServiceNotDeclared)
                        })?;
                    let port = capability
                        .as_ref()
                        .and_then(RetainedListenerCapability::loopback_port);
                    let guard = capability
                        .as_ref()
                        .map(RetainedListenerCapability::clone_guard);
                    let activity = self.inner.io_activity.begin(permit.cancellation.sender());
                    drop(registry);
                    drop(wake_barrier);
                    let healthy = match (port, guard) {
                        (Some(port), Some(_guard)) => {
                            let _activity = activity;
                            Self::probe_http(port, &origin, &policy, permit.cancellation.clone())
                                .await
                        }
                        #[cfg(test)]
                        (None, Some(_guard)) => {
                            drop(activity);
                            true
                        }
                        _ => {
                            drop(activity);
                            false
                        }
                    };
                    let mut registry = self.inner.registry.lock().await;
                    self.ensure_active()?;
                    let _wake_barrier = self.enter_publisher_transition()?;
                    if !healthy {
                        self.outcome(registry.fail_rebind(
                            &permit.fence,
                            TerminalAttemptFailure::EndpointUnhealthy,
                        ))?;
                        // Terminal failure does not change the route
                        // projection, but a same-request waiter may be blocked
                        // in the Joined branch below.
                        self.notify_change();
                        return Err(Self::terminal_error(
                            TerminalAttemptFailure::EndpointUnhealthy,
                        ));
                    }
                    let grant = self.outcome(
                        registry.commit_rebind(
                            &permit.fence,
                            capability
                                .take()
                                .expect("candidate capability consumed exactly once"),
                        ),
                    )?;
                    let state = Self::state_for(&registry, &grant.lease.service)?;
                    self.notify_change();
                    return Self::rebind_result(&grant, state);
                }
                BeginRebindCandidate::Replay(grant) => {
                    let state = Self::state_for(&registry, &grant.lease.service)?;
                    return Self::rebind_result(&grant, state);
                }
                BeginRebindCandidate::Terminal(failure) => {
                    return Err(Self::terminal_error(failure));
                }
                BeginRebindCandidate::Joined(_) => {
                    drop(registry);
                    drop(wake_barrier);
                    changes
                        .changed()
                        .await
                        .map_err(|_| Self::operation_canceled())?;
                }
            }
        }
    }

    pub(super) fn rebind_result(
        grant: &LeaseGrant,
        state: PublicationState,
    ) -> Result<protocol::RebindResult, protocol::ProtocolError> {
        protocol::RebindResult::new(
            grant.lease.wire(),
            protocol::BindingRevision::new(grant.binding_revision)
                .map_err(|error| Self::internal(error.to_string()))?,
            Self::wire_origin(&grant.origin)?,
            Self::duration_ms(grant.schedule.renew_after)?,
            Self::duration_ms(grant.schedule.expires_in)?,
            Self::wire_publication_state(state),
        )
        .map_err(|error| Self::internal(error.to_string()))
    }

    pub(crate) async fn wait_ready(
        &self,
        handle: &protocol::LeaseHandle,
        principal: &PublisherPrincipal,
        expected_binding_revision: protocol::BindingRevision,
    ) -> Result<protocol::WaitReadyResult, protocol::ProtocolError> {
        self.ensure_deadline_driver();
        let (handle, wait_fence) = {
            let mut registry = self.inner.registry.lock().await;
            self.ensure_active()?;
            let _wake_barrier = self.enter_publisher_transition()?;
            let handle = registry
                .lease_handle_for_wire(handle)
                .ok_or_else(|| Self::error(&PublicationRegistryError::LeaseLost))?;
            let wait_fence = self.outcome(registry.begin_wait_ready(
                &handle,
                principal,
                expected_binding_revision.get(),
            ))?;
            (handle, wait_fence)
        };
        #[cfg(test)]
        self.wait_at_wait_ready_capture_hook().await;
        let mut changes = self.subscribe_changes();
        loop {
            let (projection, wait_remaining) = {
                let mut registry = self.inner.registry.lock().await;
                self.ensure_active()?;
                let _wake_barrier = self.enter_publisher_transition()?;
                self.outcome(registry.wait_projection(
                    &handle,
                    principal,
                    expected_binding_revision.get(),
                    &wait_fence,
                ))?
            };
            match projection.state {
                PublicationState::Ready => {
                    return Ok(protocol::WaitReadyResult {
                        binding_revision: expected_binding_revision,
                        origin: Self::wire_origin(&projection.origin)?,
                        publication_state: protocol::ReadyState::Ready,
                    });
                }
                PublicationState::RoutePaused => {
                    return Err(protocol::ProtocolError::new(
                        protocol::StableErrorCode::ProjectPaused,
                        "the project route is paused; resume the project before waiting again",
                        Some("run `locald up` to resume this project".to_owned()),
                    ));
                }
                PublicationState::WaitingForPublisher | PublicationState::InstanceMissing => {
                    return Err(Self::error(&PublicationRegistryError::LeaseLost));
                }
                PublicationState::CheckingEndpoint | PublicationState::EndpointUnhealthy => {}
            }
            match tokio::time::timeout(wait_remaining, changes.changed()).await {
                Ok(Ok(())) => {}
                Ok(Err(_)) => return Err(Self::operation_canceled()),
                Err(_) => {
                    return Err(protocol::ProtocolError::new(
                        protocol::StableErrorCode::WaitTimedOut,
                        "the exact binding did not become routable before the readiness deadline",
                        None,
                    ));
                }
            }
        }
    }

    #[cfg(test)]
    pub(super) fn set_wait_ready_capture_hook(&self, hook: WaitReadyCaptureHook) {
        *self
            .inner
            .wait_ready_capture_hook
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(hook);
    }

    #[cfg(test)]
    pub(super) async fn wait_at_wait_ready_capture_hook(&self) {
        let hook = self
            .inner
            .wait_ready_capture_hook
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(hook) = hook {
            hook.reached.notify_one();
            hook.resume.notified().await;
        }
    }

    pub(crate) async fn release(
        &self,
        handle: &protocol::LeaseHandle,
        principal: &PublisherPrincipal,
    ) -> Result<protocol::ReleaseResult, protocol::ProtocolError> {
        self.ensure_deadline_driver();
        let mut registry = self.inner.registry.lock().await;
        self.ensure_active()?;
        let _wake_barrier = self.enter_publisher_transition()?;
        let handle = registry
            .lease_handle_for_wire(handle)
            .ok_or_else(|| Self::error(&PublicationRegistryError::LeaseLost))?;
        self.outcome(registry.release(&handle, principal))?;
        drop(registry);
        self.notify_change();
        Ok(protocol::ReleaseResult::released())
    }

    pub(crate) async fn projection(
        &self,
        key: &ServiceKey,
    ) -> Result<Option<(PublicationState, SemanticOrigin)>, protocol::ProtocolError> {
        self.ensure_deadline_driver();
        let mut registry = self.inner.registry.lock().await;
        self.ensure_active()?;
        let _wake_barrier = self.enter_registry_transition()?;
        let projection = self.outcome(registry.snapshot(key))?;
        drop(registry);
        Ok(projection.map(|projection| (projection.state, projection.origin)))
    }

    pub(crate) async fn projection_and_route(
        &self,
        key: &ServiceKey,
        include_route: bool,
    ) -> Result<
        Option<(
            PublicationState,
            SemanticOrigin,
            PublishedHttpHealthPolicy,
            Option<locald_core::resolver::PublishedRoute>,
        )>,
        protocol::ProtocolError,
    > {
        self.ensure_deadline_driver();
        let mut registry = self.inner.registry.lock().await;
        self.ensure_active()?;
        let _wake_barrier = self.enter_registry_transition()?;
        let Some(projection) = self.outcome(registry.snapshot(key))? else {
            return Ok(None);
        };
        let route = if include_route && projection.state == PublicationState::Ready {
            self.outcome(registry.select_route(key))?
                .map(|route| self.public_route(route))
        } else {
            None
        };
        Ok(Some((
            projection.state,
            projection.origin,
            projection.health_policy,
            route,
        )))
    }

    pub(super) fn public_route(
        &self,
        route: PublishedRouteSelection,
    ) -> locald_core::resolver::PublishedRoute {
        let activity = self.inner.io_activity.begin(route.cancellation.sender());
        let guard: Arc<dyn Send + Sync> = Arc::new(RetainedRouteGuard {
            _listener: route.capability_guard,
            _activity: activity,
        });
        locald_core::resolver::PublishedRoute {
            port: route.port,
            binding_revision: route.binding_revision,
            traffic_scope_revision: route.traffic_scope_revision,
            semantic_origin: route.semantic_origin.to_string(),
            cancellation: route.cancellation.receiver,
            capability_guard: guard,
        }
    }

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

    pub(super) fn ensure_deadline_driver(&self) {
        if self
            .inner
            .deadline_driver_started
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let Some(wake_signals) = self
            .inner
            .wake_receiver
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        else {
            self.inner
                .deadline_driver_started
                .store(false, Ordering::Release);
            return;
        };
        let weak = Arc::downgrade(&self.inner);
        let changes = self.subscribe_changes();
        tokio::spawn(Self::deadline_driver(weak, changes, wake_signals));
    }

    pub(super) async fn deadline_driver(
        weak: Weak<PublisherAuthorityInner>,
        mut changes: watch::Receiver<u64>,
        mut wake_signals: mpsc::UnboundedReceiver<PublisherWakeSignal>,
    ) {
        loop {
            let Some(inner) = weak.upgrade() else {
                return;
            };
            if inner.shutdown.load(Ordering::Acquire) {
                return;
            }
            let authority = Self { inner };
            let deadline = authority.next_deadline().await;
            drop(authority);
            match deadline {
                Ok(None) => {
                    tokio::select! {
                        signal = wake_signals.recv() => {
                            if !Self::handle_wake_signal(&weak, signal).await {
                                return;
                            }
                        }
                        change_notification = changes.changed() => {
                            if change_notification.is_err() {
                                return;
                            }
                        }
                    }
                }
                Ok(Some(duration)) => {
                    tokio::select! {
                        () = tokio::time::sleep(duration) => {
                            let Some(inner) = weak.upgrade() else {
                                return;
                            };
                            let authority = Self { inner };
                            let _ = authority.sweep_deadlines().await;
                        }
                        change_notification = changes.changed() => {
                            if change_notification.is_err() {
                                return;
                            }
                        }
                        signal = wake_signals.recv() => {
                            if !Self::handle_wake_signal(&weak, signal).await {
                                return;
                            }
                        }
                    }
                }
                Err(_) => {
                    tokio::select! {
                        () = tokio::time::sleep(Duration::from_secs(1)) => {}
                        change_notification = changes.changed() => {
                            if change_notification.is_err() {
                                return;
                            }
                        }
                        signal = wake_signals.recv() => {
                            if !Self::handle_wake_signal(&weak, signal).await {
                                return;
                            }
                        }
                    }
                }
            }
        }
    }

    pub(super) async fn handle_wake_signal(
        weak: &Weak<PublisherAuthorityInner>,
        signal: Option<PublisherWakeSignal>,
    ) -> bool {
        let Some(signal) = signal else {
            return false;
        };
        let Some(inner) = weak.upgrade() else {
            return false;
        };
        let authority = Self { inner };
        let trustworthy = matches!(signal, PublisherWakeSignal::Resumed);
        let result = authority.apply_wake_barrier(trustworthy).await;
        !matches!(signal, PublisherWakeSignal::Failed) && result.is_ok()
    }

    pub(super) async fn apply_wake_barrier(
        &self,
        trustworthy: bool,
    ) -> Result<(), protocol::ProtocolError> {
        let mut registry = self.inner.registry.lock().await;
        let wake_barrier = self
            .inner
            .wake_barrier_gate
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.ensure_active()?;
        let effective_trustworthy = trustworthy
            && matches!(
                &*self
                    .inner
                    .wake_observation
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
                PublisherWakeObservation::BarrierPending(_)
            );
        let result = self.outcome_with_preparation_error(
            registry.wake_barrier(effective_trustworthy),
            &Self::operation_canceled(),
        );
        let mut retired_registration = None;
        if effective_trustworthy {
            let mut observation = self
                .inner
                .wake_observation
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let previous = std::mem::replace(&mut *observation, PublisherWakeObservation::Inactive);
            match (previous, result.is_ok()) {
                (PublisherWakeObservation::BarrierPending(registration), true) => {
                    *observation = PublisherWakeObservation::Active(registration);
                }
                (PublisherWakeObservation::BarrierPending(registration), false) => {
                    retired_registration = Some(registration);
                    *observation = PublisherWakeObservation::Failed(WakeError::Failed(
                        "the suspend-inclusive server clock failed during resume".to_owned(),
                    ));
                }
                (other, _) => *observation = other,
            }
        }
        drop(registry);
        drop(wake_barrier);
        drop(retired_registration);
        // The synchronous wake callback already nudged observers so an exact
        // wait can enforce its suspend-clock deadline even if it wins the
        // registry race. This second edge publishes the completed barrier.
        self.notify_change();
        result
    }

    pub(super) async fn next_deadline(&self) -> Result<Option<Duration>, protocol::ProtocolError> {
        let mut registry = self.inner.registry.lock().await;
        self.ensure_active()?;
        let _wake_barrier = self.enter_registry_transition()?;
        let result = self.outcome(registry.next_deadline());
        drop(registry);
        result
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
            Self::wire_attempt_state(state),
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

    pub(super) const fn wire_attempt_state(state: AttemptState) -> protocol::AttemptState {
        match state {
            AttemptState::Pending => protocol::AttemptState::Pending,
            AttemptState::InFlight => protocol::AttemptState::InFlight,
            AttemptState::Terminal => protocol::AttemptState::Terminal,
        }
    }

    pub(super) const fn wire_publication_state(
        state: PublicationState,
    ) -> protocol::PublicationState {
        match state {
            PublicationState::WaitingForPublisher => {
                protocol::PublicationState::WaitingForPublisher
            }
            PublicationState::CheckingEndpoint => protocol::PublicationState::CheckingEndpoint,
            PublicationState::EndpointUnhealthy => protocol::PublicationState::EndpointUnhealthy,
            PublicationState::Ready => protocol::PublicationState::Ready,
            PublicationState::RoutePaused => protocol::PublicationState::RoutePaused,
            PublicationState::InstanceMissing => protocol::PublicationState::InstanceMissing,
        }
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
