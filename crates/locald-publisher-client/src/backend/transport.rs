//! Dedicated framed Unix publisher transport with `SCM_RIGHTS` listener transfer.

use super::unix_io::{PUBLISHER_IO, authenticate_peer_uid, connect_unix_before, poll_fd_before};
use super::{
    BackendError, BackendErrorKind, DeliveryCertainty, MAX_PUBLISHER_RESPONSE_BYTES,
    PUBLISHER_REQUEST_TIMEOUT, PublisherTransport, RESPONSE_CONTROL_WORDS, TransportFailure,
    TransportReply,
};
#[cfg(target_os = "macos")]
use locald_publisher_protocol::MACOS_PUBLISHER_AUDIT_TOKEN_PROOF_BYTES;
use locald_publisher_protocol::{
    AbsolutePath, DescriptorPrelude, EncodedRequestFrame, RESPONSE_HEADER_BYTES,
    parse_frame_body_length,
};
use nix::errno::Errno;
use nix::poll::PollFlags;
use nix::sys::socket::{ControlMessage, MsgFlags, UnixAddr, sendmsg};
use nix::unistd::Uid;
use std::io::{IoSlice, Write as _};
use std::net::Shutdown;
use std::os::fd::{AsFd as _, AsRawFd as _, BorrowedFd};
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

fn poll_fd_before_publisher(
    descriptor: BorrowedFd<'_>,
    events: PollFlags,
    deadline: Instant,
) -> Result<(), BackendError> {
    poll_fd_before(descriptor, events, deadline, &PUBLISHER_IO)
}

/// Strict production transport for locald's dedicated Unix publisher socket.
///
/// Every exchange uses a fresh close-on-exec, nonblocking connection and one
/// absolute deadline. The first semantic-frame byte carries the complete
/// `SCM_RIGHTS` contract. On macOS, the transport inserts the fixed native
/// audit-token proof after that byte and before the semantic frame's length;
/// Linux sends the encoded request-frame bytes unchanged. Response ancillary
/// data is never accepted.
///
/// On macOS, every process-spawn or direct-exec path in the publisher host must
/// hold the process-global [`crate::ProcessSpawnBarrier`] spawn permit. The
/// transport takes the exclusive side of that same barrier through successful
/// socket close-on-exec and nonblocking setup, and through disposal of any
/// unexpected descriptors installed while receiving a response.
#[derive(Debug, Clone, Copy, Default)]
pub struct UnixPublisherTransport;

impl PublisherTransport for UnixPublisherTransport {
    fn exchange(
        &self,
        publisher_socket: &AbsolutePath,
        request: &EncodedRequestFrame,
        listener: Option<BorrowedFd<'_>>,
    ) -> Result<TransportReply, TransportFailure> {
        validate_listener_contract(request, listener)?;
        let request_deadline = Instant::now()
            .checked_add(PUBLISHER_REQUEST_TIMEOUT)
            .ok_or_else(|| {
                publisher_failure(
                    DeliveryCertainty::NotSent,
                    BackendErrorKind::Io,
                    "publisher transport deadline overflowed",
                )
            })?;
        let mut stream = connect_unix_before(publisher_socket, request_deadline, &PUBLISHER_IO)
            .map_err(|error| {
                let certainty = if error.kind == BackendErrorKind::Protocol {
                    DeliveryCertainty::Fatal
                } else {
                    DeliveryCertainty::NotSent
                };
                TransportFailure::new(certainty, error)
            })?;
        let peer_uid = authenticate_publisher_peer(&stream)?;

        send_request_before(&mut stream, request, listener, request_deadline)?;
        stream.shutdown(Shutdown::Write).map_err(|error| {
            publisher_failure(
                DeliveryCertainty::OutcomeUnknown,
                BackendErrorKind::Unreachable,
                format!("cannot finish locald publisher request: {error}"),
            )
        })?;
        let response_deadline = Instant::now()
            .checked_add(Duration::from_millis(request.response_timeout_ms()))
            .ok_or_else(|| {
                publisher_failure(
                    DeliveryCertainty::OutcomeUnknown,
                    BackendErrorKind::Io,
                    "publisher response deadline overflowed",
                )
            })?;
        let response_frame = receive_response_before(&stream, response_deadline)?;

        Ok(TransportReply {
            peer_uid,
            response_frame,
        })
    }
}

