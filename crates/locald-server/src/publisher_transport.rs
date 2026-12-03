//! Authenticated Unix transport for externally published listener capabilities.
//!
//! The publisher protocol deliberately uses a dedicated framed socket. This
//! module owns that socket, authenticates every connection from kernel state,
//! receives listener descriptors without leaking them across process spawn,
//! and hands an already-validated capability to the publication dispatcher.

#![allow(clippy::redundant_pub_crate)] // Sibling modules consume the private transport boundary.

use async_trait::async_trait;
#[cfg(any(target_os = "macos", test))]
use locald_publisher_protocol::MACOS_PUBLISHER_AUDIT_TOKEN_PROOF_BYTES;
use locald_publisher_protocol::{
    DaemonEpoch, DescriptorPrelude, FRAME_TIMEOUT_MS, FrameError, MAX_FRAME_JSON_BYTES,
    ProtocolError, RequestEnvelope, ResponseEnvelope, StableErrorCode, decode_request_frame,
    encode_response_frame,
};
use nix::fcntl::{FcntlArg, FdFlag, fcntl};
#[cfg(target_os = "macos")]
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
#[cfg(not(target_os = "macos"))]
use nix::sys::socket::sockopt::{AcceptConn, ReusePort};
use nix::sys::socket::{MsgFlags, SockType, getsockopt, sockopt::SockType as SocketType};
use std::collections::BTreeSet;
use std::fmt;
use std::fs;
use std::io::{self, Read as _, Seek as _, Write as _};
use std::mem::{size_of, zeroed};
use std::net::{Ipv4Addr, SocketAddr, TcpListener};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::os::fd::AsFd as _;
use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd, RawFd};
use std::os::unix::fs::{
    FileTypeExt as _, MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _,
};
use std::os::unix::net::{UnixListener as StdUnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use thiserror::Error;
#[cfg(target_os = "macos")]
use tokio::io::unix::AsyncFd;
#[cfg(not(target_os = "macos"))]
use tokio::net::UnixListener;
use tokio::sync::oneshot;
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::MissedTickBehavior;
use tracing::{debug, warn};

const REQUEST_FIXED_BYTES: usize = 5;
const RESPONSE_FIXED_BYTES: usize = 4;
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

#[cfg(any(target_os = "macos", test))]
#[derive(Clone, Copy, PartialEq, Eq)]
struct MacOsAuditToken([u8; MACOS_PUBLISHER_AUDIT_TOKEN_PROOF_BYTES]);

#[cfg(any(target_os = "macos", test))]
#[derive(Clone, Copy, PartialEq, Eq)]
struct MacOsPeerIdentity {
    user_id: u32,
    process_id: u32,
}

#[cfg(target_os = "macos")]
const _: [(); MACOS_PUBLISHER_AUDIT_TOKEN_PROOF_BYTES] =
    [(); size_of::<nix::sys::socket::audit_token_t>()];

#[cfg(any(target_os = "macos", test))]
impl MacOsAuditToken {
    fn parse(bytes: &[u8]) -> Result<Self, PublisherSocketError> {
        bytes.try_into().map(Self).map_err(|_| {
            PublisherSocketError::PeerIdentityUnavailable(
                "macOS publisher audit proof has an invalid length".to_owned(),
            )
        })
    }

    #[cfg(target_os = "macos")]
    fn from_native(token: nix::sys::socket::audit_token_t) -> Self {
        let mut bytes = [0_u8; MACOS_PUBLISHER_AUDIT_TOKEN_PROOF_BYTES];
        for (bytes, word) in bytes
            .as_chunks_mut::<{ size_of::<u32>() }>()
            .0
            .iter_mut()
            .zip(token.val)
        {
            bytes.copy_from_slice(&word.to_ne_bytes());
        }
        Self(bytes)
    }

    #[cfg(target_os = "macos")]
    fn into_native(self) -> nix::sys::socket::audit_token_t {
        let mut words = [0_u32; MACOS_PUBLISHER_AUDIT_TOKEN_PROOF_BYTES / size_of::<u32>()];
        for (word, bytes) in words
            .iter_mut()
            .zip(self.0.as_chunks::<{ size_of::<u32>() }>().0)
        {
            *word = u32::from_ne_bytes(*bytes);
        }
        nix::sys::socket::audit_token_t { val: words }
    }
}

#[cfg(any(target_os = "macos", test))]
impl fmt::Debug for MacOsAuditToken {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("MacOsAuditToken(<redacted>)")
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

/// Kernel-observed process-birth evidence for one publisher connection.
#[derive(Clone, PartialEq, Eq, Hash)]
pub(crate) enum PublisherProcessBirthEvidence {
    /// Darwin process generation from the authenticated audit token.
    #[cfg(target_os = "macos")]
    MacOs { process_id_version: i32 },
    /// Linux boot identity plus `/proc/<pid>/stat` start ticks.
    #[cfg(target_os = "linux")]
    Linux { boot_id: Box<str>, start_ticks: u64 },
}

impl fmt::Debug for PublisherProcessBirthEvidence {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("PublisherProcessBirthEvidence(<redacted>)")
    }
}

/// Exact same-user publisher authority observed from the accepted socket.
#[derive(Clone, PartialEq, Eq, Hash)]
pub(crate) struct PublisherPrincipalEvidence {
    uid: u32,
    pid: u32,
    birth: PublisherProcessBirthEvidence,
}

impl PublisherPrincipalEvidence {
    pub(crate) const fn uid(&self) -> u32 {
        self.uid
    }

    pub(crate) const fn pid(&self) -> u32 {
        self.pid
    }

    pub(crate) const fn birth(&self) -> &PublisherProcessBirthEvidence {
        &self.birth
    }
}

impl fmt::Debug for PublisherPrincipalEvidence {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("PublisherPrincipalEvidence(<redacted>)")
    }
}

/// Stable kernel identity of a validated listener capability.
#[derive(Clone, PartialEq, Eq, Hash)]
pub(crate) enum PublisherListenerIdentity {
    /// Darwin listener identity from `PROC_PIDFDSOCKETINFO`.
    #[cfg(target_os = "macos")]
    MacOsIpv4 {
        address: [u8; 4],
        port: u16,
        pcb_generation: u64,
    },
    /// Linux listener identity and network-namespace proof.
    #[cfg(target_os = "linux")]
    LinuxIpv4 {
        address: [u8; 4],
        port: u16,
        socket_cookie: u64,
        network_namespace_cookie: u64,
    },
}

impl PublisherListenerIdentity {
    #[cfg(test)]
    pub(crate) const fn address(&self) -> [u8; 4] {
        match self {
            #[cfg(target_os = "macos")]
            Self::MacOsIpv4 { address, .. } => *address,
            #[cfg(target_os = "linux")]
            Self::LinuxIpv4 { address, .. } => *address,
        }
    }

    #[cfg(test)]
    pub(crate) const fn port(&self) -> u16 {
        match self {
            #[cfg(target_os = "macos")]
            Self::MacOsIpv4 { port, .. } => *port,
            #[cfg(target_os = "linux")]
            Self::LinuxIpv4 { port, .. } => *port,
        }
    }
}

impl fmt::Debug for PublisherListenerIdentity {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("PublisherListenerIdentity(<redacted>)")
    }
}

/// An owned, validated listener whose descriptor keeps its binding reserved.
pub(crate) struct ValidatedPublisherListener {
    identity: PublisherListenerIdentity,
    guard: Arc<TcpListener>,
}

impl ValidatedPublisherListener {
    #[cfg(test)]
    const fn identity(&self) -> &PublisherListenerIdentity {
        &self.identity
    }

    /// Consume the capability into its identity and root ownership guard.
    pub(crate) fn into_parts(self) -> (PublisherListenerIdentity, Arc<dyn Send + Sync>) {
        (self.identity, self.guard)
    }
}

impl fmt::Debug for ValidatedPublisherListener {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("ValidatedPublisherListener(<redacted>)")
    }
}

/// Authenticated authority accompanying one decoded publisher request.
pub(crate) struct PublisherRequestContext {
    principal: PublisherPrincipalEvidence,
    listener: Option<ValidatedPublisherListener>,
    peer_closed: Option<oneshot::Receiver<()>>,
}

impl PublisherRequestContext {
    pub(crate) const fn principal(&self) -> &PublisherPrincipalEvidence {
        &self.principal
    }

    pub(crate) fn take_listener(&mut self) -> Option<ValidatedPublisherListener> {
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
        let Some(barrier) = config.spawn_barrier.as_ref() else {
            return Err(PublisherSocketError::SpawnBarrierUnavailable);
        };
        let guard = match barrier.enter_descriptor_receipt() {
            Ok(guard) => guard,
            Err(PublisherSocketError::SpawnBarrierBusy) => {
                tokio::time::sleep(Duration::from_millis(1)).await;
                continue;
            }
            Err(error) => return Err(error),
        };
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

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SocketFileIdentity {
    device: u64,
    inode: u64,
    changed: i64,
    changed_ns: i64,
}

impl SocketFileIdentity {
    fn of(metadata: &fs::Metadata) -> Self {
        Self {
            device: metadata.dev(),
            inode: metadata.ino(),
            changed: metadata.ctime(),
            changed_ns: metadata.ctime_nsec(),
        }
    }
}

/// The file lock lasts as long as the publisher listener. Its record lets the
/// next owner distinguish our crashed listener from an unrelated refused one.
/// Never unlink this file: all generations must contend on the same lock.
#[derive(Debug)]
struct SocketOwnership {
    file: fs::File,
    previous: Option<SocketFileIdentity>,
}

impl SocketOwnership {
    fn acquire(path: &Path, expected_uid: u32) -> Result<Self, PublisherSocketError> {
        let mut lock_path = path.as_os_str().to_owned();
        lock_path.push(".owner");
        let lock_path = PathBuf::from(lock_path);
        let mut file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(PUBLISHER_SOCKET_MODE)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
            .open(&lock_path)
            .map_err(|error| {
                PublisherSocketError::UnsafeSocketOccupant(format!(
                    "cannot open ownership record for {}: {error}",
                    path.display()
                ))
            })?;
        let metadata = file.metadata().map_err(PublisherSocketError::Io)?;
        if !metadata.is_file()
            || metadata.uid() != expected_uid
            || metadata.mode() & 0o777 != PUBLISHER_SOCKET_MODE
            || metadata.nlink() != 1
        {
            return Err(PublisherSocketError::UnsafeSocketOccupant(format!(
                "{} has an unsafe ownership record",
                path.display()
            )));
        }
        file.try_lock().map_err(|error| {
            PublisherSocketError::UnsafeSocketOccupant(format!(
                "{} is still owned, or its ownership cannot be established: {error}",
                path.display()
            ))
        })?;
        let current = fs::symlink_metadata(&lock_path).map_err(PublisherSocketError::Io)?;
        if current.dev() != metadata.dev() || current.ino() != metadata.ino() {
            return Err(PublisherSocketError::UnsafeSocketOccupant(format!(
                "ownership record for {} was replaced",
                path.display()
            )));
        }
        let mut bytes = Vec::new();
        std::io::Read::by_ref(&mut file)
            .take(4097)
            .read_to_end(&mut bytes)
            .map_err(PublisherSocketError::Io)?;
        if bytes.len() > 4096 {
            return Err(PublisherSocketError::UnsafeSocketOccupant(format!(
                "{} has an oversized ownership record",
                path.display()
            )));
        }
        let previous = if bytes.is_empty() {
            None
        } else {
            Some(serde_json::from_slice(&bytes).map_err(|error| {
                PublisherSocketError::UnsafeSocketOccupant(format!(
                    "{} has an unreadable ownership record; preserve the socket for inspection: {error}", path.display()
                ))
            })?)
        };
        Ok(Self { file, previous })
    }

    fn record(&mut self, identity: SocketFileIdentity) -> Result<(), PublisherSocketError> {
        let bytes = serde_json::to_vec(&identity)
            .map_err(|error| PublisherSocketError::Io(io::Error::other(error)))?;
        self.file.rewind().map_err(PublisherSocketError::Io)?;
        self.file.set_len(0).map_err(PublisherSocketError::Io)?;
        self.file
            .write_all(&bytes)
            .map_err(PublisherSocketError::Io)?;
        self.file.sync_data().map_err(PublisherSocketError::Io)?;
        self.previous = Some(identity);
        Ok(())
    }
}

enum ReceivedRequest {
    Dispatch {
        stream: UnixStream,
        request: RequestEnvelope,
        context: PublisherRequestContext,
    },
    Reject {
        stream: UnixStream,
        error: ProtocolError,
    },
}

async fn serve_connection(
    stream: tokio::net::UnixStream,
    config: Arc<PublisherSocketConfig>,
    handler: Arc<dyn PublisherRequestHandler>,
) -> Result<(), PublisherSocketError> {
    let stream = stream.into_std().map_err(PublisherSocketError::Io)?;
    stream
        .set_nonblocking(false)
        .map_err(PublisherSocketError::Io)?;
    let received = tokio::task::spawn_blocking(move || receive_request(stream, &config))
        .await
        .map_err(PublisherSocketError::Join)??;
    let (stream, response) = match received {
        ReceivedRequest::Dispatch {
            stream,
            request,
            mut context,
        } => {
            let disconnect_stream = stream.try_clone().map_err(PublisherSocketError::Io)?;
            let (peer_closed_tx, peer_closed_rx) = oneshot::channel();
            let (monitor_stop_tx, monitor_stop_rx) = oneshot::channel();
            let monitor = tokio::spawn(monitor_peer_close(
                disconnect_stream,
                peer_closed_tx,
                monitor_stop_rx,
            ));
            context.peer_closed = Some(peer_closed_rx);
            let response = handler.handle(request, context).await;
            let _ = monitor_stop_tx.send(());
            monitor.await.map_err(PublisherSocketError::Join)?;
            (stream, response?)
        }
        ReceivedRequest::Reject { stream, error } => {
            let epoch = handler.daemon_epoch().await;
            let response =
                encode_response_frame(&ResponseEnvelope::<serde_json::Value>::error(epoch, error))?;
            (stream, response)
        }
    };
    validate_response_frame(&response)?;
    tokio::task::spawn_blocking(move || write_response(stream, &response))
        .await
        .map_err(PublisherSocketError::Join)??;
    Ok(())
}

/// Observe a full peer close without confusing the required request
/// write-half shutdown with cancellation.
///
/// A zero-length send does not add bytes to the response stream. On the two
/// version-1 platforms it succeeds while the peer remains open after
/// `shutdown(SHUT_WR)` and fails with a connection error after the peer closes
/// its socket. Unexpected probe failures fail closed by canceling only the
/// request currently using this connection.
async fn monitor_peer_close(
    stream: UnixStream,
    peer_closed: oneshot::Sender<()>,
    mut stop: oneshot::Receiver<()>,
) {
    let mut interval = tokio::time::interval(PEER_CLOSE_POLL_INTERVAL);
    interval.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            biased;
            _ = &mut stop => return,
            _ = interval.tick() => {
                match peer_connection_closed(&stream) {
                    Ok(false) => {}
                    Ok(true) => {
                        let _ = peer_closed.send(());
                        return;
                    }
                    Err(error) => {
                        debug!(error = %error, "publisher peer-close probe failed; canceling request");
                        let _ = peer_closed.send(());
                        return;
                    }
                }
            }
        }
    }
}

