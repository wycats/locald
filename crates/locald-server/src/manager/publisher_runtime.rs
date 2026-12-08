use super::ProcessManager;
use super::config_apply::{ConfigApplyOptions, ConfigIdentityExpectation, ConfigPhysicalIdentity};
use super::lifecycle_transactions::LifecycleTargetResolution;
use super::publication_store::CompleteHostSetSyncFailure;
#[cfg(test)]
use super::test_hooks::{HookPoint, TestCounter};
use crate::port_allocator::PortGuard;
use crate::publication::{
    PublisherAuthority, PublisherCandidateAcquisitionPreparation, PublisherPreparationDeadline,
    PublisherPreparationWaiter, PublisherPrincipal, RetainedListenerCapability,
};
use anyhow::{Context, Result};
use locald_core::config::LocaldConfig;
use locald_core::config::ServiceConfig;
use locald_core::ipc::Event;
use locald_core::ipc::PublicationState;
use locald_core::registry::Registry;
use locald_core::service::ListenerName;
use locald_core::service::{ServiceKey, ServiceName, ServiceRuntimeBindings};
use locald_core::{
    DomainClaim, DomainError, DomainPattern, DomainTarget, ProjectInstanceId,
    PublishedHttpHealthPolicy, PublishedServiceAdmission, SemanticOrigin,
};
use locald_publisher_protocol as publisher_protocol;
use std::collections::BTreeMap;
use std::collections::{BTreeSet, HashMap};
use std::fmt;
use std::future::Future;
use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex as StdMutex};
use tokio::sync::{Mutex, watch};
use tracing::{info, warn};

pub(super) const MAX_PUBLISHER_BEGIN_OPERATIONS: usize = 256;

#[derive(Debug)]
pub(super) struct ServiceListenerRuntime {
    pub(super) bindings: ServiceRuntimeBindings,
    pub(super) guards: Vec<PortGuard>,
}

pub(super) type PublisherBeginCompletion =
    Result<publisher_protocol::BeginAcquisitionResult, publisher_protocol::ProtocolError>;
pub(super) type PublisherBeginSender = watch::Sender<Option<PublisherBeginCompletion>>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct PublisherBeginRequest {
    pub(super) principal: PublisherPrincipal,
    pub(super) replacement: Option<publisher_protocol::AcquisitionAttemptHandle>,
}

struct PublisherBeginOperation {
    id: u64,
    request: PublisherBeginRequest,
    sender: PublisherBeginSender,
    validated: bool,
    deadline: Option<PublisherPreparationDeadline>,
}

#[derive(Default)]
struct PublisherBeginOperationState {
    entries: HashMap<ServiceKey, PublisherBeginOperation>,
    unvalidated_by_instance: HashMap<ProjectInstanceId, ServiceKey>,
}

#[derive(Clone)]
pub(super) struct PublisherBeginOperations {
    state: Arc<StdMutex<PublisherBeginOperationState>>,
    next_id: Arc<AtomicU64>,
    max_operations: usize,
}

impl fmt::Debug for PublisherBeginOperations {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PublisherBeginOperations")
            .field("state", &"<redacted publisher operations>")
            .finish_non_exhaustive()
    }
}

pub(super) enum PublisherBeginAdmission {
    Owner {
        id: u64,
        receiver: watch::Receiver<Option<PublisherBeginCompletion>>,
    },
    Joined(watch::Receiver<Option<PublisherBeginCompletion>>),
}

pub(super) struct PublisherBeginOwnerAdmissionGuard {
    operations: PublisherBeginOperations,
    key: ServiceKey,
    id: u64,
    armed: bool,
}

impl PublisherBeginOwnerAdmissionGuard {
    pub(super) fn new(operations: PublisherBeginOperations, key: ServiceKey, id: u64) -> Self {
        Self {
            operations,
            key,
            id,
            armed: true,
        }
    }

    pub(super) fn disarm(mut self) {
        self.armed = false;
    }
}

impl Drop for PublisherBeginOwnerAdmissionGuard {
    fn drop(&mut self) {
        if self.armed {
            self.operations.finish(
                &self.key,
                self.id,
                Err(publisher_protocol::ProtocolError::new(
                    publisher_protocol::StableErrorCode::OperationCanceled,
                    "publisher preparation admission was canceled",
                    None,
                )),
            );
        }
    }
}

impl PublisherBeginOperations {
    pub(super) fn new() -> Self {
        Self::with_max_operations(MAX_PUBLISHER_BEGIN_OPERATIONS)
    }

    pub(super) fn with_max_operations(max_operations: usize) -> Self {
        Self {
            state: Arc::new(StdMutex::new(PublisherBeginOperationState::default())),
            next_id: Arc::new(AtomicU64::new(1)),
            max_operations,
        }
    }

    pub(super) fn admit(
        &self,
        key: &ServiceKey,
        request: PublisherBeginRequest,
    ) -> Result<PublisherBeginAdmission, publisher_protocol::ProtocolError> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(current) = state.entries.get(key) {
            if current.request == request {
                return Ok(PublisherBeginAdmission::Joined(current.sender.subscribe()));
            }
            return Err(publisher_protocol::ProtocolError::new(
                publisher_protocol::StableErrorCode::AcquisitionInProgress,
                "another publisher request owns preparation for this service",
                Some("wait for the current preparation to finish, then retry".to_owned()),
            ));
        }
        if state.unvalidated_by_instance.contains_key(&key.instance()) {
            return Err(publisher_protocol::ProtocolError::new(
                publisher_protocol::StableErrorCode::AcquisitionInProgress,
                "another unvalidated publisher request is being admitted for this project instance",
                Some("wait for declaration validation to finish, then retry".to_owned()),
            ));
        }
        if state.entries.len() >= self.max_operations {
            return Err(publisher_protocol::ProtocolError::new(
                publisher_protocol::StableErrorCode::Internal,
                "publisher preparation capacity is temporarily exhausted",
                Some(
                    "wait for an in-flight publisher preparation to finish, then retry".to_owned(),
                ),
            ));
        }
        let id = self.next_id.fetch_add(1, AtomicOrdering::Relaxed);
        let (sender, receiver) = watch::channel(None);
        state
            .unvalidated_by_instance
            .insert(key.instance(), key.clone());
        state.entries.insert(
            key.clone(),
            PublisherBeginOperation {
                id,
                request,
                sender,
                validated: false,
                deadline: None,
            },
        );
        Ok(PublisherBeginAdmission::Owner { id, receiver })
    }

    /// Convert the project-level provisional slot into the exact validated
    /// service slot. The operation ID fences a timed-out predecessor from
    /// validating or reserving authority after a successor was admitted.
    pub(super) fn mark_validated(&self, key: &ServiceKey, id: u64) -> bool {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(operation) = state.entries.get_mut(key) else {
            return false;
        };
        if operation.id != id {
            return false;
        }
        operation.validated = true;
        if state.unvalidated_by_instance.get(&key.instance()) == Some(key) {
            state.unvalidated_by_instance.remove(&key.instance());
        }
        true
    }

    pub(super) fn set_deadline(
        &self,
        key: &ServiceKey,
        id: u64,
        deadline: PublisherPreparationDeadline,
    ) -> bool {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(operation) = state.entries.get_mut(key) else {
            return false;
        };
        if operation.id != id {
            return false;
        }
        operation.deadline = Some(deadline);
        true
    }

    #[cfg(test)]
    pub(super) fn deadline(&self, key: &ServiceKey) -> Option<PublisherPreparationDeadline> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entries
            .get(key)
            .and_then(|operation| operation.deadline.clone())
    }

    pub(super) fn is_current(&self, key: &ServiceKey, id: u64) -> bool {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entries
            .get(key)
            .is_some_and(|operation| operation.id == id)
    }

    pub(super) fn finish(&self, key: &ServiceKey, id: u64, completion: PublisherBeginCompletion) {
        let sender = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if state
                .entries
                .get(key)
                .is_none_or(|operation| operation.id != id)
            {
                return;
            }
            let operation = state
                .entries
                .remove(key)
                .expect("publisher operation was just fenced by ID");
            if !operation.validated
                && state.unvalidated_by_instance.get(&key.instance()) == Some(key)
            {
                state.unvalidated_by_instance.remove(&key.instance());
            }
            Some(operation.sender)
        };
        if let Some(sender) = sender {
            sender.send_replace(Some(completion));
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct PublisherColdAdmission<'a> {
    pub(super) operation_id: u64,
    pub(super) key: &'a ServiceKey,
    pub(super) deadline: &'a PublisherPreparationDeadline,
    pub(super) principal: &'a PublisherPrincipal,
    pub(super) replacement: Option<&'a publisher_protocol::AcquisitionAttemptHandle>,
}

