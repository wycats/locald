//! Authenticated Unix transport for externally published listener capabilities.
//!
//! The publisher protocol deliberately uses a dedicated framed socket. This
//! module owns that socket, authenticates every connection from kernel state,
//! receives listener descriptors without leaking them across process spawn,
//! and hands an already-validated capability to the publication dispatcher.

#![allow(clippy::redundant_pub_crate)] // Sibling modules consume the private transport boundary.

mod framing;
mod listener_validation;
mod peer_auth;
mod socket_lifecycle;
#[cfg(test)]
mod tests;

use crate::publication::{PublisherPrincipal, RetainedListenerCapability};
use async_trait::async_trait;
#[cfg(target_os = "macos")]
use framing::make_close_on_exec_io;
use framing::serve_connection;
use locald_publisher_protocol::{DaemonEpoch, FrameError, RequestEnvelope, StableErrorCode};
use socket_lifecycle::{
    SocketOwnership, bind_socket, ensure_supported_platform, remove_owned_socket,
};
use std::collections::BTreeSet;
use std::fmt;
use std::io;
use std::mem::size_of;
use std::os::fd::RawFd;
#[cfg(target_os = "macos")]
use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
#[cfg(target_os = "macos")]
use std::os::unix::net::{UnixListener as StdUnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
#[cfg(target_os = "macos")]
use std::time::Instant;
#[cfg(test)]
use tests::test_spawn_barrier;
use thiserror::Error;
#[cfg(target_os = "macos")]
use tokio::io::unix::AsyncFd;
#[cfg(not(target_os = "macos"))]
use tokio::net::UnixListener;
use tokio::sync::oneshot;
use tokio::task::{JoinHandle, JoinSet};
use tracing::{debug, warn};

const REQUEST_FIXED_BYTES: usize = locald_publisher_protocol::REQUEST_HEADER_BYTES;
const RESPONSE_FIXED_BYTES: usize = locald_publisher_protocol::RESPONSE_HEADER_BYTES;
const RUN_DIRECTORY_MODE: u32 = 0o700;
const PUBLISHER_SOCKET_MODE: u32 = 0o600;
const PEER_CLOSE_POLL_INTERVAL: Duration = Duration::from_millis(10);
const MAX_CONCURRENT_PUBLISHER_CONNECTIONS: usize = 64;
const ACCEPT_FAILURE_BACKOFF_INITIAL: Duration = Duration::from_millis(100);
const ACCEPT_FAILURE_BACKOFF_MAXIMUM: Duration = Duration::from_secs(1);
const MAX_RECEIVED_DESCRIPTORS: usize = 16;
#[cfg(target_os = "macos")]
const STARTUP_DESCRIPTOR_WAIT: Duration = Duration::from_millis(500);
const RECEIVE_CONTROL_WORDS: usize = (size_of::<libc::cmsghdr>()
    + MAX_RECEIVED_DESCRIPTORS * size_of::<RawFd>())
.div_ceil(size_of::<usize>());

#[cfg(target_os = "macos")]
pub(super) async fn acquire_spawn_barrier_with_retry<'a>(
    spawn_barrier: Option<&'a Arc<dyn PublisherSpawnBarrier>>,
    deadline: Option<Instant>,
) -> Result<Box<dyn PublisherSpawnBarrierGuard + 'a>, PublisherSocketError> {
    let barrier = spawn_barrier.ok_or(PublisherSocketError::SpawnBarrierUnavailable)?;
    loop {
        match barrier.enter_descriptor_receipt() {
            Ok(guard) => return Ok(guard),
            Err(PublisherSocketError::SpawnBarrierBusy) => {
                if deadline.is_some_and(|limit| Instant::now() >= limit) {
                    return Err(PublisherSocketError::SpawnBarrierBusy);
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            Err(error) => return Err(error),
        }
    }
}

/// A daemon-wide exclusion entered around descriptor receipt on macOS.
///
/// Every process-spawning path in the daemon must take the corresponding spawn
/// side of the same barrier. Linux obtains close-on-exec atomically through
/// `MSG_CMSG_CLOEXEC` and does not enter this barrier.
pub(crate) trait PublisherSpawnBarrier: Send + Sync + fmt::Debug {
    /// Hold process spawning until every descriptor received by one `recvmsg`
    /// call has been made close-on-exec.
    #[cfg_attr(
        not(target_os = "macos"),
        allow(
            dead_code,
            reason = "Linux receives descriptors atomically with MSG_CMSG_CLOEXEC"
        )
    )]
    fn enter_descriptor_receipt(
        &self,
    ) -> Result<Box<dyn PublisherSpawnBarrierGuard + '_>, PublisherSocketError>;
}