fn peer_connection_closed(stream: &UnixStream) -> io::Result<bool> {
    loop {
        // SAFETY: `stream` owns a valid socket for this call, the null buffer
        // is valid for a zero-length send, and no bytes are read or written.
        #[allow(unsafe_code)]
        let result = unsafe {
            libc::send(
                stream.as_raw_fd(),
                std::ptr::null(),
                0,
                libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL,
            )
        };
        if result == 0 {
            return Ok(false);
        }
        let error = io::Error::last_os_error();
        if error.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        return match error.raw_os_error() {
            Some(libc::EPIPE | libc::ECONNRESET | libc::ENOTCONN) => Ok(true),
            _ => Err(error),
        };
    }
}

fn receive_request(
    stream: UnixStream,
    config: &PublisherSocketConfig,
) -> Result<ReceivedRequest, PublisherSocketError> {
    let deadline = Instant::now() + Duration::from_millis(FRAME_TIMEOUT_MS);
    #[cfg(not(target_os = "macos"))]
    let principal = observe_peer_principal(&stream, config.expected_uid)?;
    let mut frame = Vec::with_capacity(REQUEST_FIXED_BYTES + MAX_FRAME_JSON_BYTES);

    let (first_byte, descriptors) = recv_one_chunk(&stream, 1, deadline, config)?;
    if first_byte.len() != 1 {
        return Err(PublisherSocketError::InvalidDescriptorTransfer);
    }
    frame.extend_from_slice(&first_byte);
    let prelude = DescriptorPrelude::parse(first_byte[0])?;
    let listener_fd = match (prelude, descriptors.len()) {
        (DescriptorPrelude::None, 0) => None,
        (DescriptorPrelude::Listener, 0) => return Err(PublisherSocketError::ListenerMissing),
        (DescriptorPrelude::Listener, 1) => descriptors.into_iter().next(),
        (DescriptorPrelude::None | DescriptorPrelude::Listener, _) => {
            return Err(PublisherSocketError::InvalidDescriptorTransfer);
        }
    };

    #[cfg(target_os = "macos")]
    let (macos_audit_proof, principal) = {
        let (proof, late_descriptors) = recv_exact_chunks(
            &stream,
            MACOS_PUBLISHER_AUDIT_TOKEN_PROOF_BYTES,
            deadline,
            config,
        )?;
        if !late_descriptors.is_empty() {
            return Err(PublisherSocketError::InvalidDescriptorTransfer);
        }
        let proof = MacOsAuditToken::parse(&proof)?;
        let principal = observe_macos_peer_principal(&stream, config.expected_uid, proof)?;
        (proof, principal)
    };

    let (header, late_descriptors) =
        recv_exact_chunks(&stream, RESPONSE_FIXED_BYTES, deadline, config)?;
    if !late_descriptors.is_empty() {
        return Err(PublisherSocketError::InvalidDescriptorTransfer);
    }
    frame.extend_from_slice(&header);
    let body_length = u32::from_be_bytes(
        header
            .as_slice()
            .try_into()
            .map_err(|_| PublisherSocketError::InvalidDescriptorTransfer)?,
    ) as usize;
    if body_length > MAX_FRAME_JSON_BYTES {
        return Err(PublisherSocketError::InvalidFrame(FrameError::BodyTooLarge));
    }
    let (body, late_descriptors) = recv_exact_chunks(&stream, body_length, deadline, config)?;
    if !late_descriptors.is_empty() {
        return Err(PublisherSocketError::InvalidDescriptorTransfer);
    }
    frame.extend_from_slice(&body);
    require_request_eof(&stream, deadline, config)?;
    #[cfg(target_os = "macos")]
    validate_current_macos_peer(
        &stream,
        macos_audit_proof,
        MacOsPeerIdentity {
            user_id: principal.uid,
            process_id: principal.pid,
        },
    )?;
    let request = match decode_request_frame(&frame) {
        Ok(request) => request,
        Err(error) => {
            let Some(error) = semantic_frame_rejection(&error) else {
                return Err(PublisherSocketError::InvalidFrame(error));
            };
            return Ok(ReceivedRequest::Reject { stream, error });
        }
    };

    let listener = match listener_fd {
        Some(listener_fd) => match validate_listener(listener_fd, &config.front_door_ports) {
            Ok(listener) => Some(listener),
            Err(error) if is_listener_capability_rejection(&error) => {
                let error = ProtocolError::new(error.stable_code(), error.to_string(), None);
                return Ok(ReceivedRequest::Reject { stream, error });
            }
            Err(error) => return Err(error),
        },
        None => None,
    };
    Ok(ReceivedRequest::Dispatch {
        stream,
        request,
        context: PublisherRequestContext {
            principal,
            listener,
            peer_closed: None,
        },
    })
}

fn semantic_frame_rejection(error: &FrameError) -> Option<ProtocolError> {
    let (code, message) = match error {
        FrameError::ProtocolVersionMismatch { actual } => (
            StableErrorCode::ProtocolMismatch,
            format!(
                "publisher protocol version {actual} is not supported; locald requires version 1"
            ),
        ),
        FrameError::Deserialize(error) if error.classify() == serde_json::error::Category::Data => {
            (
                StableErrorCode::InvalidRequest,
                "the publisher request does not satisfy the version-1 schema".to_owned(),
            )
        }
        FrameError::BodyTooLarge
        | FrameError::TruncatedRequestHeader
        | FrameError::TruncatedResponseHeader
        | FrameError::LengthMismatch { .. }
        | FrameError::InvalidDescriptorPrelude(_)
        | FrameError::DescriptorOperationMismatch { .. }
        | FrameError::Serialize(_)
        | FrameError::Deserialize(_) => return None,
    };
    Some(ProtocolError::new(code, message, None))
}

const fn is_listener_capability_rejection(error: &PublisherSocketError) -> bool {
    match error {
        PublisherSocketError::ListenerInvalid
        | PublisherSocketError::ListenerNotIpv4Loopback
        | PublisherSocketError::ListenerShareable
        | PublisherSocketError::ListenerFrontDoorConflict(_) => true,
        #[cfg(target_os = "linux")]
        PublisherSocketError::NetworkNamespaceMismatch
        | PublisherSocketError::NetworkNamespaceUnverifiable(_) => true,
        _ => false,
    }
}

fn recv_exact_chunks(
    stream: &UnixStream,
    length: usize,
    deadline: Instant,
    config: &PublisherSocketConfig,
) -> Result<(Vec<u8>, Vec<OwnedFd>), PublisherSocketError> {
    let mut bytes = Vec::with_capacity(length);
    let mut descriptors = Vec::new();
    while bytes.len() < length {
        let (chunk, received) = recv_one_chunk(stream, length - bytes.len(), deadline, config)?;
        bytes.extend_from_slice(&chunk);
        descriptors.extend(received);
    }
    Ok((bytes, descriptors))
}

fn recv_one_chunk(
    stream: &UnixStream,
    maximum: usize,
    deadline: Instant,
    config: &PublisherSocketConfig,
) -> Result<(Vec<u8>, Vec<OwnedFd>), PublisherSocketError> {
    if maximum == 0 {
        return Ok((Vec::new(), Vec::new()));
    }
    let mut buffer = vec![0_u8; maximum.min(8_192)];
    let received = receive_owned_request_chunk(stream, &mut buffer, deadline, config)?;
    let received_bytes = received.bytes;
    let control_truncated = received.flags.contains(MsgFlags::MSG_CTRUNC);
    let descriptors = received.descriptors;
    if control_truncated || received.unexpected_control {
        return Err(PublisherSocketError::InvalidDescriptorTransfer);
    }
    if received_bytes == 0 {
        return Err(PublisherSocketError::Io(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "publisher closed before completing its request",
        )));
    }
    buffer.truncate(received_bytes);
    Ok((buffer, descriptors))
}

fn require_request_eof(
    stream: &UnixStream,
    deadline: Instant,
    config: &PublisherSocketConfig,
) -> Result<(), PublisherSocketError> {
    let mut byte = [0_u8; 1];
    let received = receive_owned_request_chunk(stream, &mut byte, deadline, config)?;
    let descriptors = received.descriptors;
    if received.bytes == 0
        && descriptors.is_empty()
        && !received.flags.contains(MsgFlags::MSG_CTRUNC)
        && !received.unexpected_control
    {
        Ok(())
    } else {
        Err(PublisherSocketError::InvalidDescriptorTransfer)
    }
}

fn receive_owned_request_chunk(
    stream: &UnixStream,
    buffer: &mut [u8],
    deadline: Instant,
    config: &PublisherSocketConfig,
) -> Result<OwnedReceive, PublisherSocketError> {
    #[cfg(not(target_os = "macos"))]
    {
        let _ = config;
        set_remaining_read_timeout(stream, deadline)?;
        #[cfg(target_os = "linux")]
        let flags = MsgFlags::MSG_CMSG_CLOEXEC;
        #[cfg(not(target_os = "linux"))]
        let flags = MsgFlags::empty();
        let received = loop {
            match receive_owned_chunk(stream, buffer, flags) {
                Ok(received) => break received,
                Err(nix::errno::Errno::EAGAIN) => {
                    return Err(PublisherSocketError::FrameTimeout);
                }
                Err(nix::errno::Errno::EINTR) => {}
                Err(error) => return Err(PublisherSocketError::Io(io::Error::from(error))),
            }
        };
        make_received_descriptors_close_on_exec(&received)?;
        Ok(received)
    }

    #[cfg(target_os = "macos")]
    {
        loop {
            wait_for_request_readiness(stream, deadline)?;
            let barrier = config
                .spawn_barrier
                .as_ref()
                .ok_or(PublisherSocketError::SpawnBarrierUnavailable)?;
            let guard = barrier.enter_descriptor_receipt()?;
            if Instant::now() >= deadline {
                drop(guard);
                return Err(PublisherSocketError::FrameTimeout);
            }
            match receive_owned_chunk(stream, buffer, MsgFlags::MSG_DONTWAIT) {
                Ok(received) => {
                    if let Err(error) = make_received_descriptors_close_on_exec(&received) {
                        drop(received);
                        drop(guard);
                        return Err(error);
                    }
                    drop(guard);
                    return Ok(received);
                }
                Err(nix::errno::Errno::EAGAIN | nix::errno::Errno::EINTR) => {
                    drop(guard);
                }
                Err(error) => {
                    drop(guard);
                    return Err(PublisherSocketError::Io(io::Error::from(error)));
                }
            }
        }
    }
}

