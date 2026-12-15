use std::fs::File;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use locald_publisher_protocol::PUBLISHER_SOCKET_RELATIVE_PATH;

use super::fs::{
    ensure_directory, remove_owner_directory_tree, remove_owner_regular_file,
    remove_publisher_record_for_owner, remove_stale_command_socket_for_owner,
    remove_stale_publisher_socket_for_owner,
};
use super::launchctl;
use super::paths::{InstallationPaths, SetupOwner, launch_agent_plist_path, launch_agent_service};
use super::setup::{SetupPlatform, SystemPlatform, resolve_setup_owner};

const DAEMON_QUIESCENCE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
const DAEMON_QUIESCENCE_WINDOW: std::time::Duration = std::time::Duration::from_millis(500);
const DAEMON_SHUTDOWN_REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1);
const DAEMON_QUIESCENCE_POLL: std::time::Duration = std::time::Duration::from_millis(50);

pub(super) fn quiesce_runtime_transactionally<T>(
    bootout: impl FnOnce() -> Result<()>,
    stop_daemon: impl FnOnce() -> Result<T>,
    restore_launch_agent: impl FnOnce() -> Result<()>,
) -> Result<T> {
    bootout()?;
    match stop_daemon() {
        Ok(guard) => Ok(guard),
        Err(quiescence_error) => match restore_launch_agent() {
            Ok(()) => Err(quiescence_error),
            Err(restart_error) => Err(quiescence_error.context(format!(
                "the daemon could not be quiesced and the locald LaunchAgent could not be restored: {restart_error:#}"
            ))),
        },
    }
}

pub(super) fn bootout_launch_agent(owner: &SetupOwner) -> Result<()> {
    let service = launch_agent_service(owner.uid);
    launchctl::bootout_if_present(&service, "menu bar agent")
}

pub(super) struct DaemonQuiescence {
    pub(super) _catalog_writer_lock: File,
    pub(super) command_socket: PathBuf,
    pub(super) daemon_was_running: bool,
}

/// One fail-closed macOS teardown transaction.
///
/// The catalog-writer lock remains held until the authoritative installation
/// record is removed, preventing a `LaunchAgent` or manual daemon restart from
/// racing artifact retirement.
pub(crate) struct MacOsTeardownTransaction {
    pub(super) owner: SetupOwner,
    pub(super) daemon_quiescence: DaemonQuiescence,
}

impl MacOsTeardownTransaction {
    /// Remove the owner-controlled menu bar agent bundle and any legacy bare
    /// agent binary while daemon restart remains fenced.
    pub(crate) fn remove_agent_binary(&self) -> Result<()> {
        let data = self.owner.home.join("Library/Application Support/locald");
        let bundle_path = data.join(locald_utils::agent::AGENT_BUNDLE_NAME);
        let legacy_path = data.join(locald_utils::agent::AGENT_LEGACY_BINARY_NAME);
        remove_owner_directory_tree(&self.owner, &bundle_path, "menu bar agent bundle")?;
        remove_owner_regular_file(&self.owner, &legacy_path, "legacy menu bar agent")
    }

    /// Remove the authoritative record last and complete the transaction.
    pub(crate) fn remove_publisher_record(self) -> Result<()> {
        remove_stale_command_socket_for_owner(&self.owner, &self.daemon_quiescence.command_socket)?;
        let path = InstallationPaths::publisher_installation_for_owner(&self.owner);
        let publisher_socket = path
            .parent()
            .context("publisher installation record has no data directory")?
            .join(PUBLISHER_SOCKET_RELATIVE_PATH);
        remove_stale_publisher_socket_for_owner(&self.owner, &publisher_socket)?;
        remove_publisher_record_for_owner(&self.owner, &path)
    }
}

/// Stop `launchd` and the user daemon, remove the `LaunchAgent` plist, and retain
/// the daemon's catalog-writer lock for the rest of teardown.
pub(crate) fn begin_teardown_transaction() -> Result<MacOsTeardownTransaction> {
    let owner = resolve_setup_owner()?;
    let launch_agent = launch_agent_plist_path(&owner.home);
    let platform = SystemPlatform;
    begin_teardown_transaction_with(
        &owner,
        &launch_agent,
        || bootout_launch_agent(&owner),
        || stop_user_daemon(&owner),
        || platform.start_launch_agent(&owner, &launch_agent),
    )
}

