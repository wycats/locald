//! Client errors, wait outcomes, and authority-loss reacquisition state.

use super::{PreparedPublication, PublisherClient};
use crate::backend::{BackendError, DeliveryCertainty, TransportFailure};
use crate::clock::ClockError;
use crate::installation::InstalledPublisher;
use crate::wake::WakeError;
use locald_publisher_protocol::{
    AbsolutePath, FrameError, ProjectInstanceId, ProtocolError, ServiceName, StableErrorCode,
    WaitReadyResult,
};
use std::fmt;
use std::net::TcpListener;
use thiserror::Error;

/// Authority-scoped readiness result.
#[derive(Debug)]
pub enum WaitOutcome {
    /// Exact binding route authorization was observed.
    Ready(WaitReadyResult),
    /// The observational server-side wait reached its fixed bound.
    TimedOut,
    /// The captured binding was replaced before readiness was observed.
    BindingReplaced,
    /// Current lease authority was lost and fresh installation is required.
    ReacquisitionRequired(Reacquisition),
}

/// Why a live client state requires fresh preparation and origin installation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReacquisitionReason {
    /// The daemon restarted and selected a new random epoch.
    DaemonEpochChanged,
    /// This exact lease expired or was retired.
    LeaseLost,
}

/// Retained identity, service, and listener needed for explicit reacquisition.
pub struct Reacquisition {
    /// Exact reason fresh authority is required.
    pub reason: ReacquisitionReason,
    pub(super) project_locator: AbsolutePath,
    pub(super) expected_project_instance_id: ProjectInstanceId,
    pub(super) service_name: ServiceName,
    pub(super) listener: TcpListener,
}

impl fmt::Debug for Reacquisition {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Reacquisition")
            .field("reason", &self.reason)
            .field("project_locator", &self.project_locator)
            .field(
                "expected_project_instance_id",
                &self.expected_project_instance_id,
            )
            .field("service_name", &self.service_name)
            .field("listener", &"<retained listener>")
            .finish()
    }
}

impl Reacquisition {
    /// Resolve the same physical instance afresh and prepare a new attempt.
    /// The listener is returned separately so origin installation remains a
    /// required typed step before acquisition.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError`] when project resolution fails, resolves another
    /// instance, or fresh acquisition preparation fails.
    pub fn prepare(
        self,
        client: &PublisherClient,
        installation: &InstalledPublisher,
    ) -> Result<(PreparedPublication, TcpListener), ClientError> {
        let project = client.for_project(installation, self.project_locator)?;
        if project.project_instance_id != self.expected_project_instance_id {
            return Err(ClientError::ProjectInstanceMismatch {
                expected: self.expected_project_instance_id,
                actual: project.project_instance_id,
            });
        }
        let prepared = project.prepare(self.service_name)?;
        Ok((prepared, self.listener))
    }
}

pub(crate) fn authority_loss_reason(error: &ClientError) -> Option<ReacquisitionReason> {
    match error {
        ClientError::DaemonEpochChanged => Some(ReacquisitionReason::DaemonEpochChanged),
        ClientError::Protocol(error) if error.code() == StableErrorCode::DaemonEpochChanged => {
            Some(ReacquisitionReason::DaemonEpochChanged)
        }
        ClientError::Protocol(error) if error.code() == StableErrorCode::LeaseLost => {
            Some(ReacquisitionReason::LeaseLost)
        }
        ClientError::LeaseExpired => Some(ReacquisitionReason::LeaseLost),
        _ => None,
    }
}

pub(crate) fn mutation_outcome_is_uncertain(error: &ClientError) -> bool {
    match error {
        ClientError::Transport(failure) => failure.certainty != DeliveryCertainty::NotSent,
        ClientError::Protocol(_)
        | ClientError::ListenerClone(_)
        | ClientError::RebindAuthorityMismatch => false,
        _ => true,
    }
}

