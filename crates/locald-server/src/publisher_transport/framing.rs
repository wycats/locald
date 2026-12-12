//! Publisher connection framing, descriptor receipt, peer-close monitoring, and response writing.

use super::listener_validation::validate_listener;
#[cfg(not(target_os = "macos"))]
use super::peer_auth::observe_peer_principal;
#[cfg(target_os = "macos")]
use super::peer_auth::{
    MacOsAuditToken, MacOsPeerIdentity, observe_macos_peer_principal, validate_current_macos_peer,
};
use super::{
    PEER_CLOSE_POLL_INTERVAL, PublisherRequestContext, PublisherRequestHandler,
    PublisherSocketConfig, PublisherSocketError, RECEIVE_CONTROL_WORDS, REQUEST_FIXED_BYTES,
    RESPONSE_FIXED_BYTES,
};
#[cfg(target_os = "macos")]
use locald_publisher_protocol::MACOS_PUBLISHER_AUDIT_TOKEN_PROOF_BYTES;
use locald_publisher_protocol::{
    DescriptorPrelude, FRAME_TIMEOUT_MS, FrameError, MAX_FRAME_JSON_BYTES, ProtocolError,
    RequestEnvelope, ResponseEnvelope, StableErrorCode, decode_request_frame,
    encode_response_frame,
};
use nix::fcntl::{FcntlArg, FdFlag, fcntl};
#[cfg(target_os = "macos")]
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use nix::sys::socket::MsgFlags;
use std::io::{self, Write as _};
#[cfg(target_os = "macos")]
use std::os::fd::AsFd as _;
use std::os::fd::{AsRawFd as _, OwnedFd};
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::oneshot;
use tokio::time::MissedTickBehavior;
use tracing::debug;

pub(super) enum ReceivedRequest {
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

pub(super) async fn serve_connection(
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

pub(super) fn peer_connection_closed(stream: &UnixStream) -> io::Result<bool> {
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

pub(super) fn receive_request(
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
            user_id: principal.uid(),
            process_id: principal.pid(),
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

pub(super) fn semantic_frame_rejection(error: &FrameError) -> Option<ProtocolError> {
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

pub(super) fn receive_owned_request_chunk(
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
        let remaining = remaining_frame_timeout(deadline)?;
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

pub(super) struct OwnedReceive {
    pub(super) bytes: usize,
    pub(super) flags: MsgFlags,
    pub(super) descriptors: Vec<OwnedFd>,
    pub(super) unexpected_control: bool,
}

pub(super) fn receive_owned_chunk(
    stream: &UnixStream,
    buffer: &mut [u8],
    flags: MsgFlags,
) -> Result<OwnedReceive, nix::errno::Errno> {
    let received = locald_utils::unix_cmsg::receive_owned_chunk::<RECEIVE_CONTROL_WORDS>(
        stream.as_raw_fd(),
        buffer,
        flags,
    )?;
    Ok(OwnedReceive {
        bytes: received.bytes,
        flags: received.flags,
        descriptors: received.descriptors,
        unexpected_control: received.unexpected_control,
    })
}

pub(super) fn make_close_on_exec(descriptor: &OwnedFd) -> Result<(), PublisherSocketError> {
    make_close_on_exec_io(descriptor).map_err(PublisherSocketError::Io)
}

pub(super) fn make_close_on_exec_io(descriptor: &OwnedFd) -> io::Result<()> {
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

pub(super) fn validate_response_frame(response: &[u8]) -> Result<(), PublisherSocketError> {
    let header: [u8; RESPONSE_FIXED_BYTES] = response
        .get(..RESPONSE_FIXED_BYTES)
        .and_then(|slice| slice.try_into().ok())
        .ok_or(PublisherSocketError::InvalidResponseFrame)?;
    let body_length = locald_publisher_protocol::parse_frame_body_length(header)
        .map_err(|_| PublisherSocketError::InvalidResponseFrame)?;
    if response.len() != RESPONSE_FIXED_BYTES.saturating_add(body_length) {
        return Err(PublisherSocketError::InvalidResponseFrame);
    }
    Ok(())
}

fn remaining_frame_timeout(deadline: Instant) -> Result<Duration, PublisherSocketError> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|remaining| !remaining.is_zero())
        .ok_or(PublisherSocketError::FrameTimeout)
}

#[cfg(not(target_os = "macos"))]
fn set_remaining_read_timeout(
    stream: &UnixStream,
    deadline: Instant,
) -> Result<(), PublisherSocketError> {
    let remaining = remaining_frame_timeout(deadline)?;
    stream
        .set_read_timeout(Some(remaining))
        .map_err(PublisherSocketError::Io)
}

fn set_remaining_write_timeout(
    stream: &UnixStream,
    deadline: Instant,
) -> Result<(), PublisherSocketError> {
    let remaining = remaining_frame_timeout(deadline)?;
    stream
        .set_write_timeout(Some(remaining))
        .map_err(PublisherSocketError::Io)
}
