//! Publisher socket run-directory preparation, ownership locking, and stale-socket cleanup.

#[cfg(target_os = "macos")]
use super::STARTUP_DESCRIPTOR_WAIT;
#[cfg(target_os = "linux")]
use super::peer_auth::linux_pidfd_proc_pid;
use super::{
    PUBLISHER_SOCKET_MODE, PublisherSocketConfig, PublisherSocketError, PublisherSpawnBarrier,
    RUN_DIRECTORY_MODE,
};
use nix::fcntl::{FcntlArg, FdFlag, fcntl};
use nix::sys::socket::SockType;
#[cfg(target_os = "linux")]
use nix::sys::socket::getsockopt;
use std::fs;
use std::io::{self, Read as _, Seek as _, Write as _};
use std::os::fd::AsRawFd as _;
use std::os::unix::fs::{
    FileTypeExt as _, MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _,
};
use std::os::unix::net::{UnixListener as StdUnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
#[cfg(target_os = "macos")]
use std::time::Instant;
use tracing::warn;

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SocketFileIdentity {
    pub(super) device: u64,
    pub(super) inode: u64,
    changed: i64,
    changed_ns: i64,
}

impl SocketFileIdentity {
    pub(super) fn of(metadata: &fs::Metadata) -> Self {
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
pub(super) struct SocketOwnership {
    pub(super) file: fs::File,
    previous: Option<SocketFileIdentity>,
}

impl SocketOwnership {
    pub(super) fn acquire(path: &Path, expected_uid: u32) -> Result<Self, PublisherSocketError> {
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

    pub(super) fn record(
        &mut self,
        identity: SocketFileIdentity,
    ) -> Result<(), PublisherSocketError> {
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

pub(super) async fn bind_socket(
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
    let listener = {
        let guard = super::acquire_spawn_barrier_with_retry(
            config.spawn_barrier.as_ref(),
            Some(Instant::now() + STARTUP_DESCRIPTOR_WAIT),
        )
        .await?;
        let listener =
            StdUnixListener::bind(&config.socket_path).map_err(PublisherSocketError::Bind)?;
        drop(guard);
        listener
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

pub(super) fn prepare_run_directory(
    path: &Path,
    expected_uid: u32,
) -> Result<(), PublisherSocketError> {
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

pub(super) async fn remove_safe_stale_socket(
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
pub(super) async fn connect_for_stale_check(
    path: &Path,
    _spawn_barrier: Option<&Arc<dyn PublisherSpawnBarrier>>,
) -> Result<io::Result<UnixStream>, PublisherSocketError> {
    Ok(nonblocking_stale_connection(path))
}

#[cfg(target_os = "macos")]
pub(super) async fn connect_for_stale_check(
    path: &Path,
    spawn_barrier: Option<&Arc<dyn PublisherSpawnBarrier>>,
) -> Result<io::Result<UnixStream>, PublisherSocketError> {
    let guard = super::acquire_spawn_barrier_with_retry(
        spawn_barrier,
        Some(Instant::now() + STARTUP_DESCRIPTOR_WAIT),
    )
    .await?;
    let connection = nonblocking_stale_connection(path);
    drop(guard);
    Ok(connection)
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

pub(super) fn remove_owned_socket(path: &Path, identity: SocketFileIdentity) {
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
pub(super) fn ensure_supported_platform() -> Result<(), PublisherSocketError> {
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
pub(super) const fn ensure_supported_platform() -> Result<(), PublisherSocketError> {
    Ok(())
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(super) const fn ensure_supported_platform() -> Result<(), PublisherSocketError> {
    Err(PublisherSocketError::UnsupportedPlatform)
}

#[cfg(any(target_os = "linux", test))]
pub(super) fn require_linux_peer_identity_capability(
    observe_peer: impl FnOnce() -> Result<u32, PublisherSocketError>,
) -> Result<(), PublisherSocketError> {
    match observe_peer() {
        Ok(pid) if pid > 0 => Ok(()),
        Ok(_) | Err(_) => Err(PublisherSocketError::UnsupportedPlatform),
    }
}
