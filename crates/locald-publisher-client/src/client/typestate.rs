//! Typestate wrappers for staged origin installation during acquisition and rebind.

use super::ProjectPublisher;
use super::error::ClientError;
use super::lease::{Lease, LeaseDriver};
use crate::clock::{ClockError, RenewalSchedule};
use crate::supervisor::{LeaseSnapshot, PendingSupervisor, SupervisorHandle, SupervisorShared};
use locald_publisher_protocol::{
    AcquireArguments, AcquireResult, AcquisitionAttemptHandle, AttemptState, BindingRevision,
    LeaseHandle, PublisherRequest, RebindAttemptHandle, SemanticOrigin, ServiceName,
};
use std::fmt;
use std::net::TcpListener;
use std::os::fd::AsFd as _;
use std::sync::Arc;

/// Acquisition attempt plus the daemon-derived origin not yet acknowledged.
pub struct PreparedPublication {
    pub(super) project: ProjectPublisher,
    pub(super) service_name: ServiceName,
    pub(super) attempt_handle: AcquisitionAttemptHandle,
    pub(super) origin: SemanticOrigin,
    pub(super) attempt_state: AttemptState,
}

impl fmt::Debug for PreparedPublication {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PreparedPublication")
            .field("service_name", &self.service_name)
            .field("origin", &self.origin)
            .field("attempt_state", &self.attempt_state)
            .finish_non_exhaustive()
    }
}

impl PreparedPublication {
    /// Exact origin that the caller must install before acquisition.
    #[must_use]
    pub const fn origin(&self) -> &SemanticOrigin {
        &self.origin
    }

    /// Server-observed execution state for this exact attempt.
    #[must_use]
    pub const fn attempt_state(&self) -> AttemptState {
        self.attempt_state
    }

    /// Enter the consuming terminal typestate without discarding exact replay
    /// authority. Non-terminal preparation is returned unchanged.
    ///
    /// # Errors
    ///
    /// Returns the unchanged preparation when its attempt is not terminal.
    #[allow(
        clippy::result_large_err,
        reason = "the error intentionally returns the unchanged authority typestate"
    )]
    pub fn into_terminal(self) -> Result<TerminalPreparedPublication, Self> {
        if self.attempt_state == AttemptState::Terminal {
            Ok(TerminalPreparedPublication { prepared: self })
        } else {
            Err(self)
        }
    }

    /// Confirm caller-performed installation of the exact daemon-derived origin.
    ///
    /// # Errors
    ///
    /// Returns [`OriginInstallError`] with the unchanged state when the
    /// installed origin differs from daemon authority.
    #[allow(
        clippy::result_large_err,
        reason = "the error intentionally returns the unchanged authority typestate"
    )]
    pub fn confirm_origin_installed(
        self,
        installed_origin: &SemanticOrigin,
    ) -> Result<InstalledOrigin, OriginInstallError<Self>> {
        if installed_origin != &self.origin {
            return Err(OriginInstallError { state: self });
        }
        Ok(InstalledOrigin { prepared: self })
    }
}

/// A terminal acquisition attempt that may be replayed exactly or explicitly
/// replaced without exposing its opaque server handle.
pub struct TerminalPreparedPublication {
    prepared: PreparedPublication,
}

impl fmt::Debug for TerminalPreparedPublication {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("TerminalPreparedPublication")
            .field("origin", &self.prepared.origin)
            .finish_non_exhaustive()
    }
}

impl TerminalPreparedPublication {
    /// Exact origin installed by the terminal request.
    #[must_use]
    pub const fn origin(&self) -> &SemanticOrigin {
        self.prepared.origin()
    }

    /// Confirm the origin and preserve the terminal handle for exact acquire
    /// replay with the same listener identity.
    ///
    /// # Errors
    ///
    /// Returns [`OriginInstallError`] with the unchanged terminal state when
    /// the installed origin differs from daemon authority.
    #[allow(
        clippy::result_large_err,
        reason = "the error intentionally returns the unchanged authority typestate"
    )]
    pub fn confirm_origin_installed(
        self,
        installed_origin: &SemanticOrigin,
    ) -> Result<InstalledOrigin, OriginInstallError<Self>> {
        if installed_origin != &self.prepared.origin {
            return Err(OriginInstallError { state: self });
        }
        Ok(InstalledOrigin {
            prepared: self.prepared,
        })
    }

    /// Explicitly replace this exact terminal attempt. The consumed handle is
    /// named internally in the compare-and-swap begin request.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError`] when the compare-and-swap begin exchange fails.
    pub fn replace(self) -> Result<PreparedPublication, ClientError> {
        let PreparedPublication {
            project,
            service_name,
            attempt_handle,
            ..
        } = self.prepared;
        project.prepare_with_replacement(service_name, Some(attempt_handle))
    }
}