/// Type-erased lifetime guard returned by [`PublisherSpawnBarrier`].
#[cfg_attr(
    not(target_os = "macos"),
    allow(
        dead_code,
        reason = "Linux receives descriptors atomically with MSG_CMSG_CLOEXEC"
    )
)]
pub(crate) trait PublisherSpawnBarrierGuard: Send {}

impl PublisherSpawnBarrierGuard for locald_utils::process_spawn::DescriptorReceiptGuard {}

#[cfg(target_os = "macos")]
#[derive(Debug)]
struct GlobalPublisherSpawnBarrier;

#[cfg(target_os = "macos")]
impl PublisherSpawnBarrier for GlobalPublisherSpawnBarrier {
    fn enter_descriptor_receipt(
        &self,
    ) -> Result<Box<dyn PublisherSpawnBarrierGuard + '_>, PublisherSocketError> {
        locald_utils::process_spawn::ProcessSpawnBarrier::global()
            .try_enter_descriptor_receipt()
            .map(|guard| Box::new(guard) as Box<dyn PublisherSpawnBarrierGuard>)
            .map_err(|_| PublisherSocketError::SpawnBarrierBusy)
    }
}

/// Return the process-global descriptor-receipt adapter on platforms that
/// cannot atomically receive descriptors with close-on-exec set.
#[allow(clippy::unnecessary_wraps)] // One cross-platform constructor feeds the shared config.
pub(crate) fn publisher_spawn_barrier() -> Option<Arc<dyn PublisherSpawnBarrier>> {
    #[cfg(target_os = "macos")]
    {
        Some(Arc::new(GlobalPublisherSpawnBarrier))
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

/// Server configuration that is fixed before the publisher socket is bound.
pub(crate) struct PublisherSocketConfig {
    socket_path: PathBuf,
    expected_uid: u32,
    front_door_ports: BTreeSet<u16>,
    spawn_barrier: Option<Arc<dyn PublisherSpawnBarrier>>,
    max_connections: usize,
}

impl PublisherSocketConfig {
    /// Construct a configuration for the daemon's effective UID.
    pub(crate) fn for_current_user(
        socket_path: PathBuf,
        front_door_ports: impl IntoIterator<Item = u16>,
        spawn_barrier: Option<Arc<dyn PublisherSpawnBarrier>>,
    ) -> Self {
        Self {
            socket_path,
            expected_uid: nix::unistd::geteuid().as_raw(),
            front_door_ports: front_door_ports.into_iter().collect(),
            spawn_barrier,
            max_connections: MAX_CONCURRENT_PUBLISHER_CONNECTIONS,
        }
    }

    #[cfg(test)]
    fn for_test(socket_path: PathBuf, front_door_ports: impl IntoIterator<Item = u16>) -> Self {
        Self {
            socket_path,
            expected_uid: nix::unistd::geteuid().as_raw(),
            front_door_ports: front_door_ports.into_iter().collect(),
            spawn_barrier: test_spawn_barrier(),
            max_connections: MAX_CONCURRENT_PUBLISHER_CONNECTIONS,
        }
    }
}

impl fmt::Debug for PublisherSocketConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PublisherSocketConfig")
            .field("socket_path", &self.socket_path)
            .field("expected_uid", &self.expected_uid)
            .field("front_door_ports", &self.front_door_ports)
            .field("has_spawn_barrier", &self.spawn_barrier.is_some())
            .field("max_connections", &self.max_connections)
            .finish()
    }
}

/// Authenticated authority accompanying one decoded publisher request.
pub(crate) struct PublisherRequestContext {
    principal: PublisherPrincipal,
    listener: Option<RetainedListenerCapability>,
    peer_closed: Option<oneshot::Receiver<()>>,
}

impl PublisherRequestContext {
    pub(crate) const fn principal(&self) -> &PublisherPrincipal {
        &self.principal
    }

    pub(crate) fn take_listener(&mut self) -> Option<RetainedListenerCapability> {
        self.listener.take()
    }

