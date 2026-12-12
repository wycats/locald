//! Shared nonblocking Unix-socket creation, connect, poll, and peer-UID authentication helpers.

use super::{BackendError, BackendErrorKind};
use locald_publisher_protocol::AbsolutePath;
use nix::errno::Errno;
#[cfg(target_os = "macos")]
use nix::fcntl::{FcntlArg, FdFlag, OFlag, fcntl};
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use nix::sys::socket::sockopt::SocketError;
use nix::sys::socket::{AddressFamily, SockFlag, SockType, UnixAddr, connect, getsockopt, socket};
use std::io::Write as _;
use std::os::fd::{AsFd as _, AsRawFd as _, BorrowedFd};
use std::os::unix::net::UnixStream;
use std::time::Instant;

pub(super) struct SocketIoContext {
    pub(super) label: &'static str,
    pub(super) timeout_message: &'static str,
}

pub(super) const COMMAND_IO: SocketIoContext = SocketIoContext {
    label: "locald command",
    timeout_message: "locald command discovery exceeded its 5-second deadline",
};

pub(super) const PUBLISHER_IO: SocketIoContext = SocketIoContext {
    label: "locald publisher",
    timeout_message: "locald publisher I/O exceeded its operation deadline",
};

pub(super) fn connect_unix_before(
    socket_path: &AbsolutePath,
    deadline: Instant,
    context: &SocketIoContext,
) -> Result<UnixStream, BackendError> {
    let label = context.label;
    let descriptor = create_nonblocking_unix_socket_before(deadline).map_err(|error| {
        BackendError::new(
            BackendErrorKind::Io,
            format!("cannot create {label} socket: {error}"),
        )
    })?;
    let address = UnixAddr::new(socket_path.as_path()).map_err(|error| {
        BackendError::new(
            BackendErrorKind::Protocol,
            format!("invalid {label} socket path: {error}"),
        )
    })?;
    match connect(descriptor.as_raw_fd(), &address) {
        Ok(()) | Err(Errno::EISCONN) => {}
        Err(Errno::EINPROGRESS | Errno::EALREADY | Errno::EAGAIN) => {
            poll_fd_before(descriptor.as_fd(), PollFlags::POLLOUT, deadline, context)?;
            let socket_error = getsockopt(&descriptor, SocketError).map_err(|error| {
                BackendError::new(
                    BackendErrorKind::Unreachable,
                    format!("cannot inspect {label} connection: {error}"),
                )
            })?;
            if socket_error != 0 {
                return Err(BackendError::new(
                    BackendErrorKind::Unreachable,
                    format!(
                        "cannot connect to {label} socket: {}",
                        std::io::Error::from_raw_os_error(socket_error)
                    ),
                ));
            }
        }
        Err(error) => {
            return Err(BackendError::new(
                BackendErrorKind::Unreachable,
                format!("cannot connect to {label} socket: {error}"),
            ));
        }
    }
    Ok(UnixStream::from(descriptor))
}

pub(super) fn poll_fd_before(
    descriptor: BorrowedFd<'_>,
    events: PollFlags,
    deadline: Instant,
    context: &SocketIoContext,
) -> Result<(), BackendError> {
    let label = context.label;
    loop {
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .ok_or_else(|| {
                BackendError::new(BackendErrorKind::Unreachable, context.timeout_message)
            })?;
        let timeout = PollTimeout::try_from(remaining).unwrap_or(PollTimeout::MAX);
        let mut descriptors = [PollFd::new(descriptor, events)];
        match poll(&mut descriptors, timeout) {
            Ok(0) => {
                return Err(BackendError::new(
                    BackendErrorKind::Unreachable,
                    context.timeout_message,
                ));
            }
            Ok(_) => {
                let revents = descriptors[0].revents().unwrap_or(PollFlags::POLLNVAL);
                if revents.contains(PollFlags::POLLNVAL) {
                    return Err(BackendError::new(
                        BackendErrorKind::Io,
                        format!("{label} descriptor became invalid"),
                    ));
                }
                return Ok(());
            }
            Err(Errno::EINTR) => {}
            Err(error) => {
                return Err(BackendError::new(
                    BackendErrorKind::Io,
                    format!("cannot wait for {label} I/O: {error}"),
                ));
            }
        }
    }
}