pub(super) fn begin_teardown_transaction_with(
    owner: &SetupOwner,
    launch_agent: &Path,
    bootout: impl FnOnce() -> Result<()>,
    stop_daemon: impl FnOnce() -> Result<DaemonQuiescence>,
    restore_launch_agent: impl FnOnce() -> Result<()>,
) -> Result<MacOsTeardownTransaction> {
    let daemon_quiescence =
        quiesce_runtime_transactionally(bootout, stop_daemon, restore_launch_agent)?;
    remove_owner_regular_file(owner, launch_agent, "LaunchAgent plist")?;
    Ok(MacOsTeardownTransaction {
        owner: owner.clone(),
        daemon_quiescence,
    })
}

enum CatalogWriterLockProbe {
    Busy,
    Acquired(File),
}

pub(super) fn stop_user_daemon(owner: &SetupOwner) -> Result<DaemonQuiescence> {
    let socket = locald_utils::ipc::socket_path().context("could not resolve locald socket")?;
    let lock = owner
        .home
        .join("Library/Application Support/com.locald.locald/catalog.writer.lock");
    stop_user_daemon_at(
        owner.uid,
        owner.gid,
        &socket,
        &lock,
        DAEMON_QUIESCENCE_TIMEOUT,
        DAEMON_QUIESCENCE_WINDOW,
        DAEMON_SHUTDOWN_REQUEST_TIMEOUT,
    )
}

pub(super) fn stop_user_daemon_at(
    user_uid: u32,
    primary_group: u32,
    socket: &Path,
    catalog_writer_lock: &Path,
    timeout: std::time::Duration,
    stable_window: std::time::Duration,
    request_timeout: std::time::Duration,
) -> Result<DaemonQuiescence> {
    let deadline = std::time::Instant::now() + timeout;
    let mut stable_since = None;
    let mut acquired_lock = None;
    // A starting daemon may own the catalog before ordinary IPC exists.
    // Its authenticated lifecycle control is available independently of that
    // readiness boundary. Legacy installations still use verified IPC below.
    let mut daemon_was_running = match catalog_writer_lock.parent() {
        Some(data) => locald_utils::daemon::stop(data, user_uid, timeout)?,
        None => false,
    };

    loop {
        anyhow::ensure!(
            std::time::Instant::now() < deadline,
            "timed out waiting for the installed locald daemon to become quiescent"
        );

        let socket_absent = match locald_utils::ipc::connect_before(socket, deadline) {
            Ok(mut stream) => {
                daemon_was_running = true;
                let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                let bounded_request = request_timeout.min(remaining);
                match crate::client::send_request_on_verified_stream_with_timeout(
                    &mut stream,
                    &locald_core::IpcRequest::Shutdown,
                    user_uid,
                    &socket.display().to_string(),
                    bounded_request,
                ) {
                    Ok(locald_core::IpcResponse::Ok) => {}
                    Ok(response) => anyhow::bail!(
                        "locald returned an unexpected shutdown response: {response:?}"
                    ),
                    Err(error) => {
                        return Err(anyhow::anyhow!(error)
                            .context("could not stop the installed locald daemon"));
                    }
                }
                false
            }
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                ) =>
            {
                true
            }
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("could not verify daemon shutdown at {}", socket.display())
                });
            }
        };

        let lock_available = if acquired_lock.is_some() {
            true
        } else {
            match try_acquire_catalog_writer_lock(catalog_writer_lock, user_uid, primary_group)? {
                CatalogWriterLockProbe::Busy => false,
                CatalogWriterLockProbe::Acquired(file) => {
                    acquired_lock = Some(file);
                    true
                }
            }
        };

        if socket_absent && lock_available {
            let stable_since = stable_since.get_or_insert_with(std::time::Instant::now);
            if stable_since.elapsed() >= stable_window {
                let catalog_writer_lock = acquired_lock
                    .take()
                    .context("daemon quiescence completed without holding the catalog lock")?;
                return Ok(DaemonQuiescence {
                    _catalog_writer_lock: catalog_writer_lock,
                    command_socket: socket.to_path_buf(),
                    daemon_was_running,
                });
            }
        } else {
            stable_since = None;
        }

        #[allow(clippy::disallowed_methods)]
        std::thread::sleep(
            DAEMON_QUIESCENCE_POLL
                .min(deadline.saturating_duration_since(std::time::Instant::now())),
        );
    }
}