/// Preparation after the caller explicitly installed the exact origin.
pub struct InstalledOrigin {
    prepared: PreparedPublication,
}

impl fmt::Debug for InstalledOrigin {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("InstalledOrigin")
            .field("service_name", &self.prepared.service_name)
            .field("origin", &self.prepared.origin)
            .finish_non_exhaustive()
    }
}

impl InstalledOrigin {
    /// Duplicate and transfer an already-bound listener, then start the
    /// client-owned lease supervisor. This consumes the installed-origin
    /// authority so one attempt cannot be driven by multiple caller paths.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError`] when listener duplication, acquisition,
    /// response validation, timing, wake registration, or supervisor startup
    /// fails.
    pub fn acquire(self, listener: &TcpListener) -> Result<Lease, ClientError> {
        let pending = PendingSupervisor::register(
            &self.prepared.project.inner.session,
            self.prepared.project.wake_monitor.as_ref(),
        )
        .map_err(ClientError::Wake)?;
        let retained_listener = listener
            .try_clone()
            .map_err(|error| ClientError::ListenerClone(error.to_string()))?;
        let observed_listener = retained_listener
            .try_clone()
            .map_err(|error| ClientError::ListenerClone(error.to_string()))?;
        let response = self.prepared.project.exchange::<AcquireResult>(
            PublisherRequest::Acquire(AcquireArguments {
                acquisition_attempt_handle: self.prepared.attempt_handle.clone(),
                acknowledged_origin: self.prepared.origin.clone(),
            }),
            Some(retained_listener.as_fd()),
            None,
        )?;
        let lease_handle = response.value.lease_handle().clone();
        let start_result = (|| -> Result<SupervisorHandle, ClientError> {
            if response.value.origin() != &self.prepared.origin {
                return Err(ClientError::OriginChanged);
            }
            let timing = response
                .timing
                .as_ref()
                .ok_or(ClientError::Clock(ClockError::Unavailable))?;
            let response_received = timing.response_received.map_err(ClientError::Clock)?;
            let schedule = RenewalSchedule::from_response(
                timing.request_started,
                response.value.renew_after_ms(),
                response.value.expires_in_ms(),
            )
            .map_err(ClientError::Clock)?;
            if schedule.expired(response_received) {
                return Err(ClientError::LeaseExpired);
            }
            let shared = Arc::new(SupervisorShared::new(
                LeaseSnapshot::active(
                    response.value.binding_revision(),
                    response.value.origin().clone(),
                    response.value.publication_state(),
                ),
                lease_handle.clone(),
                schedule,
                observed_listener,
            ));
            let driver = LeaseDriver {
                project: self.prepared.project.clone(),
                lease_handle: lease_handle.clone(),
                binding_revision: response.value.binding_revision(),
                origin: response.value.origin().clone(),
                schedule,
                renewal_retry_not_before: None,
                listener: retained_listener,
                shared: Arc::clone(&shared),
            };
            // If thread creation fails after acquisition, there is no supervisor
            // to own cleanup; the error path below performs one bounded release.
            pending
                .start(
                    self.prepared.project.fence.clone(),
                    shared,
                    self.prepared.project.command_timeout(),
                    driver,
                )
                .map_err(ClientError::Wake)
        })();
        let supervisor = match start_result {
            Ok(supervisor) => supervisor,
            Err(error) => {
                drop(response);
                self.prepared.project.best_effort_release(lease_handle);
                return Err(error);
            }
        };
        Ok(Lease {
            project: self.prepared.project.clone(),
            service_name: self.prepared.service_name,
            supervisor,
        })
    }
}

/// Origin acknowledgement failed locally before any capability transfer.
pub struct OriginInstallError<S> {
    state: S,
}

impl<S> fmt::Debug for OriginInstallError<S> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("OriginInstallError")
            .finish_non_exhaustive()
    }
}

impl<S> OriginInstallError<S> {
    /// Recover the unchanged pre-acknowledgement state.
    #[must_use]
    pub fn into_state(self) -> S {
        self.state
    }
}