fn make_received_descriptors_close_on_exec(
    received: &OwnedReceive,
) -> Result<(), PublisherSocketError> {
    // Own every transferred descriptor before any validation can return. This
    // makes surplus, truncated, and mixed ancillary messages leak-free.
    if let Some(error) = received
        .descriptors
        .iter()
        .find_map(|descriptor| make_close_on_exec(descriptor).err())
    {
        return Err(error);
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn wait_for_request_readiness(
    stream: &UnixStream,
    deadline: Instant,
) -> Result<(), PublisherSocketError> {
    loop {
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .filter(|remaining| !remaining.is_zero())
            .ok_or(PublisherSocketError::FrameTimeout)?;
        let timeout_millis =
            remaining.as_millis() + u128::from(remaining.subsec_nanos() % 1_000_000 != 0);
        let timeout = PollTimeout::try_from(timeout_millis).map_err(|error| {
            PublisherSocketError::Io(io::Error::new(io::ErrorKind::InvalidInput, error))
        })?;
        let mut descriptors = [PollFd::new(stream.as_fd(), PollFlags::POLLIN)];
        match poll(&mut descriptors, timeout) {
            Ok(0) => return Err(PublisherSocketError::FrameTimeout),
            Ok(_) => {
                let events = descriptors[0].revents().ok_or_else(|| {
                    PublisherSocketError::Io(io::Error::other(
                        "publisher readiness returned unknown poll flags",
                    ))
                })?;
                if events.contains(PollFlags::POLLNVAL) {
                    return Err(PublisherSocketError::Io(io::Error::from_raw_os_error(
                        libc::EBADF,
                    )));
                }
                if events.intersects(PollFlags::POLLIN | PollFlags::POLLHUP | PollFlags::POLLERR) {
                    return Ok(());
                }
            }
            Err(nix::errno::Errno::EINTR) => {}
            Err(error) => return Err(PublisherSocketError::Io(io::Error::from(error))),
        }
    }
}

struct OwnedReceive {
    bytes: usize,
    flags: MsgFlags,
    descriptors: Vec<OwnedFd>,
    unexpected_control: bool,
}

#[allow(
    unsafe_code,
    reason = "recvmsg control records must be walked directly so SCM_RIGHTS descriptors are owned and closed even when MSG_CTRUNC is set"
)]
fn receive_owned_chunk(
    stream: &UnixStream,
    buffer: &mut [u8],
    flags: MsgFlags,
) -> Result<OwnedReceive, nix::errno::Errno> {
    let mut control = [0_usize; RECEIVE_CONTROL_WORDS];
    let mut iov = libc::iovec {
        iov_base: buffer.as_mut_ptr().cast(),
        iov_len: buffer.len(),
    };
    // SAFETY: all pointers installed below reference live, correctly aligned
    // stack allocations for the duration of recvmsg.
    let mut message = unsafe { zeroed::<libc::msghdr>() };
    message.msg_iov = &raw mut iov;
    message.msg_iovlen = 1;
    message.msg_control = control.as_mut_ptr().cast();
    #[cfg_attr(
        target_os = "linux",
        allow(
            clippy::useless_conversion,
            reason = "libc::msghdr::msg_controllen uses target-specific integer types"
        )
    )]
    let control_length = size_of::<[usize; RECEIVE_CONTROL_WORDS]>()
        .try_into()
        .map_err(|_| nix::errno::Errno::EINVAL)?;
    message.msg_controllen = control_length;

    // SAFETY: `message` describes initialized writable storage and `stream`
    // remains borrowed for the complete syscall.
    let received = unsafe { libc::recvmsg(stream.as_raw_fd(), &raw mut message, flags.bits()) };
    if received < 0 {
        return Err(nix::errno::Errno::last());
    }
    let (descriptors, unexpected_control) = own_received_control_messages(&message);
    Ok(OwnedReceive {
        bytes: received as usize,
        flags: MsgFlags::from_bits_truncate(message.msg_flags),
        descriptors,
        unexpected_control,
    })
}

#[allow(
    unsafe_code,
    reason = "kernel-produced cmsghdr records must be bounds-walked to own every installed SCM_RIGHTS descriptor before rejecting malformed or truncated ancillary data"
)]
fn own_received_control_messages(message: &libc::msghdr) -> (Vec<OwnedFd>, bool) {
    let control_start = message.msg_control as usize;
    #[cfg_attr(
        target_os = "linux",
        allow(
            clippy::unnecessary_cast,
            reason = "libc::msghdr::msg_controllen uses target-specific integer types"
        )
    )]
    let control_end = control_start.saturating_add(message.msg_controllen as usize);
    let mut descriptors = Vec::new();
    let mut unexpected_control = false;
    // SAFETY: recvmsg initialized the control storage described by `message`.
    let mut header = unsafe { libc::CMSG_FIRSTHDR(message) };
    while !header.is_null() {
        let header_address = header as usize;
        if header_address < control_start
            || header_address.saturating_add(size_of::<libc::cmsghdr>()) > control_end
        {
            unexpected_control = true;
            break;
        }
        // SAFETY: the complete fixed header was bounds-checked above.
        let header_value = unsafe { &*header };
        let header_length = header_value.cmsg_len as usize;
        // SAFETY: CMSG_LEN computes only the platform's aligned fixed-header
        // size for an empty payload.
        let data_offset = unsafe { libc::CMSG_LEN(0) as usize };
        // SAFETY: CMSG_DATA performs pointer arithmetic from the checked header.
        let data_address = unsafe { libc::CMSG_DATA(header) as usize };
        let declared_end = header_address.saturating_add(header_length);
        let payload_end = declared_end.min(control_end);
        let header_is_complete = header_length >= data_offset && declared_end <= control_end;
        if header_length < data_offset || data_address > payload_end {
            unexpected_control = true;
            break;
        }
        if header_value.cmsg_level == libc::SOL_SOCKET && header_value.cmsg_type == libc::SCM_RIGHTS
        {
            let descriptor_bytes = payload_end - data_address;
            if !descriptor_bytes.is_multiple_of(size_of::<RawFd>()) {
                unexpected_control = true;
            }
            for offset in (0..descriptor_bytes).step_by(size_of::<RawFd>()) {
                if offset + size_of::<RawFd>() > descriptor_bytes {
                    break;
                }
                // SAFETY: this whole RawFd lies inside the bounds-checked
                // SCM_RIGHTS payload. recvmsg transferred its ownership.
                let raw = unsafe {
                    (data_address as *const RawFd)
                        .add(offset / size_of::<RawFd>())
                        .read_unaligned()
                };
                // SAFETY: every SCM_RIGHTS value installed by recvmsg is now
                // uniquely owned by this process.
                descriptors.push(unsafe { OwnedFd::from_raw_fd(raw) });
            }
        } else {
            unexpected_control = true;
        }
        if !header_is_complete {
            unexpected_control = true;
            break;
        }
        // SAFETY: the current header is complete and lies within `message`.
        header = unsafe { libc::CMSG_NXTHDR(message, header) };
    }
    (descriptors, unexpected_control)
}

fn make_close_on_exec(descriptor: &OwnedFd) -> Result<(), PublisherSocketError> {
    make_close_on_exec_io(descriptor).map_err(PublisherSocketError::Io)
}

fn make_close_on_exec_io(descriptor: &OwnedFd) -> io::Result<()> {
    let current = fcntl(descriptor, FcntlArg::F_GETFD).map_err(io::Error::from)?;
    let flags = FdFlag::from_bits_truncate(current) | FdFlag::FD_CLOEXEC;
    fcntl(descriptor, FcntlArg::F_SETFD(flags)).map_err(io::Error::from)?;
    Ok(())
}

fn write_response(mut stream: UnixStream, response: &[u8]) -> Result<(), PublisherSocketError> {
    let deadline = Instant::now() + Duration::from_millis(FRAME_TIMEOUT_MS);
    let mut remaining = response;
    while !remaining.is_empty() {
        set_remaining_write_timeout(&stream, deadline)?;
        match stream.write(remaining) {
            Ok(0) => {
                return Err(PublisherSocketError::Io(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "publisher response write returned zero",
                )));
            }
            Ok(written) => remaining = &remaining[written..],
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                return Err(PublisherSocketError::FrameTimeout);
            }
            Err(error) => return Err(PublisherSocketError::Io(error)),
        }
    }
    Ok(())
}

fn validate_response_frame(response: &[u8]) -> Result<(), PublisherSocketError> {
    let header = response
        .get(..RESPONSE_FIXED_BYTES)
        .ok_or(PublisherSocketError::InvalidResponseFrame)?;
    let body_length = u32::from_be_bytes(
        header
            .try_into()
            .map_err(|_| PublisherSocketError::InvalidResponseFrame)?,
    ) as usize;
    if body_length > MAX_FRAME_JSON_BYTES
        || response.len() != RESPONSE_FIXED_BYTES.saturating_add(body_length)
    {
        return Err(PublisherSocketError::InvalidResponseFrame);
    }
    Ok(())
}

#[cfg(not(target_os = "macos"))]
fn set_remaining_read_timeout(
    stream: &UnixStream,
    deadline: Instant,
) -> Result<(), PublisherSocketError> {
    let remaining = deadline
        .checked_duration_since(Instant::now())
        .filter(|remaining| !remaining.is_zero())
        .ok_or(PublisherSocketError::FrameTimeout)?;
    stream
        .set_read_timeout(Some(remaining))
        .map_err(PublisherSocketError::Io)
}

fn set_remaining_write_timeout(
    stream: &UnixStream,
    deadline: Instant,
) -> Result<(), PublisherSocketError> {
    let remaining = deadline
        .checked_duration_since(Instant::now())
        .filter(|remaining| !remaining.is_zero())
        .ok_or(PublisherSocketError::FrameTimeout)?;
    stream
        .set_write_timeout(Some(remaining))
        .map_err(PublisherSocketError::Io)
}

#[cfg(not(target_os = "macos"))]
fn observe_peer_principal(
    stream: &UnixStream,
    expected_uid: u32,
) -> Result<PublisherPrincipalEvidence, PublisherSocketError> {
    let (uid, pid) = peer_uid_pid(stream)?;
    if uid != expected_uid {
        return Err(PublisherSocketError::PeerUidMismatch {
            expected: expected_uid,
            actual: uid,
        });
    }
    let birth = process_birth_for_peer(stream, pid)?;
    Ok(PublisherPrincipalEvidence { uid, pid, birth })
}

#[cfg(target_os = "linux")]
fn peer_uid_pid(stream: &UnixStream) -> Result<(u32, u32), PublisherSocketError> {
    let credentials = getsockopt(stream, nix::sys::socket::sockopt::PeerCredentials)
        .map_err(|error| PublisherSocketError::PeerIdentityUnavailable(error.to_string()))?;
    let pid = positive_linux_peer_pid(credentials.pid())?;
    Ok((credentials.uid(), pid))
}

#[cfg(any(target_os = "linux", test))]
fn positive_linux_peer_pid(pid: libc::pid_t) -> Result<u32, PublisherSocketError> {
    u32::try_from(pid)
        .ok()
        .filter(|pid| *pid > 0)
        .ok_or_else(|| {
            PublisherSocketError::PeerIdentityUnavailable("peer PID is not positive".to_owned())
        })
}

#[cfg(target_os = "macos")]
fn peer_uid_pid(stream: &UnixStream) -> Result<(u32, u32), PublisherSocketError> {
    let (uid, _) = nix::unistd::getpeereid(stream)
        .map_err(|error| PublisherSocketError::PeerIdentityUnavailable(error.to_string()))?;
    let pid = getsockopt(stream, nix::sys::socket::sockopt::LocalPeerPid)
        .map_err(|error| PublisherSocketError::PeerIdentityUnavailable(error.to_string()))?;
    let pid = u32::try_from(pid)
        .ok()
        .filter(|pid| *pid > 0)
        .ok_or_else(|| {
            PublisherSocketError::PeerIdentityUnavailable("peer PID is not positive".to_owned())
        })?;
    Ok((uid.as_raw(), pid))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn peer_uid_pid(_stream: &UnixStream) -> Result<(u32, u32), PublisherSocketError> {
    Err(PublisherSocketError::UnsupportedPlatform)
}

#[cfg(target_os = "macos")]
fn observe_macos_peer_principal(
    stream: &UnixStream,
    expected_uid: u32,
    audit_proof: MacOsAuditToken,
) -> Result<PublisherPrincipalEvidence, PublisherSocketError> {
    let (user_id, process_id) = peer_uid_pid(stream)?;
    let identity = MacOsPeerIdentity {
        user_id,
        process_id,
    };
    if identity.user_id != expected_uid {
        return Err(PublisherSocketError::PeerUidMismatch {
            expected: expected_uid,
            actual: identity.user_id,
        });
    }
    let process_id_version = validate_current_macos_peer(stream, audit_proof, identity)?;
    let birth = PublisherProcessBirthEvidence::MacOs { process_id_version };
    Ok(PublisherPrincipalEvidence {
        uid: identity.user_id,
        pid: identity.process_id,
        birth,
    })
}

#[cfg(target_os = "macos")]
fn validate_current_macos_peer(
    stream: &UnixStream,
    audit_proof: MacOsAuditToken,
    credentials: MacOsPeerIdentity,
) -> Result<i32, PublisherSocketError> {
    let (user_id, process_id) = peer_uid_pid(stream)?;
    let current = MacOsPeerIdentity {
        user_id,
        process_id,
    };
    let socket_token = getsockopt(stream, nix::sys::socket::sockopt::LocalPeerToken)
        .map(MacOsAuditToken::from_native)
        .map_err(|error| PublisherSocketError::PeerIdentityUnavailable(error.to_string()))?;
    let (proof_identity, process_id_version) = macos_audit_token_identity(audit_proof)?;
    validate_macos_peer_proof_values(
        audit_proof,
        socket_token,
        credentials,
        current,
        proof_identity,
    )?;
    Ok(process_id_version)
}

#[cfg(any(target_os = "macos", test))]
fn validate_macos_peer_proof_values(
    audit_proof: MacOsAuditToken,
    socket_token: MacOsAuditToken,
    credentials: MacOsPeerIdentity,
    current: MacOsPeerIdentity,
    proof_identity: MacOsPeerIdentity,
) -> Result<(), PublisherSocketError> {
    if audit_proof != socket_token {
        return Err(PublisherSocketError::PeerIdentityUnavailable(
            "macOS socket peer audit token does not match the request proof".to_owned(),
        ));
    }
    if current != credentials || proof_identity != credentials {
        return Err(PublisherSocketError::PeerIdentityUnavailable(
            "macOS publisher audit proof does not match the socket credentials".to_owned(),
        ));
    }
    Ok(())
}

#[cfg(target_os = "macos")]
#[link(name = "bsm")]
#[allow(
    unsafe_code,
    reason = "public libbsm audit-token accessors are not exposed by libc or nix"
)]
unsafe extern "C" {
    fn audit_token_to_euid(token: nix::sys::socket::audit_token_t) -> libc::uid_t;
    fn audit_token_to_pid(token: nix::sys::socket::audit_token_t) -> libc::pid_t;
    fn audit_token_to_pidversion(token: nix::sys::socket::audit_token_t) -> libc::c_int;
}