#[allow(unsafe_code)]
fn try_acquire_catalog_writer_lock(
    path: &Path,
    user_uid: u32,
    primary_group: u32,
) -> Result<CatalogWriterLockProbe> {
    use std::os::fd::AsRawFd as _;

    let parent = path
        .parent()
        .context("daemon lock path has no parent directory")?;
    let name = path
        .file_name()
        .context("daemon lock path has no file name")?;
    let directory = ensure_directory(parent, user_uid, primary_group, 0o700)
        .with_context(|| format!("could not secure daemon state at {}", parent.display()))?;
    let common_flags =
        nix::fcntl::OFlag::O_RDWR | nix::fcntl::OFlag::O_NOFOLLOW | nix::fcntl::OFlag::O_CLOEXEC;
    let file = match nix::fcntl::openat(
        &directory,
        name,
        common_flags | nix::fcntl::OFlag::O_CREAT | nix::fcntl::OFlag::O_EXCL,
        nix::sys::stat::Mode::from_bits_truncate(0o600),
    ) {
        Ok(file) => {
            nix::unistd::fchown(
                &file,
                Some(nix::unistd::Uid::from_raw(user_uid)),
                Some(nix::unistd::Gid::from_raw(primary_group)),
            )
            .with_context(|| format!("could not assign daemon lock at {}", path.display()))?;
            nix::unistd::fsync(&file)
                .with_context(|| format!("could not sync daemon lock at {}", path.display()))?;
            nix::unistd::fsync(&directory).with_context(|| {
                format!(
                    "could not sync daemon lock directory at {}",
                    parent.display()
                )
            })?;
            File::from(file)
        }
        Err(nix::errno::Errno::EEXIST) => {
            let file = nix::fcntl::openat(
                &directory,
                name,
                common_flags,
                nix::sys::stat::Mode::empty(),
            )
            .with_context(|| format!("could not open daemon lock at {}", path.display()))?;
            File::from(file)
        }
        Err(error) => {
            return Err(error)
                .with_context(|| format!("could not create daemon lock at {}", path.display()));
        }
    };
    let metadata = file
        .metadata()
        .with_context(|| format!("could not inspect daemon lock at {}", path.display()))?;
    anyhow::ensure!(
        metadata.is_file() && metadata.uid() == user_uid,
        "daemon lock at {} is not a safe owner-controlled regular file",
        path.display()
    );
    if metadata.mode() & 0o7777 != 0o600 {
        nix::sys::stat::fchmod(&file, nix::sys::stat::Mode::from_bits_truncate(0o600))
            .with_context(|| format!("could not secure daemon lock at {}", path.display()))?;
        file.sync_all()
            .with_context(|| format!("could not sync daemon lock at {}", path.display()))?;
    }
    let metadata = file
        .metadata()
        .with_context(|| format!("could not verify daemon lock at {}", path.display()))?;
    anyhow::ensure!(
        metadata.is_file() && metadata.uid() == user_uid && metadata.mode() & 0o7777 == 0o600,
        "daemon lock at {} could not be secured as an owner-only regular file",
        path.display()
    );

    let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if result == 0 {
        return Ok(CatalogWriterLockProbe::Acquired(file));
    }
    let error = std::io::Error::last_os_error();
    if error.kind() == std::io::ErrorKind::WouldBlock {
        Ok(CatalogWriterLockProbe::Busy)
    } else {
        Err(error).with_context(|| format!("could not lock daemon state at {}", path.display()))
    }
}