pub(super) fn validate_listener_contract(
    request: &EncodedRequestFrame,
    listener: Option<BorrowedFd<'_>>,
) -> Result<(), TransportFailure> {
    let valid = matches!(
        (request.descriptor(), listener),
        (DescriptorPrelude::None, None) | (DescriptorPrelude::Listener, Some(_))
    );
    if valid {
        Ok(())
    } else {
        Err(publisher_failure(
            DeliveryCertainty::Fatal,
            BackendErrorKind::Protocol,
            "publisher listener descriptor does not match the encoded request contract",
        ))
    }
}

fn authenticate_publisher_peer(stream: &UnixStream) -> Result<u32, TransportFailure> {
    let peer_uid = authenticate_peer_uid(stream).map_err(|error| {
        TransportFailure::new(
            DeliveryCertainty::Fatal,
            BackendError {
                message: error.message.replace("command peer", "publisher peer"),
                ..error
            },
        )
    })?;
    let expected_uid = Uid::effective().as_raw();
    if peer_uid == expected_uid {
        Ok(peer_uid)
    } else {
        Err(publisher_failure(
            DeliveryCertainty::Fatal,
            BackendErrorKind::Authentication,
            format!("locald publisher peer UID {peer_uid} differs from client UID {expected_uid}"),
        ))
    }
}