#[cfg(target_os = "macos")]
fn macos_audit_token_identity(
    token: MacOsAuditToken,
) -> Result<(MacOsPeerIdentity, i32), PublisherSocketError> {
    let native = token.into_native();
    // SAFETY: these public libbsm accessors accept one complete audit_token_t
    // value and do not retain references to caller memory.
    #[allow(unsafe_code)]
    let (uid, pid, process_id_version) = unsafe {
        (
            audit_token_to_euid(native),
            audit_token_to_pid(native),
            audit_token_to_pidversion(native),
        )
    };
    let pid = u32::try_from(pid)
        .ok()
        .filter(|pid| *pid > 0)
        .ok_or_else(|| {
            PublisherSocketError::PeerIdentityUnavailable(
                "macOS publisher audit proof has no positive PID".to_owned(),
            )
        })?;
    Ok((
        MacOsPeerIdentity {
            user_id: uid,
            process_id: pid,
        },
        process_id_version,
    ))
}

#[cfg(any(target_os = "linux", test))]
fn capture_process_birth_while_same_peer<Peer: PartialEq, Birth>(
    mut observe_peer: impl FnMut() -> Result<Peer, PublisherSocketError>,
    capture_birth: impl FnOnce(&Peer) -> Result<Birth, PublisherSocketError>,
) -> Result<Birth, PublisherSocketError> {
    let peer_before = observe_peer()?;
    let birth = capture_birth(&peer_before)?;
    let peer_after = observe_peer()?;
    if peer_before != peer_after {
        return Err(PublisherSocketError::PeerIdentityUnavailable(
            "peer process changed during identity capture".to_owned(),
        ));
    }
    Ok(birth)
}

#[cfg(target_os = "linux")]
fn process_birth_for_peer(
    stream: &UnixStream,
    _credential_pid: u32,
) -> Result<PublisherProcessBirthEvidence, PublisherSocketError> {
    let peer_pidfd = getsockopt(stream, nix::sys::socket::sockopt::PeerPidfd)
        .map_err(|error| PublisherSocketError::PeerIdentityUnavailable(error.to_string()))?;
    // pidfd fdinfo renders `Pid` in the procfs mount's PID namespace. Use
    // that value for `/proc/<pid>/stat` rather than assuming that the numeric
    // SO_PEERCRED PID resolves through the same procfs mount.
    capture_process_birth_while_same_peer(
        || linux_pidfd_proc_pid(&peer_pidfd),
        |proc_pid| process_birth(*proc_pid),
    )
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn process_birth_for_peer(
    _stream: &UnixStream,
    pid: u32,
) -> Result<PublisherProcessBirthEvidence, PublisherSocketError> {
    process_birth(pid)
}

#[cfg(target_os = "linux")]
#[allow(
    clippy::disallowed_methods,
    reason = "peer authentication requires synchronous pidfd state from the daemon's procfs namespace"
)]
fn linux_pidfd_proc_pid(peer_pidfd: &OwnedFd) -> Result<u32, PublisherSocketError> {
    let fdinfo = fs::read_to_string(format!("/proc/self/fdinfo/{}", peer_pidfd.as_raw_fd()))
        .map_err(|error| PublisherSocketError::PeerIdentityUnavailable(error.to_string()))?;
    parse_linux_pidfd_proc_pid(&fdinfo)
}

#[cfg(any(target_os = "linux", test))]
fn parse_linux_pidfd_proc_pid(fdinfo: &str) -> Result<u32, PublisherSocketError> {
    let mut pid_values = fdinfo.lines().filter_map(|line| line.strip_prefix("Pid:"));
    let pid = pid_values
        .next()
        .ok_or_else(|| {
            PublisherSocketError::PeerIdentityUnavailable(
                "peer pidfd has no process identity".to_owned(),
            )
        })?
        .trim()
        .parse::<i64>()
        .map_err(|error| PublisherSocketError::PeerIdentityUnavailable(error.to_string()))?;
    if pid_values.next().is_some() {
        return Err(PublisherSocketError::PeerIdentityUnavailable(
            "peer pidfd has ambiguous process identity".to_owned(),
        ));
    }
    u32::try_from(pid)
        .ok()
        .filter(|pid| *pid > 0)
        .ok_or_else(|| {
            PublisherSocketError::PeerIdentityUnavailable(
                "peer pidfd process is no longer live".to_owned(),
            )
        })
}

#[cfg(target_os = "linux")]
#[allow(
    clippy::disallowed_methods,
    reason = "peer authentication requires one synchronous snapshot of the Linux procfs birth identifiers"
)]
fn process_birth(pid: u32) -> Result<PublisherProcessBirthEvidence, PublisherSocketError> {
    let boot_id = fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .map_err(|error| PublisherSocketError::PeerIdentityUnavailable(error.to_string()))?;
    let boot_id = boot_id.trim();
    if boot_id.is_empty() {
        return Err(PublisherSocketError::PeerIdentityUnavailable(
            "Linux boot ID is empty".to_owned(),
        ));
    }
    let stat = fs::read_to_string(format!("/proc/{pid}/stat"))
        .map_err(|error| PublisherSocketError::PeerIdentityUnavailable(error.to_string()))?;
    let command_end = stat.rfind(") ").ok_or_else(|| {
        PublisherSocketError::PeerIdentityUnavailable("malformed Linux process stat".to_owned())
    })?;
    let start_ticks = stat[command_end + 2..]
        .split_ascii_whitespace()
        .nth(19)
        .ok_or_else(|| {
            PublisherSocketError::PeerIdentityUnavailable(
                "Linux process stat has no start time".to_owned(),
            )
        })?
        .parse::<u64>()
        .map_err(|error| PublisherSocketError::PeerIdentityUnavailable(error.to_string()))?;
    Ok(PublisherProcessBirthEvidence::Linux {
        boot_id: boot_id.into(),
        start_ticks,
    })
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn process_birth(_pid: u32) -> Result<PublisherProcessBirthEvidence, PublisherSocketError> {
    Err(PublisherSocketError::UnsupportedPlatform)
}

fn validate_listener(
    descriptor: OwnedFd,
    front_door_ports: &BTreeSet<u16>,
) -> Result<ValidatedPublisherListener, PublisherSocketError> {
    let socket_type =
        getsockopt(&descriptor, SocketType).map_err(|_| PublisherSocketError::ListenerInvalid)?;
    #[cfg(not(target_os = "macos"))]
    let accepting =
        getsockopt(&descriptor, AcceptConn).map_err(|_| PublisherSocketError::ListenerInvalid)?;
    if socket_type != SockType::Stream {
        return Err(PublisherSocketError::ListenerInvalid);
    }
    #[cfg(not(target_os = "macos"))]
    if !accepting {
        return Err(PublisherSocketError::ListenerInvalid);
    }
    #[cfg(not(target_os = "macos"))]
    let reuse_port =
        getsockopt(&descriptor, ReusePort).map_err(|_| PublisherSocketError::ListenerInvalid)?;
    #[cfg(not(target_os = "macos"))]
    if reuse_port {
        return Err(PublisherSocketError::ListenerShareable);
    }

    let listener = TcpListener::from(descriptor);
    let address = listener
        .local_addr()
        .map_err(|_| PublisherSocketError::ListenerInvalid)?;
    let SocketAddr::V4(address) = address else {
        return Err(PublisherSocketError::ListenerNotIpv4Loopback);
    };
    if *address.ip() != Ipv4Addr::LOCALHOST || address.port() == 0 {
        return Err(PublisherSocketError::ListenerNotIpv4Loopback);
    }
    if front_door_ports.contains(&address.port()) {
        return Err(PublisherSocketError::ListenerFrontDoorConflict(
            address.port(),
        ));
    }
    let identity = platform_listener_identity(&listener, address.port())?;
    Ok(ValidatedPublisherListener {
        identity,
        guard: Arc::new(listener),
    })
}

#[cfg(target_os = "linux")]
fn platform_listener_identity(
    listener: &TcpListener,
    port: u16,
) -> Result<PublisherListenerIdentity, PublisherSocketError> {
    let socket_cookie = linux_socket_cookie(listener.as_fd(), libc::SO_COOKIE)
        .map_err(|_| PublisherSocketError::ListenerInvalid)?;
    let listener_namespace = linux_socket_cookie(listener.as_fd(), libc::SO_NETNS_COOKIE)
        .map_err(|error| PublisherSocketError::NetworkNamespaceUnverifiable(error.to_string()))?;
    let reference = create_linux_namespace_reference()
        .map_err(|error| PublisherSocketError::NetworkNamespaceUnverifiable(error.to_string()))?;
    let daemon_namespace = linux_socket_cookie(reference.as_fd(), libc::SO_NETNS_COOKIE)
        .map_err(|error| PublisherSocketError::NetworkNamespaceUnverifiable(error.to_string()))?;
    if listener_namespace != daemon_namespace {
        return Err(PublisherSocketError::NetworkNamespaceMismatch);
    }
    Ok(PublisherListenerIdentity::LinuxIpv4 {
        address: Ipv4Addr::LOCALHOST.octets(),
        port,
        socket_cookie,
        network_namespace_cookie: listener_namespace,
    })
}

#[cfg(target_os = "linux")]
fn linux_socket_cookie(
    descriptor: std::os::fd::BorrowedFd<'_>,
    option: libc::c_int,
) -> io::Result<u64> {
    let mut value = 0_u64;
    let mut length = libc::socklen_t::try_from(std::mem::size_of::<u64>()).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "socket-cookie storage length does not fit socklen_t",
        )
    })?;
    // SAFETY: the descriptor is borrowed for the syscall and the output points
    // to initialized, correctly sized writable storage.
    #[allow(unsafe_code)]
    let result = unsafe {
        libc::getsockopt(
            descriptor.as_raw_fd(),
            libc::SOL_SOCKET,
            option,
            (&raw mut value).cast(),
            &raw mut length,
        )
    };
    if result == -1 {
        return Err(io::Error::last_os_error());
    }
    if length as usize != std::mem::size_of::<u64>() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "kernel returned an invalid socket-cookie length",
        ));
    }
    Ok(value)
}

#[cfg(target_os = "linux")]
fn create_linux_namespace_reference() -> io::Result<OwnedFd> {
    // SAFETY: `socket` returns a new descriptor or -1. Successful ownership is
    // transferred immediately to `OwnedFd`.
    #[allow(unsafe_code)]
    let descriptor = unsafe {
        libc::socket(
            libc::AF_INET,
            libc::SOCK_STREAM | libc::SOCK_CLOEXEC,
            libc::IPPROTO_TCP,
        )
    };
    if descriptor == -1 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the successful `socket` call returned a uniquely owned fd.
    #[allow(unsafe_code)]
    Ok(unsafe { OwnedFd::from_raw_fd(descriptor) })
}

#[cfg(target_os = "macos")]
fn platform_listener_identity(
    listener: &TcpListener,
    port: u16,
) -> Result<PublisherListenerIdentity, PublisherSocketError> {
    let pcb_generation = macos_listener_generation(listener.as_raw_fd())?;
    Ok(PublisherListenerIdentity::MacOsIpv4 {
        address: Ipv4Addr::LOCALHOST.octets(),
        port,
        pcb_generation,
    })
}