    /// Wait until the publisher closes the request connection completely.
    ///
    /// A cooperative request write-half shutdown is part of framing and does
    /// not complete this future. Contexts constructed outside the socket
    /// server have no connection lifetime and therefore remain pending.
    pub(crate) async fn wait_for_peer_close(&mut self) {
        match self.peer_closed.as_mut() {
            Some(peer_closed) => {
                let _ = peer_closed.await;
            }
            None => std::future::pending().await,
        }
    }
}

impl fmt::Debug for PublisherRequestContext {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PublisherRequestContext")
            .field("principal", &self.principal)
            .field("has_listener", &self.listener.is_some())
            .field("tracks_peer_close", &self.peer_closed.is_some())
            .finish()
    }
}

/// Narrow dispatch boundary between transport validation and publication state.
#[async_trait]
pub(crate) trait PublisherRequestHandler: Send + Sync + fmt::Debug + 'static {
    /// Return the current daemon lifetime for a transport-generated rejection.
    /// This read-only hook must not enter request dispatch or mutate authority.
    async fn daemon_epoch(&self) -> DaemonEpoch;

    /// Handle one fully decoded request and return one complete framed response.
    async fn handle(
        &self,
        request: RequestEnvelope,
        context: PublisherRequestContext,
    ) -> Result<Vec<u8>, PublisherSocketError>;
}

/// Dedicated publisher socket server and its owned accept task.
pub(crate) struct PublisherSocketServer {
    socket_path: PathBuf,
    shutdown: Option<oneshot::Sender<()>>,
    task: Option<JoinHandle<()>>,
}

/// Field order ensures cancellation closes the listener before releasing its
/// file lock, even when the accept task never reaches its normal cleanup.
struct OwnedPublisherListener<T> {
    listener: T,
    _ownership: SocketOwnership,
}

impl PublisherSocketServer {
    /// Securely bind the dedicated socket and begin serving connections.
    pub(crate) async fn bind(
        config: PublisherSocketConfig,
        handler: Arc<dyn PublisherRequestHandler>,
    ) -> Result<Self, PublisherSocketError> {
        ensure_supported_platform()?;
        let (listener, socket_identity, socket_ownership) = bind_socket(&config).await?;
        let socket_path = config.socket_path.clone();
        #[cfg(target_os = "macos")]
        let listener = AsyncFd::new(listener).map_err(PublisherSocketError::Bind)?;
        #[cfg(not(target_os = "macos"))]
        let listener = UnixListener::from_std(listener).map_err(PublisherSocketError::Bind)?;
        let listener = OwnedPublisherListener {
            listener,
            _ownership: socket_ownership,
        };
        let (shutdown_tx, mut shutdown_rx) = oneshot::channel();
        let cleanup_path = socket_path.clone();
        let config = Arc::new(config);
        let task = tokio::spawn(async move {
            let mut connections = JoinSet::new();
            let mut accept_backoff = AcceptFailureBackoff::new();
            let mut accept_delayed = false;
            let accept_retry = tokio::time::sleep(Duration::ZERO);
            tokio::pin!(accept_retry);
            loop {
                tokio::select! {
                    biased;
                    _ = &mut shutdown_rx => break,
                    completed = connections.join_next(), if !connections.is_empty() => {
                        if let Some(Err(error)) = completed {
                            debug!(error = %error, "publisher connection task failed");
                        }
                    }
                    () = &mut accept_retry, if accept_delayed => {
                        accept_delayed = false;
                    }
                    accepted = accept_publisher_connection(&listener.listener, &config),
                        if !accept_delayed && connections.len() < config.max_connections => {
                        match accepted {
                            Ok(stream) => {
                                accept_backoff.reset();
                                let config = Arc::clone(&config);
                                let handler = Arc::clone(&handler);
                                connections.spawn(async move {
                                    if let Err(error) = serve_connection(stream, config, handler).await {
                                    debug!(error = %error, "publisher connection rejected");
                                    }
                                });
                            }
                            Err(error) => {
                                let retry_after = accept_backoff.next_delay();
                                accept_retry
                                    .as_mut()
                                    .reset(tokio::time::Instant::now() + retry_after);
                                accept_delayed = true;
                                warn!(
                                    error = %error,
                                    retry_after_ms = retry_after.as_millis(),
                                    "publisher socket accept failed; backing off"
                                );
                            }
                        }
                    }
                }
            }
            while let Some(completed) = connections.join_next().await {
                if let Err(error) = completed {
                    debug!(error = %error, "publisher connection task failed during shutdown");
                }
            }
            remove_owned_socket(&cleanup_path, socket_identity);
            // Keep ownership until the listener and all admitted connections
            // have gone. Dropping the public server handle only requests this.
            drop(listener);
        });
        Ok(Self {
            socket_path,
            shutdown: Some(shutdown_tx),
            task: Some(task),
        })
    }

