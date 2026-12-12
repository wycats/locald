//! Live publication lease handle and background supervisor driver.

use super::ProjectPublisher;
use super::error::{
    ClientError, Reacquisition, ReacquisitionReason, WaitOutcome, authority_loss_reason,
};
use super::typestate::{
    PreparedRebind, RebindInstalledOrigin, RebindReplacementAuthority, TerminalPreparedRebind,
};
use crate::backend::{DeliveryCertainty, TransportFailure};
use crate::clock::{ClockError, RenewalSchedule, SuspendInstant};
use crate::supervisor::{
    LeaseSnapshot, LeaseState, SupervisorCallError, SupervisorDriver, SupervisorHandle,
    SupervisorShared,
};
use locald_publisher_protocol::{
    BeginRebindArguments, BeginRebindResult, BindingRevision, LeaseHandle, PublisherRequest,
    RebindArguments, RebindResult, ReleaseArguments, ReleaseResult, RenewArguments, RenewResult,
    SemanticOrigin, ServiceName, StableErrorCode, WaitReadyArguments, WaitReadyResult,
};
use std::fmt;
use std::net::TcpListener;
use std::os::fd::AsFd as _;
use std::sync::Arc;
use std::time::Duration;

/// Cloneable handle to one client-supervised publication lease.
///
/// Clones share one supervisor and one release sequence. Dropping the final
/// clone is nonblocking and signals a best-effort exact-handle release.
#[derive(Clone)]
pub struct Lease {
    pub(super) project: ProjectPublisher,
    pub(super) service_name: ServiceName,
    pub(super) supervisor: SupervisorHandle,
}

impl fmt::Debug for Lease {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Lease")
            .field("service_name", &self.service_name)
            .field("snapshot", &self.snapshot())
            .finish_non_exhaustive()
    }
}

impl Lease {
    /// Observe the latest authenticated, redacted lease state.
    #[must_use]
    pub fn snapshot(&self) -> LeaseSnapshot {
        self.supervisor.snapshot()
    }

    /// Wait for a local snapshot transition without performing publisher IPC.
    #[must_use]
    pub fn wait_for_change(&self, after_sequence: u64, timeout: Duration) -> LeaseSnapshot {
        self.supervisor.wait_for_change(after_sequence, timeout)
    }

    /// Ask the supervisor thread to begin a candidate rebind. Renewal and wake
    /// ordering remain owned by that thread while this synchronous call waits.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError`] when lease authority is inactive or the
    /// serialized begin-rebind exchange fails.
    pub fn prepare_rebind(&self) -> Result<PreparedRebind, ClientError> {
        self.supervisor
            .begin_rebind(None)
            .map_err(|error| self.map_supervisor_error(error))
    }

    pub(super) fn replace_terminal_rebind(
        &self,
        terminal: TerminalPreparedRebind,
    ) -> Result<PreparedRebind, ClientError> {
        let PreparedRebind {
            lease_handle,
            expected_binding_revision,
            attempt_handle,
            ..
        } = terminal.prepared;
        self.supervisor
            .begin_rebind(Some(RebindReplacementAuthority {
                lease_handle,
                expected_binding_revision,
                attempt_handle,
            }))
            .map_err(|error| self.map_supervisor_error(error))
    }

    /// Consume an origin-confirmed candidate and ask the supervisor to install
    /// its duplicated listener capability.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError`] when the listener cannot be duplicated, the
    /// candidate is stale, or the serialized rebind fails.
    pub fn rebind(
        &self,
        candidate: RebindInstalledOrigin,
        listener: &TcpListener,
    ) -> Result<(), ClientError> {
        let retained_listener = listener
            .try_clone()
            .map_err(|error| ClientError::ListenerClone(error.to_string()))?;
        self.supervisor
            .rebind(candidate, retained_listener)
            .map_err(|error| self.map_supervisor_error(error))
    }