#[cfg(target_os = "macos")]
fn macos_listener_generation(descriptor: RawFd) -> Result<u64, PublisherSocketError> {
    let info = libproc::file_info::pidfdinfo::<libproc::net_info::SocketFDInfo>(
        std::process::id() as i32,
        descriptor,
    )
    .map_err(|_| PublisherSocketError::ListenerInvalid)?;
    if info.psi.soi_type != libc::SOCK_STREAM
        || info.psi.soi_protocol != libc::IPPROTO_TCP
        || info.psi.soi_family != libc::AF_INET
        || !matches!(
            libproc::net_info::SocketInfoKind::from(info.psi.soi_kind),
            libproc::net_info::SocketInfoKind::Tcp
        )
    {
        return Err(PublisherSocketError::ListenerInvalid);
    }
    let options = libc::c_int::from(info.psi.soi_options);
    if options & libc::SO_ACCEPTCONN == 0 {
        return Err(PublisherSocketError::ListenerInvalid);
    }
    if options & libc::SO_REUSEPORT != 0 {
        return Err(PublisherSocketError::ListenerShareable);
    }
    // SAFETY: `soi_kind == SOCKINFO_TCP`, so Darwin initialized the TCP arm of
    // this C union.
    #[allow(unsafe_code)]
    let tcp = unsafe { info.psi.soi_proto.pri_tcp };
    if !matches!(
        libproc::net_info::TcpSIState::from(tcp.tcpsi_state),
        libproc::net_info::TcpSIState::Listen
    ) {
        return Err(PublisherSocketError::ListenerInvalid);
    }
    Ok(tcp.tcpsi_ini.insi_gencnt)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn platform_listener_identity(
    _listener: &TcpListener,
    _port: u16,
) -> Result<PublisherListenerIdentity, PublisherSocketError> {
    Err(PublisherSocketError::UnsupportedPlatform)
}

async fn bind_socket(
    config: &PublisherSocketConfig,
) -> Result<(StdUnixListener, SocketFileIdentity, SocketOwnership), PublisherSocketError> {
    let parent = config
        .socket_path
        .parent()
        .filter(|parent| parent.is_absolute())
        .ok_or(PublisherSocketError::InvalidSocketPath)?;
    prepare_run_directory(parent, config.expected_uid)?;
    let mut ownership = remove_safe_stale_socket(
        &config.socket_path,
        config.expected_uid,
        config.spawn_barrier.as_ref(),
    )
    .await?;
    #[cfg(target_os = "macos")]
    let descriptor_deadline = Instant::now() + STARTUP_DESCRIPTOR_WAIT;
    #[cfg(target_os = "macos")]
    let listener = loop {
        let barrier = config
            .spawn_barrier
            .as_ref()
            .ok_or(PublisherSocketError::SpawnBarrierUnavailable)?;
        match barrier.enter_descriptor_receipt() {
            Ok(guard) => {
                let listener = StdUnixListener::bind(&config.socket_path)
                    .map_err(PublisherSocketError::Bind)?;
                drop(guard);
                break listener;
            }
            Err(PublisherSocketError::SpawnBarrierBusy) => {
                if Instant::now() >= descriptor_deadline {
                    return Err(PublisherSocketError::SpawnBarrierBusy);
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            Err(error) => return Err(error),
        }
    };
    #[cfg(not(target_os = "macos"))]
    let listener =
        StdUnixListener::bind(&config.socket_path).map_err(PublisherSocketError::Bind)?;
    fs::set_permissions(
        &config.socket_path,
        fs::Permissions::from_mode(PUBLISHER_SOCKET_MODE),
    )
    .map_err(PublisherSocketError::Bind)?;
    let metadata = fs::symlink_metadata(&config.socket_path).map_err(PublisherSocketError::Bind)?;
    if !metadata.file_type().is_socket()
        || metadata.uid() != config.expected_uid
        || metadata.mode() & 0o777 != PUBLISHER_SOCKET_MODE
    {
        return Err(PublisherSocketError::UnsafeSocketOccupant(
            config.socket_path.display().to_string(),
        ));
    }
    listener
        .set_nonblocking(true)
        .map_err(PublisherSocketError::Bind)?;
    let identity = SocketFileIdentity::of(&metadata);
    if let Err(error) = ownership.record(identity) {
        remove_owned_socket(&config.socket_path, identity);
        return Err(error);
    }
    Ok((listener, identity, ownership))
}

fn prepare_run_directory(path: &Path, expected_uid: u32) -> Result<(), PublisherSocketError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            if !metadata.file_type().is_dir()
                || metadata.file_type().is_symlink()
                || metadata.uid() != expected_uid
            {
                return Err(PublisherSocketError::InsecureRunDirectory(
                    path.display().to_string(),
                ));
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            fs::create_dir(path).map_err(|error| {
                PublisherSocketError::InsecureRunDirectory(format!("{}: {error}", path.display()))
            })?;
        }
        Err(error) => {
            return Err(PublisherSocketError::InsecureRunDirectory(format!(
                "{}: {error}",
                path.display()
            )));
        }
    }
    fs::set_permissions(path, fs::Permissions::from_mode(RUN_DIRECTORY_MODE)).map_err(|error| {
        PublisherSocketError::InsecureRunDirectory(format!("{}: {error}", path.display()))
    })?;
    let metadata = fs::symlink_metadata(path).map_err(|error| {
        PublisherSocketError::InsecureRunDirectory(format!("{}: {error}", path.display()))
    })?;
    if !metadata.file_type().is_dir()
        || metadata.file_type().is_symlink()
        || metadata.uid() != expected_uid
        || metadata.mode() & 0o777 != RUN_DIRECTORY_MODE
    {
        return Err(PublisherSocketError::InsecureRunDirectory(
            path.display().to_string(),
        ));
    }
    Ok(())
}

async fn remove_safe_stale_socket(
    path: &Path,
    expected_uid: u32,
    spawn_barrier: Option<&Arc<dyn PublisherSpawnBarrier>>,
) -> Result<SocketOwnership, PublisherSocketError> {
    let ownership = SocketOwnership::acquire(path, expected_uid)?;
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(ownership),
        Err(error) => {
            return Err(PublisherSocketError::UnsafeSocketOccupant(format!(
                "{}: {error}",
                path.display()
            )));
        }
    };
    if !metadata.file_type().is_socket() || metadata.uid() != expected_uid {
        return Err(PublisherSocketError::UnsafeSocketOccupant(
            path.display().to_string(),
        ));
    }
    match connect_for_stale_check(path, spawn_barrier).await? {
        Ok(_) => {
            return Err(PublisherSocketError::UnsafeSocketOccupant(format!(
                "{} has an active listener",
                path.display()
            )));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(ownership),
        Err(error) if error.kind() == io::ErrorKind::ConnectionRefused => {
            // Darwin also refuses a connection when a live listener's backlog
            // is full. Only our released ownership plus this exact recorded
            // socket can distinguish a crash from that busy listener.
            if cfg!(target_os = "macos")
                && ownership.previous != Some(SocketFileIdentity::of(&metadata))
            {
                return Err(PublisherSocketError::UnsafeSocketOccupant(format!(
                    "cannot prove {} is stale: connection refused without matching released ownership. Stop its owner normally; inspect an older leftover socket before removing it",
                    path.display()
                )));
            }
        }
        Err(error) => {
            return Err(PublisherSocketError::UnsafeSocketOccupant(format!(
                "cannot prove {} is stale: {error}",
                path.display()
            )));
        }
    }
    match fs::symlink_metadata(path) {
        Ok(current)
            if current.file_type().is_socket()
                && SocketFileIdentity::of(&current) == SocketFileIdentity::of(&metadata) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(ownership),
        _ => {
            return Err(PublisherSocketError::UnsafeSocketOccupant(format!(
                "{} changed during stale-socket inspection",
                path.display()
            )));
        }
    }
    fs::remove_file(path).map_err(|error| {
        PublisherSocketError::UnsafeSocketOccupant(format!(
            "cannot remove stale {}: {error}",
            path.display()
        ))
    })?;
    Ok(ownership)
}

#[cfg(not(target_os = "macos"))]
#[allow(
    clippy::unused_async,
    reason = "the shared platform call site awaits the macOS spawn barrier"
)]
async fn connect_for_stale_check(
    path: &Path,
    _spawn_barrier: Option<&Arc<dyn PublisherSpawnBarrier>>,
) -> Result<io::Result<UnixStream>, PublisherSocketError> {
    Ok(nonblocking_stale_connection(path))
}