impl<S> fmt::Display for OriginInstallError<S> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("installed origin does not match the daemon-derived origin")
    }
}

impl<S> std::error::Error for OriginInstallError<S> {}

/// Rebind attempt before candidate-origin installation.
pub struct PreparedRebind {
    pub(super) lease_handle: LeaseHandle,
    pub(super) expected_binding_revision: BindingRevision,
    pub(super) attempt_handle: RebindAttemptHandle,
    pub(super) origin: SemanticOrigin,
    pub(super) attempt_state: AttemptState,
}

pub(crate) struct RebindReplacementAuthority {
    pub(super) lease_handle: LeaseHandle,
    pub(super) expected_binding_revision: BindingRevision,
    pub(super) attempt_handle: RebindAttemptHandle,
}

impl fmt::Debug for RebindReplacementAuthority {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RebindReplacementAuthority")
            .field("expected_binding_revision", &self.expected_binding_revision)
            .finish_non_exhaustive()
    }
}

impl fmt::Debug for PreparedRebind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PreparedRebind")
            .field("origin", &self.origin)
            .field("attempt_state", &self.attempt_state)
            .finish_non_exhaustive()
    }
}

impl PreparedRebind {
    /// Exact candidate origin that must be installed before capability transfer.
    #[must_use]
    pub const fn origin(&self) -> &SemanticOrigin {
        &self.origin
    }

    /// Server-observed execution state for this exact rebind attempt.
    #[must_use]
    pub const fn attempt_state(&self) -> AttemptState {
        self.attempt_state
    }

    /// Enter the consuming terminal typestate without discarding exact replay
    /// authority. Non-terminal preparation is returned unchanged.
    ///
    /// # Errors
    ///
    /// Returns the unchanged preparation when its attempt is not terminal.
    pub fn into_terminal(self) -> Result<TerminalPreparedRebind, Self> {
        if self.attempt_state == AttemptState::Terminal {
            Ok(TerminalPreparedRebind { prepared: self })
        } else {
            Err(self)
        }
    }

    /// Confirm caller-performed installation of the exact candidate origin.
    ///
    /// # Errors
    ///
    /// Returns [`OriginInstallError`] with the unchanged state when the
    /// installed origin differs from daemon authority.
    pub fn confirm_origin_installed(
        self,
        installed_origin: &SemanticOrigin,
    ) -> Result<RebindInstalledOrigin, OriginInstallError<Self>> {
        if installed_origin != &self.origin {
            return Err(OriginInstallError { state: self });
        }
        Ok(RebindInstalledOrigin { prepared: self })
    }
}

/// A terminal rebind attempt that may be replayed exactly or explicitly
/// replaced through its owning lease supervisor.
pub struct TerminalPreparedRebind {
    pub(super) prepared: PreparedRebind,
}

impl fmt::Debug for TerminalPreparedRebind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("TerminalPreparedRebind")
            .field("origin", &self.prepared.origin)
            .finish_non_exhaustive()
    }
}

impl TerminalPreparedRebind {
    /// Exact candidate origin carried by the terminal attempt.
    #[must_use]
    pub const fn origin(&self) -> &SemanticOrigin {
        self.prepared.origin()
    }

    /// Confirm origin installation and retain this terminal handle for exact
    /// rebind replay with the same listener identity.
    ///
    /// # Errors
    ///
    /// Returns [`OriginInstallError`] with the unchanged terminal state when
    /// the installed origin differs from daemon authority.
    pub fn confirm_origin_installed(
        self,
        installed_origin: &SemanticOrigin,
    ) -> Result<RebindInstalledOrigin, OriginInstallError<Self>> {
        if installed_origin != &self.prepared.origin {
            return Err(OriginInstallError { state: self });
        }
        Ok(RebindInstalledOrigin {
            prepared: self.prepared,
        })
    }

    /// Explicitly replace this exact terminal attempt on its owning lease.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError`] when the terminal authority is stale or the
    /// serialized compare-and-swap begin exchange fails.
    pub fn replace(self, lease: &Lease) -> Result<PreparedRebind, ClientError> {
        lease.replace_terminal_rebind(self)
    }
}

/// Rebind attempt whose exact candidate origin was installed by the caller.
pub struct RebindInstalledOrigin {
    pub(super) prepared: PreparedRebind,
}

impl fmt::Debug for RebindInstalledOrigin {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RebindInstalledOrigin")
            .field("origin", &self.prepared.origin)
            .finish_non_exhaustive()
    }
}