    pub(crate) fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Stop accepting, wait for the accept task, and remove only this socket.
    pub(crate) async fn shutdown(mut self) -> Result<(), PublisherSocketError> {
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
        if let Some(task) = self.task.take() {
            task.await.map_err(PublisherSocketError::Join)?;
        }
        Ok(())
    }
}

#[derive(Debug)]
struct AcceptFailureBackoff {
    next: Duration,
}

impl AcceptFailureBackoff {
    const fn new() -> Self {
        Self {
            next: ACCEPT_FAILURE_BACKOFF_INITIAL,
        }
    }

    fn next_delay(&mut self) -> Duration {
        let delay = self.next;
        self.next = self
            .next
            .saturating_mul(2)
            .min(ACCEPT_FAILURE_BACKOFF_MAXIMUM);
        delay
    }

    fn reset(&mut self) {
        self.next = ACCEPT_FAILURE_BACKOFF_INITIAL;
    }
}

#[cfg(not(target_os = "macos"))]
async fn accept_publisher_connection(
    listener: &UnixListener,
    _config: &PublisherSocketConfig,
) -> Result<tokio::net::UnixStream, PublisherSocketError> {
    listener
        .accept()
        .await
        .map(|(stream, _)| stream)
        .map_err(PublisherSocketError::Io)
}