fn send_request_before(
    stream: &mut UnixStream,
    request: &EncodedRequestFrame,
    listener: Option<BorrowedFd<'_>>,
    deadline: Instant,
) -> Result<(), TransportFailure> {
    let bytes = request.as_bytes();
    let Some(first_byte) = bytes.first() else {
        return Err(publisher_failure(
            DeliveryCertainty::Fatal,
            BackendErrorKind::Protocol,
            "publisher request frame is empty",
        ));
    };
    let mut request_start = Vec::with_capacity(1 + MACOS_REQUEST_PROOF_BYTES);
    request_start.push(*first_byte);
    #[cfg(target_os = "macos")]
    request_start.extend_from_slice(
        &current_macos_audit_token()
            .map_err(|error| TransportFailure::new(DeliveryCertainty::NotSent, error))?,
    );

    let start_written = loop {
        let iov = [IoSlice::new(&request_start)];
        let sent = listener.map_or_else(
            || sendmsg::<UnixAddr>(stream.as_raw_fd(), &iov, &[], MsgFlags::MSG_DONTWAIT, None),
            |listener| {
                let descriptors = [listener.as_raw_fd()];
                let control = [ControlMessage::ScmRights(&descriptors)];
                sendmsg::<UnixAddr>(
                    stream.as_raw_fd(),
                    &iov,
                    &control,
                    MsgFlags::MSG_DONTWAIT,
                    None,
                )
            },
        );
        match sent {
            Ok(sent @ 1..) if sent <= request_start.len() => break sent,
            Ok(0) => {
                return Err(publisher_failure(
                    DeliveryCertainty::NotSent,
                    BackendErrorKind::Unreachable,
                    "locald publisher closed before receiving the first request byte",
                ));
            }
            Ok(_) => {
                return Err(publisher_failure(
                    DeliveryCertainty::OutcomeUnknown,
                    BackendErrorKind::Protocol,
                    "locald publisher reported an invalid initial request byte count",
                ));
            }
            Err(Errno::EINTR) => {}
            Err(Errno::EAGAIN) => {
                poll_fd_before_publisher(stream.as_fd(), PollFlags::POLLOUT, deadline)
                    .map_err(|error| TransportFailure::new(DeliveryCertainty::NotSent, error))?;
            }
            Err(error) => {
                return Err(publisher_failure(
                    DeliveryCertainty::NotSent,
                    BackendErrorKind::Unreachable,
                    format!("cannot send first locald publisher request byte: {error}"),
                ));
            }
        }
    };

    let mut proof_written = start_written;
    while proof_written < request_start.len() {
        match stream.write(&request_start[proof_written..]) {
            Ok(0) => {
                return Err(publisher_failure(
                    DeliveryCertainty::OutcomeUnknown,
                    BackendErrorKind::Unreachable,
                    "locald publisher closed while receiving the process-identity proof",
                ));
            }
            Ok(count) => proof_written += count,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                poll_fd_before_publisher(stream.as_fd(), PollFlags::POLLOUT, deadline).map_err(
                    |error| TransportFailure::new(DeliveryCertainty::OutcomeUnknown, error),
                )?;
            }
            Err(error) => {
                return Err(publisher_failure(
                    DeliveryCertainty::OutcomeUnknown,
                    BackendErrorKind::Unreachable,
                    format!("cannot send locald publisher process-identity proof: {error}"),
                ));
            }
        }
    }

    let mut written = 1;
    while written < bytes.len() {
        match stream.write(&bytes[written..]) {
            Ok(0) => {
                return Err(publisher_failure(
                    DeliveryCertainty::OutcomeUnknown,
                    BackendErrorKind::Unreachable,
                    "locald publisher closed while receiving the request",
                ));
            }
            Ok(count) => written += count,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                poll_fd_before_publisher(stream.as_fd(), PollFlags::POLLOUT, deadline).map_err(
                    |error| TransportFailure::new(DeliveryCertainty::OutcomeUnknown, error),
                )?;
            }
            Err(error) => {
                return Err(publisher_failure(
                    DeliveryCertainty::OutcomeUnknown,
                    BackendErrorKind::Unreachable,
                    format!("cannot send locald publisher request: {error}"),
                ));
            }
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
const MACOS_REQUEST_PROOF_BYTES: usize = MACOS_PUBLISHER_AUDIT_TOKEN_PROOF_BYTES;
#[cfg(not(target_os = "macos"))]
const MACOS_REQUEST_PROOF_BYTES: usize = 0;

#[cfg(target_os = "macos")]
fn current_macos_audit_token() -> Result<[u8; MACOS_PUBLISHER_AUDIT_TOKEN_PROOF_BYTES], BackendError>
{
    locald_utils::unix_cmsg::current_macos_audit_token()
        .map_err(|error| BackendError::new(BackendErrorKind::Authentication, error))
}

fn receive_response_before(
    stream: &UnixStream,
    deadline: Instant,
) -> Result<Vec<u8>, TransportFailure> {
    let mut response = Vec::new();
    let mut expected = None;
    loop {
        let mut chunk = [0_u8; 4096];
        let received = receive_publisher_chunk(stream.as_raw_fd(), &mut chunk);
        let (count, flags, had_control) = match received {
            Ok(message) => message,
            Err(Errno::EINTR) => continue,
            Err(Errno::EAGAIN) => {
                poll_fd_before_publisher(stream.as_fd(), PollFlags::POLLIN, deadline).map_err(
                    |error| TransportFailure::new(DeliveryCertainty::OutcomeUnknown, error),
                )?;
                continue;
            }
            Err(error) => {
                return Err(publisher_receive_failure(error));
            }
        };
        if had_control || flags.intersects(MsgFlags::MSG_TRUNC | MsgFlags::MSG_CTRUNC) {
            return Err(publisher_failure(
                DeliveryCertainty::OutcomeUnknown,
                BackendErrorKind::Protocol,
                "locald publisher response carried ancillary data or was truncated",
            ));
        }
        if count == 0 {
            return finish_publisher_response(response, expected);
        }
        response.extend_from_slice(&chunk[..count]);

        if response.len() > MAX_PUBLISHER_RESPONSE_BYTES {
            return Err(publisher_failure(
                DeliveryCertainty::OutcomeUnknown,
                BackendErrorKind::Protocol,
                "locald publisher response exceeds the protocol frame bound",
            ));
        }
        if expected.is_none() && response.len() >= RESPONSE_HEADER_BYTES {
            let header: [u8; RESPONSE_HEADER_BYTES] =
                response[..RESPONSE_HEADER_BYTES].try_into().map_err(|_| {
                    publisher_failure(
                        DeliveryCertainty::OutcomeUnknown,
                        BackendErrorKind::Protocol,
                        "locald publisher response has an invalid length prefix",
                    )
                })?;
            let body_length = parse_frame_body_length(header).map_err(|_| {
                publisher_failure(
                    DeliveryCertainty::OutcomeUnknown,
                    BackendErrorKind::Protocol,
                    "locald publisher response exceeds the protocol JSON bound",
                )
            })?;
            expected = Some(RESPONSE_HEADER_BYTES + body_length);
        }
        if expected.is_some_and(|expected| response.len() > expected) {
            return Err(publisher_failure(
                DeliveryCertainty::OutcomeUnknown,
                BackendErrorKind::Protocol,
                "locald publisher response contains trailing bytes",
            ));
        }
    }
}

pub(super) fn publisher_receive_failure(error: Errno) -> TransportFailure {
    publisher_failure(
        DeliveryCertainty::OutcomeUnknown,
        BackendErrorKind::Unreachable,
        format!("cannot receive locald publisher response: {error}"),
    )
}

#[cfg(not(target_os = "macos"))]
fn receive_publisher_chunk(
    descriptor: std::os::fd::RawFd,
    chunk: &mut [u8],
) -> Result<(usize, MsgFlags, bool), Errno> {
    receive_publisher_chunk_unlocked(descriptor, chunk, || {}, |_| {}, || {})
}

#[cfg(target_os = "macos")]
fn receive_publisher_chunk(
    descriptor: std::os::fd::RawFd,
    chunk: &mut [u8],
) -> Result<(usize, MsgFlags, bool), Errno> {
    receive_publisher_chunk_with_barrier(
        crate::ProcessSpawnBarrier::global(),
        descriptor,
        chunk,
        || {},
        |_| {},
        || {},
    )
}

#[cfg(target_os = "macos")]
pub(super) fn receive_publisher_chunk_with_barrier(
    barrier: &crate::ProcessSpawnBarrier,
    descriptor: std::os::fd::RawFd,
    chunk: &mut [u8],
    after_receive: impl FnOnce(),
    after_descriptor_closed: impl FnMut(std::os::fd::RawFd),
    after_control_cleanup: impl FnOnce(),
) -> Result<(usize, MsgFlags, bool), Errno> {
    // Darwin has no MSG_CMSG_CLOEXEC. Exclude every cooperating spawn or exec
    // before recvmsg can install an unexpected descriptor, and retain the
    // exclusion until every installed descriptor has been secured and closed.
    let _acquisition = barrier
        .try_enter_descriptor_acquisition()
        .map_err(|_| Errno::EBUSY)?;
    receive_publisher_chunk_unlocked(
        descriptor,
        chunk,
        after_receive,
        after_descriptor_closed,
        after_control_cleanup,
    )
}

pub(super) fn receive_publisher_chunk_unlocked(
    descriptor: std::os::fd::RawFd,
    chunk: &mut [u8],
    after_receive: impl FnOnce(),
    mut after_descriptor_closed: impl FnMut(std::os::fd::RawFd),
    after_control_cleanup: impl FnOnce(),
) -> Result<(usize, MsgFlags, bool), Errno> {
    let received = locald_utils::unix_cmsg::receive_owned_chunk::<RESPONSE_CONTROL_WORDS>(
        descriptor,
        chunk,
        publisher_recv_flags(),
    )?;
    after_receive();
    for owned in received.descriptors {
        let raw = owned.as_raw_fd();
        // Mark close-on-exec before closing so no concurrent fork/exec can inherit it.
        let _ = nix::fcntl::fcntl(
            &owned,
            nix::fcntl::FcntlArg::F_SETFD(nix::fcntl::FdFlag::FD_CLOEXEC),
        )
        .ok();
        drop(owned);
        after_descriptor_closed(raw);
    }
    after_control_cleanup();
    Ok((received.bytes, received.flags, received.had_control))
}

fn finish_publisher_response(
    response: Vec<u8>,
    expected: Option<usize>,
) -> Result<Vec<u8>, TransportFailure> {
    let Some(expected) = expected else {
        return Err(publisher_failure(
            DeliveryCertainty::OutcomeUnknown,
            BackendErrorKind::Protocol,
            "locald publisher closed with a truncated response header",
        ));
    };
    if response.len() == expected {
        Ok(response)
    } else {
        Err(publisher_failure(
            DeliveryCertainty::OutcomeUnknown,
            BackendErrorKind::Protocol,
            "locald publisher closed with a truncated response body",
        ))
    }
}

#[cfg(target_os = "linux")]
const fn publisher_recv_flags() -> MsgFlags {
    MsgFlags::MSG_DONTWAIT.union(MsgFlags::MSG_CMSG_CLOEXEC)
}

#[cfg(not(target_os = "linux"))]
const fn publisher_recv_flags() -> MsgFlags {
    MsgFlags::MSG_DONTWAIT
}

fn publisher_failure(
    certainty: DeliveryCertainty,
    kind: BackendErrorKind,
    message: impl Into<String>,
) -> TransportFailure {
    TransportFailure::new(certainty, BackendError::new(kind, message))
}