pub(super) struct PublisherAcquisitionOperation {
    pub(super) arguments: publisher_protocol::BeginAcquisitionArguments,
    pub(super) principal: PublisherPrincipal,
    pub(super) project_locator: PathBuf,
    pub(super) resolved: ProjectInstanceId,
    pub(super) key: ServiceKey,
    pub(super) operation_id: u64,
    pub(super) deadline: PublisherPreparationDeadline,
}

/// Owns daemon-lifetime publisher endpoint authority, in-flight acquisition
/// coordination, publisher transition locking, and per-service sticky listener
/// port bindings.
#[derive(Clone, Debug)]
pub(super) struct PublisherRuntime {
    authority: PublisherAuthority,
    begin_operations: PublisherBeginOperations,
    transition_lock: Arc<Mutex<()>>,
    listener_runtimes: Arc<Mutex<HashMap<ServiceKey, ServiceListenerRuntime>>>,
}

impl PublisherRuntime {
    pub(super) fn new(authority: PublisherAuthority) -> Self {
        Self {
            authority,
            begin_operations: PublisherBeginOperations::new(),
            transition_lock: Arc::new(Mutex::new(())),
            listener_runtimes: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub(super) const fn authority(&self) -> &PublisherAuthority {
        &self.authority
    }

    pub(super) fn clone_authority(&self) -> PublisherAuthority {
        self.authority.clone()
    }

    pub(super) const fn begin_operations(&self) -> &PublisherBeginOperations {
        &self.begin_operations
    }

    pub(super) const fn transition_lock(&self) -> &Arc<Mutex<()>> {
        &self.transition_lock
    }

    pub(super) const fn listener_runtimes(
        &self,
    ) -> &Arc<Mutex<HashMap<ServiceKey, ServiceListenerRuntime>>> {
        &self.listener_runtimes
    }

    pub(super) async fn release_listener_guards(&self, key: &ServiceKey) {
        if let Some(runtime) = self.listener_runtimes.lock().await.get_mut(key) {
            runtime.guards.clear();
        }
    }

    pub(super) async fn remove_listener_runtime(&self, key: &ServiceKey) {
        self.listener_runtimes.lock().await.remove(key);
    }

    pub(super) async fn wait_for_begin(
        mut receiver: watch::Receiver<Option<PublisherBeginCompletion>>,
    ) -> PublisherBeginCompletion {
        loop {
            let completion = receiver.borrow().clone();
            if let Some(completion) = completion {
                return completion;
            }
            if receiver.changed().await.is_err() {
                return Err(publisher_protocol::ProtocolError::new(
                    publisher_protocol::StableErrorCode::OperationCanceled,
                    "publisher preparation coordination ended before completion",
                    None,
                ));
            }
        }
    }

    pub(super) fn monitor_candidate_preparation(
        &self,
        key: ServiceKey,
        operation_id: u64,
        waiter: PublisherPreparationWaiter,
    ) {
        let publisher = self.clone();
        tokio::spawn(async move {
            let completion = publisher
                .authority
                .wait_for_candidate_preparation(waiter)
                .await;
            publisher
                .begin_operations
                .finish(&key, operation_id, completion);
        });
    }

    pub(super) fn monitor_admission_deadline(
        &self,
        key: ServiceKey,
        operation_id: u64,
        deadline: PublisherPreparationDeadline,
        completion: watch::Receiver<Option<PublisherBeginCompletion>>,
    ) {
        let publisher = self.clone();
        tokio::spawn(async move {
            tokio::select! {
                error = publisher
                    .authority
                    .wait_for_candidate_preparation_deadline(deadline) => {
                    publisher.begin_operations.finish(
                        &key,
                        operation_id,
                        Err(error),
                    );
                }
                _ = Self::wait_for_begin(completion) => {}
            }
        });
    }

    pub(super) fn candidate_canceled_protocol_error() -> publisher_protocol::ProtocolError {
        publisher_protocol::ProtocolError::new(
            publisher_protocol::StableErrorCode::OperationCanceled,
            "publisher candidate convergence is no longer current",
            None,
        )
    }

    pub(super) fn candidate_canceled_error() -> anyhow::Error {
        anyhow::Error::new(Self::candidate_canceled_protocol_error())
    }

    pub(super) fn ensure_cold_admission_current(
        &self,
        admission: Option<PublisherColdAdmission<'_>>,
    ) -> Result<()> {
        if let Some(admission) = admission {
            if !self
                .begin_operations
                .is_current(admission.key, admission.operation_id)
            {
                return Err(Self::candidate_canceled_error());
            }
        }
        Ok(())
    }

    pub(super) async fn await_cold_admission<T, F>(
        &self,
        admission: Option<PublisherColdAdmission<'_>>,
        future: F,
    ) -> Result<T>
    where
        F: Future<Output = T>,
    {
        self.ensure_cold_admission_current(admission)?;
        let output = if let Some(admission) = admission {
            tokio::select! {
                biased;
                error = self.authority.wait_for_candidate_preparation_deadline(
                    admission.deadline.clone(),
                ) => {
                    return Err(anyhow::Error::new(error));
                }
                output = future => output,
            }
        } else {
            future.await
        };
        self.ensure_cold_admission_current(admission)?;
        Ok(output)
    }

    pub(super) fn ensure_candidate_convergence_current(
        &self,
        admission: Option<PublisherColdAdmission<'_>>,
        preparation: Option<&PublisherCandidateAcquisitionPreparation>,
    ) -> Result<()> {
        let Some(admission) = admission else {
            return Ok(());
        };
        if !self
            .begin_operations
            .is_current(admission.key, admission.operation_id)
        {
            return Err(Self::candidate_canceled_error());
        }
        if preparation.is_some_and(|preparation| {
            matches!(
                preparation,
                PublisherCandidateAcquisitionPreparation::Required(permit)
                    if permit.is_cancelled()
            )
        }) {
            return Err(Self::candidate_canceled_error());
        }
        Ok(())
    }

    pub(super) async fn await_candidate_convergence<T, F>(
        &self,
        admission: Option<PublisherColdAdmission<'_>>,
        preparation: &mut Option<PublisherCandidateAcquisitionPreparation>,
        future: F,
    ) -> Result<T>
    where
        F: Future<Output = T>,
    {
        self.ensure_candidate_convergence_current(admission, preparation.as_ref())?;
        let output = match (admission, preparation.as_mut()) {
            (Some(admission), Some(PublisherCandidateAcquisitionPreparation::Required(permit))) => {
                tokio::select! {
                    biased;
                    () = permit.cancelled() => {
                        return Err(Self::candidate_canceled_error());
                    }
                    error = self.authority.wait_for_candidate_preparation_deadline(
                        admission.deadline.clone(),
                    ) => {
                        return Err(anyhow::Error::new(error));
                    }
                    output = future => output,
                }
            }
            (Some(admission), _) => {
                tokio::select! {
                    biased;
                    error = self.authority.wait_for_candidate_preparation_deadline(
                        admission.deadline.clone(),
                    ) => {
                        return Err(anyhow::Error::new(error));
                    }
                    output = future => output,
                }
            }
            (None, Some(PublisherCandidateAcquisitionPreparation::Required(permit))) => {
                tokio::select! {
                    biased;
                    () = permit.cancelled() => {
                        return Err(Self::candidate_canceled_error());
                    }
                    output = future => output,
                }
            }
            (None, _) => future.await,
        };
        self.ensure_candidate_convergence_current(admission, preparation.as_ref())?;
        Ok(output)
    }

    pub(super) async fn fail_candidate_after_config_error(
        &self,
        preparation: &mut Option<PublisherCandidateAcquisitionPreparation>,
        error: &anyhow::Error,
    ) {
        self.fail_candidate_with_protocol_error(preparation, Self::config_admission_error(error))
            .await;
    }

    pub(super) async fn fail_candidate_with_protocol_error(
        &self,
        preparation: &mut Option<PublisherCandidateAcquisitionPreparation>,
        protocol_error: publisher_protocol::ProtocolError,
    ) {
        let Some(PublisherCandidateAcquisitionPreparation::Required(permit)) = preparation.take()
        else {
            return;
        };
        let _ = self
            .authority
            .fail_candidate_acquisition_preparation(*permit, protocol_error)
            .await;
    }

    pub(super) fn config_admission_error(
        error: &anyhow::Error,
    ) -> publisher_protocol::ProtocolError {
        if let Some(protocol_error) = error.downcast_ref::<publisher_protocol::ProtocolError>() {
            return protocol_error.clone();
        }
        if error.downcast_ref::<CompleteHostSetSyncFailure>().is_some() {
            return publisher_protocol::ProtocolError::new(
                publisher_protocol::StableErrorCode::HostsSyncFailed,
                format!("could not synchronize the complete locald hosts set: {error}"),
                Some(
                    "repair `sudo locald admin setup` and hosts synchronization, then retry"
                        .to_owned(),
                ),
            );
        }
        if let Some(domain_error) = error
            .downcast_ref::<DomainError>()
            .filter(|domain_error| Self::is_cross_instance_domain_conflict(domain_error))
        {
            return publisher_protocol::ProtocolError::new(
                publisher_protocol::StableErrorCode::DomainConflict,
                domain_error.to_string(),
                Some(
                    "choose a domain not claimed by another project instance, then retry"
                        .to_owned(),
                ),
            );
        }
        publisher_protocol::ProtocolError::new(
            publisher_protocol::StableErrorCode::Internal,
            format!("locald could not finish publisher declaration admission: {error}"),
            Some(
                "retry after locald state changes; restart locald if the error persists".to_owned(),
            ),
        )
    }

    pub(super) fn is_cross_instance_domain_conflict(error: &DomainError) -> bool {
        let DomainError::Conflict {
            existing,
            requested,
            ..
        } = error
        else {
            return false;
        };
        let DomainTarget::Service {
            project_instance_id: existing_instance,
            ..
        } = existing.as_ref()
        else {
            return false;
        };
        let DomainTarget::Service {
            project_instance_id: requested_instance,
            ..
        } = requested.as_ref()
        else {
            return false;
        };
        existing_instance != requested_instance
    }

    pub(super) async fn acquire(
        &self,
        handle: &publisher_protocol::AcquisitionAttemptHandle,
        principal: &PublisherPrincipal,
        acknowledged_origin: &publisher_protocol::SemanticOrigin,
        capability: RetainedListenerCapability,
        check_available: impl FnOnce() -> Result<(), publisher_protocol::ProtocolError>,
    ) -> Result<publisher_protocol::AcquireResult, publisher_protocol::ProtocolError> {
        let _publication_guard = self.transition_lock.lock().await;
        check_available()?;
        self.authority
            .acquire(handle, principal, acknowledged_origin, capability)
            .await
    }

    pub(super) async fn renew(
        &self,
        handle: &publisher_protocol::LeaseHandle,
        principal: &PublisherPrincipal,
        check_available: impl FnOnce() -> Result<(), publisher_protocol::ProtocolError>,
    ) -> Result<publisher_protocol::RenewResult, publisher_protocol::ProtocolError> {
        let _publication_guard = self.transition_lock.lock().await;
        check_available()?;
        self.authority.renew(handle, principal).await
    }

    pub(super) async fn begin_rebind(
        &self,
        handle: &publisher_protocol::LeaseHandle,
        principal: &PublisherPrincipal,
        expected_binding_revision: publisher_protocol::BindingRevision,
        replacement: Option<&publisher_protocol::RebindAttemptHandle>,
        check_available: impl FnOnce() -> Result<(), publisher_protocol::ProtocolError>,
    ) -> Result<publisher_protocol::BeginRebindResult, publisher_protocol::ProtocolError> {
        let _publication_guard = self.transition_lock.lock().await;
        check_available()?;
        self.authority
            .begin_rebind(handle, principal, expected_binding_revision, replacement)
            .await
    }

    pub(super) async fn rebind(
        &self,
        handle: &publisher_protocol::RebindAttemptHandle,
        principal: &PublisherPrincipal,
        acknowledged_origin: &publisher_protocol::SemanticOrigin,
        capability: RetainedListenerCapability,
        check_available: impl FnOnce() -> Result<(), publisher_protocol::ProtocolError>,
    ) -> Result<publisher_protocol::RebindResult, publisher_protocol::ProtocolError> {
        check_available()?;
        self.authority
            .rebind(handle, principal, acknowledged_origin, capability)
            .await
    }

    pub(super) async fn release(
        &self,
        handle: &publisher_protocol::LeaseHandle,
        principal: &PublisherPrincipal,
        check_available: impl FnOnce() -> Result<(), publisher_protocol::ProtocolError>,
    ) -> Result<publisher_protocol::ReleaseResult, publisher_protocol::ProtocolError> {
        let _publication_guard = self.transition_lock.lock().await;
        check_available()?;
        self.authority.release(handle, principal).await
    }

    pub(super) fn published_state_guidance(
        state: PublicationState,
    ) -> (PublicationState, String, Option<String>) {
        let (explanation, next_step) = match state {
            PublicationState::WaitingForPublisher => (
                "The stable service identity is declared, but no external publisher currently fulfills it.",
                Some("Start the service with its owning workflow."),
            ),
            PublicationState::CheckingEndpoint => (
                "The owning workflow has published an exact endpoint, but locald has not authorized it for routing yet.",
                Some("Wait for locald to verify the published endpoint."),
            ),
            PublicationState::EndpointUnhealthy => (
                "The owning workflow is publishing this service, but its exact endpoint is unhealthy.",
                Some("Inspect the owning workflow and its `/api/health` endpoint."),
            ),
            PublicationState::Ready => (
                "The owning workflow is publishing a healthy endpoint through this stable origin.",
                None,
            ),
            PublicationState::RoutePaused => (
                "The project route is paused; locald is preserving this published origin without routing it.",
                Some("Resume the project to allow its owning workflow to restore publication."),
            ),
            PublicationState::InstanceMissing => (
                "The worktree for this published service is missing; locald is preserving its stable origin without routing it.",
                Some(
                    "Restore the worktree, or explicitly forget the project if this identity is no longer needed.",
                ),
            ),
        };
        (state, explanation.to_owned(), next_step.map(str::to_owned))
    }

    pub(super) fn build_published_service_admissions(
        instance_id: ProjectInstanceId,
        config: &LocaldConfig,
        claims: &[DomainClaim],
        advertised_https_port: u16,
    ) -> Result<Vec<PublishedServiceAdmission>> {
        let mut admissions = Vec::new();
        for (configured_name, service_config) in &config.services {
            let Some(published) = service_config.published() else {
                continue;
            };
            let runtime_name = format!("{}:{configured_name}", config.project.name);
            let mut domain_claims = BTreeSet::new();
            let mut primary_domain = None;
            for claim in claims {
                let DomainTarget::Service {
                    project_instance_id,
                    service_name: Some(service_name),
                    primary,
                } = &claim.target
                else {
                    continue;
                };
                if *project_instance_id != instance_id || service_name != &runtime_name {
                    continue;
                }
                domain_claims.insert(claim.domain.clone());
                if *primary {
                    anyhow::ensure!(
                        primary_domain.is_none(),
                        "published service `{configured_name}` has more than one primary domain"
                    );
                    let DomainPattern::Exact(domain) = &claim.domain else {
                        anyhow::bail!(
                            "published service `{configured_name}` has a wildcard primary domain"
                        );
                    };
                    primary_domain = Some(domain.clone());
                }
            }
            let primary_domain = primary_domain.with_context(|| {
                format!("published service `{configured_name}` has no primary exact domain")
            })?;
            let health = published.normalized_health_check();
            admissions.push(PublishedServiceAdmission {
                service_name: ServiceName::new(configured_name.clone()),
                origin: SemanticOrigin::https(&primary_domain, advertised_https_port),
                domain_claims,
                health_policy: PublishedHttpHealthPolicy::new(
                    health.path(),
                    health.interval_secs(),
                    health.timeout_secs(),
                )?,
            });
        }
        Ok(admissions)
    }

    pub(super) fn admitted_published_service_projection(
        registry: &Registry,
        instance_id: ProjectInstanceId,
    ) -> Vec<PublishedServiceAdmission> {
        registry
            .published_declarations_for_instance(instance_id)
            .into_iter()
            .flat_map(|declarations| declarations.values())
            .map(|declaration| PublishedServiceAdmission {
                service_name: declaration.service_name.clone(),
                origin: declaration.origin.clone(),
                domain_claims: declaration.domain_claims.clone(),
                health_policy: declaration.health_policy.clone(),
            })
            .collect()
    }
}

impl ProcessManager {
    pub(super) async fn allocate_listener_runtime(
        &self,
        key: &ServiceKey,
        service_config: &ServiceConfig,
        primary_port: Option<u16>,
        display_name: &str,
    ) -> Result<ServiceListenerRuntime> {
        let previous = self
            .publisher
            .listener_runtimes()
            .lock()
            .await
            .get(key)
            .map_or_else(BTreeMap::new, |runtime| {
                runtime.bindings.listeners().clone()
            });
        let mut listeners = BTreeMap::new();
        let mut guards = Vec::with_capacity(service_config.listeners().len());

        for configured_name in service_config.listeners() {
            let name = ListenerName::new(configured_name.clone());
            let guard = if let Some(sticky_port) = previous.get(&name) {
                if let Some(guard) = self.port_allocator.try_allocate_specific(*sticky_port) {
                    info!(
                        "Reusing listener {configured_name} port {sticky_port} for service {display_name}"
                    );
                    guard
                } else {
                    warn!(
                        "Listener {configured_name} sticky port {sticky_port} for service {display_name} is taken, assigning a new port"
                    );
                    self.port_allocator.allocate()?
                }
            } else {
                self.port_allocator.allocate()?
            };
            anyhow::ensure!(
                Some(guard.port()) != primary_port,
                "listener `{configured_name}` for service `{display_name}` collided with its primary port"
            );
            let port = guard.port();
            listeners.insert(name, port);
            guards.push(guard);
        }

        Ok(ServiceListenerRuntime {
            bindings: ServiceRuntimeBindings::new(primary_port, listeners),
            guards,
        })
    }

    pub(super) async fn release_listener_guards(&self, key: &ServiceKey) {
        self.publisher.release_listener_guards(key).await;
    }

    pub(super) async fn remove_listener_runtime(&self, key: &ServiceKey) {
        self.publisher.remove_listener_runtime(key).await;
    }

    pub(super) async fn publish_publisher_pause_transition(
        &self,
        instance_id: ProjectInstanceId,
        was_paused: bool,
        is_paused: bool,
    ) -> Result<bool> {
        let changed = was_paused != is_paused;
        // Always reaffirm the durable value. A prior lifecycle transaction can
        // have committed while a resume barrier was pending; retrying the
        // idempotent lifecycle operation must heal endpoint authority rather
        // than returning early from the durable no-op.
        let _publisher_transition = self.publisher.transition_lock().lock().await;
        self.publisher
            .authority()
            .set_project_paused(instance_id, is_paused)
            .await
            .map_err(|error| anyhow::anyhow!(error.to_string()))
            .context("failed to publish project pause policy to endpoint authority")?;
        let has_published_declarations = self
            .publication
            .registry()
            .lock()
            .await
            .published_declarations_for_instance(instance_id)
            .is_some_and(|declarations| !declarations.is_empty());
        if changed && has_published_declarations {
            let _ = self.event_sender.send(Event::ServiceListChanged);
        }
        Ok(changed && has_published_declarations)
    }

    /// Resolve the stable project-instance identity fenced into publisher
    /// acquisition requests without registering, starting, or attaching to
    /// the project.
    pub(crate) async fn resolve_published_endpoint_project_instance(
        &self,
        project_locator: &Path,
    ) -> Result<ProjectInstanceId> {
        anyhow::ensure!(
            project_locator.is_absolute(),
            "published endpoint project locator must be an absolute path"
        );
        anyhow::ensure!(
            project_locator.to_str().is_some(),
            "published endpoint project locator must be valid UTF-8"
        );
        if self
            .pending_catalog_projection_for_path(project_locator)
            .await
            .is_some()
        {
            anyhow::bail!(
                "locald is still checking the catalogued project at {}; retry publisher resolution after its startup checks finish",
                project_locator.display()
            );
        }

        match self.resolve_lifecycle_target(project_locator).await? {
            LifecycleTargetResolution::Catalogued(target) => Ok(target.instance_id),
            LifecycleTargetResolution::UnregisteredPhysical { instance_id } => Ok(instance_id),
            LifecycleTargetResolution::UnresolvedLegacy => anyhow::bail!(
                "published endpoint project identity is not stable yet; run `locald up` once from this non-Git project before publishing it"
            ),
            LifecycleTargetResolution::Ambiguous => anyhow::bail!(
                "published endpoint project locator matches multiple catalogued project instances"
            ),
        }
    }

    /// Return the daemon-lifetime authority used by the dedicated publisher
    /// transport after a request has crossed the manager's preparation gate.
    #[must_use]
    pub(crate) fn publisher_authority(&self) -> PublisherAuthority {
        self.publisher.clone_authority()
    }

    /// Reconcile durable catalog identity and availability pause policy into
    /// the daemon-lifetime publisher authority before transport discovery is
    /// advertised.
    pub(crate) async fn hydrate_publisher_availability_state(&self) -> Result<()> {
        let _publication_guard = self.publication.lock().await;
        let _publisher_transition = self.publisher.transition_lock().lock().await;
        self.ensure_lifecycle_publication_available()?;
        let catalog = self.publication.registry().lock().await.clone();
        for instance_id in catalog.instances.keys().copied() {
            if self.project_verification_pending(instance_id) {
                self.publisher
                    .authority()
                    .set_project_verification_pending(instance_id)
                    .await
                    .map_err(|error| anyhow::anyhow!(error.to_string()))?;
            }
        }
        self.publisher
            .authority()
            .reconcile_catalog(&catalog)
            .await
            .map_err(|error| anyhow::anyhow!(error.to_string()))
            .context("failed to reconcile publisher declarations during startup")?;

        Ok(())
    }

    /// Publish only this project's verified policy. Reading its durable record
    /// must not hold either global publication lock. A concurrent policy change
    /// wins over the snapshot read here.
    pub(crate) async fn hydrate_project_publisher_availability_state(
        &self,
        instance_id: ProjectInstanceId,
    ) -> Result<()> {
        let revision = self
            .publisher
            .authority()
            .project_policy_revision(instance_id)
            .await;
        let paused = self
            .availability
            .load(instance_id)
            .await?
            .snapshot()
            .await?
            .is_paused();
        let _publication_guard = self.publication.lock().await;
        let _publisher_transition = self.publisher.transition_lock().lock().await;
        self.ensure_lifecycle_publication_available()?;
        self.publisher
            .authority()
            .hydrate_project_policy(instance_id, revision, paused)
            .await
            .map_err(|error| anyhow::anyhow!(error.to_string()))
    }

    /// Resolve and prepare one declared published service under the same
    /// lifecycle/domain/hosts serialization boundary as configuration
    /// publication.
    pub(crate) async fn begin_published_endpoint_acquisition(
        &self,
        arguments: publisher_protocol::BeginAcquisitionArguments,
        principal: PublisherPrincipal,
    ) -> Result<publisher_protocol::BeginAcquisitionResult, publisher_protocol::ProtocolError> {
        self.ensure_accepting_new_lifecycle_request()
            .map_err(|error| {
                publisher_protocol::ProtocolError::new(
                    publisher_protocol::StableErrorCode::Internal,
                    error.to_string(),
                    Some("restart locald so lifecycle recovery can finish".to_owned()),
                )
            })?;
        let project_locator = arguments.project_locator.as_path().to_path_buf();

        // The expected stable identity is supplied by the caller. Reject its
        // pending startup gate before touching the checkout or admitting work.
        let expected_is_pending = self
            .publication
            .registry()
            .lock()
            .await
            .instances
            .keys()
            .any(|instance| {
                instance.as_uuid() == arguments.expected_project_instance_id.as_uuid()
                    && self.project_verification_pending(*instance)
            });
        if expected_is_pending {
            return Err(publisher_protocol::ProtocolError::new(
                publisher_protocol::StableErrorCode::Internal,
                "locald is still checking this project's checkout, availability setting, and previous processes",
                Some("retry after this project's startup checks finish".to_owned()),
            ));
        }

        let resolved = self
            .resolve_published_endpoint_project_instance(&project_locator)
            .await
            .map_err(|error| {
                publisher_protocol::ProtocolError::new(
                    publisher_protocol::StableErrorCode::ProjectNotFound,
                    error.to_string(),
                    Some("run `locald up` once from this project, then retry".to_owned()),
                )
            })?;
        if resolved.as_uuid() != arguments.expected_project_instance_id.as_uuid() {
            return Err(publisher_protocol::ProtocolError::new(
                publisher_protocol::StableErrorCode::ProjectInstanceMismatch,
                "the project locator no longer resolves to the expected physical worktree",
                Some("resolve the project through locald again before retrying".to_owned()),
            ));
        }
        let key = ServiceKey::new(resolved, ServiceName::new(arguments.service_name.as_str()));
        let lifecycle_availability = self
            .ensure_publisher_lifecycle_available()
            .map_err(|error| {
                publisher_protocol::ProtocolError::new(
                    publisher_protocol::StableErrorCode::Internal,
                    error.to_string(),
                    Some("restart locald so lifecycle recovery can finish".to_owned()),
                )
            });
        let request = PublisherBeginRequest {
            principal: principal.clone(),
            replacement: arguments.replace_terminal_attempt_handle.clone(),
        };
        let admission = self.publisher.begin_operations().admit(&key, request)?;
        let receiver = match admission {
            PublisherBeginAdmission::Joined(receiver) => receiver,
            PublisherBeginAdmission::Owner { id, receiver } => {
                if let Err(error) = lifecycle_availability {
                    self.publisher
                        .begin_operations()
                        .finish(&key, id, Err(error));
                    return PublisherRuntime::wait_for_begin(receiver).await;
                }
                let admission_guard = PublisherBeginOwnerAdmissionGuard::new(
                    self.publisher.begin_operations().clone(),
                    key.clone(),
                    id,
                );
                let deadline = match self
                    .publisher
                    .authority()
                    .begin_candidate_preparation_deadline()
                    .await
                {
                    Ok(deadline) => deadline,
                    Err(error) => {
                        self.publisher
                            .begin_operations()
                            .finish(&key, id, Err(error));
                        admission_guard.disarm();
                        return PublisherRuntime::wait_for_begin(receiver).await;
                    }
                };
                if !self
                    .publisher
                    .begin_operations()
                    .set_deadline(&key, id, deadline.clone())
                {
                    admission_guard.disarm();
                    return PublisherRuntime::wait_for_begin(receiver).await;
                }
                self.publisher.monitor_admission_deadline(
                    key.clone(),
                    id,
                    deadline.clone(),
                    receiver.clone(),
                );
                let worker_manager = self.clone();
                let completion_publisher = self.publisher.clone();
                let worker_key = key.clone();
                let completion_key = key.clone();
                let worker = tokio::spawn(async move {
                    worker_manager
                        .execute_published_endpoint_acquisition(PublisherAcquisitionOperation {
                            arguments,
                            principal,
                            project_locator,
                            resolved,
                            key: worker_key,
                            operation_id: id,
                            deadline,
                        })
                        .await
                });
                tokio::spawn(async move {
                    let completion = match worker.await {
                        Ok(completion) => completion,
                        Err(error) => Err(publisher_protocol::ProtocolError::new(
                            publisher_protocol::StableErrorCode::Internal,
                            format!("publisher preparation worker failed: {error}"),
                            Some("retry publication after locald recovers".to_owned()),
                        )),
                    };
                    completion_publisher
                        .begin_operations()
                        .finish(&completion_key, id, completion);
                });
                admission_guard.disarm();
                receiver
            }
        };
        PublisherRuntime::wait_for_begin(receiver).await
    }

    pub(super) async fn execute_published_endpoint_acquisition(
        &self,
        operation: PublisherAcquisitionOperation,
    ) -> PublisherBeginCompletion {
        let PublisherAcquisitionOperation {
            arguments,
            principal,
            project_locator,
            resolved,
            key,
            operation_id,
            deadline,
        } = operation;
        // The manager operation is already visible to same-request joiners and
        // competing principals before any cold config or hosts work begins.
        let publisher_cold_admission = PublisherColdAdmission {
            operation_id,
            key: &key,
            deadline: &deadline,
            principal: &principal,
            replacement: arguments.replace_terminal_attempt_handle.as_ref(),
        };
        let mut preparation = Some(
            self.admit_published_endpoint_config_if_needed(
                &project_locator,
                resolved,
                publisher_cold_admission,
            )
            .await
            .map_err(|error| Self::publisher_config_admission_error(&error))?,
        );

        // An exact authority join observes the owner's already-running
        // convergence. It must not repeat post-admission Git discovery or wait
        // behind manager locks after that owner has completed or been fenced.
        if matches!(
            preparation.as_ref(),
            Some(PublisherCandidateAcquisitionPreparation::Joined(_))
        ) {
            let Some(PublisherCandidateAcquisitionPreparation::Joined(waiter)) = preparation.take()
            else {
                unreachable!("joined preparation was just matched");
            };
            return self
                .publisher
                .authority()
                .wait_for_candidate_preparation(waiter)
                .await;
        }

        let revalidated = match self
            .await_publisher_candidate_convergence(
                Some(publisher_cold_admission),
                &mut preparation,
                async {
                    #[cfg(test)]
                    {
                        self.wait_at_hook(HookPoint::PublisherPostAdmissionRevalidation)
                            .await;
                        self.test_hooks
                            .inc(TestCounter::PublisherPostAdmissionRevalidation);
                    }
                    self.resolve_published_endpoint_project_instance(&project_locator)
                        .await
                },
            )
            .await
        {
            Ok(Ok(revalidated)) => revalidated,
            Ok(Err(error)) => {
                let protocol_error = publisher_protocol::ProtocolError::new(
                    publisher_protocol::StableErrorCode::ProjectNotFound,
                    error.to_string(),
                    Some("resolve the project through locald again before retrying".to_owned()),
                );
                self.fail_publisher_candidate_with_protocol_error(
                    &mut preparation,
                    protocol_error.clone(),
                )
                .await;
                return Err(protocol_error);
            }
            Err(error) => {
                let protocol_error = Self::publisher_config_admission_error(&error);
                self.fail_publisher_candidate_with_protocol_error(
                    &mut preparation,
                    protocol_error.clone(),
                )
                .await;
                return Err(protocol_error);
            }
        };
        if revalidated != resolved {
            let error = publisher_protocol::ProtocolError::new(
                publisher_protocol::StableErrorCode::ProjectInstanceMismatch,
                "the project identity changed while its published declaration was being admitted",
                Some("resolve the project through locald again before retrying".to_owned()),
            );
            self.fail_publisher_candidate_with_protocol_error(&mut preparation, error.clone())
                .await;
            return Err(error);
        }

        let _transition = match self
            .await_publisher_candidate_convergence(
                Some(publisher_cold_admission),
                &mut preparation,
                async {
                    #[cfg(test)]
                    {
                        self.wait_at_hook(HookPoint::PublisherFinalTransition).await;
                        self.test_hooks
                            .inc(TestCounter::PublisherFinalTransitionWait);
                    }
                    self.publisher.transition_lock().lock().await
                },
            )
            .await
        {
            Ok(transition) => transition,
            Err(error) => {
                let protocol_error = Self::publisher_config_admission_error(&error);
                self.fail_publisher_candidate_with_protocol_error(
                    &mut preparation,
                    protocol_error.clone(),
                )
                .await;
                return Err(protocol_error);
            }
        };
        let Some(PublisherCandidateAcquisitionPreparation::Required(permit)) = preparation.take()
        else {
            unreachable!("joined preparation returned before post-admission convergence");
        };
        self.publisher
            .authority()
            .complete_candidate_acquisition_preparation(*permit)
            .await
    }

    pub(super) fn monitor_publisher_candidate_preparation(
        &self,
        key: ServiceKey,
        operation_id: u64,
        waiter: PublisherPreparationWaiter,
    ) {
        self.publisher
            .monitor_candidate_preparation(key, operation_id, waiter);
    }

    pub(super) fn ensure_publisher_cold_admission_current(
        &self,
        admission: Option<PublisherColdAdmission<'_>>,
    ) -> Result<()> {
        self.publisher.ensure_cold_admission_current(admission)
    }

    pub(super) fn ensure_publisher_candidate_convergence_current(
        &self,
        admission: Option<PublisherColdAdmission<'_>>,
        preparation: Option<&PublisherCandidateAcquisitionPreparation>,
    ) -> Result<()> {
        self.publisher
            .ensure_candidate_convergence_current(admission, preparation)
    }

    pub(super) async fn await_publisher_cold_admission<T, F>(
        &self,
        admission: Option<PublisherColdAdmission<'_>>,
        future: F,
    ) -> Result<T>
    where
        F: Future<Output = T>,
    {
        self.publisher.await_cold_admission(admission, future).await
    }

    pub(super) async fn await_publisher_candidate_convergence<T, F>(
        &self,
        admission: Option<PublisherColdAdmission<'_>>,
        preparation: &mut Option<PublisherCandidateAcquisitionPreparation>,
        future: F,
    ) -> Result<T>
    where
        F: Future<Output = T>,
    {
        self.publisher
            .await_candidate_convergence(admission, preparation, future)
            .await
    }

    pub(super) async fn fail_publisher_candidate_after_config_error(
        &self,
        preparation: &mut Option<PublisherCandidateAcquisitionPreparation>,
        error: &anyhow::Error,
    ) {
        self.publisher
            .fail_candidate_after_config_error(preparation, error)
            .await;
    }

    pub(super) async fn fail_publisher_candidate_with_protocol_error(
        &self,
        preparation: &mut Option<PublisherCandidateAcquisitionPreparation>,
        protocol_error: publisher_protocol::ProtocolError,
    ) {
        self.publisher
            .fail_candidate_with_protocol_error(preparation, protocol_error)
            .await;
    }

    pub(super) fn publisher_config_admission_error(
        error: &anyhow::Error,
    ) -> publisher_protocol::ProtocolError {
        PublisherRuntime::config_admission_error(error)
    }

    pub(crate) async fn acquire_published_endpoint(
        &self,
        handle: &publisher_protocol::AcquisitionAttemptHandle,
        principal: &PublisherPrincipal,
        acknowledged_origin: &publisher_protocol::SemanticOrigin,
        capability: RetainedListenerCapability,
    ) -> Result<publisher_protocol::AcquireResult, publisher_protocol::ProtocolError> {
        self.publisher
            .acquire(handle, principal, acknowledged_origin, capability, || {
                self.ensure_publisher_mutation_available()
            })
            .await
    }

    pub(crate) async fn renew_published_endpoint(
        &self,
        handle: &publisher_protocol::LeaseHandle,
        principal: &PublisherPrincipal,
    ) -> Result<publisher_protocol::RenewResult, publisher_protocol::ProtocolError> {
        self.publisher
            .renew(handle, principal, || {
                self.ensure_publisher_mutation_available()
            })
            .await
    }

    pub(crate) async fn begin_published_endpoint_rebind(
        &self,
        handle: &publisher_protocol::LeaseHandle,
        principal: &PublisherPrincipal,
        expected_binding_revision: publisher_protocol::BindingRevision,
        replacement: Option<&publisher_protocol::RebindAttemptHandle>,
    ) -> Result<publisher_protocol::BeginRebindResult, publisher_protocol::ProtocolError> {
        self.publisher
            .begin_rebind(
                handle,
                principal,
                expected_binding_revision,
                replacement,
                || self.ensure_publisher_mutation_available(),
            )
            .await
    }

    pub(crate) async fn rebind_published_endpoint(
        &self,
        handle: &publisher_protocol::RebindAttemptHandle,
        principal: &PublisherPrincipal,
        acknowledged_origin: &publisher_protocol::SemanticOrigin,
        capability: RetainedListenerCapability,
    ) -> Result<publisher_protocol::RebindResult, publisher_protocol::ProtocolError> {
        self.publisher
            .rebind(handle, principal, acknowledged_origin, capability, || {
                self.ensure_publisher_mutation_available()
            })
            .await
    }

    pub(crate) async fn release_published_endpoint(
        &self,
        handle: &publisher_protocol::LeaseHandle,
        principal: &PublisherPrincipal,
    ) -> Result<publisher_protocol::ReleaseResult, publisher_protocol::ProtocolError> {
        self.publisher
            .release(handle, principal, || {
                self.ensure_publisher_mutation_available()
            })
            .await
    }

    pub(super) fn ensure_publisher_mutation_available(
        &self,
    ) -> Result<(), publisher_protocol::ProtocolError> {
        self.ensure_accepting_new_lifecycle_request()
            .and_then(|()| self.ensure_publisher_lifecycle_available())
            .map_err(|error| {
                publisher_protocol::ProtocolError::new(
                    publisher_protocol::StableErrorCode::Internal,
                    error.to_string(),
                    Some("restart locald so lifecycle recovery can finish".to_owned()),
                )
            })
    }

    pub(super) fn ensure_publisher_lifecycle_available(&self) -> Result<()> {
        self.publication.ensure_publisher_lifecycle_available()
    }

    pub(super) async fn admit_published_endpoint_config_if_needed(
        &self,
        project_locator: &Path,
        expected_instance: ProjectInstanceId,
        publisher_admission: PublisherColdAdmission<'_>,
    ) -> Result<PublisherCandidateAcquisitionPreparation> {
        let (project_path, transition_lock) = self
            .await_publisher_cold_admission(
                Some(publisher_admission),
                self.transition_lock_for_path(project_locator),
            )
            .await?;
        let _transition_guard = self
            .await_publisher_cold_admission(Some(publisher_admission), transition_lock.lock())
            .await?;
        let _runtime_projection_guard = self
            .await_publisher_cold_admission(
                Some(publisher_admission),
                self.runtime_projection_lock.read(),
            )
            .await?;

        let resolution = self
            .await_publisher_cold_admission(
                Some(publisher_admission),
                self.resolve_lifecycle_target(&project_path),
            )
            .await??;
        let expectation = match resolution {
            LifecycleTargetResolution::Catalogued(target) => {
                anyhow::ensure!(
                    target.instance_id == expected_instance,
                    "project identity changed before published declaration admission"
                );
                ConfigIdentityExpectation::Existing(expected_instance)
            }
            LifecycleTargetResolution::UnregisteredPhysical { instance_id } => {
                anyhow::ensure!(
                    instance_id == expected_instance,
                    "project identity changed before published declaration admission"
                );
                ConfigIdentityExpectation::Initial(ConfigPhysicalIdentity::Git(expected_instance))
            }
            LifecycleTargetResolution::UnresolvedLegacy => anyhow::bail!(
                "non-Git projects require one ordinary locald registration before publication"
            ),
            LifecycleTargetResolution::Ambiguous => {
                anyhow::bail!("project locator matches multiple catalogued project instances")
            }
        };

        let outcome = self
            .apply_config_locked(
                project_path,
                None,
                false,
                Some(expectation),
                ConfigApplyOptions::foreground(false, None)
                    .with_publisher_cold_admission(publisher_admission),
            )
            .await?;
        anyhow::ensure!(
            outcome.instance_id == expected_instance,
            "project identity changed while admitting published configuration"
        );
        drop(outcome.pending_initial);
        outcome
            .publisher_preparation
            .context("published config admission completed without candidate preparation authority")
    }
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::publication::PublisherProcessBirth;
    use locald_core::DomainName;
    use proptest::prelude::*;

    fn test_instance_id(n: u128) -> ProjectInstanceId {
        format!("00000000-0000-0000-0000-{n:012x}")
            .parse()
            .expect("valid test ProjectInstanceId")
    }

    fn test_principal(uid: u32, pid: u32) -> PublisherPrincipal {
        PublisherPrincipal::new(uid, pid, PublisherProcessBirth::Test(u64::from(pid)))
    }

    fn test_request(variant: u8) -> PublisherBeginRequest {
        PublisherBeginRequest {
            principal: test_principal(501, 1000 + u32::from(variant)),
            replacement: None,
        }
    }

    #[derive(Clone, Debug)]
    enum BeginOp {
        Admit {
            instance_idx: u128,
            service_idx: usize,
            req_variant: u8,
            with_guard: bool,
        },
        MarkValidated {
            slot: usize,
            stale_offset: u64,
        },
        Finish {
            slot: usize,
            stale_offset: u64,
            ok: bool,
        },
        DropGuard {
            guard_idx: usize,
            disarm: bool,
        },
    }

    fn begin_op_strategy() -> impl Strategy<Value = BeginOp> {
        prop_oneof![
            4 => (1u128..=2, 0usize..=2, 0u8..=2, any::<bool>()).prop_map(
                |(instance_idx, service_idx, req_variant, with_guard)| BeginOp::Admit {
                    instance_idx,
                    service_idx,
                    req_variant,
                    with_guard,
                },
            ),
            2 => (any::<usize>(), 0u64..=1).prop_map(|(slot, stale_offset)| BeginOp::MarkValidated {
                slot,
                stale_offset,
            }),
            2 => (any::<usize>(), 0u64..=1, any::<bool>()).prop_map(
                |(slot, stale_offset, ok)| BeginOp::Finish {
                    slot,
                    stale_offset,
                    ok,
                },
            ),
            2 => (any::<usize>(), any::<bool>()).prop_map(|(guard_idx, disarm)| BeginOp::DropGuard {
                guard_idx,
                disarm,
            }),
        ]
    }

    #[derive(Clone)]
    struct TrackedOwner {
        key: ServiceKey,
        id: u64,
        request: PublisherBeginRequest,
        validated: bool,
    }

    proptest! {
        #[test]
        fn prop_begin_operations_coalescing_fencing_and_capacity(
            max_operations in 1usize..=4,
            ops in prop::collection::vec(begin_op_strategy(), 1..40),
        ) {
            let operations = PublisherBeginOperations::with_max_operations(max_operations);
            let mut active: Vec<TrackedOwner> = Vec::new();
            let mut guards: Vec<(ServiceKey, u64, PublisherBeginOwnerAdmissionGuard)> = Vec::new();

            for op in ops {
                match op {
                    BeginOp::Admit {
                        instance_idx,
                        service_idx,
                        req_variant,
                        with_guard,
                    } => {
                        let instance = test_instance_id(instance_idx);
                        let key = ServiceKey::new(instance, format!("svc-{service_idx}"));
                        let request = test_request(req_variant);
                        let existing_same_key = active.iter().find(|entry| entry.key == key);
                        let unvalidated_same_instance = active
                            .iter()
                            .find(|entry| entry.key.instance() == instance && !entry.validated);

                        match operations.admit(&key, request.clone()) {
                            Ok(PublisherBeginAdmission::Owner { id, .. }) => {
                                prop_assert!(existing_same_key.is_none());
                                prop_assert!(unvalidated_same_instance.is_none());
                                prop_assert!(active.len() < max_operations);
                                prop_assert!(operations.is_current(&key, id));
                                active.push(TrackedOwner {
                                    key: key.clone(),
                                    id,
                                    request,
                                    validated: false,
                                });
                                if with_guard {
                                    guards.push((
                                        key,
                                        id,
                                        PublisherBeginOwnerAdmissionGuard::new(
                                            operations.clone(),
                                            active.last().unwrap().key.clone(),
                                            id,
                                        ),
                                    ));
                                }
                            }
                            Ok(PublisherBeginAdmission::Joined(_)) => {
                                let same = existing_same_key.expect("Joined requires existing owner");
                                prop_assert_eq!(&same.request, &request);
                            }
                            Err(err) => {
                                let conflict = existing_same_key
                                    .is_some_and(|e| e.request != request)
                                    || unvalidated_same_instance.is_some();
                                let full = existing_same_key.is_none()
                                    && unvalidated_same_instance.is_none()
                                    && active.len() >= max_operations;
                                prop_assert!(conflict || full);
                                if conflict {
                                    prop_assert_eq!(
                                        err.code(),
                                        publisher_protocol::StableErrorCode::AcquisitionInProgress
                                    );
                                } else {
                                    prop_assert_eq!(
                                        err.code(),
                                        publisher_protocol::StableErrorCode::Internal
                                    );
                                }
                            }
                        }
                    }
                    BeginOp::MarkValidated { slot, stale_offset } => {
                        if !active.is_empty() {
                            let idx = slot % active.len();
                            let entry = &mut active[idx];
                            let target_id = entry.id.saturating_add(stale_offset);
                            let ok = operations.mark_validated(&entry.key, target_id);
                            prop_assert_eq!(ok, stale_offset == 0);
                            if stale_offset == 0 {
                                entry.validated = true;
                            }
                        }
                    }
                    BeginOp::Finish {
                        slot,
                        stale_offset,
                        ok,
                    } => {
                        if !active.is_empty() {
                            let idx = slot % active.len();
                            let key = active[idx].key.clone();
                            let id = active[idx].id;
                            let target_id = id.saturating_add(stale_offset);
                            let completion = if ok {
                                Err(publisher_protocol::ProtocolError::new(
                                    publisher_protocol::StableErrorCode::OperationCanceled,
                                    "finished test ok-err",
                                    None,
                                ))
                            } else {
                                Err(publisher_protocol::ProtocolError::new(
                                    publisher_protocol::StableErrorCode::Internal,
                                    "finished test err",
                                    None,
                                ))
                            };
                            operations.finish(&key, target_id, completion);
                            if stale_offset == 0 {
                                prop_assert!(!operations.is_current(&key, id));
                                active.swap_remove(idx);
                            } else {
                                prop_assert!(operations.is_current(&key, id));
                            }
                        }
                    }
                    BeginOp::DropGuard { guard_idx, disarm } => {
                        if !guards.is_empty() {
                            let idx = guard_idx % guards.len();
                            let (key, id, guard) = guards.swap_remove(idx);
                            if disarm {
                                guard.disarm();
                            } else {
                                drop(guard);
                                active.retain(|entry| !(entry.key == key && entry.id == id));
                                prop_assert!(!operations.is_current(&key, id));
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn prop_published_state_guidance_and_error_classification() {
        let states = [
            PublicationState::WaitingForPublisher,
            PublicationState::CheckingEndpoint,
            PublicationState::EndpointUnhealthy,
            PublicationState::Ready,
            PublicationState::RoutePaused,
            PublicationState::InstanceMissing,
        ];
        for state in states {
            let (returned, explanation, next_step) =
                PublisherRuntime::published_state_guidance(state);
            assert_eq!(returned, state);
            assert!(!explanation.is_empty());
            if state == PublicationState::Ready {
                assert!(next_step.is_none());
            } else {
                assert!(next_step.is_some_and(|step| !step.is_empty()));
            }
        }

        proptest!(|(i1 in 1u128..=4, i2 in 1u128..=4)| {
            let domain: DomainName = "svc.example.localhost".parse().unwrap();
            let id1 = test_instance_id(i1);
            let id2 = test_instance_id(i2);

            let protocol_err = publisher_protocol::ProtocolError::new(
                publisher_protocol::StableErrorCode::PreparationTimedOut,
                "timed out",
                None,
            );
            let mapped_proto =
                PublisherRuntime::config_admission_error(&anyhow::Error::new(protocol_err.clone()));
            prop_assert_eq!(mapped_proto, protocol_err);

            let mapped_hosts =
                PublisherRuntime::config_admission_error(&anyhow::Error::new(CompleteHostSetSyncFailure));
            prop_assert_eq!(
                mapped_hosts.code(),
                publisher_protocol::StableErrorCode::HostsSyncFailed
            );

            let conflict = DomainError::Conflict {
                domain: DomainPattern::Exact(domain),
                existing: Box::new(DomainTarget::Service {
                    project_instance_id: id1,
                    service_name: Some("p1:web".to_owned()),
                    primary: true,
                }),
                requested: Box::new(DomainTarget::Service {
                    project_instance_id: id2,
                    service_name: Some("p2:web".to_owned()),
                    primary: true,
                }),
            };
            let mapped_conflict = PublisherRuntime::config_admission_error(&anyhow::Error::new(conflict));
            let expected_code = if i1 != i2 {
                publisher_protocol::StableErrorCode::DomainConflict
            } else {
                publisher_protocol::StableErrorCode::Internal
            };
            prop_assert_eq!(mapped_conflict.code(), expected_code);

            let mapped_generic =
                PublisherRuntime::config_admission_error(&anyhow::anyhow!("unexpected failure"));
            prop_assert_eq!(
                mapped_generic.code(),
                publisher_protocol::StableErrorCode::Internal
            );
        });
    }
}