#[cfg(target_os = "macos")]
async fn accept_publisher_connection(
    listener: &AsyncFd<StdUnixListener>,
    config: &PublisherSocketConfig,
) -> Result<tokio::net::UnixStream, PublisherSocketError> {
    loop {
        let mut readiness = listener
            .readable()
            .await
            .map_err(PublisherSocketError::Io)?;
        let guard = acquire_spawn_barrier_with_retry(config.spawn_barrier.as_ref(), None).await?;
        let accepted = readiness.try_io(|listener| {
            // SAFETY: `listener` is a live AF_UNIX listener. Null address
            // pointers request no peer pathname, and a successful return
            // transfers one new descriptor into this process.
            #[allow(unsafe_code)]
            let raw = unsafe {
                libc::accept(
                    listener.get_ref().as_raw_fd(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            };
            if raw == -1 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: accept returned a newly owned descriptor.
            #[allow(unsafe_code)]
            let descriptor = unsafe { OwnedFd::from_raw_fd(raw) };
            make_close_on_exec_io(&descriptor)?;
            Ok(descriptor)
        });
        drop(guard);
        let descriptor = match accepted {
            Ok(Ok(descriptor)) => descriptor,
            Ok(Err(error)) => return Err(PublisherSocketError::Io(error)),
            Err(_) => continue,
        };
        let stream = UnixStream::from(descriptor);
        stream
            .set_nonblocking(true)
            .map_err(PublisherSocketError::Io)?;
        return tokio::net::UnixStream::from_std(stream).map_err(PublisherSocketError::Io);
    }
}

impl fmt::Debug for PublisherSocketServer {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PublisherSocketServer")
            .field("socket_path", &self.socket_path)
            .field("shutdown_requested", &self.shutdown.is_none())
            .field("running", &self.task.is_some())
            .finish()
    }
}

impl Drop for PublisherSocketServer {
    fn drop(&mut self) {
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
    }
}

/// Fail-closed publisher transport failure.
#[derive(Debug, Error)]
pub(crate) enum PublisherSocketError {
    #[error("publisher socket is unsupported on this platform")]
    #[cfg_attr(
        target_os = "macos",
        allow(
            dead_code,
            reason = "the shared error vocabulary is emitted by Linux capability activation and unsupported targets"
        )
    )]
    UnsupportedPlatform,
    #[error("publisher socket path must have an absolute parent directory")]
    InvalidSocketPath,
    #[error("publisher run directory is not a real daemon-owned directory: {0}")]
    InsecureRunDirectory(String),
    #[error("publisher socket path is occupied by an active or unsafe entry: {0}")]
    UnsafeSocketOccupant(String),
    #[error("failed to bind publisher socket: {0}")]
    Bind(#[source] io::Error),
    #[error("publisher connection exceeded its five-second frame deadline")]
    FrameTimeout,
    #[error("publisher connection I/O failed: {0}")]
    Io(#[source] io::Error),
    #[error("publisher request frame is invalid: {0}")]
    InvalidFrame(#[from] FrameError),
    #[error("publisher request carried an invalid descriptor transfer")]
    InvalidDescriptorTransfer,
    #[error("publisher request requires one listener descriptor")]
    ListenerMissing,
    #[error("publisher peer identity is unavailable: {0}")]
    PeerIdentityUnavailable(String),
    #[error("publisher peer UID {actual} does not match daemon UID {expected}")]
    PeerUidMismatch { expected: u32, actual: u32 },
    #[error("transferred descriptor is not an IPv4 TCP listener")]
    ListenerInvalid,
    #[error("transferred listener is not bound exactly to 127.0.0.1 on a nonzero port")]
    ListenerNotIpv4Loopback,
    #[error("transferred listener permits address sharing")]
    ListenerShareable,
    #[error("transferred listener collides with locald front-door port {0}")]
    ListenerFrontDoorConflict(u16),
    #[error("listener network namespace differs from locald")]
    #[cfg(target_os = "linux")]
    NetworkNamespaceMismatch,
    #[error("listener network namespace cannot be verified: {0}")]
    #[cfg(target_os = "linux")]
    NetworkNamespaceUnverifiable(String),
    #[error("macOS descriptor receipt requires the daemon process-spawn barrier")]
    #[cfg_attr(
        not(target_os = "macos"),
        allow(
            dead_code,
            reason = "the descriptor receipt barrier is required only on macOS"
        )
    )]
    SpawnBarrierUnavailable,
    #[error("publisher descriptor receipt collided with process creation; retry the request")]
    #[cfg_attr(
        not(target_os = "macos"),
        allow(
            dead_code,
            reason = "the descriptor receipt barrier is required only on macOS"
        )
    )]
    SpawnBarrierBusy,
    #[error("publisher response frame is invalid")]
    InvalidResponseFrame,
    #[error("publisher accept task failed: {0}")]
    Join(#[source] tokio::task::JoinError),
}

impl PublisherSocketError {
    /// Map transport and capability failures into the stable wire vocabulary.
    pub(crate) const fn stable_code(&self) -> StableErrorCode {
        match self {
            Self::PeerIdentityUnavailable(_) => StableErrorCode::PeerIdentityUnavailable,
            Self::PeerUidMismatch { .. } => StableErrorCode::PeerUidMismatch,
            Self::ListenerMissing => StableErrorCode::ListenerMissing,
            Self::ListenerInvalid | Self::InvalidDescriptorTransfer => {
                StableErrorCode::ListenerInvalid
            }
            Self::ListenerNotIpv4Loopback => StableErrorCode::ListenerNotIpv4Loopback,
            Self::ListenerShareable => StableErrorCode::ListenerShareable,
            Self::ListenerFrontDoorConflict(_) => StableErrorCode::ListenerFrontDoorConflict,
            #[cfg(target_os = "linux")]
            Self::NetworkNamespaceMismatch => StableErrorCode::NetworkNamespaceMismatch,
            #[cfg(target_os = "linux")]
            Self::NetworkNamespaceUnverifiable(_) => StableErrorCode::NetworkNamespaceUnverifiable,
            Self::UnsupportedPlatform | Self::SpawnBarrierUnavailable => {
                StableErrorCode::PublicationUnsupported
            }
            Self::FrameTimeout | Self::InvalidFrame(_) | Self::InvalidResponseFrame => {
                StableErrorCode::InvalidRequest
            }
            Self::InvalidSocketPath
            | Self::InsecureRunDirectory(_)
            | Self::UnsafeSocketOccupant(_)
            | Self::Bind(_)
            | Self::Io(_)
            | Self::SpawnBarrierBusy
            | Self::Join(_) => StableErrorCode::Internal,
        }
    }
}