#[cfg(target_os = "macos")]
async fn connect_for_stale_check(
    path: &Path,
    spawn_barrier: Option<&Arc<dyn PublisherSpawnBarrier>>,
) -> Result<io::Result<UnixStream>, PublisherSocketError> {
    let barrier = spawn_barrier.ok_or(PublisherSocketError::SpawnBarrierUnavailable)?;
    let deadline = Instant::now() + STARTUP_DESCRIPTOR_WAIT;
    loop {
        match barrier.enter_descriptor_receipt() {
            Ok(guard) => {
                let connection = nonblocking_stale_connection(path);
                drop(guard);
                return Ok(connection);
            }
            Err(PublisherSocketError::SpawnBarrierBusy) => {
                if Instant::now() >= deadline {
                    return Err(PublisherSocketError::SpawnBarrierBusy);
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            Err(error) => return Err(error),
        }
    }
}

/// A full listener backlog is evidence of an occupant, never a reason to wait
/// before reaching managed shutdown. Connection refusal alone does not prove
/// staleness on macOS; the caller also checks released recorded ownership.
/// macOS callers hold the spawn barrier until close-on-exec is set.
fn nonblocking_stale_connection(path: &Path) -> io::Result<UnixStream> {
    use nix::sys::socket::{AddressFamily, SockFlag, UnixAddr, connect, socket};
    #[cfg(target_os = "macos")]
    let flags = SockFlag::empty();
    #[cfg(not(target_os = "macos"))]
    let flags = SockFlag::SOCK_CLOEXEC;
    let descriptor = socket(AddressFamily::Unix, SockType::Stream, flags, None)?;
    fcntl(&descriptor, FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC))?;
    let stream = UnixStream::from(descriptor);
    stream.set_nonblocking(true)?;
    connect(stream.as_raw_fd(), &UnixAddr::new(path)?)?;
    Ok(stream)
}

fn remove_owned_socket(path: &Path, identity: SocketFileIdentity) {
    let owned = fs::symlink_metadata(path).is_ok_and(|metadata| {
        metadata.file_type().is_socket() && SocketFileIdentity::of(&metadata) == identity
    });
    if owned {
        if let Err(error) = fs::remove_file(path) {
            warn!(path = %path.display(), error = %error, "failed to remove publisher socket");
        }
    }
}

#[cfg(target_os = "linux")]
fn ensure_supported_platform() -> Result<(), PublisherSocketError> {
    require_linux_peer_identity_capability(|| {
        let (_publisher, daemon) = UnixStream::pair()
            .map_err(|error| PublisherSocketError::PeerIdentityUnavailable(error.to_string()))?;
        let peer_pidfd = getsockopt(&daemon, nix::sys::socket::sockopt::PeerPidfd)
            .map_err(|error| PublisherSocketError::PeerIdentityUnavailable(error.to_string()))?;
        linux_pidfd_proc_pid(&peer_pidfd)
    })
}

#[cfg(target_os = "macos")]
#[allow(
    clippy::unnecessary_wraps,
    reason = "the shared platform-activation signature lets bind fail closed before socket creation"
)]
const fn ensure_supported_platform() -> Result<(), PublisherSocketError> {
    Ok(())
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
const fn ensure_supported_platform() -> Result<(), PublisherSocketError> {
    Err(PublisherSocketError::UnsupportedPlatform)
}

#[cfg(any(target_os = "linux", test))]
fn require_linux_peer_identity_capability(
    observe_peer: impl FnOnce() -> Result<u32, PublisherSocketError>,
) -> Result<(), PublisherSocketError> {
    match observe_peer() {
        Ok(pid) if pid > 0 => Ok(()),
        Ok(_) | Err(_) => Err(PublisherSocketError::UnsupportedPlatform),
    }
}

#[cfg(test)]
fn test_spawn_barrier() -> Option<Arc<dyn PublisherSpawnBarrier>> {
    #[cfg(target_os = "macos")]
    {
        Some(Arc::new(TestSpawnBarrier))
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

#[cfg(all(test, target_os = "macos"))]
#[derive(Debug)]
struct TestSpawnBarrier;

#[cfg(all(test, target_os = "macos"))]
struct TestSpawnBarrierGuard;

#[cfg(all(test, target_os = "macos"))]
impl PublisherSpawnBarrierGuard for TestSpawnBarrierGuard {}

#[cfg(all(test, target_os = "macos"))]
impl PublisherSpawnBarrier for TestSpawnBarrier {
    fn enter_descriptor_receipt(
        &self,
    ) -> Result<Box<dyn PublisherSpawnBarrierGuard + '_>, PublisherSocketError> {
        Ok(Box::new(TestSpawnBarrierGuard))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use locald_publisher_protocol::{
        AcquireArguments, AcquisitionAttemptHandle, DaemonEpoch, PublisherRequest,
        ReleaseArguments, encode_request_frame,
    };
    use nix::sys::socket::{ControlMessage, sendmsg};
    use std::io::IoSlice;
    #[cfg(target_os = "linux")]
    use std::os::fd::AsRawFd;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::Notify;

    #[derive(Debug)]
    struct PeerCloseTestHandler {
        entered: Arc<Notify>,
        canceled: Arc<Notify>,
    }

    #[derive(Debug)]
    struct RejectionTestHandler {
        epoch: DaemonEpoch,
        dispatches: Arc<AtomicUsize>,
    }

    #[derive(Debug)]
    struct CapacityTestHandler {
        entered: tokio::sync::mpsc::UnboundedSender<()>,
        release: Arc<tokio::sync::Semaphore>,
    }

    #[cfg(target_os = "macos")]
    #[derive(Debug, Default)]
    struct CountingSpawnBarrier {
        entries: AtomicUsize,
    }

    #[cfg(target_os = "macos")]
    struct CountingSpawnBarrierGuard;

    #[cfg(target_os = "macos")]
    impl PublisherSpawnBarrierGuard for CountingSpawnBarrierGuard {}

    #[cfg(target_os = "macos")]
    impl PublisherSpawnBarrier for CountingSpawnBarrier {
        fn enter_descriptor_receipt(
            &self,
        ) -> Result<Box<dyn PublisherSpawnBarrierGuard + '_>, PublisherSocketError> {
            self.entries.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(CountingSpawnBarrierGuard))
        }
    }

    #[cfg(target_os = "macos")]
    #[derive(Debug)]
    struct ReadinessRaceSpawnBarrier {
        drain: UnixStream,
        entries: AtomicUsize,
        dropped: Arc<(std::sync::Mutex<usize>, std::sync::Condvar)>,
    }

    #[cfg(target_os = "macos")]
    struct ReadinessRaceSpawnBarrierGuard {
        dropped: Arc<(std::sync::Mutex<usize>, std::sync::Condvar)>,
    }

    #[cfg(target_os = "macos")]
    impl Drop for ReadinessRaceSpawnBarrierGuard {
        fn drop(&mut self) {
            let (count, changed) = &*self.dropped;
            *count.lock().expect("lock guard-drop count") += 1;
            changed.notify_all();
        }
    }

    #[cfg(target_os = "macos")]
    impl PublisherSpawnBarrierGuard for ReadinessRaceSpawnBarrierGuard {}

    #[cfg(target_os = "macos")]
    impl PublisherSpawnBarrier for ReadinessRaceSpawnBarrier {
        fn enter_descriptor_receipt(
            &self,
        ) -> Result<Box<dyn PublisherSpawnBarrierGuard + '_>, PublisherSocketError> {
            if self.entries.fetch_add(1, Ordering::SeqCst) == 0 {
                let mut byte = [0_u8; 1];
                loop {
                    // SAFETY: `drain` owns a live socket and `byte` is writable
                    // for exactly the supplied length.
                    #[allow(unsafe_code)]
                    let received = unsafe {
                        libc::recv(
                            self.drain.as_raw_fd(),
                            byte.as_mut_ptr().cast(),
                            byte.len(),
                            libc::MSG_DONTWAIT,
                        )
                    };
                    if received == 1 {
                        break;
                    }
                    if received == -1
                        && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted
                    {
                        continue;
                    }
                    assert_eq!(
                        received, 1,
                        "first readiness byte must be available before gate entry"
                    );
                    break;
                }
            }
            Ok(Box::new(ReadinessRaceSpawnBarrierGuard {
                dropped: Arc::clone(&self.dropped),
            }))
        }
    }

    #[async_trait]
    impl PublisherRequestHandler for RejectionTestHandler {
        async fn daemon_epoch(&self) -> DaemonEpoch {
            self.epoch.clone()
        }

        async fn handle(
            &self,
            _request: RequestEnvelope,
            _context: PublisherRequestContext,
        ) -> Result<Vec<u8>, PublisherSocketError> {
            self.dispatches.fetch_add(1, Ordering::SeqCst);
            encode_response_frame(&ResponseEnvelope::success(
                self.epoch.clone(),
                serde_json::json!({}),
            ))
            .map_err(PublisherSocketError::InvalidFrame)
        }
    }

    #[async_trait]
    impl PublisherRequestHandler for PeerCloseTestHandler {
        async fn daemon_epoch(&self) -> DaemonEpoch {
            DaemonEpoch::from_bytes([1; 16])
        }

        async fn handle(
            &self,
            _request: RequestEnvelope,
            mut context: PublisherRequestContext,
        ) -> Result<Vec<u8>, PublisherSocketError> {
            self.entered.notify_one();
            context.wait_for_peer_close().await;
            self.canceled.notify_one();
            Ok(vec![0, 0, 0, 2, b'{', b'}'])
        }
    }

    #[async_trait]
    impl PublisherRequestHandler for CapacityTestHandler {
        async fn daemon_epoch(&self) -> DaemonEpoch {
            DaemonEpoch::from_bytes([1; 16])
        }

        async fn handle(
            &self,
            _request: RequestEnvelope,
            _context: PublisherRequestContext,
        ) -> Result<Vec<u8>, PublisherSocketError> {
            self.entered
                .send(())
                .map_err(|_| PublisherSocketError::Io(io::Error::other("entry receiver closed")))?;
            let permit = Arc::clone(&self.release)
                .acquire_owned()
                .await
                .map_err(|_| PublisherSocketError::Io(io::Error::other("release gate closed")))?;
            permit.forget();
            Ok(vec![0, 0, 0, 2, b'{', b'}'])
        }
    }

    fn release_request() -> RequestEnvelope {
        RequestEnvelope::v1(
            DaemonEpoch::from_bytes([1; 16]),
            PublisherRequest::Release(ReleaseArguments {
                lease_handle: locald_publisher_protocol::LeaseHandle::from_bytes([2; 32]),
            }),
        )
    }

    fn acquire_request() -> RequestEnvelope {
        RequestEnvelope::v1(
            DaemonEpoch::from_bytes([1; 16]),
            PublisherRequest::Acquire(AcquireArguments {
                acquisition_attempt_handle: AcquisitionAttemptHandle::from_bytes([2; 32]),
                acknowledged_origin: locald_publisher_protocol::SemanticOrigin::parse(
                    "https://workbench.example.localhost",
                )
                .expect("test origin is valid"),
            }),
        )
    }

    #[cfg(target_os = "macos")]
    fn current_macos_audit_proof() -> MacOsAuditToken {
        const TASK_AUDIT_TOKEN: libc::task_flavor_t = 15;
        const TASK_AUDIT_TOKEN_WORDS: usize =
            MACOS_PUBLISHER_AUDIT_TOKEN_PROOF_BYTES / size_of::<u32>();

        let mut words = [0_u32; TASK_AUDIT_TOKEN_WORDS];
        let mut word_count = libc::mach_msg_type_number_t::try_from(words.len())
            .expect("audit-token word count fits the Mach ABI");
        // SAFETY: `words` is writable storage for exactly `word_count` Mach
        // natural words, and the current task port remains valid for the call.
        #[allow(unsafe_code, deprecated)]
        let result = unsafe {
            libc::task_info(
                libc::mach_task_self(),
                TASK_AUDIT_TOKEN,
                words.as_mut_ptr().cast(),
                &raw mut word_count,
            )
        };
        assert_eq!(result, libc::KERN_SUCCESS, "obtain current audit token");
        assert_eq!(
            usize::try_from(word_count).ok(),
            Some(words.len()),
            "current audit token has the expected length"
        );

        let mut bytes = [0_u8; MACOS_PUBLISHER_AUDIT_TOKEN_PROOF_BYTES];
        for (bytes, word) in bytes
            .as_chunks_mut::<{ size_of::<u32>() }>()
            .0
            .iter_mut()
            .zip(words)
        {
            bytes.copy_from_slice(&word.to_ne_bytes());
        }
        MacOsAuditToken(bytes)
    }

    fn write_frame(stream: &mut UnixStream, request: &RequestEnvelope, descriptor: Option<RawFd>) {
        let frame = encode_request_frame(request).expect("test request encodes");
        let mut request_start = vec![frame.as_bytes()[0]];
        #[cfg(target_os = "macos")]
        request_start.extend_from_slice(&current_macos_audit_proof().0);
        let first = [IoSlice::new(&request_start)];
        let sent = match descriptor {
            Some(descriptor) => sendmsg::<nix::sys::socket::UnixAddr>(
                stream.as_raw_fd(),
                &first,
                &[ControlMessage::ScmRights(&[descriptor])],
                MsgFlags::empty(),
                None,
            )
            .expect("descriptor send succeeds"),
            None => sendmsg::<nix::sys::socket::UnixAddr>(
                stream.as_raw_fd(),
                &first,
                &[],
                MsgFlags::empty(),
                None,
            )
            .expect("frame send succeeds"),
        };
        assert_eq!(sent, request_start.len());
        stream
            .write_all(&frame.as_bytes()[1..])
            .expect("frame body writes");
    }

    fn send_frame(stream: &mut UnixStream, request: &RequestEnvelope, descriptor: Option<RawFd>) {
        write_frame(stream, request, descriptor);
        stream
            .shutdown(std::net::Shutdown::Write)
            .expect("finish publisher request");
    }

    fn send_raw_body(socket_path: &Path, prelude: DescriptorPrelude, body: &[u8]) -> UnixStream {
        let mut publisher = UnixStream::connect(socket_path).expect("connect publisher");
        let length = u32::try_from(body.len())
            .expect("test frame length fits")
            .to_be_bytes();
        publisher
            .write_all(&[prelude as u8])
            .expect("write descriptor prelude");
        #[cfg(target_os = "macos")]
        publisher
            .write_all(&current_macos_audit_proof().0)
            .expect("write publisher audit proof");
        publisher.write_all(&length).expect("write body length");
        publisher.write_all(body).expect("write request body");
        publisher
            .shutdown(std::net::Shutdown::Write)
            .expect("finish publisher request");
        publisher
    }

    fn read_rejection(mut publisher: UnixStream, expected_epoch: &DaemonEpoch) -> StableErrorCode {
        publisher
            .set_read_timeout(Some(Duration::from_secs(1)))
            .expect("bound rejection read");
        let mut frame = Vec::new();
        publisher
            .read_to_end(&mut frame)
            .expect("read framed publisher rejection");
        assert!(!frame.is_empty(), "semantic rejection must be framed");
        let response =
            locald_publisher_protocol::decode_response_frame::<serde_json::Value>(&frame)
                .expect("decode publisher rejection");
        assert_eq!(response.daemon_epoch(), expected_epoch);
        response
            .into_result()
            .expect_err("semantic rejection is not a success")
            .code()
    }

    fn assert_silent_close(mut publisher: UnixStream) {
        publisher
            .set_read_timeout(Some(Duration::from_secs(1)))
            .expect("bound silent close read");
        let mut response = Vec::new();
        match publisher.read_to_end(&mut response) {
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::ConnectionReset => {}
            Err(error) => panic!("read silent transport close: {error}"),
        }
        assert!(
            response.is_empty(),
            "transport, framing, and ancillary failures close without a response"
        );
    }

    fn request_json(request: &RequestEnvelope) -> serde_json::Value {
        serde_json::to_value(request).expect("serialize request as test JSON")
    }

    #[test]
    fn peer_close_probe_distinguishes_request_eof_from_full_close() {
        let (sender, receiver) = UnixStream::pair().expect("socket pair");
        sender
            .shutdown(std::net::Shutdown::Write)
            .expect("finish publisher request");
        assert!(
            !peer_connection_closed(&receiver).expect("inspect cooperative request EOF"),
            "request write-half EOF is framing, not cancellation"
        );
        drop(sender);
        assert!(
            peer_connection_closed(&receiver).expect("inspect full publisher close"),
            "closing the complete publisher socket is cancellation"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn socket_server_delivers_only_full_peer_close_as_cancellation() {
        let temporary = tempfile::tempdir().expect("temporary directory");
        let socket_path = temporary.path().join("run/publisher-v1.sock");
        let entered = Arc::new(Notify::new());
        let canceled = Arc::new(Notify::new());
        let server = PublisherSocketServer::bind(
            PublisherSocketConfig::for_test(socket_path.clone(), []),
            Arc::new(PeerCloseTestHandler {
                entered: Arc::clone(&entered),
                canceled: Arc::clone(&canceled),
            }),
        )
        .await
        .expect("bind publisher socket");

        let mut publisher = UnixStream::connect(&socket_path).expect("connect publisher");
        send_frame(&mut publisher, &release_request(), None);
        tokio::time::timeout(Duration::from_secs(1), entered.notified())
            .await
            .expect("dispatch starts after request EOF");
        assert!(
            tokio::time::timeout(Duration::from_millis(75), canceled.notified())
                .await
                .is_err(),
            "cooperative request EOF keeps the waiter active"
        );

        drop(publisher);
        tokio::time::timeout(Duration::from_secs(1), canceled.notified())
            .await
            .expect("full publisher close cancels the waiter");
        tokio::time::timeout(Duration::from_secs(1), server.shutdown())
            .await
            .expect("server joins the canceled connection task")
            .expect("publisher server shuts down");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn real_socket_frames_only_authenticated_semantic_and_listener_rejections() {
        let temporary = tempfile::tempdir().expect("temporary directory");
        let socket_path = temporary.path().join("run/publisher-v1.sock");
        let epoch = DaemonEpoch::from_bytes([1; 16]);
        let dispatches = Arc::new(AtomicUsize::new(0));
        let server = PublisherSocketServer::bind(
            PublisherSocketConfig::for_test(socket_path.clone(), []),
            Arc::new(RejectionTestHandler {
                epoch: epoch.clone(),
                dispatches: Arc::clone(&dispatches),
            }),
        )
        .await
        .expect("bind publisher socket");

        let mut unknown_field = request_json(&release_request());
        unknown_field
            .as_object_mut()
            .expect("request is an object")
            .insert("unexpected".to_owned(), serde_json::Value::Bool(true));
        let unknown_field = serde_json::to_vec(&unknown_field).expect("encode unknown field");
        assert_eq!(
            read_rejection(
                send_raw_body(&socket_path, DescriptorPrelude::None, &unknown_field),
                &epoch,
            ),
            StableErrorCode::InvalidRequest
        );

        let mut bad_scalar = request_json(&release_request());
        bad_scalar["arguments"]["lease_handle"] = serde_json::Value::String("bad".to_owned());
        let bad_scalar = serde_json::to_vec(&bad_scalar).expect("encode bad scalar");
        assert_eq!(
            read_rejection(
                send_raw_body(&socket_path, DescriptorPrelude::None, &bad_scalar),
                &epoch,
            ),
            StableErrorCode::InvalidRequest
        );

        let mut protocol_mismatch = request_json(&release_request());
        protocol_mismatch["protocol_version"] = serde_json::Value::from(2);
        let protocol_mismatch =
            serde_json::to_vec(&protocol_mismatch).expect("encode protocol mismatch");
        assert_eq!(
            read_rejection(
                send_raw_body(&socket_path, DescriptorPrelude::None, &protocol_mismatch,),
                &epoch,
            ),
            StableErrorCode::ProtocolMismatch
        );

        let invalid_listener = std::fs::File::open("/dev/null").expect("open non-socket FD");
        let mut publisher = UnixStream::connect(&socket_path).expect("connect publisher");
        send_frame(
            &mut publisher,
            &acquire_request(),
            Some(invalid_listener.as_raw_fd()),
        );
        assert_eq!(
            read_rejection(publisher, &epoch),
            StableErrorCode::ListenerInvalid
        );

        assert_silent_close(send_raw_body(
            &socket_path,
            DescriptorPrelude::None,
            br#"{"protocol_version":1,"#,
        ));

        let late_descriptor = std::fs::File::open("/dev/null").expect("open late FD");
        let frame = encode_request_frame(&release_request()).expect("encode release frame");
        let publisher = UnixStream::connect(&socket_path).expect("connect publisher");
        let first = [IoSlice::new(&frame.as_bytes()[..1])];
        assert_eq!(
            sendmsg::<nix::sys::socket::UnixAddr>(
                publisher.as_raw_fd(),
                &first,
                &[],
                MsgFlags::empty(),
                None,
            )
            .expect("send descriptor-free prelude"),
            1
        );
        let late = [IoSlice::new(&frame.as_bytes()[1..])];
        assert!(
            sendmsg::<nix::sys::socket::UnixAddr>(
                publisher.as_raw_fd(),
                &late,
                &[ControlMessage::ScmRights(&[late_descriptor.as_raw_fd()])],
                MsgFlags::empty(),
                None,
            )
            .expect("send late descriptor")
                > 0
        );
        let _ = publisher.shutdown(std::net::Shutdown::Write);
        assert_silent_close(publisher);

        assert_eq!(
            dispatches.load(Ordering::SeqCst),
            0,
            "rejected requests never cross the mutation-dispatch boundary"
        );
        server.shutdown().await.expect("stop publisher socket");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn socket_server_bounds_admitted_connections_until_one_completes() {
        let temporary = tempfile::tempdir().expect("temporary directory");
        let socket_path = temporary.path().join("run/publisher-v1.sock");
        let (entered_tx, mut entered_rx) = tokio::sync::mpsc::unbounded_channel();
        let release = Arc::new(tokio::sync::Semaphore::new(0));
        let mut config = PublisherSocketConfig::for_test(socket_path.clone(), []);
        config.max_connections = 2;
        let server = PublisherSocketServer::bind(
            config,
            Arc::new(CapacityTestHandler {
                entered: entered_tx,
                release: Arc::clone(&release),
            }),
        )
        .await
        .expect("bind publisher socket");

        let mut publishers = Vec::new();
        for _ in 0..2 {
            let mut publisher = UnixStream::connect(&socket_path).expect("connect publisher");
            send_frame(&mut publisher, &release_request(), None);
            publishers.push(publisher);
        }
        for _ in 0..2 {
            tokio::time::timeout(Duration::from_secs(1), entered_rx.recv())
                .await
                .expect("admitted request enters handler")
                .expect("entry channel remains open");
        }

        let mut waiting = UnixStream::connect(&socket_path).expect("connect waiting publisher");
        send_frame(&mut waiting, &release_request(), None);
        assert!(
            tokio::time::timeout(Duration::from_millis(75), entered_rx.recv())
                .await
                .is_err(),
            "the configured admission cap blocks a third handler"
        );

        release.add_permits(1);
        tokio::time::timeout(Duration::from_secs(1), entered_rx.recv())
            .await
            .expect("waiting request enters after one admitted task completes")
            .expect("entry channel remains open");

        release.add_permits(2);
        tokio::time::timeout(Duration::from_secs(1), server.shutdown())
            .await
            .expect("bounded connections drain during shutdown")
            .expect("publisher server shuts down");
        drop((publishers, waiting));
    }

    #[test]
    fn accept_failure_backoff_grows_to_a_cap_and_resets_after_success() {
        let mut backoff = AcceptFailureBackoff::new();
        assert_eq!(backoff.next_delay(), Duration::from_millis(100));
        assert_eq!(backoff.next_delay(), Duration::from_millis(200));
        assert_eq!(backoff.next_delay(), Duration::from_millis(400));
        assert_eq!(backoff.next_delay(), Duration::from_millis(800));
        assert_eq!(backoff.next_delay(), Duration::from_secs(1));
        assert_eq!(backoff.next_delay(), Duration::from_secs(1));
        backoff.reset();
        assert_eq!(backoff.next_delay(), Duration::from_millis(100));
    }

    #[test]
    fn real_socket_frame_authenticates_peer_without_a_descriptor() {
        let (mut sender, receiver) = UnixStream::pair().expect("socket pair");
        send_frame(&mut sender, &release_request(), None);
        let config = PublisherSocketConfig::for_test(PathBuf::from("/tmp/unused"), []);
        let received = receive_request(receiver, &config).expect("request is accepted");
        let ReceivedRequest::Dispatch {
            request, context, ..
        } = received
        else {
            panic!("valid request must reach dispatch");
        };
        assert_eq!(request, release_request());
        assert_eq!(context.principal.uid(), config.expected_uid);
        #[cfg(target_os = "macos")]
        {
            let (_, expected_process_id_version) =
                macos_audit_token_identity(current_macos_audit_proof())
                    .expect("current audit token has a process generation");
            assert_eq!(
                context.principal.birth(),
                &PublisherProcessBirthEvidence::MacOs {
                    process_id_version: expected_process_id_version,
                }
            );
        }
        assert!(context.listener.is_none());
    }

    #[test]
    fn macos_audit_proof_parser_and_socket_binding_fail_closed() {
        let proof = MacOsAuditToken([7; MACOS_PUBLISHER_AUDIT_TOKEN_PROOF_BYTES]);
        let mut replacement = proof;
        replacement.0[MACOS_PUBLISHER_AUDIT_TOKEN_PROOF_BYTES - size_of::<i32>()..]
            .copy_from_slice(&8_i32.to_ne_bytes());
        let expected_identity = MacOsPeerIdentity {
            user_id: 501,
            process_id: 41,
        };
        let other_user = MacOsPeerIdentity {
            user_id: 502,
            process_id: 41,
        };
        let other_process = MacOsPeerIdentity {
            user_id: 501,
            process_id: 42,
        };
        assert_eq!(
            MacOsAuditToken::parse(&proof.0).expect("exact audit proof"),
            proof
        );
        assert!(
            MacOsAuditToken::parse(&proof.0[..MACOS_PUBLISHER_AUDIT_TOKEN_PROOF_BYTES - 1])
                .is_err()
        );
        assert!(
            validate_macos_peer_proof_values(
                proof,
                proof,
                expected_identity,
                expected_identity,
                expected_identity,
            )
            .is_ok()
        );

        for result in [
            validate_macos_peer_proof_values(
                proof,
                replacement,
                expected_identity,
                expected_identity,
                expected_identity,
            ),
            validate_macos_peer_proof_values(
                proof,
                proof,
                expected_identity,
                other_user,
                expected_identity,
            ),
            validate_macos_peer_proof_values(
                proof,
                proof,
                expected_identity,
                other_process,
                expected_identity,
            ),
            validate_macos_peer_proof_values(
                proof,
                proof,
                expected_identity,
                expected_identity,
                other_user,
            ),
            validate_macos_peer_proof_values(
                proof,
                proof,
                expected_identity,
                expected_identity,
                other_process,
            ),
        ] {
            assert!(matches!(
                result,
                Err(PublisherSocketError::PeerIdentityUnavailable(_))
            ));
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_audit_token_generation_distinguishes_one_pid_incarnation_from_another() {
        let principal = PublisherPrincipalEvidence {
            uid: 501,
            pid: 41,
            birth: PublisherProcessBirthEvidence::MacOs {
                process_id_version: 17,
            },
        };
        let replacement = PublisherPrincipalEvidence {
            uid: principal.uid,
            pid: principal.pid,
            birth: PublisherProcessBirthEvidence::MacOs {
                process_id_version: 18,
            },
        };

        assert_ne!(principal, replacement);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_real_socket_rejects_a_forged_audit_proof() {
        let (mut sender, receiver) = UnixStream::pair().expect("socket pair");
        let frame = encode_request_frame(&release_request()).expect("encode release frame");
        let mut proof = current_macos_audit_proof();
        proof.0[0] ^= 1;
        let mut request_start = vec![frame.as_bytes()[0]];
        request_start.extend_from_slice(&proof.0);
        assert_eq!(
            sendmsg::<nix::sys::socket::UnixAddr>(
                sender.as_raw_fd(),
                &[IoSlice::new(&request_start)],
                &[],
                MsgFlags::empty(),
                None,
            )
            .expect("send forged audit proof"),
            request_start.len()
        );
        sender
            .write_all(&frame.as_bytes()[1..])
            .expect("write request body");
        sender
            .shutdown(std::net::Shutdown::Write)
            .expect("finish publisher request");

        let config = PublisherSocketConfig::for_test(PathBuf::from("/tmp/unused"), []);
        assert!(matches!(
            receive_request(receiver, &config),
            Err(PublisherSocketError::PeerIdentityUnavailable(_))
        ));
    }

    #[test]
    fn process_birth_capture_rejects_a_peer_that_exits_after_lookup() {
        let checks = std::cell::Cell::new(0);
        let captures = std::cell::Cell::new(0);
        let result = capture_process_birth_while_same_peer(
            || {
                let check = checks.get();
                checks.set(check + 1);
                if check == 0 {
                    Ok(41_u32)
                } else {
                    Err(PublisherSocketError::PeerIdentityUnavailable(
                        "simulated peer exit".to_owned(),
                    ))
                }
            },
            |peer_pid| {
                assert_eq!(*peer_pid, 41);
                captures.set(captures.get() + 1);
                Ok(42_u64)
            },
        );
        assert!(matches!(
            result,
            Err(PublisherSocketError::PeerIdentityUnavailable(message))
                if message == "simulated peer exit"
        ));
        assert_eq!(checks.get(), 2);
        assert_eq!(captures.get(), 1);
    }

    #[test]
    fn process_birth_capture_rejects_a_changed_peer_pid() {
        let checks = std::cell::Cell::new(0);
        let result = capture_process_birth_while_same_peer(
            || {
                let check = checks.get();
                checks.set(check + 1);
                Ok(if check == 0 { 41_u32 } else { 42_u32 })
            },
            |peer_pid| {
                assert_eq!(*peer_pid, 41);
                Ok(17_u64)
            },
        );
        assert!(matches!(
            result,
            Err(PublisherSocketError::PeerIdentityUnavailable(message))
                if message == "peer process changed during identity capture"
        ));
        assert_eq!(checks.get(), 2);
    }

    #[test]
    fn process_birth_capture_skips_lookup_for_an_already_stale_peer() {
        let captures = std::cell::Cell::new(0);
        let result = capture_process_birth_while_same_peer(
            || {
                Err::<u32, _>(PublisherSocketError::PeerIdentityUnavailable(
                    "simulated stale peer".to_owned(),
                ))
            },
            |_| {
                captures.set(captures.get() + 1);
                Ok(42_u64)
            },
        );
        assert!(matches!(
            result,
            Err(PublisherSocketError::PeerIdentityUnavailable(message))
                if message == "simulated stale peer"
        ));
        assert_eq!(captures.get(), 0);
    }

    #[test]
    fn linux_pidfd_process_identity_parser_rejects_stale_or_ambiguous_values() {
        assert_eq!(
            parse_linux_pidfd_proc_pid("pos:\t0\nflags:\t02\nPid:\t41\nNSpid:\t41\n")
                .expect("live pidfd process identity"),
            41
        );
        for invalid in [
            "",
            "Pid:\t-1\n",
            "Pid:\t0\n",
            "Pid:\tnot-a-pid\n",
            "Pid:\t41\nPid:\t42\n",
        ] {
            assert!(
                parse_linux_pidfd_proc_pid(invalid).is_err(),
                "invalid fdinfo must fail closed: {invalid:?}"
            );
        }
    }

    #[test]
    fn linux_peer_credential_pid_must_be_positive() {
        assert_eq!(positive_linux_peer_pid(41).expect("positive peer PID"), 41);
        for invalid in [0, -1] {
            assert!(matches!(
                positive_linux_peer_pid(invalid),
                Err(PublisherSocketError::PeerIdentityUnavailable(_))
            ));
        }
    }

    #[test]
    fn linux_peer_identity_capability_fails_closed_when_unavailable_or_malformed() {
        assert!(require_linux_peer_identity_capability(|| Ok(41)).is_ok());
        for result in [
            require_linux_peer_identity_capability(|| Ok(0)),
            require_linux_peer_identity_capability(|| {
                Err(PublisherSocketError::PeerIdentityUnavailable(
                    "simulated missing SO_PEERPIDFD".to_owned(),
                ))
            }),
            require_linux_peer_identity_capability(|| parse_linux_pidfd_proc_pid("Pid:\t-1\n")),
        ] {
            assert!(matches!(
                result,
                Err(PublisherSocketError::UnsupportedPlatform)
            ));
        }
    }

    #[test]
    fn real_socket_frame_receives_and_validates_exact_listener_capability() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("loopback listener");
        let port = listener.local_addr().expect("listener address").port();
        let (mut sender, receiver) = UnixStream::pair().expect("socket pair");
        send_frame(&mut sender, &acquire_request(), Some(listener.as_raw_fd()));
        let config = PublisherSocketConfig::for_test(PathBuf::from("/tmp/unused"), []);
        let received = receive_request(receiver, &config).expect("request is accepted");
        let ReceivedRequest::Dispatch {
            request, context, ..
        } = received
        else {
            panic!("valid listener request must reach dispatch");
        };
        assert_eq!(request, acquire_request());
        let capability = context.listener.expect("listener capability");
        assert_eq!(
            capability.identity().address(),
            Ipv4Addr::LOCALHOST.octets()
        );
        assert_eq!(capability.identity().port(), port);
        drop(listener);
        assert!(TcpListener::bind((Ipv4Addr::LOCALHOST, port)).is_err());
        drop(capability);
        assert!(TcpListener::bind((Ipv4Addr::LOCALHOST, port)).is_ok());
    }

    #[test]
    fn descriptor_contract_rejects_missing_and_surplus_descriptors() {
        let (mut sender, receiver) = UnixStream::pair().expect("socket pair");
        send_frame(&mut sender, &acquire_request(), None);
        let config = PublisherSocketConfig::for_test(PathBuf::from("/tmp/unused"), []);
        assert!(matches!(
            receive_request(receiver, &config),
            Err(PublisherSocketError::ListenerMissing)
        ));

        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("loopback listener");
        let (mut sender, receiver) = UnixStream::pair().expect("socket pair");
        send_frame(&mut sender, &release_request(), Some(listener.as_raw_fd()));
        assert!(matches!(
            receive_request(receiver, &config),
            Err(PublisherSocketError::InvalidDescriptorTransfer)
        ));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_silent_request_times_out_without_entering_spawn_gate() {
        let (_sender, receiver) = UnixStream::pair().expect("socket pair");
        let barrier = Arc::new(CountingSpawnBarrier::default());
        let mut config = PublisherSocketConfig::for_test(PathBuf::from("/tmp/unused"), []);
        config.spawn_barrier = Some(barrier.clone());
        let mut byte = [0_u8; 1];

        assert!(matches!(
            receive_owned_request_chunk(
                &receiver,
                &mut byte,
                Instant::now() + Duration::from_millis(25),
                &config,
            ),
            Err(PublisherSocketError::FrameTimeout)
        ));
        assert_eq!(
            barrier.entries.load(Ordering::SeqCst),
            0,
            "readiness waiting must happen outside the daemon spawn gate"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_readiness_race_drops_spawn_gate_before_repolling() {
        let (mut sender, receiver) = UnixStream::pair().expect("socket pair");
        let drain = receiver.try_clone().expect("clone receiver for race");
        let dropped = Arc::new((std::sync::Mutex::new(0), std::sync::Condvar::new()));
        let barrier = Arc::new(ReadinessRaceSpawnBarrier {
            drain,
            entries: AtomicUsize::new(0),
            dropped: Arc::clone(&dropped),
        });
        let mut config = PublisherSocketConfig::for_test(PathBuf::from("/tmp/unused"), []);
        config.spawn_barrier = Some(barrier.clone());

        let receiver = std::thread::spawn(move || {
            let mut byte = [0_u8; 1];
            let chunk = receive_owned_request_chunk(
                &receiver,
                &mut byte,
                Instant::now() + Duration::from_secs(1),
                &config,
            )
            .expect("second readiness event is received");
            (chunk, byte)
        });

        sender.write_all(&[1]).expect("write first readiness byte");
        let (count, changed) = &*dropped;
        let first_drop = count.lock().expect("lock guard-drop count");
        let (first_drop, timeout) = changed
            .wait_timeout_while(first_drop, Duration::from_secs(1), |count| *count < 1)
            .expect("wait for first guard drop");
        assert!(!timeout.timed_out(), "EAGAIN must drop the spawn guard");
        drop(first_drop);

        sender.write_all(&[2]).expect("write second readiness byte");
        let (chunk, byte) = receiver.join().expect("receive thread completes");
        assert_eq!(chunk.bytes, 1);
        assert_eq!(byte, [2]);
        assert_eq!(barrier.entries.load(Ordering::SeqCst), 2);
        assert_eq!(*count.lock().expect("lock final guard-drop count"), 2);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn truncated_descriptor_control_is_owned_before_rejection() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("loopback listener");
        let duplicates = (0..=MAX_RECEIVED_DESCRIPTORS)
            .map(|_| nix::unistd::dup(&listener).expect("duplicate listener"))
            .collect::<Vec<_>>();
        let raw_descriptors = duplicates
            .iter()
            .map(AsRawFd::as_raw_fd)
            .collect::<Vec<_>>();
        let (sender, receiver) = UnixStream::pair().expect("socket pair");
        let sent = sendmsg::<nix::sys::socket::UnixAddr>(
            sender.as_raw_fd(),
            &[IoSlice::new(&[DescriptorPrelude::Listener as u8])],
            &[ControlMessage::ScmRights(&raw_descriptors)],
            MsgFlags::empty(),
            None,
        )
        .expect("send oversized descriptor control");
        assert_eq!(sent, 1);

        let mut byte = [0_u8; 1];
        let received = receive_owned_chunk(&receiver, &mut byte, MsgFlags::MSG_CMSG_CLOEXEC)
            .expect("receive truncated control while retaining installed descriptors");
        assert!(received.flags.contains(MsgFlags::MSG_CTRUNC));
        assert_eq!(received.descriptors.len(), MAX_RECEIVED_DESCRIPTORS);
        let installed = received
            .descriptors
            .iter()
            .map(AsRawFd::as_raw_fd)
            .collect::<Vec<_>>();
        for descriptor in &received.descriptors {
            let flags = nix::fcntl::fcntl(descriptor, FcntlArg::F_GETFD)
                .expect("installed descriptor remains owned");
            assert!(FdFlag::from_bits_truncate(flags).contains(FdFlag::FD_CLOEXEC));
        }
        drop(received);
        for descriptor in installed {
            // SAFETY: querying an invalid raw descriptor is defined to fail
            // with EBADF and does not dereference user memory.
            #[allow(unsafe_code)]
            let result = unsafe { libc::fcntl(descriptor, libc::F_GETFD) };
            assert_eq!(
                result, -1,
                "installed descriptor unexpectedly remained open"
            );
            assert_eq!(
                io::Error::last_os_error().raw_os_error(),
                Some(libc::EBADF),
                "every installed descriptor closes on rejection"
            );
        }
    }

    #[test]
    fn listener_front_door_collision_is_rejected() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("loopback listener");
        let port = listener.local_addr().expect("listener address").port();
        let duplicated = nix::unistd::dup(&listener).expect("duplicate listener");
        assert!(matches!(
            validate_listener(duplicated, &BTreeSet::from([port])),
            Err(PublisherSocketError::ListenerFrontDoorConflict(actual)) if actual == port
        ));
    }

    #[tokio::test]
    async fn stale_check_preserves_a_listener_with_a_full_backlog_without_waiting() {
        let temporary = tempfile::tempdir().unwrap();
        let run = temporary.path().join("run");
        let path = run.join("busy.sock");
        let barrier = publisher_spawn_barrier();
        // No ownership record: this must not be mistaken for a dead legacy
        // publisher just because Darwin refuses its full backlog.
        prepare_run_directory(&run, nix::unistd::geteuid().as_raw()).unwrap();
        let listener = StdUnixListener::bind(&path).unwrap();
        listener.set_nonblocking(true).unwrap();
        let identity = SocketFileIdentity::of(&fs::symlink_metadata(&path).unwrap());
        nix::sys::socket::listen(&listener, nix::sys::socket::Backlog::new(1).unwrap()).unwrap();
        let mut connections = Vec::new();
        let mut saturation_error = None;
        for _ in 0..16 {
            match connect_for_stale_check(&path, barrier.as_ref())
                .await
                .unwrap()
            {
                Ok(connection) => connections.push(connection),
                Err(error) => {
                    saturation_error = Some(error);
                    break;
                }
            }
        }
        let saturation_error =
            saturation_error.expect("fixture must actually fill its listener backlog");
        let started = Instant::now();
        let removal =
            remove_safe_stale_socket(&path, nix::unistd::geteuid().as_raw(), barrier.as_ref())
                .await;
        let after = fs::symlink_metadata(&path);
        assert!(
            matches!(&removal, Err(PublisherSocketError::UnsafeSocketOccupant(_))),
            "occupied backlog must not authorize stale-socket removal: \
             saturation={saturation_error:?}, removal={removal:?}, after={after:?}"
        );
        assert!(started.elapsed() < Duration::from_secs(2));
        let metadata = after.expect("occupied socket must remain present");
        assert_eq!(
            (metadata.dev(), metadata.ino()),
            (identity.device, identity.inode)
        );
        drop(connections);
        drop(listener);
        remove_owned_socket(&path, identity);
    }

    #[tokio::test]
    async fn stale_socket_cleanup_rejects_active_and_removes_inactive_occupants() {
        let temporary = tempfile::tempdir().expect("temporary directory");
        let run = temporary.path().join("run");
        let active_socket = run.join("active.sock");
        let stale_socket = run.join("stale.sock");
        prepare_run_directory(&run, nix::unistd::geteuid().as_raw()).expect("secure run dir");
        let spawn_barrier = publisher_spawn_barrier();
        let active_config = PublisherSocketConfig::for_current_user(
            active_socket.clone(),
            [],
            spawn_barrier.clone(),
        );
        let (listener, identity, ownership) =
            bind_socket(&active_config).await.expect("active socket");
        assert!(matches!(
            remove_safe_stale_socket(
                &active_socket,
                nix::unistd::geteuid().as_raw(),
                spawn_barrier.as_ref(),
            )
            .await,
            Err(PublisherSocketError::UnsafeSocketOccupant(_))
        ));
        assert!(active_socket.exists());
        drop(listener);
        remove_owned_socket(&active_socket, identity);
        drop(ownership);

        // A bound stream socket that was never placed into listening state is
        // the same refused-connect stale occupant left by a dead listener, but
        // cannot remain active if a parallel test child inherited its fd.
        let stale_descriptor = nix::sys::socket::socket(
            nix::sys::socket::AddressFamily::Unix,
            SockType::Stream,
            nix::sys::socket::SockFlag::empty(),
            None::<nix::sys::socket::SockProtocol>,
        )
        .expect("create stale socket fixture");
        make_close_on_exec(&stale_descriptor).expect("secure stale socket fixture");
        let stale_address = nix::sys::socket::UnixAddr::new(stale_socket.as_path())
            .expect("create stale socket address");
        nix::sys::socket::bind(stale_descriptor.as_raw_fd(), &stale_address)
            .expect("bind stale socket fixture");
        let mut ownership =
            SocketOwnership::acquire(&stale_socket, nix::unistd::geteuid().as_raw())
                .expect("own the fixture socket");
        ownership
            .record(SocketFileIdentity::of(
                &fs::symlink_metadata(&stale_socket).unwrap(),
            ))
            .expect("record the fixture socket before abandoning it");
        drop(stale_descriptor);
        drop(ownership);
        remove_safe_stale_socket(
            &stale_socket,
            nix::unistd::geteuid().as_raw(),
            spawn_barrier.as_ref(),
        )
        .await
        .expect("stale socket removed");
        assert!(!stale_socket.exists());
    }

    #[tokio::test]
    async fn publisher_listener_keeps_exclusive_ownership_until_it_closes() {
        let temporary = tempfile::tempdir().unwrap();
        let path = temporary.path().join("run/publisher.sock");
        let config =
            PublisherSocketConfig::for_current_user(path.clone(), [], publisher_spawn_barrier());
        let (listener, identity, ownership) = bind_socket(&config).await.unwrap();
        let competing = bind_socket(&config).await;
        assert!(matches!(
            competing,
            Err(PublisherSocketError::UnsafeSocketOccupant(_))
        ));
        assert_eq!(
            SocketFileIdentity::of(&fs::symlink_metadata(&path).unwrap()),
            identity
        );
        let held_flags = fcntl(&ownership.file, FcntlArg::F_GETFD).unwrap();
        assert!(FdFlag::from_bits_truncate(held_flags).contains(FdFlag::FD_CLOEXEC));
        drop(listener);
        remove_owned_socket(&path, identity);
        drop(ownership);
        let (next, next_identity, next_ownership) = bind_socket(&config).await.unwrap();
        drop(next);
        remove_owned_socket(&path, next_identity);
        drop(next_ownership);
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn macos_unrecorded_refused_socket_is_preserved_for_inspection() {
        let temporary = tempfile::tempdir().unwrap();
        let path = temporary.path().join("legacy.sock");
        let descriptor = nix::sys::socket::socket(
            nix::sys::socket::AddressFamily::Unix,
            SockType::Stream,
            nix::sys::socket::SockFlag::empty(),
            None::<nix::sys::socket::SockProtocol>,
        )
        .unwrap();
        make_close_on_exec(&descriptor).unwrap();
        nix::sys::socket::bind(
            descriptor.as_raw_fd(),
            &nix::sys::socket::UnixAddr::new(path.as_path()).unwrap(),
        )
        .unwrap();
        let identity = SocketFileIdentity::of(&fs::symlink_metadata(&path).unwrap());
        drop(descriptor);
        let refused = remove_safe_stale_socket(
            &path,
            nix::unistd::geteuid().as_raw(),
            publisher_spawn_barrier().as_ref(),
        )
        .await;
        assert!(matches!(
            refused,
            Err(PublisherSocketError::UnsafeSocketOccupant(_))
        ));
        assert_eq!(
            SocketFileIdentity::of(&fs::symlink_metadata(&path).unwrap()),
            identity
        );
        remove_owned_socket(&path, identity);
    }

    #[test]
    fn response_validation_is_exact_and_bounded() {
        assert!(validate_response_frame(&[0, 0, 0, 2, b'{', b'}']).is_ok());
        assert!(matches!(
            validate_response_frame(&[0, 0, 0, 1, b'{', b'}']),
            Err(PublisherSocketError::InvalidResponseFrame)
        ));
    }

    #[test]
    fn trailing_buffered_bytes_are_rejected() {
        let (mut sender, receiver) = UnixStream::pair().expect("socket pair");
        write_frame(&mut sender, &release_request(), None);
        sender.write_all(b"late").expect("trailing bytes write");
        sender
            .shutdown(std::net::Shutdown::Write)
            .expect("finish malformed publisher request");
        let config = PublisherSocketConfig::for_test(PathBuf::from("/tmp/unused"), []);
        assert!(matches!(
            receive_request(receiver, &config),
            Err(PublisherSocketError::InvalidDescriptorTransfer)
        ));
        let mut ignored = [0_u8; 1];
        let _ = sender.read(&mut ignored);
    }
}
