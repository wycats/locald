//! IPC utilities.

use crate::env::is_sandbox_active;
use std::path::PathBuf;
use thiserror::Error;

/// Errors related to IPC configuration.
#[derive(Error, Debug, Clone, Copy, PartialEq, Eq)]
pub enum IpcError {
    /// `LOCALD_SOCKET` is set but `LOCALD_SANDBOX_ACTIVE` is not.
    #[error("LOCALD_SOCKET is not allowed without LOCALD_SANDBOX_ACTIVE")]
    SocketEnvNotAllowed,
}

/// Returns the path to the locald IPC socket.
///
/// # Errors
///
/// Returns `IpcError::SocketEnvNotAllowed` if `LOCALD_SOCKET` is set but `LOCALD_SANDBOX_ACTIVE` is not.
pub fn socket_path() -> Result<PathBuf, IpcError> {
    let socket_env = std::env::var("LOCALD_SOCKET");

    if socket_env.is_ok() && !is_sandbox_active() {
        return Err(IpcError::SocketEnvNotAllowed);
    }

    socket_env.map_or_else(
        |_| Ok(PathBuf::from("/tmp/locald.sock")),
        |path| Ok(PathBuf::from(path)),
    )
}

/// Send a request to the locald daemon and return the response.
///
/// This is a basic blocking IPC client. For richer error handling
/// (distinguishing not-running vs connection-refused, etc.), use
/// the CLI's `client::send_request` instead.
///
/// # Errors
///
/// Returns an error if the socket cannot be connected to, or if
/// serialization/deserialization fails.
pub fn send_request(request: &[u8]) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    let mut stream = connect_before(&socket_path()?, deadline)?;
    write_before(&mut stream, request, deadline)?;
    Ok(read_before(&mut stream, deadline, 16 * 1024 * 1024, false)?)
}

/// Connect without letting a full Unix listener backlog defeat a control deadline.
/// Descriptor acquisition also excludes concurrent process spawns on macOS.
///
/// # Errors
/// Returns path, connection, descriptor-barrier or deadline errors.
pub fn connect_before(
    path: &std::path::Path,
    deadline: std::time::Instant,
) -> std::io::Result<std::os::unix::net::UnixStream> {
    use nix::sys::socket::{AddressFamily, SockFlag, SockType, UnixAddr, connect, socket};
    use std::os::fd::AsRawFd;
    let guard = crate::process_spawn::ProcessSpawnBarrier::global()
        .enter_descriptor_acquisition_before(deadline)
        .map_err(std::io::Error::other)?;
    let fd = socket(
        AddressFamily::Unix,
        SockType::Stream,
        SockFlag::empty(),
        None,
    )?;
    nix::fcntl::fcntl(&fd, nix::fcntl::F_SETFD(nix::fcntl::FdFlag::FD_CLOEXEC))?;
    let stream = std::os::unix::net::UnixStream::from(fd);
    stream.set_nonblocking(true)?;
    drop(guard);
    match connect(stream.as_raw_fd(), &UnixAddr::new(path)?) {
        Ok(()) => {}
        Err(nix::errno::Errno::EINPROGRESS) => {
            use std::os::fd::AsFd;
            loop {
                let remaining = remaining(deadline)?;
                let mut fds = [nix::poll::PollFd::new(
                    stream.as_fd(),
                    nix::poll::PollFlags::POLLOUT,
                )];
                let timeout =
                    nix::poll::PollTimeout::try_from(remaining).map_err(std::io::Error::other)?;
                match nix::poll::poll(&mut fds, timeout) {
                    Ok(0) => return Err(std::io::ErrorKind::TimedOut.into()),
                    Ok(_) => break,
                    Err(nix::errno::Errno::EINTR) => {}
                    Err(error) => return Err(error.into()),
                }
            }
            if let Some(error) = stream.take_error()? {
                return Err(error);
            }
        }
        Err(error) => return Err(error.into()),
    }
    stream.set_nonblocking(false)?;
    Ok(stream)
}

fn remaining(deadline: std::time::Instant) -> std::io::Result<std::time::Duration> {
    deadline
        .checked_duration_since(std::time::Instant::now())
        .filter(|left| !left.is_zero())
        .ok_or_else(|| std::io::ErrorKind::TimedOut.into())
}

fn wait_ready(
    stream: &std::os::unix::net::UnixStream,
    events: nix::poll::PollFlags,
    deadline: std::time::Instant,
) -> std::io::Result<()> {
    use std::os::fd::AsFd;
    loop {
        let timeout = nix::poll::PollTimeout::try_from(remaining(deadline)?)
            .map_err(std::io::Error::other)?;
        let mut fds = [nix::poll::PollFd::new(stream.as_fd(), events)];
        match nix::poll::poll(&mut fds, timeout) {
            Ok(0) => return Err(std::io::ErrorKind::TimedOut.into()),
            Ok(_) => return Ok(()),
            Err(nix::errno::Errno::EINTR) => {}
            Err(error) => return Err(error.into()),
        }
    }
}

