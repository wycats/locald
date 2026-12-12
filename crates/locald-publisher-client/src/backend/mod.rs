//! Concrete authenticated Unix discovery and dedicated publisher transport backends.

mod discovery;
#[cfg(test)]
mod tests;
mod transport;
mod unix_io;

pub use discovery::UnixCommandSocketDiscovery;
pub use transport::UnixPublisherTransport;

use locald_publisher_protocol::{
    AbsolutePath, EncodedRequestFrame, FRAME_TIMEOUT_MS, MAX_FRAME_JSON_BYTES, ProjectInstanceId,
    PublishedEndpointProtocolInfo, RESPONSE_HEADER_BYTES,
};
use std::os::fd::BorrowedFd;
use std::time::Duration;
use thiserror::Error;

const COMMAND_EXCHANGE_TIMEOUT: Duration = Duration::from_secs(5);
const PUBLISHER_REQUEST_TIMEOUT: Duration = Duration::from_millis(FRAME_TIMEOUT_MS);
const MAX_COMMAND_RESPONSE_BYTES: usize = locald_core::ipc::MAX_IPC_REQUEST_BYTES;
const MAX_PUBLISHER_RESPONSE_BYTES: usize = RESPONSE_HEADER_BYTES + MAX_FRAME_JSON_BYTES;
const RESPONSE_CONTROL_WORDS: usize = 512;

/// Coarse backend failure class retained across discovery and transport implementations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendErrorKind {
    /// The endpoint could not be reached.
    Unreachable,
    /// Peer authentication failed.
    Authentication,
    /// The daemon is reachable but has not activated publisher transport.
    ProtocolUnavailable,
    /// Framing, version, or response validation failed.
    Protocol,
    /// Another local I/O operation failed.
    Io,
}

/// What the transport can prove about delivery of a failed request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryCertainty {
    /// No request byte reached the daemon.
    NotSent,
    /// The request may have committed, but no complete authenticated response arrived.
    OutcomeUnknown,
    /// Retrying the request cannot recover this transport or authentication failure.
    Fatal,
}

/// One publisher-transport failure with delivery certainty preserved.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("{certainty:?}: {error}")]
pub struct TransportFailure {
    /// Whether exact request replay is required to resolve the outcome.
    pub certainty: DeliveryCertainty,
    /// Redaction-friendly underlying failure.
    pub error: BackendError,
}

impl TransportFailure {
    /// Construct a transport failure.
    #[must_use]
    pub const fn new(certainty: DeliveryCertainty, error: BackendError) -> Self {
        Self { certainty, error }
    }
}

/// A redaction-friendly failure returned by an authenticated backend.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("{kind:?}: {message}")]
pub struct BackendError {
    /// Stable coarse failure class.
    pub kind: BackendErrorKind,
    /// Actionable explanation that must not contain handles or private endpoints.
    pub message: String,
}

impl BackendError {
    /// Construct a backend failure.
    #[must_use]
    pub fn new(kind: BackendErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }
}

/// One authenticated ordinary-IPC value and its kernel-verified daemon UID.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthenticatedValue<T> {
    /// Kernel-verified UID of the daemon peer.
    pub peer_uid: u32,
    /// Typed daemon response.
    pub value: T,
}

/// Authenticated ordinary-daemon IPC needed before publication begins.
pub trait AuthenticatedDaemonDiscovery: Send + Sync + std::fmt::Debug {
    /// Read exact protocol info without requiring a project locator.
    ///
    /// # Errors
    ///
    /// Returns [`BackendError`] when the command socket cannot be reached,
    /// authenticated, decoded, or shown to support publisher discovery.
    fn protocol_info(
        &self,
        command_socket: &AbsolutePath,
    ) -> Result<AuthenticatedValue<PublishedEndpointProtocolInfo>, BackendError>;

    /// Resolve the daemon-observed physical instance for an absolute locator.
    ///
    /// # Errors
    ///
    /// Returns [`BackendError`] when authenticated project resolution fails.
    fn resolve_project(
        &self,
        command_socket: &AbsolutePath,
        project_locator: &AbsolutePath,
    ) -> Result<AuthenticatedValue<ProjectInstanceId>, BackendError>;
}

/// Authenticated reply returned by the dedicated publisher transport.
#[derive(Clone, PartialEq, Eq)]
pub struct TransportReply {
    /// Kernel-verified UID of the publisher-socket peer.
    pub peer_uid: u32,
    /// Complete length-prefixed response frame.
    pub response_frame: Vec<u8>,
}

impl std::fmt::Debug for TransportReply {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("TransportReply")
            .field("peer_uid", &self.peer_uid)
            .field(
                "response_frame",
                &format_args!("<redacted; {} bytes>", self.response_frame.len()),
            )
            .finish()
    }
}

/// Dedicated publisher transport abstraction.
///
/// Each invocation opens one connection, sends exactly one complete request,
/// receives exactly one complete response, and closes. A listener is present
/// exactly when `request.descriptor()` requires it. The Unix implementation
/// added with socket activation will transfer that borrowed descriptor via
/// `SCM_RIGHTS`; it must never encode a raw descriptor or port in JSON.
pub trait PublisherTransport: Send + Sync + std::fmt::Debug {
    /// Exchange one strict frame with the authenticated publisher socket.
    ///
    /// # Errors
    ///
    /// Returns [`TransportFailure`] with the strongest known delivery
    /// certainty when the request cannot produce an authenticated response.
    fn exchange(
        &self,
        publisher_socket: &AbsolutePath,
        request: &EncodedRequestFrame,
        listener: Option<BorrowedFd<'_>>,
    ) -> Result<TransportReply, TransportFailure>;
}