    /// Wait for the exact captured binding on a separate transport exchange.
    /// A server-side 30-second wait therefore cannot block renewal, rebind, or
    /// release work on the lease-supervisor thread.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError`] when authority is inactive or uncertain, the
    /// authenticated wait fails, or its response mismatches the captured bind.
    pub fn wait_ready(&self) -> Result<WaitOutcome, ClientError> {
        // A queued wake or due deadline is handled before this barrier, so a
        // stable-origin wait cannot overtake required maintenance. The long
        // readiness exchange itself still runs on the caller's thread.
        self.supervisor
            .synchronize()
            .map_err(|error| self.map_supervisor_error(error))?;
        let Some(authority) = self.supervisor.wait_authority() else {
            return self.current_authority_error();
        };
        let response = self.project.exchange::<WaitReadyResult>(
            PublisherRequest::WaitReady(WaitReadyArguments {
                lease_handle: authority.lease_handle,
                expected_binding_revision: authority.binding_revision,
            }),
            None,
            Some(authority.schedule),
        );
        match response {
            Ok(response) => {
                if response.value.binding_revision != authority.binding_revision
                    || response.value.origin != authority.origin
                {
                    return Err(ClientError::WaitAuthorityMismatch);
                }
                if self.supervisor.ready(authority.binding_revision) {
                    return Ok(WaitOutcome::Ready(response.value));
                }
                match self.supervisor.state() {
                    LeaseState::Active => Ok(WaitOutcome::BindingReplaced),
                    LeaseState::ReacquisitionRequired(reason) => self
                        .build_reacquisition(reason)
                        .map(WaitOutcome::ReacquisitionRequired),
                    LeaseState::AuthorityUncertain => Err(ClientError::AuthorityUncertain),
                    LeaseState::Released => Err(ClientError::LeaseInactive),
                }
            }
            Err(ClientError::Protocol(error)) if error.code() == StableErrorCode::WaitTimedOut => {
                Ok(WaitOutcome::TimedOut)
            }
            Err(ClientError::Protocol(error))
                if error.code() == StableErrorCode::BindingReplaced =>
            {
                Ok(WaitOutcome::BindingReplaced)
            }
            Err(error) => {
                if let Some(reason) = authority_loss_reason(&error) {
                    self.supervisor.invalidate(reason);
                    return match self.supervisor.state() {
                        LeaseState::ReacquisitionRequired(current_reason) => self
                            .build_reacquisition(current_reason)
                            .map(WaitOutcome::ReacquisitionRequired),
                        LeaseState::AuthorityUncertain => Err(ClientError::AuthorityUncertain),
                        LeaseState::Released => Err(ClientError::LeaseInactive),
                        LeaseState::Active => Err(error),
                    };
                }
                Err(error)
            }
        }
    }

    /// Explicitly release this lease. The call is bounded even if a backend
    /// violates its own exchange deadline; lease expiry remains the final
    /// correctness boundary after an ambiguous outcome.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError`] when release cannot converge within the local
    /// bound or another clone already initiated release.
    pub fn release(self) -> Result<(), ClientError> {
        self.supervisor
            .release()
            .map_err(|error| self.map_supervisor_error(error))
    }

    /// Recover the retained inputs needed for a fresh typed acquisition after
    /// an observed authority-loss transition.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError`] when the retained listener cannot be cloned.
    pub fn reacquisition(&self) -> Result<Option<Reacquisition>, ClientError> {
        match self.supervisor.state() {
            LeaseState::ReacquisitionRequired(reason) => self.build_reacquisition(reason).map(Some),
            _ => Ok(None),
        }
    }

    fn build_reacquisition(
        &self,
        reason: ReacquisitionReason,
    ) -> Result<Reacquisition, ClientError> {
        let listener = self
            .supervisor
            .clone_listener()
            .map_err(|error| ClientError::ListenerClone(error.to_string()))?;
        Ok(Reacquisition {
            reason,
            project_locator: self.project.project_locator.clone(),
            expected_project_instance_id: self.project.project_instance_id,
            service_name: self.service_name.clone(),
            listener,
        })
    }

    fn reacquisition_error(&self, reason: ReacquisitionReason) -> ClientError {
        match self.build_reacquisition(reason) {
            Ok(reacquisition) => ClientError::ReacquisitionRequired(reacquisition),
            Err(error) => error,
        }
    }

    fn current_authority_error_value(&self) -> ClientError {
        match self.supervisor.state() {
            LeaseState::ReacquisitionRequired(reason) => self.reacquisition_error(reason),
            LeaseState::AuthorityUncertain => ClientError::AuthorityUncertain,
            LeaseState::Released => ClientError::LeaseInactive,
            LeaseState::Active => ClientError::SupervisorStopped,
        }
    }