/// Write under one absolute deadline, including partial writes.
///
/// Leaves the stream nonblocking for further deadline-controlled operations.
/// # Errors
/// Returns transport errors or timeout before all bytes are sent.
pub fn write_before(
    stream: &mut std::os::unix::net::UnixStream,
    mut bytes: &[u8],
    deadline: std::time::Instant,
) -> std::io::Result<()> {
    use std::io::Write;
    stream.set_nonblocking(true)?;
    while !bytes.is_empty() {
        remaining(deadline)?;
        match stream.write(bytes) {
            Ok(0) => return Err(std::io::ErrorKind::WriteZero.into()),
            Ok(count) => bytes = &bytes[count..],
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                wait_ready(stream, nix::poll::PollFlags::POLLOUT, deadline)?;
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

/// Read a bounded response under one absolute deadline, optionally ending at newline.
///
/// Leaves the stream nonblocking. Polling avoids changing `SO_RCVTIMEO` after a
/// peer has closed; Darwin can reject that socket option even with unread data.
/// # Errors
/// Returns transport errors, timeout, or a response exceeding the limit.
pub fn read_before(
    stream: &mut std::os::unix::net::UnixStream,
    deadline: std::time::Instant,
    limit: usize,
    newline: bool,
) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    stream.set_nonblocking(true)?;
    let mut result = Vec::new();
    loop {
        remaining(deadline)?;
        let mut chunk = [0; 4096];
        match stream.read(&mut chunk) {
            Ok(0) => return Ok(result),
            Ok(count) => {
                if result.len().saturating_add(count) > limit {
                    return Err(std::io::Error::other("control response exceeds size limit"));
                }
                result.extend_from_slice(&chunk[..count]);
                if newline && result.contains(&b'\n') {
                    return Ok(result);
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                wait_ready(stream, nix::poll::PollFlags::POLLIN, deadline)?;
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
}

#[cfg(test)]
mod control_deadline_tests {
    use super::*;
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::time::{Duration, Instant};

    #[test]
    fn a_closed_peer_can_still_have_a_complete_unread_reply() {
        use std::io::Write;
        let (mut reader, mut writer) = UnixStream::pair().unwrap();
        writer.write_all(b"complete response").unwrap();
        drop(writer);
        assert_eq!(
            read_before(
                &mut reader,
                Instant::now() + Duration::from_secs(1),
                1024,
                false
            )
            .unwrap(),
            b"complete response"
        );
    }

    #[test]
    fn a_peer_that_does_not_read_cannot_extend_the_write_deadline() {
        let (mut writer, _reader) = UnixStream::pair().unwrap();
        let started = Instant::now();
        let bytes = vec![0; 4 * 1024 * 1024];
        let error =
            write_before(&mut writer, &bytes, started + Duration::from_millis(75)).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn partial_input_does_not_extend_the_deadline() {
        use std::io::Write;
        let (mut reader, mut writer) = UnixStream::pair().unwrap();
        let worker = std::thread::spawn(move || {
            for _ in 0..20 {
                if writer.write_all(b"a").is_err() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        });
        let started = Instant::now();
        assert!(read_before(&mut reader, started + Duration::from_millis(75), 1024, true).is_err());
        assert!(started.elapsed() < Duration::from_millis(250));
        drop(reader);
        worker.join().unwrap();
    }

    #[test]
    fn full_listener_backlog_cannot_block_control_indefinitely() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("socket");
        let listener = UnixListener::bind(&path).unwrap();
        // UnixListener's default backlog is platform-dependent (Linux can
        // admit more than 1024 clients). Control the kernel queue explicitly.
        nix::sys::socket::listen(&listener, nix::sys::socket::Backlog::new(1).unwrap()).unwrap();
        listener.set_nonblocking(true).unwrap();
        let mut clients = Vec::new();
        let mut filled = false;
        for _ in 0..16 {
            let started = Instant::now();
            let result = connect_before(&path, started + Duration::from_millis(100));
            assert!(started.elapsed() < Duration::from_secs(1));
            match result {
                Ok(stream) => clients.push(stream),
                Err(error) => {
                    assert!(
                        matches!(
                            error.kind(),
                            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                        ) || (cfg!(target_os = "macos")
                            && error.kind() == std::io::ErrorKind::ConnectionRefused),
                        "expected a full queue, got {error:?}"
                    );
                    filled = true;
                    break;
                }
            }
        }
        assert!(!clients.is_empty(), "fixture must first admit a connection");
        assert!(filled, "fixture must actually fill the accept backlog");
        // Darwin can refuse a full queue. Prove the listener is still live
        // and draining a pending connection makes room for another client.
        let (_accepted, _) = listener.accept().unwrap();
        let _replacement = connect_before(&path, Instant::now() + Duration::from_secs(1)).unwrap();
        drop(listener);
    }
}