pub(super) fn exact_replay_failure(
    first_certainty: DeliveryCertainty,
    second_failure: TransportFailure,
) -> TransportFailure {
    let certainty = if first_certainty == DeliveryCertainty::OutcomeUnknown
        || second_failure.certainty == DeliveryCertainty::OutcomeUnknown
    {
        DeliveryCertainty::OutcomeUnknown
    } else {
        second_failure.certainty
    };
    TransportFailure::new(certainty, second_failure.error)
}

/// Publisher-client failure that preserves stable protocol and transport errors.
#[derive(Debug, Error)]
pub enum ClientError {
    /// Authenticated discovery failed.
    #[error("publisher backend failed: {0}")]
    Backend(BackendError),
    /// Dedicated publisher transport failed with delivery certainty preserved.
    #[error("publisher transport failed: {0}")]
    Transport(TransportFailure),
    /// Strict frame encoding or decoding failed.
    #[error("publisher frame failed: {0}")]
    Frame(FrameError),
    /// The daemon returned a structured stable error.
    #[error("publisher operation failed: {0}")]
    Protocol(ProtocolError),
    /// Suspend-inclusive scheduling failed closed.
    #[error("publisher scheduling failed: {0}")]
    Clock(ClockError),
    /// Wake observation or supervisor startup failed.
    #[error("publisher wake supervision failed: {0}")]
    Wake(WakeError),
    /// Discovery state was structurally incompatible.
    #[error("publisher discovery is invalid: {0}")]
    InvalidDiscovery(String),
    /// A socket peer had the wrong UID.
    #[error("publisher peer UID {actual} does not match expected UID {expected}")]
    PeerUidMismatch {
        /// Effective UID required by this client session.
        expected: u32,
        /// Kernel-authenticated UID returned by the peer.
        actual: u32,
    },
    /// A response came from another daemon lifetime.
    #[error("publisher daemon epoch changed; reacquisition is required")]
    DaemonEpochChanged,
    /// Preparation resolved another physical instance.
    #[error("publisher project resolved as {actual}, expected {expected}")]
    ProjectInstanceMismatch {
        /// Daemon-observed physical identity retained by the workflow.
        expected: ProjectInstanceId,
        /// Identity returned by the latest project resolution.
        actual: ProjectInstanceId,
    },
    /// Operation/prelude and supplied descriptor disagreed locally.
    #[error("publisher listener descriptor does not match the operation")]
    ListenerDescriptorMismatch,
    /// The listener could not be duplicated without consuming the caller's copy.
    #[error("cannot duplicate publisher listener: {0}")]
    ListenerClone(String),
    /// Acquire returned an origin other than acknowledged authority.
    #[error("publisher origin changed during acquisition")]
    OriginChanged,
    /// Renew unexpectedly changed the binding revision.
    #[error("publisher renewal changed the binding revision")]
    BindingRevisionChanged,
    /// The local lease object no longer carries usable authority.
    #[error("publisher lease is inactive")]
    LeaseInactive,
    /// The conservative client-side lease expiry bound elapsed.
    #[error("publisher lease expired before authority could be refreshed")]
    LeaseExpired,
    /// A rebind candidate does not match the lease's current fences.
    #[error("publisher rebind authority no longer matches the lease")]
    RebindAuthorityMismatch,
    /// A successful rebind-phase response did not describe valid authority.
    #[error("publisher returned invalid rebind authority; lease authority is uncertain")]
    RebindResultMismatch,
    /// Readiness response did not match the exact awaited binding.
    #[error("publisher readiness response did not match awaited authority")]
    WaitAuthorityMismatch,
    /// A synchronous supervisor command exceeded its local bound.
    #[error("publisher lease supervisor command timed out")]
    SupervisorTimeout,
    /// The supervisor stopped without recording a terminal state.
    #[error("publisher lease supervisor stopped unexpectedly")]
    SupervisorStopped,
    /// A mutation may have committed but its authenticated outcome is unknown.
    #[error("publisher lease authority is uncertain")]
    AuthorityUncertain,
    /// Another clone already initiated the one release sequence.
    #[error("publisher lease release was already requested")]
    ReleaseAlreadyRequested,
    /// A live handle was invalidated and fresh typed acquisition is required.
    #[error("publisher authority was lost; reacquisition is required")]
    ReacquisitionRequired(Reacquisition),
}