    fn current_authority_error<T>(&self) -> Result<T, ClientError> {
        Err(self.current_authority_error_value())
    }

    fn map_supervisor_error(&self, error: SupervisorCallError) -> ClientError {
        match error {
            SupervisorCallError::Operation(error) => error,
            SupervisorCallError::Reacquisition(reason) => self.reacquisition_error(reason),
            SupervisorCallError::Timeout => ClientError::SupervisorTimeout,
            SupervisorCallError::ReleaseAlreadyRequested => ClientError::ReleaseAlreadyRequested,
            SupervisorCallError::Stopped => self.current_authority_error_value(),
        }
    }
}

#[derive(Debug)]
pub(super) struct LeaseDriver {
    pub(super) project: ProjectPublisher,
    pub(super) lease_handle: LeaseHandle,
    pub(super) binding_revision: BindingRevision,
    pub(super) origin: SemanticOrigin,
    pub(super) schedule: RenewalSchedule,
    pub(super) renewal_retry_not_before: Option<SuspendInstant>,
    pub(super) listener: TcpListener,
    pub(super) shared: Arc<SupervisorShared>,
}

impl LeaseDriver {
    fn defer_definitive_renewal_retry(&mut self) -> Result<(), ClientError> {
        let now = self.project.inner.now().map_err(ClientError::Clock)?;
        // Both a definitively unsent exchange and WakeBarrierPending prove that
        // this request did not mutate daemon authority. Reuse the bounded
        // pre-expiry retry schedule without replacing the original expiry.
        self.renewal_retry_not_before = self.schedule.unsent_retry_not_before(now);
        if self.renewal_retry_not_before.is_none() {
            return Err(ClientError::LeaseExpired);
        }
        Ok(())
    }
}

impl SupervisorDriver for LeaseDriver {
    fn renewal_wait(&self) -> Result<Duration, ClientError> {
        let now = self.project.inner.now().map_err(ClientError::Clock)?;
        if self.schedule.expired(now) {
            return Err(ClientError::LeaseExpired);
        }
        if let Some(retry_not_before) = self.renewal_retry_not_before {
            return Ok(retry_not_before
                .as_duration()
                .saturating_sub(now.as_duration()));
        }
        self.schedule.renew_in(now).map_err(ClientError::Clock)
    }