pub(super) fn write_all_before(
    stream: &mut UnixStream,
    bytes: &[u8],
    deadline: Instant,
) -> Result<(), BackendError> {
    let mut written = 0;
    while written < bytes.len() {
        match stream.write(&bytes[written..]) {
            Ok(0) => {
                return Err(BackendError::new(
                    BackendErrorKind::Unreachable,
                    "locald closed discovery while receiving the request",
                ));
            }
            Ok(count) => written += count,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                poll_fd_before(stream.as_fd(), PollFlags::POLLOUT, deadline, &COMMAND_IO)?;
            }
            Err(error) => {
                return Err(BackendError::new(
                    BackendErrorKind::Unreachable,
                    format!("cannot send locald discovery request: {error}"),
                ));
            }
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
pub(super) fn authenticate_peer_uid(stream: &UnixStream) -> Result<u32, BackendError> {
    let (uid, _) = nix::unistd::getpeereid(stream).map_err(|error| {
        BackendError::new(
            BackendErrorKind::Authentication,
            format!("cannot authenticate locald command peer: {error}"),
        )
    })?;
    Ok(uid.as_raw())
}

#[cfg(target_os = "linux")]
pub(super) fn authenticate_peer_uid(stream: &UnixStream) -> Result<u32, BackendError> {
    let credentials =
        nix::sys::socket::getsockopt(stream, nix::sys::socket::sockopt::PeerCredentials).map_err(
            |error| {
                BackendError::new(
                    BackendErrorKind::Authentication,
                    format!("cannot authenticate locald command peer: {error}"),
                )
            },
        )?;
    Ok(credentials.uid())
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(super) fn authenticate_peer_uid(_stream: &UnixStream) -> Result<u32, BackendError> {
    Err(BackendError::new(
        BackendErrorKind::Authentication,
        "same-UID locald command authentication is unsupported on this platform",
    ))
}

/// Result of exactly one publisher-socket request/response connection.
#[derive(Clone, PartialEq, Eq)]
#[cfg(target_os = "linux")]
pub(super) fn create_nonblocking_unix_socket_before(
    _deadline: Instant,
) -> Result<std::os::fd::OwnedFd, Errno> {
    socket(
        AddressFamily::Unix,
        SockType::Stream,
        SockFlag::SOCK_CLOEXEC | SockFlag::SOCK_NONBLOCK,
        None,
    )
}

#[cfg(target_os = "macos")]
pub(super) fn create_nonblocking_unix_socket_before(
    deadline: Instant,
) -> Result<std::os::fd::OwnedFd, Errno> {
    create_nonblocking_unix_socket_before_with_barrier(
        crate::ProcessSpawnBarrier::global(),
        deadline,
        || {},
        || {},
    )
}

#[cfg(target_os = "macos")]
pub(super) fn create_nonblocking_unix_socket_before_with_barrier(
    barrier: &crate::ProcessSpawnBarrier,
    deadline: Instant,
    after_socket: impl FnOnce(),
    after_flags: impl FnOnce(),
) -> Result<std::os::fd::OwnedFd, Errno> {
    // Waiting here is safe because no descriptor exists yet. Reuse the
    // transport's absolute request deadline so contention is bounded without
    // burning an exact NotSent replay in a busy loop.
    let _acquisition = barrier
        .enter_descriptor_acquisition_before(deadline)
        .map_err(|_| Errno::EBUSY)?;
    if Instant::now() >= deadline {
        return Err(Errno::ETIMEDOUT);
    }
    create_nonblocking_unix_socket_after_acquisition(after_socket, after_flags)
}

#[cfg(all(target_os = "macos", test))]
pub(super) fn create_nonblocking_unix_socket_with_barrier(
    barrier: &crate::ProcessSpawnBarrier,
    after_socket: impl FnOnce(),
    after_flags: impl FnOnce(),
) -> Result<std::os::fd::OwnedFd, Errno> {
    // Darwin has no SOCK_CLOEXEC/SOCK_NONBLOCK creation flags. Exclude every
    // cooperating spawn or exec from socket() through both flag updates, so
    // the descriptor cannot cross an exec boundary in the transient window.
    let _acquisition = barrier
        .try_enter_descriptor_acquisition()
        .map_err(|_| Errno::EBUSY)?;
    create_nonblocking_unix_socket_after_acquisition(after_socket, after_flags)
}

#[cfg(target_os = "macos")]
fn create_nonblocking_unix_socket_after_acquisition(
    after_socket: impl FnOnce(),
    after_flags: impl FnOnce(),
) -> Result<std::os::fd::OwnedFd, Errno> {
    let descriptor = socket(
        AddressFamily::Unix,
        SockType::Stream,
        SockFlag::empty(),
        None,
    )?;
    after_socket();
    fcntl(&descriptor, FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC))?;
    fcntl(&descriptor, FcntlArg::F_SETFL(OFlag::O_NONBLOCK))?;
    after_flags();
    Ok(descriptor)
}
