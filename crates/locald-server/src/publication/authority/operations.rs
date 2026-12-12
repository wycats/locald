//! Publisher protocol operations: candidate preparation, acquisition, renewal, rebind, readiness, release, and routing.

#[cfg(test)]
use super::WaitReadyCaptureHook;
use super::{
    Arc, AttemptState, BeginAcquisitionAttempt, BeginCandidatePreparation, BeginRebind,
    BeginRebindCandidate, LeaseGrant, PreparationCompletion, PublicationRegistryError,
    PublicationState, PublishedHttpHealthPolicy, PublishedRouteSelection,
    PublishedServiceDeclaration, PublisherAuthority, PublisherCandidateAcquisitionPreparation,
    PublisherCandidatePreparationPermit, PublisherPreparationDeadline, PublisherPreparationWaiter,
    PublisherPrincipal, RetainedListenerCapability, RetainedRouteGuard, SemanticOrigin, ServiceKey,
    TerminalAttemptFailure, protocol, watch,
};

impl PublisherAuthority {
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
            state,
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
            state,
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
            state,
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

    pub(in crate::publication) fn rebind_result(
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
            state,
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
    pub(in crate::publication) fn set_wait_ready_capture_hook(&self, hook: WaitReadyCaptureHook) {
        *self
            .inner
            .wait_ready_capture_hook
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(hook);
    }

    #[cfg(test)]
    pub(in crate::publication) async fn wait_at_wait_ready_capture_hook(&self) {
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

    pub(in crate::publication) fn public_route(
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
}