    #[allow(
        clippy::significant_drop_tightening,
        reason = "the response guard must fence live epoch activation through the complete renewal commit"
    )]
    fn renew(&mut self) -> Result<(), ClientError> {
        let now = self.project.inner.now().map_err(ClientError::Clock)?;
        if self.schedule.expired(now) {
            return Err(ClientError::LeaseExpired);
        }
        let project = self.project.clone();
        let response = project.exchange::<RenewResult>(
            PublisherRequest::Renew(RenewArguments {
                lease_handle: self.lease_handle.clone(),
            }),
            None,
            Some(self.schedule),
        );
        let response = match response {
            Ok(response) => response,
            Err(
                error @ ClientError::Transport(TransportFailure {
                    certainty: DeliveryCertainty::NotSent,
                    ..
                }),
            ) => {
                self.defer_definitive_renewal_retry()?;
                return Err(error);
            }
            Err(error) => {
                if matches!(
                    &error,
                    ClientError::Protocol(protocol_error)
                        if protocol_error.code() == StableErrorCode::WakeBarrierPending
                ) {
                    self.defer_definitive_renewal_retry()?;
                }
                return Err(error);
            }
        };
        let timing = response
            .timing
            .ok_or(ClientError::Clock(ClockError::Unavailable))?;
        let response_received = timing.response_received.map_err(ClientError::Clock)?;
        if response.value.binding_revision() != self.binding_revision {
            return Err(ClientError::BindingRevisionChanged);
        }
        let schedule = RenewalSchedule::from_response(
            timing.request_started,
            response.value.renew_after_ms(),
            response.value.expires_in_ms(),
        )
        .map_err(ClientError::Clock)?;
        if schedule.expired(response_received) {
            return Err(ClientError::LeaseExpired);
        }
        if !self.shared.renew(
            response.value.binding_revision(),
            response.value.publication_state(),
            schedule,
        ) {
            return Err(ClientError::LeaseInactive);
        }
        self.schedule = schedule;
        self.renewal_retry_not_before = None;
        Ok(())
    }

    fn begin_rebind(
        &mut self,
        replacement: Option<RebindReplacementAuthority>,
    ) -> Result<PreparedRebind, ClientError> {
        let replace_terminal_attempt = match replacement {
            Some(replacement) => {
                let same_lease = replacement.lease_handle == self.lease_handle;
                let same_revision = replacement.expected_binding_revision == self.binding_revision;
                if !same_lease || !same_revision {
                    return Err(ClientError::RebindAuthorityMismatch);
                }
                Some(replacement.attempt_handle)
            }
            None => None,
        };
        let response = self.project.exchange::<BeginRebindResult>(
            PublisherRequest::BeginRebind(BeginRebindArguments {
                lease_handle: self.lease_handle.clone(),
                expected_binding_revision: self.binding_revision,
                replace_terminal_attempt_handle: replace_terminal_attempt,
            }),
            None,
            Some(self.schedule),
        )?;
        if response.value.origin() != &self.origin {
            return Err(ClientError::RebindResultMismatch);
        }
        Ok(PreparedRebind {
            lease_handle: self.lease_handle.clone(),
            expected_binding_revision: self.binding_revision,
            attempt_handle: response.value.rebind_attempt_handle().clone(),
            origin: response.value.origin().clone(),
            attempt_state: response.value.attempt_state(),
        })
    }

    #[allow(
        clippy::significant_drop_tightening,
        reason = "the response guard must fence live epoch activation through the complete rebind commit"
    )]
    fn rebind(
        &mut self,
        candidate: RebindInstalledOrigin,
        listener: TcpListener,
    ) -> Result<(), ClientError> {
        if candidate.prepared.lease_handle != self.lease_handle
            || candidate.prepared.expected_binding_revision != self.binding_revision
        {
            return Err(ClientError::RebindAuthorityMismatch);
        }
        let attempt_handle = candidate.prepared.attempt_handle;
        let candidate_origin = candidate.prepared.origin;
        let observed_listener = listener
            .try_clone()
            .map_err(|error| ClientError::ListenerClone(error.to_string()))?;
        let response = self.project.exchange::<RebindResult>(
            PublisherRequest::Rebind(RebindArguments {
                rebind_attempt_handle: attempt_handle,
                acknowledged_origin: candidate_origin.clone(),
            }),
            Some(listener.as_fd()),
            Some(self.schedule),
        )?;
        let timing = response
            .timing
            .ok_or(ClientError::Clock(ClockError::Unavailable))?;
        let response_received = timing.response_received.map_err(ClientError::Clock)?;
        if response.value.lease_handle() != &self.lease_handle
            || response.value.origin() != &candidate_origin
            || response.value.binding_revision().get() <= self.binding_revision.get()
        {
            return Err(ClientError::RebindResultMismatch);
        }
        let schedule = RenewalSchedule::from_response(
            timing.request_started,
            response.value.renew_after_ms(),
            response.value.expires_in_ms(),
        )
        .map_err(ClientError::Clock)?;
        if schedule.expired(response_received) {
            return Err(ClientError::LeaseExpired);
        }
        if !self.shared.rebind(
            self.lease_handle.clone(),
            response.value.binding_revision(),
            response.value.origin().clone(),
            response.value.publication_state(),
            schedule,
            observed_listener,
        ) {
            return Err(ClientError::LeaseInactive);
        }
        self.binding_revision = response.value.binding_revision();
        self.origin = response.value.origin().clone();
        self.schedule = schedule;
        self.renewal_retry_not_before = None;
        self.listener = listener;
        Ok(())
    }

    #[allow(
        clippy::significant_drop_tightening,
        reason = "the response guard must fence live epoch activation through definitive release validation"
    )]
    fn release(&mut self) -> Result<(), ClientError> {
        let response = self.project.exchange::<ReleaseResult>(
            PublisherRequest::Release(ReleaseArguments {
                lease_handle: self.lease_handle.clone(),
            }),
            None,
            None,
        );
        let _response = match response {
            Ok(response) => response,
            Err(ClientError::Protocol(error)) if error.code() == StableErrorCode::LeaseLost => {
                // An ambiguous first release followed by definitive lease loss
                // proves the exact authority is gone and converges to closure.
                return Ok(());
            }
            Err(error) => return Err(error),
        };
        Ok(())
    }
}
