//! Fail-closed macOS installation, readiness, and repair transaction.

#![allow(clippy::redundant_pub_crate)] // The sibling command handler owns this transaction.

use anyhow::{Context, Result};
use locald_helper_protocol::{
    AUTHORITY_MAX_BYTES, AUTHORITY_PATH, HELPER_PATH, HELPER_PLIST_PATH, HelperAuthority,
    code_signing, load_authority,
};
use locald_publisher_protocol::{
    INSTALLATION_RECORD_MAX_BYTES, INSTALLATION_RECORD_NAME, InstallationRecord,
    PUBLISHER_SOCKET_RELATIVE_PATH, STANDARD_COMMAND_SOCKET,
};
use locald_utils::privileged::{
    CgroupStrategyKind, CleanupMode, DoctorReport, EvidenceItem, FixAdvice, FixKey, Problem,
    Severity, Status, StrategyReport,
};
use std::fs::File;
use std::io::{Read as _, Write};
use std::os::fd::OwnedFd;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

const AGENT_LABEL: &str = "com.locald.agent";
pub(crate) const AGENT_BUNDLE_BYTES: &[u8] =
    include_bytes!(env!("LOCALD_EMBEDDED_AGENT_BUNDLE_PATH"));
const HELPER_BYTES: &[u8] = include_bytes!(env!("LOCALD_EMBEDDED_HELPER_PATH"));
const DAEMON_QUIESCENCE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
const DAEMON_QUIESCENCE_WINDOW: std::time::Duration = std::time::Duration::from_millis(500);
const DAEMON_SHUTDOWN_REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1);
const DAEMON_QUIESCENCE_POLL: std::time::Duration = std::time::Duration::from_millis(50);
static TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, PartialEq, Eq)]
struct SetupOwner {
    uid: u32,
    gid: u32,
    home: PathBuf,
}

#[derive(Debug, Clone)]
struct InstallationPaths {
    certs: PathBuf,
    agent_bundle: PathBuf,
    agent_executable: PathBuf,
    legacy_agent_binary: PathBuf,
    launch_agent: PathBuf,
    publisher_installation: PathBuf,
    daemon: PathBuf,
}

impl InstallationPaths {
    fn publisher_installation_for_owner(owner: &SetupOwner) -> PathBuf {
        owner
            .home
            .join("Library")
            .join("Application Support")
            .join("com.locald.locald")
            .join(INSTALLATION_RECORD_NAME)
    }

    fn for_owner(owner: &SetupOwner, daemon: PathBuf) -> Self {
        let data = owner
            .home
            .join("Library")
            .join("Application Support")
            .join("locald");
        let agent_bundle = data.join(locald_utils::agent::AGENT_BUNDLE_NAME);
        let agent_executable = agent_bundle.join(locald_utils::agent::AGENT_EXECUTABLE_REL_PATH);
        let legacy_agent_binary = data.join(locald_utils::agent::AGENT_LEGACY_BINARY_NAME);
        Self {
            certs: data.join("certs"),
            agent_bundle,
            agent_executable,
            legacy_agent_binary,
            launch_agent: owner
                .home
                .join("Library/LaunchAgents/com.locald.agent.plist"),
            publisher_installation: Self::publisher_installation_for_owner(owner),
            daemon,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReportCaller {
    User,
    SetupRoot,
}

trait RuntimeQuiescence {}

impl<T> RuntimeQuiescence for T {}

trait SetupPlatform {
    fn install_system_trust(&self, certificate: &Path, owner: &SetupOwner) -> Result<()>;
    fn quiesce_runtime(
        &self,
        owner: &SetupOwner,
        launch_agent_plist: &Path,
    ) -> Result<Box<dyn RuntimeQuiescence>>;
    fn retire_native_host_entries(&self) -> Result<()>;
    fn start_launch_agent(&self, owner: &SetupOwner, plist: &Path) -> Result<()>;
    fn install_helper(&self, bytes: &[u8], authority: &HelperAuthority) -> Result<()>;
    fn probe_helper(&self) -> Result<()>;
}

struct SystemPlatform;

impl SetupPlatform for SystemPlatform {
    fn install_system_trust(&self, certificate: &Path, owner: &SetupOwner) -> Result<()> {
        locald_utils::macos_trust::ensure_system_trust(certificate, (owner.uid, owner.gid), || {
            eprintln!(
                "Repairing macOS system trust for locald HTTPS; authorization may be requested (120-second limit). Trust verification completes before setup changes the running services."
            );
        })
    }

    fn quiesce_runtime(
        &self,
        owner: &SetupOwner,
        launch_agent_plist: &Path,
    ) -> Result<Box<dyn RuntimeQuiescence>> {
        let runtime_quiescence = quiesce_runtime_transactionally(
            || bootout_launch_agent(owner),
            || stop_user_daemon(owner),
            || self.start_launch_agent(owner, launch_agent_plist),
        )?;
        Ok(Box::new(runtime_quiescence))
    }

    fn retire_native_host_entries(&self) -> Result<()> {
        retire_native_host_entries_at(Path::new("/etc/hosts"))
    }

    fn start_launch_agent(&self, owner: &SetupOwner, plist: &Path) -> Result<()> {
        let service = format!("gui/{}/{AGENT_LABEL}", owner.uid);
        let status = std::process::Command::new("/bin/launchctl")
            .args(["enable", &service])
            .status()
            .context("failed to run launchctl enable for menu bar agent")?;
        if !status.success() {
            anyhow::bail!("launchctl enable {service} failed with status {status}");
        }

        let status = std::process::Command::new("/bin/launchctl")
            .args(["bootstrap", &format!("gui/{}", owner.uid)])
            .arg(plist)
            .status()
            .context("failed to run launchctl bootstrap for menu bar agent")?;
        if !status.success() {
            anyhow::bail!(
                "launchctl bootstrap gui/{} failed with status {status}",
                owner.uid
            );
        }
        Ok(())
    }

    fn install_helper(&self, bytes: &[u8], authority: &HelperAuthority) -> Result<()> {
        crate::macos_helper::install(bytes, authority)
    }

    fn probe_helper(&self) -> Result<()> {
        crate::macos_helper::probe()
    }
}

fn quiesce_runtime_transactionally<T>(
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

fn bootout_launch_agent(owner: &SetupOwner) -> Result<()> {
    let service = format!("gui/{}/{AGENT_LABEL}", owner.uid);
    let output = std::process::Command::new("/bin/launchctl")
        .args(["bootout", &service])
        .output()
        .context("failed to run launchctl bootout for menu bar agent")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        if !launchctl_service_absent(output.status.code(), &stderr) {
            anyhow::bail!("launchctl bootout {service} failed: {}", stderr.trim());
        }
    }
    Ok(())
}

struct DaemonQuiescence {
    _catalog_writer_lock: File,
    command_socket: PathBuf,
}

/// One fail-closed macOS teardown transaction.
///
/// The catalog-writer lock remains held until the authoritative installation
/// record is removed, preventing a `LaunchAgent` or manual daemon restart from
/// racing artifact retirement.
pub(super) struct MacOsTeardownTransaction {
    owner: SetupOwner,
    daemon_quiescence: DaemonQuiescence,
}

impl MacOsTeardownTransaction {
    /// Remove the owner-controlled menu bar agent bundle and any legacy bare
    /// agent binary while daemon restart remains fenced.
    pub(super) fn remove_agent_binary(&self) -> Result<()> {
        let data = self.owner.home.join("Library/Application Support/locald");
        let bundle_path = data.join(locald_utils::agent::AGENT_BUNDLE_NAME);
        let legacy_path = data.join(locald_utils::agent::AGENT_LEGACY_BINARY_NAME);
        remove_owner_directory_tree(&self.owner, &bundle_path, "menu bar agent bundle")?;
        remove_owner_regular_file(&self.owner, &legacy_path, "legacy menu bar agent")
    }

    /// Remove the authoritative record last and complete the transaction.
    pub(super) fn remove_publisher_record(self) -> Result<()> {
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
pub(super) fn begin_teardown_transaction() -> Result<MacOsTeardownTransaction> {
    let owner = resolve_setup_owner()?;
    let launch_agent = owner
        .home
        .join("Library/LaunchAgents/com.locald.agent.plist");
    let platform = SystemPlatform;
    begin_teardown_transaction_with(
        &owner,
        &launch_agent,
        || bootout_launch_agent(&owner),
        || stop_user_daemon(&owner),
        || platform.start_launch_agent(&owner, &launch_agent),
    )
}

fn begin_teardown_transaction_with(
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

fn stop_user_daemon(owner: &SetupOwner) -> Result<DaemonQuiescence> {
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

fn stop_user_daemon_at(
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
    if let Some(data) = catalog_writer_lock.parent() {
        locald_utils::daemon::stop(data, user_uid, timeout)?;
    }

    loop {
        anyhow::ensure!(
            std::time::Instant::now() < deadline,
            "timed out waiting for the installed locald daemon to become quiescent"
        );

        let socket_absent = match locald_utils::ipc::connect_before(socket, deadline) {
            Ok(mut stream) => {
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

fn launchctl_service_absent(exit_code: Option<i32>, stderr: &str) -> bool {
    exit_code == Some(113)
        || stderr.contains("No such process")
        || stderr.contains("Could not find service")
        || stderr.contains("Could not find specified service")
}

fn retire_native_host_entries_at(path: &Path) -> Result<()> {
    let current = std::fs::read_to_string(path)
        .with_context(|| format!("could not read {}", path.display()))?;
    let Some(retained) = retained_macos_host_set(&current)? else {
        return Ok(());
    };
    locald_hosts::replace_hosts_file_if_unchanged(path, &current, &retained)
        .with_context(|| format!("could not atomically synchronize {}", path.display()))
}

fn retained_macos_host_set(current: &str) -> Result<Option<locald_hosts::HostSet>> {
    let managed = locald_hosts::managed_host_set(current)
        .context("could not parse locald's managed hosts-file section")?;
    let mut removed = false;
    let mut retained = Vec::new();
    for domain in managed.iter() {
        // The hosts file alone cannot distinguish a historical platform alias
        // such as `docs.local` from an active service claim with the same
        // spelling. Setup therefore removes only names macOS resolves natively.
        // The daemon's next complete-set publication retires stale `.local`
        // platform aliases while preserving service-owned claims.
        if domain == "localhost" || domain.ends_with(".localhost") {
            removed = true;
        } else {
            retained.push(domain.to_owned());
        }
    }
    if !removed {
        return Ok(None);
    }
    locald_hosts::HostSet::try_from_strings(retained)
        .map(Some)
        .context("retained hosts-file domains became invalid")
}

/// Resolve and cross-check the non-root console user that owns this setup.
fn resolve_setup_owner() -> Result<SetupOwner> {
    let uid = parse_sudo_id("SUDO_UID")?;
    let gid = parse_sudo_id("SUDO_GID")?;
    let name = std::env::var("SUDO_USER").context(
        "SUDO_USER is missing; run `sudo locald admin setup` from the active user's session",
    )?;
    if uid == 0 || gid == 0 || name == "root" {
        anyhow::bail!(
            "direct root setup has no non-root owner; run `sudo locald admin setup` from the active user's session"
        );
    }

    let by_name = nix::unistd::User::from_name(&name)
        .context("could not resolve SUDO_USER")?
        .with_context(|| format!("SUDO_USER {name:?} does not name an account"))?;
    let by_uid = nix::unistd::User::from_uid(nix::unistd::Uid::from_raw(uid))
        .context("could not resolve SUDO_UID")?
        .with_context(|| format!("SUDO_UID {uid} does not name an account"))?;
    let console_uid = std::fs::metadata("/dev/console")
        .context("could not inspect /dev/console")?
        .uid();
    validate_setup_owner_identity(
        uid,
        gid,
        &name,
        by_name.uid.as_raw(),
        by_name.gid.as_raw(),
        &by_uid.name,
        by_uid.gid.as_raw(),
        console_uid,
    )?;
    Ok(SetupOwner {
        uid,
        gid,
        home: by_name.dir,
    })
}

#[allow(clippy::similar_names, clippy::too_many_arguments)]
fn validate_setup_owner_identity(
    uid: u32,
    gid: u32,
    name: &str,
    name_uid: u32,
    name_gid: u32,
    uid_name: &str,
    uid_gid: u32,
    console_uid: u32,
) -> Result<()> {
    if name_uid != uid || name_gid != gid || uid_name != name || uid_gid != gid {
        anyhow::bail!(
            "SUDO_USER, SUDO_UID, and SUDO_GID do not describe the same account; run setup from a coherent sudo session"
        );
    }
    if console_uid != uid {
        anyhow::bail!(
            "setup owner UID {uid} does not own /dev/console (owner UID {console_uid}); run setup from the intended user's active console session"
        );
    }
    Ok(())
}

fn parse_sudo_id(name: &str) -> Result<u32> {
    std::env::var(name)
        .with_context(|| {
            format!(
                "{name} is missing; run `sudo locald admin setup` from the active user's session"
            )
        })?
        .parse()
        .with_context(|| format!("{name} is not a valid numeric ID"))
}

/// Run the complete idempotent macOS repair transaction.
pub fn run_setup() -> Result<()> {
    if !nix::unistd::geteuid().is_root() {
        use std::os::unix::process::CommandExt;
        let executable = std::env::current_exe().context("could not resolve locald executable")?;
        let error = std::process::Command::new("/usr/bin/sudo")
            .arg("--")
            .arg(executable)
            .args(["admin", "setup"])
            .exec();
        anyhow::bail!("failed to exec sudo for admin setup: {error}");
    }

    let owner = resolve_setup_owner()?;
    let daemon = std::env::current_exe()
        .context("could not resolve locald executable")?
        .canonicalize()
        .context("could not canonicalize locald executable")?;
    let paths = InstallationPaths::for_owner(&owner, daemon);
    let authority = crate::macos_helper::authority_for_current_executable(owner.uid)?;

    cliclack::intro("locald admin setup (macOS)")?;
    run_setup_with(
        &owner,
        &paths,
        AGENT_BUNDLE_BYTES,
        HELPER_BYTES,
        &authority,
        &SystemPlatform,
    )?;

    let report = collect_report_for(ReportCaller::SetupRoot, false)?;
    if report.has_critical_failures() {
        anyhow::bail!(
            "macOS setup completed its repair transaction, but readiness checks still fail; run `locald doctor --json` for details"
        );
    }
    cliclack::outro("Setup complete")?;
    println!(
        "Next: try a web command with `locald try`, or run `locald up` in a configured project."
    );
    Ok(())
}

fn run_setup_with(
    owner: &SetupOwner,
    paths: &InstallationPaths,
    agent_bundle_bytes: &[u8],
    helper_bytes: &[u8],
    authority: &HelperAuthority,
    platform: &impl SetupPlatform,
) -> Result<()> {
    install_publisher_record(owner, &paths.publisher_installation)
        .context("could not publish the locald installation record")?;

    let ca = locald_utils::cert::repair_root_ca_in_dir(&paths.certs, owner.uid, owner.gid)
        .context("could not establish valid Root CA material")?;
    platform
        .install_system_trust(&ca.paths.cert_path, owner)
        .context("could not install Root CA into system trust")?;
    platform
        .retire_native_host_entries()
        .context("could not remove redundant .localhost hosts-file entries")?;

    let agent_directory = ensure_directory(
        paths
            .agent_bundle
            .parent()
            .context("agent bundle path has no parent")?,
        owner.uid,
        owner.gid,
        0o700,
    )
    .context("could not repair the locald application-support directory")?;
    atomic_install_agent_bundle_at(
        &agent_directory,
        &paths.agent_bundle,
        agent_bundle_bytes,
        owner.uid,
        owner.gid,
    )
    .context("could not install the embedded menu bar agent bundle")?;
    remove_owner_regular_file_at(
        &agent_directory,
        &paths.legacy_agent_binary,
        owner.uid,
        "legacy menu bar agent",
    )
    .context("could not remove the legacy standalone menu bar agent")?;
    let launch_agent_directory = ensure_directory(
        paths
            .launch_agent
            .parent()
            .context("LaunchAgent path has no parent")?,
        owner.uid,
        owner.gid,
        0o755,
    )
    .context("could not repair the user's LaunchAgents directory")?;
    let plist = render_launch_agent_plist(&paths.agent_executable, &paths.daemon);
    atomic_install_file_at(
        &launch_agent_directory,
        &paths.launch_agent,
        plist.as_bytes(),
        0o644,
        owner.uid,
        owner.gid,
    )
    .context("could not install the locald LaunchAgent plist")?;

    let runtime_quiescence = platform
        .quiesce_runtime(owner, &paths.launch_agent)
        .context("could not quiesce the installed locald runtime for repair")?;
    let helper_result = (|| {
        platform
            .install_helper(helper_bytes, authority)
            .map_err(|error| {
                anyhow::anyhow!("could not install the privileged helper transaction: {error:#}")
            })?;
        platform
            .probe_helper()
            .context("privileged helper postflight probe failed")
    })();
    drop(runtime_quiescence);
    let launch_agent_result = platform
        .start_launch_agent(owner, &paths.launch_agent)
        .context("could not start the locald menu bar agent");

    match (helper_result, launch_agent_result) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(error), Ok(())) | (Ok(()), Err(error)) => Err(error),
        (Err(repair_error), Err(restart_error)) => Err(repair_error.context(format!(
            "the helper repair failed and the locald LaunchAgent could not be restored: {restart_error:#}"
        ))),
    }
}

fn install_publisher_record(owner: &SetupOwner, path: &Path) -> Result<()> {
    let record = InstallationRecord::v1().context("publisher installation policy is invalid")?;
    let bytes = serde_json::to_vec(&record)
        .context("could not encode the publisher installation record")?;
    anyhow::ensure!(
        bytes.len() <= INSTALLATION_RECORD_MAX_BYTES,
        "publisher installation record exceeds its protocol size bound"
    );
    let directory = ensure_directory(
        path.parent()
            .context("publisher installation record has no parent")?,
        owner.uid,
        owner.gid,
        0o700,
    )
    .context("could not secure the publisher installation directory")?;
    atomic_install_file_at(&directory, path, &bytes, 0o600, owner.uid, owner.gid)
        .context("could not atomically install the publisher installation record")
}

/// Collect the canonical structured macOS installation-readiness report.
pub fn collect_report(verbose: bool) -> Result<DoctorReport> {
    if std::env::var_os("LOCALD_SANDBOX_ACTIVE").is_some()
        || crate::global_config::load().server.is_sandbox()
    {
        return Ok(sandbox_report());
    }
    collect_report_for(ReportCaller::User, verbose)
}

fn collect_report_for(caller: ReportCaller, _verbose: bool) -> Result<DoctorReport> {
    let current_executable = std::env::current_exe()
        .context("could not resolve current locald executable")?
        .canonicalize()
        .context("could not canonicalize current locald executable")?;

    let authority_result = (caller == ReportCaller::SetupRoot)
        .then(|| load_authority(Path::new(AUTHORITY_PATH)).map_err(anyhow::Error::from));
    let owner_result = match caller {
        ReportCaller::User => console_owner(),
        ReportCaller::SetupRoot => authority_result.as_ref().map_or_else(
            || {
                Err(anyhow::anyhow!(
                    "helper authority was not loaded for setup postflight"
                ))
            },
            |result| {
                result.as_ref().map_or_else(
                    |error| Err(anyhow::anyhow!("helper authority unavailable: {error}")),
                    setup_owner_from_authority,
                )
            },
        ),
    };
    let paths = owner_result
        .as_ref()
        .map(|owner| InstallationPaths::for_owner(owner, current_executable.clone()));
    let mut problems = Vec::new();

    push_check(
        &mut problems,
        "macos.console_user",
        "Console-user identity is coherent",
        validate_report_caller(
            caller,
            authority_result
                .as_ref()
                .and_then(|result| result.as_ref().ok()),
            owner_result.as_ref().ok(),
        ),
    );

    match paths.as_ref() {
        Ok(paths) => {
            push_check(
                &mut problems,
                "macos.publisher.installation",
                "Publisher installation record is valid and securely installed",
                owner_result.as_ref().map_or_else(
                    |error| Err(anyhow::anyhow!("setup owner unavailable: {error}")),
                    |owner| {
                        validate_publisher_installation_record(&paths.publisher_installation, owner)
                    },
                ),
            );
            push_check(
                &mut problems,
                "macos.ca.material",
                "Root CA certificate and key are valid and matched",
                locald_utils::cert::validate_root_ca_material_in_dir(&paths.certs).map(|_| ()),
            );
            push_check(
                &mut problems,
                "macos.ca.permissions",
                "Root CA ownership and permissions are exact",
                owner_result.as_ref().map_or_else(
                    |error| Err(anyhow::anyhow!("setup owner unavailable: {error}")),
                    |owner| {
                        locald_utils::cert::validate_root_ca_permissions_in_dir(
                            &paths.certs,
                            owner.uid,
                            owner.gid,
                        )
                    },
                ),
            );
            push_check(
                &mut problems,
                "macos.ca.trust",
                "Root CA is trusted by the macOS system trust store",
                owner_result.as_ref().map_or_else(
                    |error| Err(anyhow::anyhow!("setup owner unavailable: {error}")),
                    |owner| match locald_utils::macos_trust::probe(
                        &paths.certs.join("rootCA.pem"),
                        Some((owner.uid, owner.gid)),
                    )? {
                        locald_utils::macos_trust::TrustReadiness::Ready => Ok(()),
                        state => Err(anyhow::anyhow!(
                            "Root CA system trust is not ready: {state:?}"
                        )),
                    },
                ),
            );
            push_check(
                &mut problems,
                "macos.agent.binary",
                "Embedded menu bar agent is installed with exact integrity",
                locald_utils::agent::verify_bundle_integrity(
                    &paths.agent_bundle,
                    AGENT_BUNDLE_BYTES,
                    owner_result
                        .as_ref()
                        .ok()
                        .map(|owner| (owner.uid, owner.gid)),
                ),
            );
            push_check(
                &mut problems,
                "macos.agent.launch_agent",
                "LaunchAgent targets the installed agent and current locald executable",
                validate_launch_agent(
                    &paths.launch_agent,
                    paths,
                    owner_result
                        .as_ref()
                        .ok()
                        .map(|owner| (owner.uid, owner.gid)),
                ),
            );
        }
        Err(error) => {
            for (id, summary) in [
                (
                    "macos.publisher.installation",
                    "Publisher installation record is valid and securely installed",
                ),
                (
                    "macos.ca.material",
                    "Root CA certificate and key are valid and matched",
                ),
                (
                    "macos.ca.permissions",
                    "Root CA ownership and permissions are exact",
                ),
                (
                    "macos.ca.trust",
                    "Root CA is trusted by the macOS system trust store",
                ),
                (
                    "macos.agent.binary",
                    "Embedded menu bar agent is installed with exact integrity",
                ),
                (
                    "macos.agent.launch_agent",
                    "LaunchAgent targets the installed agent and current locald executable",
                ),
            ] {
                push_check(
                    &mut problems,
                    id,
                    summary,
                    Err(anyhow::anyhow!(error.to_string())),
                );
            }
        }
    }

    let helper_binary = validate_file(Path::new(HELPER_PATH), HELPER_BYTES, Some((0, 0)), 0o755);
    let helper_plist = validate_helper_plist(Path::new(HELPER_PLIST_PATH));
    let helper_authority = validate_helper_authority(
        caller,
        authority_result
            .as_ref()
            .map(|result| result.as_ref().map_err(std::string::ToString::to_string)),
        &current_executable,
    );
    let helper_static_ready =
        helper_binary.is_ok() && helper_plist.is_ok() && helper_authority.is_ok();

    push_check(
        &mut problems,
        "macos.helper.binary",
        "Privileged helper binary has exact integrity",
        helper_binary,
    );
    push_check(
        &mut problems,
        "macos.helper.plist",
        "Privileged helper LaunchDaemon is installed securely",
        helper_plist,
    );
    push_check(
        &mut problems,
        "macos.helper.authority",
        "Helper authority is installed with secure metadata",
        helper_authority,
    );
    push_check(
        &mut problems,
        "macos.helper.probe",
        "Privileged helper is reachable and authorizes this locald executable",
        if helper_static_ready {
            crate::macos_helper::probe()
        } else {
            Err(anyhow::anyhow!(
                "helper probe skipped until binary, plist, and authority checks pass"
            ))
        },
    );

    Ok(report_from_problems(problems))
}

fn setup_owner_from_authority(authority: &HelperAuthority) -> Result<SetupOwner> {
    let user = nix::unistd::User::from_uid(nix::unistd::Uid::from_raw(authority.console_user_uid))?
        .with_context(|| {
            format!(
                "configured helper user {} no longer exists",
                authority.console_user_uid
            )
        })?;
    Ok(SetupOwner {
        uid: user.uid.as_raw(),
        gid: user.gid.as_raw(),
        home: user.dir,
    })
}

fn console_owner() -> Result<SetupOwner> {
    let console_uid = std::fs::metadata("/dev/console")
        .context("could not inspect /dev/console")?
        .uid();
    if console_uid == 0 {
        anyhow::bail!("/dev/console is not owned by a non-root user");
    }
    let user = nix::unistd::User::from_uid(nix::unistd::Uid::from_raw(console_uid))?
        .with_context(|| format!("console owner UID {console_uid} does not name an account"))?;
    Ok(SetupOwner {
        uid: user.uid.as_raw(),
        gid: user.gid.as_raw(),
        home: user.dir,
    })
}

fn validate_helper_authority(
    caller: ReportCaller,
    authority: Option<std::result::Result<&HelperAuthority, String>>,
    current_executable: &Path,
) -> Result<()> {
    validate_authority_metadata(Path::new(AUTHORITY_PATH))?;
    if caller == ReportCaller::User {
        // The root-only authority contents are reloaded, validated, and used to
        // authenticate every helper request. The probe below therefore verifies
        // the live file without making it readable by the configured user.
        return Ok(());
    }
    let authority = authority
        .context("helper authority was not loaded for setup postflight")?
        .map_err(anyhow::Error::msg)?;
    if authority.executable_path != current_executable {
        anyhow::bail!(
            "helper authority targets {}, current executable is {}",
            authority.executable_path.display(),
            current_executable.display()
        );
    }
    if authority.executable_version != env!("LOCALD_BUILD_VERSION") {
        anyhow::bail!(
            "helper authority version {} does not match current version {}",
            authority.executable_version,
            env!("LOCALD_BUILD_VERSION")
        );
    }
    code_signing::path_satisfies_requirement(current_executable, &authority.designated_requirement)
        .context("current executable does not satisfy helper authority")
}

fn validate_authority_metadata(path: &Path) -> Result<()> {
    let metadata = std::fs::symlink_metadata(path)
        .with_context(|| format!("could not inspect {}", path.display()))?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        anyhow::bail!("helper authority is not a regular file");
    }
    let mode = metadata.mode() & 0o7777;
    if metadata.uid() != 0 || metadata.gid() != 0 {
        anyhow::bail!(
            "helper authority must be owned by root:wheel (found {}:{})",
            metadata.uid(),
            metadata.gid()
        );
    }
    if mode != 0o600 {
        anyhow::bail!("helper authority must have mode 0600 (found {mode:04o})");
    }
    if metadata.len() > AUTHORITY_MAX_BYTES {
        anyhow::bail!("helper authority exceeds {AUTHORITY_MAX_BYTES} bytes");
    }
    Ok(())
}

fn validate_report_caller(
    caller: ReportCaller,
    authority: Option<&HelperAuthority>,
    owner: Option<&SetupOwner>,
) -> Result<()> {
    let owner = owner.context("configured helper user is unavailable")?;
    let console_uid = std::fs::metadata("/dev/console")?.uid();
    let configured_uid = authority.map_or(owner.uid, |authority| authority.console_user_uid);
    if console_uid != configured_uid || owner.uid != configured_uid {
        anyhow::bail!(
            "configured UID {}, console UID {}, and account UID {} do not agree",
            configured_uid,
            console_uid,
            owner.uid
        );
    }
    let caller_uid = nix::unistd::getuid().as_raw();
    match caller {
        ReportCaller::User if caller_uid != owner.uid => {
            anyhow::bail!(
                "locald is running as UID {caller_uid}, expected UID {}",
                owner.uid
            )
        }
        ReportCaller::SetupRoot if caller_uid != 0 => {
            anyhow::bail!("setup postflight must run as root")
        }
        ReportCaller::User | ReportCaller::SetupRoot => Ok(()),
    }
}

fn validate_file(path: &Path, expected: &[u8], owner: Option<(u32, u32)>, mode: u32) -> Result<()> {
    let metadata = std::fs::symlink_metadata(path)
        .with_context(|| format!("could not inspect {}", path.display()))?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        anyhow::bail!("{} is not a regular file", path.display());
    }
    let actual_mode = metadata.mode() & 0o7777;
    if actual_mode != mode {
        anyhow::bail!(
            "{} has mode {actual_mode:04o}, expected {mode:04o}",
            path.display()
        );
    }
    if let Some((uid, gid)) = owner
        && (metadata.uid() != uid || metadata.gid() != gid)
    {
        anyhow::bail!(
            "{} is owned by {}:{}, expected {uid}:{gid}",
            path.display(),
            metadata.uid(),
            metadata.gid()
        );
    }
    if std::fs::read(path)? != expected {
        anyhow::bail!("{} does not match the embedded component", path.display());
    }
    Ok(())
}

fn validate_publisher_installation_record(path: &Path, owner: &SetupOwner) -> Result<()> {
    let parent = path
        .parent()
        .context("publisher installation record has no parent directory")?;
    let directory = open_existing_directory(parent)?.with_context(|| {
        format!(
            "publisher installation record directory is missing at {}",
            parent.display()
        )
    })?;
    let directory_metadata = nix::sys::stat::fstat(&directory)
        .with_context(|| format!("could not inspect {}", parent.display()))?;
    let directory_mode = directory_metadata.st_mode & 0o7777;
    anyhow::ensure!(
        nix::sys::stat::SFlag::from_bits_truncate(directory_metadata.st_mode)
            == nix::sys::stat::SFlag::S_IFDIR,
        "publisher installation record directory at {} is not a real directory",
        parent.display()
    );
    anyhow::ensure!(
        directory_metadata.st_uid == owner.uid && directory_metadata.st_gid == owner.gid,
        "publisher installation record directory at {} is owned by {}:{}, expected {}:{}",
        parent.display(),
        directory_metadata.st_uid,
        directory_metadata.st_gid,
        owner.uid,
        owner.gid
    );
    anyhow::ensure!(
        directory_mode == 0o700,
        "publisher installation record directory at {} has mode {directory_mode:04o}, expected 0700",
        parent.display()
    );

    let name = path
        .file_name()
        .context("publisher installation record has no file name")?;
    let descriptor = match nix::fcntl::openat(
        &directory,
        name,
        nix::fcntl::OFlag::O_RDONLY
            | nix::fcntl::OFlag::O_NOFOLLOW
            | nix::fcntl::OFlag::O_CLOEXEC
            | nix::fcntl::OFlag::O_NONBLOCK,
        nix::sys::stat::Mode::empty(),
    ) {
        Ok(descriptor) => descriptor,
        Err(nix::errno::Errno::ENOENT) => {
            anyhow::bail!(
                "publisher installation record is missing at {}",
                path.display()
            )
        }
        Err(error) => {
            return Err(error).with_context(|| format!("could not open {} safely", path.display()));
        }
    };
    let metadata = nix::sys::stat::fstat(&descriptor)
        .with_context(|| format!("could not inspect {}", path.display()))?;
    let mode = metadata.st_mode & 0o7777;
    anyhow::ensure!(
        nix::sys::stat::SFlag::from_bits_truncate(metadata.st_mode)
            == nix::sys::stat::SFlag::S_IFREG,
        "publisher installation record at {} is not a regular non-symlink file",
        path.display()
    );
    anyhow::ensure!(
        metadata.st_uid == owner.uid && metadata.st_gid == owner.gid,
        "publisher installation record at {} is owned by {}:{}, expected {}:{}",
        path.display(),
        metadata.st_uid,
        metadata.st_gid,
        owner.uid,
        owner.gid
    );
    anyhow::ensure!(
        mode == 0o600,
        "publisher installation record at {} has mode {mode:04o}, expected 0600",
        path.display()
    );
    anyhow::ensure!(
        metadata.st_size >= 0 && metadata.st_size as usize <= INSTALLATION_RECORD_MAX_BYTES,
        "publisher installation record exceeds {INSTALLATION_RECORD_MAX_BYTES} bytes"
    );

    let mut bytes = Vec::new();
    File::from(descriptor)
        .take((INSTALLATION_RECORD_MAX_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .with_context(|| format!("could not read {}", path.display()))?;
    anyhow::ensure!(
        bytes.len() <= INSTALLATION_RECORD_MAX_BYTES,
        "publisher installation record exceeds {INSTALLATION_RECORD_MAX_BYTES} bytes"
    );
    let record = serde_json::from_slice::<InstallationRecord>(&bytes)
        .context("publisher installation record is malformed or incompatible")?;
    record
        .validate()
        .context("publisher installation record is incompatible")
}

fn validate_launch_agent(
    path: &Path,
    paths: &InstallationPaths,
    owner: Option<(u32, u32)>,
) -> Result<()> {
    let expected = render_launch_agent_plist(&paths.agent_executable, &paths.daemon);
    validate_file(path, expected.as_bytes(), owner, 0o644)
        .context("LaunchAgent plist does not target the installed components")
}

fn validate_helper_plist(path: &Path) -> Result<()> {
    let expected = crate::macos_helper::render_launch_daemon_plist();
    validate_file(path, expected.as_bytes(), Some((0, 0)), 0o644)
        .context("helper plist does not publish the exact expected service")
}

fn push_check(problems: &mut Vec<Problem>, id: &str, summary: &str, result: Result<()>) {
    match result {
        Ok(()) => problems.push(Problem {
            id: id.to_string(),
            severity: Severity::Critical,
            status: Status::Pass,
            summary: summary.to_string(),
            details: None,
            remediation: vec![],
            evidence: vec![],
            fix: None,
        }),
        Err(error) => {
            let details = format!("{error:#}");
            problems.push(Problem {
                id: id.to_string(),
                severity: Severity::Critical,
                status: Status::Fail,
                summary: summary.to_string(),
                details: Some(details.clone()),
                remediation: vec!["sudo locald admin setup".to_string()],
                evidence: vec![EvidenceItem {
                    key: "error".to_string(),
                    value: details,
                }],
                fix: Some(FixKey::RunAdminSetup),
            });
        }
    }
}

fn report_from_problems(problems: Vec<Problem>) -> DoctorReport {
    let fixes = problems
        .iter()
        .any(|problem| problem.status == Status::Fail)
        .then(|| FixAdvice {
            key: FixKey::RunAdminSetup,
            summary: "Repair the complete privileged macOS installation".to_string(),
            commands: vec!["sudo locald admin setup".to_string()],
        })
        .into_iter()
        .collect();
    DoctorReport {
        strategy: StrategyReport {
            cgroup_root: CgroupStrategyKind::Direct,
            why: "macOS privileged helper and trusted HTTPS".to_string(),
        },
        mode: CleanupMode::Enabled,
        problems,
        fixes,
    }
}

fn sandbox_report() -> DoctorReport {
    let problems = [
        ("macos.console_user", "Console-user identity"),
        (
            "macos.publisher.installation",
            "Publisher installation record",
        ),
        ("macos.ca.material", "Root CA material"),
        ("macos.ca.permissions", "Root CA permissions"),
        ("macos.ca.trust", "System Root CA trust"),
        ("macos.agent.binary", "Menu bar agent integrity"),
        ("macos.agent.launch_agent", "LaunchAgent target"),
        ("macos.helper.binary", "Privileged helper integrity"),
        ("macos.helper.plist", "Privileged helper LaunchDaemon"),
        ("macos.helper.authority", "Privileged helper authority"),
        ("macos.helper.probe", "Privileged helper probe"),
    ]
    .into_iter()
    .map(|(id, summary)| Problem {
        id: id.to_string(),
        severity: Severity::Info,
        status: Status::Skip,
        summary: format!("{summary} is not required in explicit sandbox mode"),
        details: None,
        remediation: vec![],
        evidence: vec![],
        fix: None,
    })
    .collect();
    report_from_problems(problems)
}

pub fn render_launch_agent_plist(agent: &Path, daemon: &Path) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{AGENT_LABEL}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{}</string>
    </array>
    <key>EnvironmentVariables</key>
    <dict>
        <key>LOCALD_DAEMON_PATH</key>
        <string>{}</string>
    </dict>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <true/>
    <key>LimitLoadToSessionType</key>
    <string>Aqua</string>
</dict>
</plist>"#,
        escape_xml(&agent.display().to_string()),
        escape_xml(&daemon.display().to_string())
    )
}

fn escape_xml(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

fn ensure_directory(path: &Path, uid: u32, gid: u32, mode: u32) -> Result<OwnedFd> {
    if !path.is_absolute() {
        anyhow::bail!(
            "installation directory must be absolute: {}",
            path.display()
        );
    }

    let flags = nix::fcntl::OFlag::O_RDONLY
        | nix::fcntl::OFlag::O_DIRECTORY
        | nix::fcntl::OFlag::O_NOFOLLOW
        | nix::fcntl::OFlag::O_CLOEXEC;
    let mut directory = nix::fcntl::open("/", flags, nix::sys::stat::Mode::empty())
        .context("could not open the filesystem root safely")?;
    let mut current = PathBuf::from("/");

    for component in path.components() {
        let std::path::Component::Normal(name) = component else {
            if matches!(component, std::path::Component::RootDir) {
                continue;
            }
            anyhow::bail!(
                "installation directory has an unsupported component: {}",
                path.display()
            );
        };
        current.push(name);
        let next = match nix::fcntl::openat(&directory, name, flags, nix::sys::stat::Mode::empty())
        {
            Ok(next) => next,
            Err(nix::errno::Errno::ENOENT) => {
                nix::sys::stat::mkdirat(
                    &directory,
                    name,
                    nix::sys::stat::Mode::from_bits_truncate(0o700),
                )
                .with_context(|| format!("could not create {} safely", current.display()))?;
                nix::unistd::fsync(&directory)
                    .with_context(|| format!("could not sync {}", current.display()))?;
                let created =
                    nix::fcntl::openat(&directory, name, flags, nix::sys::stat::Mode::empty())
                        .with_context(|| format!("could not open {} safely", current.display()))?;
                nix::sys::stat::fchmod(&created, nix::sys::stat::Mode::from_bits_truncate(0o700))
                    .with_context(|| format!("could not secure {}", current.display()))?;
                nix::unistd::fchown(
                    &created,
                    Some(nix::unistd::Uid::from_raw(uid)),
                    Some(nix::unistd::Gid::from_raw(gid)),
                )
                .with_context(|| format!("could not assign {}", current.display()))?;
                created
            }
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("could not open {} safely", current.display()));
            }
        };
        directory = next;
    }

    let mode = u16::try_from(mode).context("installation directory mode is out of range")?;
    nix::sys::stat::fchmod(&directory, nix::sys::stat::Mode::from_bits_truncate(mode))?;
    nix::unistd::fchown(
        &directory,
        Some(nix::unistd::Uid::from_raw(uid)),
        Some(nix::unistd::Gid::from_raw(gid)),
    )?;
    Ok(directory)
}

fn atomic_install_file_at(
    directory: &OwnedFd,
    path: &Path,
    bytes: &[u8],
    mode: u32,
    uid: u32,
    gid: u32,
) -> Result<()> {
    let name = path
        .file_name()
        .context("installation path has no file name")?;
    match nix::sys::stat::fstatat(directory, name, nix::fcntl::AtFlags::AT_SYMLINK_NOFOLLOW) {
        Ok(metadata)
            if !nix::sys::stat::SFlag::from_bits_truncate(metadata.st_mode)
                .contains(nix::sys::stat::SFlag::S_IFREG) =>
        {
            anyhow::bail!(
                "installation path is not a regular file: {}",
                path.display()
            );
        }
        Ok(_) | Err(nix::errno::Errno::ENOENT) => {}
        Err(error) => {
            return Err(error)
                .with_context(|| format!("could not inspect {} safely", path.display()));
        }
    }
    let sequence = TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let temporary = format!(
        ".{}.tmp.{}.{}",
        name.to_string_lossy(),
        std::process::id(),
        sequence
    );
    let temporary_fd = nix::fcntl::openat(
        directory,
        temporary.as_str(),
        nix::fcntl::OFlag::O_WRONLY
            | nix::fcntl::OFlag::O_CREAT
            | nix::fcntl::OFlag::O_EXCL
            | nix::fcntl::OFlag::O_NOFOLLOW
            | nix::fcntl::OFlag::O_CLOEXEC,
        nix::sys::stat::Mode::from_bits_truncate(0o600),
    )
    .with_context(|| format!("could not create temporary file for {}", path.display()))?;
    let mut file = File::from(temporary_fd);
    let result = (|| -> Result<()> {
        file.write_all(bytes)?;
        file.set_permissions(std::fs::Permissions::from_mode(mode))?;
        nix::unistd::fchown(
            &file,
            Some(nix::unistd::Uid::from_raw(uid)),
            Some(nix::unistd::Gid::from_raw(gid)),
        )?;
        file.sync_all()?;
        nix::fcntl::renameat(directory, temporary.as_str(), directory, name)
            .with_context(|| format!("could not publish {}", path.display()))?;
        nix::unistd::fsync(directory)
            .with_context(|| format!("could not synchronize {}", path.display()))?;
        Ok(())
    })();
    if result.is_err() {
        let _ = nix::unistd::unlinkat(
            directory,
            temporary.as_str(),
            nix::unistd::UnlinkatFlags::NoRemoveDir,
        );
    }
    result
}

fn open_existing_directory(path: &Path) -> Result<Option<OwnedFd>> {
    if !path.is_absolute() {
        anyhow::bail!(
            "installation directory must be absolute: {}",
            path.display()
        );
    }

    let flags = nix::fcntl::OFlag::O_RDONLY
        | nix::fcntl::OFlag::O_DIRECTORY
        | nix::fcntl::OFlag::O_NOFOLLOW
        | nix::fcntl::OFlag::O_CLOEXEC;
    let mut directory = nix::fcntl::open("/", flags, nix::sys::stat::Mode::empty())
        .context("could not open the filesystem root safely")?;
    let mut current = PathBuf::from("/");
    for component in path.components() {
        let std::path::Component::Normal(name) = component else {
            if matches!(component, std::path::Component::RootDir) {
                continue;
            }
            anyhow::bail!(
                "installation directory has an unsupported component: {}",
                path.display()
            );
        };
        current.push(name);
        directory = match nix::fcntl::openat(&directory, name, flags, nix::sys::stat::Mode::empty())
        {
            Ok(next) => next,
            Err(nix::errno::Errno::ENOENT) => return Ok(None),
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("could not open {} safely", current.display()));
            }
        };
    }
    Ok(Some(directory))
}

fn remove_publisher_record_for_owner(owner: &SetupOwner, path: &Path) -> Result<()> {
    remove_owner_regular_file(owner, path, "publisher installation record")
}

fn remove_stale_publisher_socket_for_owner(owner: &SetupOwner, path: &Path) -> Result<()> {
    remove_stale_unix_socket_for_owner(
        owner,
        path,
        "publisher socket",
        SocketParentAuthority::OwnerControlled,
    )
}

fn remove_stale_command_socket_for_owner(owner: &SetupOwner, path: &Path) -> Result<()> {
    let parent_authority = if path == Path::new(STANDARD_COMMAND_SOCKET) {
        SocketParentAuthority::MacOsTemporaryDirectory
    } else {
        // Hermetic tests use an owner-controlled command-socket directory.
        SocketParentAuthority::OwnerControlled
    };
    remove_stale_unix_socket_for_owner(owner, path, "command socket", parent_authority)
}

#[derive(Debug, Clone, Copy)]
enum SocketParentAuthority {
    OwnerControlled,
    MacOsTemporaryDirectory,
}

fn remove_stale_unix_socket_for_owner(
    owner: &SetupOwner,
    path: &Path,
    role: &str,
    parent_authority: SocketParentAuthority,
) -> Result<()> {
    let requested_parent = path
        .parent()
        .with_context(|| format!("{role} has no parent directory"))?;
    // `/tmp` is the system-owned `/private/tmp` symlink on macOS. Open the
    // stable real directory directly so descriptor-anchored inspection does
    // not follow an attacker-controlled path component.
    let parent = match parent_authority {
        SocketParentAuthority::OwnerControlled => requested_parent,
        SocketParentAuthority::MacOsTemporaryDirectory => Path::new("/private/tmp"),
    };
    let Some(directory) = open_existing_directory(parent)? else {
        return Ok(());
    };
    let name = path
        .file_name()
        .with_context(|| format!("{role} has no file name"))?;
    let metadata =
        match nix::sys::stat::fstatat(&directory, name, nix::fcntl::AtFlags::AT_SYMLINK_NOFOLLOW) {
            Ok(metadata) => metadata,
            Err(nix::errno::Errno::ENOENT) => return Ok(()),
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("could not inspect {} safely", path.display()));
            }
        };
    let directory_metadata = nix::sys::stat::fstat(&directory)
        .with_context(|| format!("could not inspect {}", parent.display()))?;
    let directory_mode = directory_metadata.st_mode & 0o7777;
    let directory_is_safe = match parent_authority {
        SocketParentAuthority::OwnerControlled => {
            directory_metadata.st_uid == owner.uid && directory_mode & 0o022 == 0
        }
        SocketParentAuthority::MacOsTemporaryDirectory => {
            directory_metadata.st_uid == 0
                && directory_mode & libc::S_ISVTX as libc::mode_t != 0
                && directory_mode & 0o002 != 0
        }
    };
    anyhow::ensure!(
        nix::sys::stat::SFlag::from_bits_truncate(directory_metadata.st_mode)
            == nix::sys::stat::SFlag::S_IFDIR
            && directory_is_safe,
        "{role} directory at {} is not a safe teardown directory",
        parent.display()
    );
    anyhow::ensure!(
        nix::sys::stat::SFlag::from_bits_truncate(metadata.st_mode)
            == nix::sys::stat::SFlag::S_IFSOCK
            && metadata.st_uid == owner.uid,
        "{role} at {} is not an owner-controlled Unix socket",
        path.display()
    );

    match std::os::unix::net::UnixStream::connect(path) {
        Ok(_) => anyhow::bail!("{role} at {} still has an active listener", path.display()),
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound
            ) => {}
        Err(error) => {
            return Err(error)
                .with_context(|| format!("could not prove {role} {} is stale", path.display()));
        }
    }

    let current =
        match nix::sys::stat::fstatat(&directory, name, nix::fcntl::AtFlags::AT_SYMLINK_NOFOLLOW) {
            Ok(metadata) => metadata,
            Err(nix::errno::Errno::ENOENT) => return Ok(()),
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("could not recheck {} safely", path.display()));
            }
        };
    let same_file = current.st_dev == metadata.st_dev && current.st_ino == metadata.st_ino;
    let same_owner = current.st_uid == owner.uid;
    let remains_socket = nix::sys::stat::SFlag::from_bits_truncate(current.st_mode)
        == nix::sys::stat::SFlag::S_IFSOCK;
    anyhow::ensure!(
        same_file && same_owner && remains_socket,
        "{role} at {} changed while proving it stale",
        path.display()
    );
    nix::unistd::unlinkat(&directory, name, nix::unistd::UnlinkatFlags::NoRemoveDir)
        .with_context(|| format!("could not remove stale {role} {}", path.display()))?;
    nix::unistd::fsync(&directory).with_context(|| {
        format!(
            "could not synchronize stale {role} removal at {}",
            path.display()
        )
    })?;
    match nix::sys::stat::fstatat(&directory, name, nix::fcntl::AtFlags::AT_SYMLINK_NOFOLLOW) {
        Err(nix::errno::Errno::ENOENT) => Ok(()),
        Ok(_) => anyhow::bail!("{role} at {} still exists after removal", path.display()),
        Err(error) => {
            Err(error).with_context(|| format!("could not verify removal of {}", path.display()))
        }
    }
}

fn remove_owner_regular_file(owner: &SetupOwner, path: &Path, role: &str) -> Result<()> {
    let parent = path
        .parent()
        .with_context(|| format!("{role} has no parent"))?;
    let Some(directory) = open_existing_directory(parent)? else {
        return Ok(());
    };
    let directory_metadata = nix::sys::stat::fstat(&directory)
        .with_context(|| format!("could not inspect {}", parent.display()))?;
    anyhow::ensure!(
        nix::sys::stat::SFlag::from_bits_truncate(directory_metadata.st_mode)
            == nix::sys::stat::SFlag::S_IFDIR
            && directory_metadata.st_uid == owner.uid,
        "{role} directory at {} is not owned by the setup user",
        parent.display()
    );
    remove_owner_regular_file_at(&directory, path, owner.uid, role)
}

fn remove_owner_regular_file_at(
    directory: &OwnedFd,
    path: &Path,
    owner_uid: u32,
    role: &str,
) -> Result<()> {
    let name = path
        .file_name()
        .with_context(|| format!("{role} has no file name"))?;
    let metadata =
        match nix::sys::stat::fstatat(directory, name, nix::fcntl::AtFlags::AT_SYMLINK_NOFOLLOW) {
            Ok(metadata) => metadata,
            Err(nix::errno::Errno::ENOENT) => return Ok(()),
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("could not inspect {} safely", path.display()));
            }
        };
    anyhow::ensure!(
        nix::sys::stat::SFlag::from_bits_truncate(metadata.st_mode)
            == nix::sys::stat::SFlag::S_IFREG
            && metadata.st_uid == owner_uid,
        "{role} at {} is not an owner-controlled regular file",
        path.display()
    );
    nix::unistd::unlinkat(directory, name, nix::unistd::UnlinkatFlags::NoRemoveDir)
        .with_context(|| format!("could not remove {} safely", path.display()))?;
    nix::unistd::fsync(directory)
        .with_context(|| format!("could not synchronize removal of {}", path.display()))
}

fn remove_owner_directory_tree(owner: &SetupOwner, path: &Path, role: &str) -> Result<()> {
    use std::os::fd::AsFd;

    let parent = path
        .parent()
        .with_context(|| format!("{role} has no parent"))?;
    let Some(directory) = open_existing_directory(parent)? else {
        return Ok(());
    };
    let directory_metadata = nix::sys::stat::fstat(&directory)
        .with_context(|| format!("could not inspect {}", parent.display()))?;
    anyhow::ensure!(
        nix::sys::stat::SFlag::from_bits_truncate(directory_metadata.st_mode)
            == nix::sys::stat::SFlag::S_IFDIR
            && directory_metadata.st_uid == owner.uid,
        "{role} directory at {} is not owned by the setup user",
        parent.display()
    );
    let name = path
        .file_name()
        .with_context(|| format!("{role} has no directory name"))?;
    remove_dir_tree_at(directory.as_fd(), name, owner.uid, role)
}

fn remove_dir_tree_at(
    parent: std::os::fd::BorrowedFd<'_>,
    name: &std::ffi::OsStr,
    owner_uid: u32,
    role: &str,
) -> Result<()> {
    use std::os::fd::AsFd;
    use std::os::unix::ffi::OsStrExt;

    let metadata =
        match nix::sys::stat::fstatat(parent, name, nix::fcntl::AtFlags::AT_SYMLINK_NOFOLLOW) {
            Ok(metadata) => metadata,
            Err(nix::errno::Errno::ENOENT) => return Ok(()),
            Err(error) => {
                return Err(error).with_context(|| {
                    format!(
                        "could not inspect {role} `{}` safely",
                        Path::new(name).display()
                    )
                });
            }
        };
    anyhow::ensure!(
        nix::sys::stat::SFlag::from_bits_truncate(metadata.st_mode)
            == nix::sys::stat::SFlag::S_IFDIR
            && metadata.st_uid == owner_uid,
        "{role} `{}` is not an owner-controlled directory",
        Path::new(name).display()
    );

    let flags = nix::fcntl::OFlag::O_RDONLY
        | nix::fcntl::OFlag::O_DIRECTORY
        | nix::fcntl::OFlag::O_NOFOLLOW
        | nix::fcntl::OFlag::O_CLOEXEC;
    let fd = nix::fcntl::openat(parent, name, flags, nix::sys::stat::Mode::empty())
        .with_context(|| format!("could not open {role} `{}`", Path::new(name).display()))?;
    let opened = nix::sys::stat::fstat(&fd).with_context(|| {
        format!(
            "could not verify opened {role} `{}`",
            Path::new(name).display()
        )
    })?;
    anyhow::ensure!(
        opened.st_dev == metadata.st_dev
            && opened.st_ino == metadata.st_ino
            && opened.st_uid == owner_uid,
        "{role} `{}` changed while opening safely",
        Path::new(name).display()
    );

    let mut dir = nix::dir::Dir::from_fd(fd)
        .with_context(|| format!("could not read {role} `{}`", Path::new(name).display()))?;
    let mut children = Vec::new();
    for entry in dir.iter() {
        let entry = entry
            .with_context(|| format!("could not iterate {role} `{}`", Path::new(name).display()))?;
        let raw_name = entry.file_name().to_bytes();
        if raw_name == b"." || raw_name == b".." {
            continue;
        }
        children.push(std::ffi::OsStr::from_bytes(raw_name).to_os_string());
    }

    for child in children {
        let child_meta = nix::sys::stat::fstatat(
            dir.as_fd(),
            child.as_os_str(),
            nix::fcntl::AtFlags::AT_SYMLINK_NOFOLLOW,
        )
        .with_context(|| {
            format!(
                "could not inspect `{}` inside {role}",
                child.to_string_lossy()
            )
        })?;
        let kind = nix::sys::stat::SFlag::from_bits_truncate(child_meta.st_mode);
        if kind == nix::sys::stat::SFlag::S_IFDIR {
            remove_dir_tree_at(dir.as_fd(), child.as_os_str(), owner_uid, role)?;
        } else if kind == nix::sys::stat::SFlag::S_IFREG {
            anyhow::ensure!(
                child_meta.st_uid == owner_uid,
                "`{}` inside {role} is not owned by the setup user",
                child.to_string_lossy()
            );
            nix::unistd::unlinkat(
                dir.as_fd(),
                child.as_os_str(),
                nix::unistd::UnlinkatFlags::NoRemoveDir,
            )
            .with_context(|| {
                format!(
                    "could not remove `{}` inside {role}",
                    child.to_string_lossy()
                )
            })?;
        } else {
            anyhow::bail!(
                "`{}` inside {role} is not a regular file or directory",
                child.to_string_lossy()
            );
        }
    }

    nix::unistd::fsync(dir.as_fd()).with_context(|| {
        format!(
            "could not synchronize {role} `{}`",
            Path::new(name).display()
        )
    })?;
    drop(dir);

    nix::unistd::unlinkat(parent, name, nix::unistd::UnlinkatFlags::RemoveDir)
        .with_context(|| format!("could not remove {role} `{}`", Path::new(name).display()))?;
    nix::unistd::fsync(parent).with_context(|| format!("could not synchronize removal of {role}"))
}

fn renameat_swap(directory: &OwnedFd, from_name: &str, to_name: &std::ffi::OsStr) -> Result<()> {
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt;

    let from = std::ffi::CString::new(from_name).context("staging bundle name contains NUL")?;
    let to =
        std::ffi::CString::new(to_name.as_bytes()).context("target bundle name contains NUL")?;
    // SAFETY: `directory` stays open and valid for the duration of `renameatx_np`,
    // and both `from` and `to` are valid NUL-terminated C strings.
    #[allow(unsafe_code)]
    let rc = unsafe {
        libc::renameatx_np(
            directory.as_raw_fd(),
            from.as_ptr(),
            directory.as_raw_fd(),
            to.as_ptr(),
            libc::RENAME_SWAP,
        )
    };
    if rc != 0 {
        return Err(std::io::Error::last_os_error()).with_context(|| {
            format!(
                "could not atomically swap `{from_name}` and `{}`",
                Path::new(to_name).display()
            )
        });
    }
    Ok(())
}

fn open_or_descend_bundle_parent(
    staging_fd: std::os::fd::BorrowedFd<'_>,
    rel_path: &Path,
) -> Result<(OwnedFd, std::ffi::OsString)> {
    use std::os::fd::AsFd;

    let mut components: Vec<_> = rel_path.components().collect();
    let Some(std::path::Component::Normal(leaf)) = components.pop() else {
        anyhow::bail!(
            "bundle entry path missing leaf name: {}",
            rel_path.display()
        );
    };
    let flags = nix::fcntl::OFlag::O_RDONLY
        | nix::fcntl::OFlag::O_DIRECTORY
        | nix::fcntl::OFlag::O_NOFOLLOW
        | nix::fcntl::OFlag::O_CLOEXEC;
    let mut current = staging_fd
        .try_clone_to_owned()
        .context("could not duplicate staging bundle directory handle")?;
    for component in components {
        let std::path::Component::Normal(part) = component else {
            anyhow::bail!(
                "unsupported path component in bundle entry: {}",
                rel_path.display()
            );
        };
        current = nix::fcntl::openat(current.as_fd(), part, flags, nix::sys::stat::Mode::empty())
            .with_context(|| {
            format!(
                "could not open bundle parent directory for {}",
                rel_path.display()
            )
        })?;
    }
    Ok((current, leaf.to_os_string()))
}

fn atomic_install_agent_bundle_at(
    directory: &OwnedFd,
    bundle_path: &Path,
    bundle_tar_bytes: &[u8],
    uid: u32,
    gid: u32,
) -> Result<()> {
    use locald_utils::agent::BundleEntryKind;
    use std::os::fd::AsFd;

    let entries = locald_utils::agent::parse_bundle_tar(bundle_tar_bytes)
        .context("invalid embedded menu bar agent bundle archive")?;
    let bundle_name = bundle_path
        .file_name()
        .context("agent bundle path has no directory name")?;

    let existing = match nix::sys::stat::fstatat(
        directory,
        bundle_name,
        nix::fcntl::AtFlags::AT_SYMLINK_NOFOLLOW,
    ) {
        Ok(metadata) => {
            anyhow::ensure!(
                nix::sys::stat::SFlag::from_bits_truncate(metadata.st_mode)
                    == nix::sys::stat::SFlag::S_IFDIR,
                "installation path is not a directory: {}",
                bundle_path.display()
            );
            true
        }
        Err(nix::errno::Errno::ENOENT) => false,
        Err(error) => {
            return Err(error)
                .with_context(|| format!("could not inspect {} safely", bundle_path.display()));
        }
    };

    let sequence = TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let staging = format!(
        ".{}.tmp.{}.{}",
        bundle_name.to_string_lossy(),
        std::process::id(),
        sequence
    );
    nix::sys::stat::mkdirat(
        directory,
        staging.as_str(),
        nix::sys::stat::Mode::from_bits_truncate(0o700),
    )
    .with_context(|| {
        format!(
            "could not create temporary bundle for {}",
            bundle_path.display()
        )
    })?;

    let mut swapped = false;
    let result = (|| -> Result<()> {
        let dir_flags = nix::fcntl::OFlag::O_RDONLY
            | nix::fcntl::OFlag::O_DIRECTORY
            | nix::fcntl::OFlag::O_NOFOLLOW
            | nix::fcntl::OFlag::O_CLOEXEC;
        let staging_fd = nix::fcntl::openat(
            directory,
            staging.as_str(),
            dir_flags,
            nix::sys::stat::Mode::empty(),
        )
        .with_context(|| {
            format!(
                "could not open staging bundle directory for {}",
                bundle_path.display()
            )
        })?;
        nix::sys::stat::fchmod(&staging_fd, nix::sys::stat::Mode::from_bits_truncate(0o755))?;
        nix::unistd::fchown(
            &staging_fd,
            Some(nix::unistd::Uid::from_raw(uid)),
            Some(nix::unistd::Gid::from_raw(gid)),
        )?;

        for entry in &entries {
            let (parent_fd, leaf) = open_or_descend_bundle_parent(staging_fd.as_fd(), &entry.path)?;
            match &entry.kind {
                BundleEntryKind::Directory { mode } => {
                    nix::sys::stat::mkdirat(
                        &parent_fd,
                        leaf.as_os_str(),
                        nix::sys::stat::Mode::from_bits_truncate(0o700),
                    )
                    .with_context(|| {
                        format!("could not create bundle directory {}", entry.path.display())
                    })?;
                    let child_fd = nix::fcntl::openat(
                        &parent_fd,
                        leaf.as_os_str(),
                        dir_flags,
                        nix::sys::stat::Mode::empty(),
                    )?;
                    let mode_bits =
                        u16::try_from(*mode).context("bundle directory mode is out of range")?;
                    nix::sys::stat::fchmod(
                        &child_fd,
                        nix::sys::stat::Mode::from_bits_truncate(mode_bits),
                    )?;
                    nix::unistd::fchown(
                        &child_fd,
                        Some(nix::unistd::Uid::from_raw(uid)),
                        Some(nix::unistd::Gid::from_raw(gid)),
                    )?;
                    nix::unistd::fsync(&parent_fd)?;
                }
                BundleEntryKind::File { mode, bytes } => {
                    let file_fd = nix::fcntl::openat(
                        &parent_fd,
                        leaf.as_os_str(),
                        nix::fcntl::OFlag::O_WRONLY
                            | nix::fcntl::OFlag::O_CREAT
                            | nix::fcntl::OFlag::O_EXCL
                            | nix::fcntl::OFlag::O_NOFOLLOW
                            | nix::fcntl::OFlag::O_CLOEXEC,
                        nix::sys::stat::Mode::from_bits_truncate(0o600),
                    )
                    .with_context(|| {
                        format!("could not create bundle file {}", entry.path.display())
                    })?;
                    let mut file = File::from(file_fd);
                    file.write_all(bytes)?;
                    file.set_permissions(std::fs::Permissions::from_mode(*mode))?;
                    nix::unistd::fchown(
                        &file,
                        Some(nix::unistd::Uid::from_raw(uid)),
                        Some(nix::unistd::Gid::from_raw(gid)),
                    )?;
                    file.sync_all()?;
                    nix::unistd::fsync(&parent_fd)?;
                }
            }
        }

        nix::unistd::fsync(&staging_fd)?;
        drop(staging_fd);

        if existing {
            renameat_swap(directory, staging.as_str(), bundle_name)?;
            swapped = true;
            nix::unistd::fsync(directory)
                .with_context(|| format!("could not synchronize {}", bundle_path.display()))?;
            remove_dir_tree_at(
                directory.as_fd(),
                std::ffi::OsStr::new(staging.as_str()),
                uid,
                "previous menu bar agent bundle",
            )?;
        } else {
            nix::fcntl::renameat(directory, staging.as_str(), directory, bundle_name)
                .with_context(|| format!("could not publish {}", bundle_path.display()))?;
            swapped = true;
            nix::unistd::fsync(directory)
                .with_context(|| format!("could not synchronize {}", bundle_path.display()))?;
        }
        Ok(())
    })();

    if result.is_err() && !swapped {
        let _ = remove_dir_tree_at(
            directory.as_fd(),
            std::ffi::OsStr::new(staging.as_str()),
            uid,
            "staging menu bar agent bundle",
        );
    }
    result
}

/// Atomically install `locald-agent.app` for the current user (cleaning up any
/// legacy bare `locald-agent` file).
pub(crate) fn install_agent_bundle_for_current_user(bundle_tar_bytes: &[u8]) -> Result<()> {
    let uid = nix::unistd::getuid().as_raw();
    let gid = nix::unistd::getgid().as_raw();
    let bundle_path = locald_utils::agent::agent_bundle_path()?;
    let parent = bundle_path
        .parent()
        .context("agent bundle path has no parent directory")?;
    let directory = ensure_directory(parent, uid, gid, 0o700)
        .context("could not repair the locald application-support directory")?;
    atomic_install_agent_bundle_at(&directory, &bundle_path, bundle_tar_bytes, uid, gid)
        .context("could not install the embedded menu bar agent bundle")?;
    let legacy_path = parent.join(locald_utils::agent::AGENT_LEGACY_BINARY_NAME);
    remove_owner_regular_file_at(&directory, &legacy_path, uid, "legacy menu bar agent")
        .context("could not remove the legacy standalone menu bar agent")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    struct RecordingPlatform {
        calls: Arc<Mutex<Vec<&'static str>>>,
        fail_at: Vec<&'static str>,
    }

    impl RecordingPlatform {
        fn record(&self, call: &'static str) -> Result<()> {
            self.calls.lock().unwrap().push(call);
            if self.fail_at.contains(&call) {
                anyhow::bail!("injected {call} failure");
            }
            Ok(())
        }
    }

    struct RecordingQuiescence {
        calls: Arc<Mutex<Vec<&'static str>>>,
    }

    impl Drop for RecordingQuiescence {
        fn drop(&mut self) {
            self.calls.lock().unwrap().push("release");
        }
    }

    impl SetupPlatform for RecordingPlatform {
        fn install_system_trust(&self, _certificate: &Path, _owner: &SetupOwner) -> Result<()> {
            self.record("trust")
        }

        fn quiesce_runtime(
            &self,
            _owner: &SetupOwner,
            _launch_agent_plist: &Path,
        ) -> Result<Box<dyn RuntimeQuiescence>> {
            self.record("quiesce")?;
            Ok(Box::new(RecordingQuiescence {
                calls: Arc::clone(&self.calls),
            }))
        }

        fn retire_native_host_entries(&self) -> Result<()> {
            self.record("hosts-cleanup")
        }

        fn start_launch_agent(&self, _owner: &SetupOwner, _plist: &Path) -> Result<()> {
            self.record("agent")
        }

        fn install_helper(&self, _bytes: &[u8], _authority: &HelperAuthority) -> Result<()> {
            self.record("helper")
        }

        fn probe_helper(&self) -> Result<()> {
            self.record("probe")
        }
    }

    fn sample_bundle_tar(plist: &[u8], agent: &[u8]) -> Vec<u8> {
        let dir = tempfile::tempdir().unwrap();
        let bundle = dir.path().join(locald_utils::agent::AGENT_BUNDLE_NAME);
        std::fs::create_dir_all(bundle.join("Contents/MacOS")).unwrap();
        std::fs::create_dir_all(bundle.join("Contents/Resources")).unwrap();
        for dir_path in [
            bundle.clone(),
            bundle.join("Contents"),
            bundle.join("Contents/MacOS"),
            bundle.join("Contents/Resources"),
        ] {
            std::fs::set_permissions(&dir_path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let plist_path = bundle.join(locald_utils::agent::AGENT_INFO_PLIST_REL_PATH);
        std::fs::write(&plist_path, plist).unwrap();
        std::fs::set_permissions(&plist_path, std::fs::Permissions::from_mode(0o644)).unwrap();

        let exe_path = bundle.join(locald_utils::agent::AGENT_EXECUTABLE_REL_PATH);
        std::fs::write(&exe_path, agent).unwrap();
        std::fs::set_permissions(&exe_path, std::fs::Permissions::from_mode(0o755)).unwrap();

        locald_utils::agent::pack_bundle_tar(&bundle).unwrap()
    }

    fn fixture() -> (
        tempfile::TempDir,
        SetupOwner,
        InstallationPaths,
        HelperAuthority,
    ) {
        // Keep the derived publisher socket below Darwin's short `sun_path`
        // bound while still exercising the complete owner-home hierarchy.
        let root = tempfile::tempdir_in("/tmp").unwrap();
        let owner = SetupOwner {
            uid: nix::unistd::getuid().as_raw(),
            gid: nix::unistd::getgid().as_raw(),
            home: root.path().canonicalize().unwrap(),
        };
        let daemon = root.path().join("bin/locald");
        std::fs::create_dir_all(daemon.parent().unwrap()).unwrap();
        std::fs::write(&daemon, b"locald").unwrap();
        let paths = InstallationPaths::for_owner(&owner, daemon.clone());
        let authority = HelperAuthority::new(
            owner.uid,
            "identifier test".to_string(),
            daemon,
            "test".to_string(),
        )
        .unwrap();
        (root, owner, paths, authority)
    }

    fn publisher_socket_fixture(paths: &InstallationPaths) -> PathBuf {
        let socket = paths
            .publisher_installation
            .parent()
            .unwrap()
            .join(PUBLISHER_SOCKET_RELATIVE_PATH);
        std::fs::create_dir_all(socket.parent().unwrap()).unwrap();
        std::fs::set_permissions(
            socket.parent().unwrap(),
            std::fs::Permissions::from_mode(0o700),
        )
        .unwrap();
        socket
    }

    fn teardown_transaction(
        root: &tempfile::TempDir,
        owner: &SetupOwner,
    ) -> MacOsTeardownTransaction {
        teardown_transaction_with_command_socket(root, owner, owner.home.join("locald.sock"))
    }

    fn teardown_transaction_with_command_socket(
        root: &tempfile::TempDir,
        owner: &SetupOwner,
        command_socket: PathBuf,
    ) -> MacOsTeardownTransaction {
        let catalog_writer_lock = std::fs::File::create(root.path().join("catalog.writer.lock"))
            .expect("create teardown writer lock");
        MacOsTeardownTransaction {
            owner: owner.clone(),
            daemon_quiescence: DaemonQuiescence {
                _catalog_writer_lock: catalog_writer_lock,
                command_socket,
            },
        }
    }

    fn assert_publisher_installation_record_is_intact(paths: &InstallationPaths) {
        assert_eq!(
            serde_json::from_slice::<InstallationRecord>(
                &std::fs::read(&paths.publisher_installation).unwrap()
            )
            .unwrap(),
            InstallationRecord::v1().unwrap()
        );
    }

    #[test]
    fn publisher_record_readiness_accepts_the_setup_owned_v1_record() {
        let (_root, owner, paths, _authority) = fixture();
        install_publisher_record(&owner, &paths.publisher_installation).unwrap();

        validate_publisher_installation_record(&paths.publisher_installation, &owner)
            .expect("the setup-owned record must satisfy readiness");
    }

    #[test]
    fn publisher_record_readiness_rejects_a_missing_record() {
        let (_root, owner, paths, _authority) = fixture();

        let error = validate_publisher_installation_record(&paths.publisher_installation, &owner)
            .expect_err("a missing publisher record must fail readiness");

        assert!(format!("{error:#}").contains("record directory is missing"));
    }

    #[test]
    fn publisher_record_readiness_rejects_malformed_content() {
        let (_root, owner, paths, _authority) = fixture();
        install_publisher_record(&owner, &paths.publisher_installation).unwrap();
        std::fs::write(&paths.publisher_installation, b"not-json").unwrap();

        let error = validate_publisher_installation_record(&paths.publisher_installation, &owner)
            .expect_err("a malformed publisher record must fail readiness");

        assert!(format!("{error:#}").contains("malformed or incompatible"));
    }

    #[test]
    fn publisher_record_readiness_rejects_unsafe_mode() {
        let (_root, owner, paths, _authority) = fixture();
        install_publisher_record(&owner, &paths.publisher_installation).unwrap();
        std::fs::set_permissions(
            &paths.publisher_installation,
            std::fs::Permissions::from_mode(0o644),
        )
        .unwrap();

        let error = validate_publisher_installation_record(&paths.publisher_installation, &owner)
            .expect_err("a group-readable publisher record must fail readiness");

        assert!(format!("{error:#}").contains("mode 0644, expected 0600"));
    }

    #[test]
    fn publisher_record_readiness_uses_the_resolved_setup_owner() {
        let (_root, owner, paths, _authority) = fixture();
        install_publisher_record(&owner, &paths.publisher_installation).unwrap();
        let different_owner = SetupOwner {
            uid: owner.uid.wrapping_add(1),
            gid: owner.gid,
            home: owner.home.clone(),
        };

        let error =
            validate_publisher_installation_record(&paths.publisher_installation, &different_owner)
                .expect_err(
                    "a record outside the resolved setup owner's authority must fail readiness",
                );

        assert!(format!("{error:#}").contains("expected"));
        assert!(format!("{error:#}").contains(&different_owner.uid.to_string()));
    }

    #[test]
    fn repair_transaction_is_atomic_idempotent_and_replaces_stale_components() {
        let (_root, owner, paths, authority) = fixture();
        let platform = RecordingPlatform::default();
        let bundle_v1 = sample_bundle_tar(b"<plist>v1</plist>", b"agent-v1");

        run_setup_with(
            &owner,
            &paths,
            &bundle_v1,
            b"helper-v1",
            &authority,
            &platform,
        )
        .unwrap();
        std::fs::write(&paths.legacy_agent_binary, b"legacy").unwrap();
        std::fs::write(&paths.publisher_installation, b"stale").unwrap();
        run_setup_with(
            &owner,
            &paths,
            &bundle_v1,
            b"helper-v1",
            &authority,
            &platform,
        )
        .unwrap();

        locald_utils::agent::verify_bundle_integrity(
            &paths.agent_bundle,
            &bundle_v1,
            Some((owner.uid, owner.gid)),
        )
        .unwrap();
        assert!(!paths.legacy_agent_binary.exists());
        assert_eq!(std::fs::read(&paths.agent_executable).unwrap(), b"agent-v1");
        assert_eq!(
            serde_json::from_slice::<InstallationRecord>(
                &std::fs::read(&paths.publisher_installation).unwrap()
            )
            .unwrap(),
            InstallationRecord::v1().unwrap()
        );
        let publisher_directory = paths.publisher_installation.parent().unwrap();
        assert_eq!(
            std::fs::metadata(publisher_directory).unwrap().mode() & 0o7777,
            0o700
        );
        assert_eq!(
            std::fs::metadata(&paths.publisher_installation)
                .unwrap()
                .mode()
                & 0o7777,
            0o600
        );
        assert_eq!(
            std::fs::metadata(&paths.publisher_installation)
                .unwrap()
                .uid(),
            owner.uid
        );
        assert_eq!(
            std::fs::metadata(&paths.publisher_installation)
                .unwrap()
                .gid(),
            owner.gid
        );
        assert_eq!(
            std::fs::metadata(&paths.agent_executable).unwrap().mode() & 0o7777,
            0o755
        );
        assert_eq!(
            std::fs::metadata(&paths.launch_agent).unwrap().mode() & 0o7777,
            0o644
        );
        assert_eq!(
            platform.calls.lock().unwrap().as_slice(),
            [
                "trust",
                "hosts-cleanup",
                "quiesce",
                "helper",
                "probe",
                "release",
                "agent",
                "trust",
                "hosts-cleanup",
                "quiesce",
                "helper",
                "probe",
                "release",
                "agent"
            ]
        );
    }

    #[test]
    fn installation_record_is_durable_before_the_first_platform_step() {
        let (_root, owner, paths, authority) = fixture();
        let platform = RecordingPlatform {
            fail_at: vec!["trust"],
            ..RecordingPlatform::default()
        };
        let bundle_v1 = sample_bundle_tar(b"<plist>v1</plist>", b"agent-v1");

        let error = run_setup_with(
            &owner,
            &paths,
            &bundle_v1,
            b"helper-v1",
            &authority,
            &platform,
        )
        .expect_err("the first platform failure must stop setup");

        assert!(format!("{error:#}").contains("could not install Root CA into system trust"));
        assert_eq!(platform.calls.lock().unwrap().as_slice(), ["trust"]);
        assert_eq!(
            serde_json::from_slice::<InstallationRecord>(
                &std::fs::read(&paths.publisher_installation).unwrap()
            )
            .unwrap(),
            InstallationRecord::v1().unwrap()
        );
        assert!(!paths.agent_bundle.exists());
        assert!(!paths.launch_agent.exists());
    }

    #[test]
    fn publisher_record_removal_is_safe_durable_and_idempotent() {
        let (_root, owner, paths, _authority) = fixture();
        install_publisher_record(&owner, &paths.publisher_installation).unwrap();

        // Teardown must still remove installed-invalid evidence rather than
        // requiring setup to repair its permissions first.
        std::fs::set_permissions(
            paths.publisher_installation.parent().unwrap(),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        std::fs::set_permissions(
            &paths.publisher_installation,
            std::fs::Permissions::from_mode(0o644),
        )
        .unwrap();

        remove_publisher_record_for_owner(&owner, &paths.publisher_installation).unwrap();
        assert!(!paths.publisher_installation.exists());
        remove_publisher_record_for_owner(&owner, &paths.publisher_installation).unwrap();
    }

    #[test]
    fn publisher_record_removal_rejects_a_symlink() {
        let (root, owner, paths, _authority) = fixture();
        let parent = paths.publisher_installation.parent().unwrap();
        let directory = ensure_directory(parent, owner.uid, owner.gid, 0o700).unwrap();
        drop(directory);
        let outside = root.path().join("outside-record");
        std::fs::write(&outside, b"outside").unwrap();
        std::os::unix::fs::symlink(&outside, &paths.publisher_installation).unwrap();

        remove_publisher_record_for_owner(&owner, &paths.publisher_installation)
            .expect_err("a symlinked record must fail closed");

        assert!(std::fs::symlink_metadata(&paths.publisher_installation).is_ok());
        assert_eq!(std::fs::read(&outside).unwrap(), b"outside");
    }

    fn crash_stale_socket(path: &std::path::Path) {
        use nix::sys::socket::{AddressFamily, SockFlag, SockType, UnixAddr, bind, socket};
        use std::os::fd::AsRawFd;
        // A fork in another parallel test can briefly inherit an open listener.
        // Never listen: this leaves the same refused-connect file without a
        // temporary accept queue that would contradict the stale fixture.
        let descriptor = socket(
            AddressFamily::Unix,
            SockType::Stream,
            SockFlag::empty(),
            None,
        )
        .unwrap();
        nix::fcntl::fcntl(
            &descriptor,
            nix::fcntl::FcntlArg::F_SETFD(nix::fcntl::FdFlag::FD_CLOEXEC),
        )
        .unwrap();
        bind(descriptor.as_raw_fd(), &UnixAddr::new(path).unwrap()).unwrap();
    }

    #[test]
    fn teardown_removes_a_stale_publisher_socket_before_the_installation_record() {
        let (root, owner, paths, _authority) = fixture();
        install_publisher_record(&owner, &paths.publisher_installation).unwrap();
        let socket = publisher_socket_fixture(&paths);
        crash_stale_socket(&socket);

        teardown_transaction(&root, &owner)
            .remove_publisher_record()
            .expect("remove stale socket and installation record");

        assert!(std::fs::symlink_metadata(&socket).is_err());
        assert!(std::fs::symlink_metadata(&paths.publisher_installation).is_err());
    }

    #[test]
    fn teardown_removes_a_crash_stale_command_socket_before_the_installation_record() {
        let (_root, owner, paths, _authority) = fixture();
        install_publisher_record(&owner, &paths.publisher_installation).unwrap();
        let command_socket = owner.home.join("locald.sock");
        crash_stale_socket(&command_socket);
        let daemon_quiescence = stop_user_daemon_at(
            owner.uid,
            owner.gid,
            &command_socket,
            &owner.home.join("catalog.writer.lock"),
            std::time::Duration::from_secs(1),
            std::time::Duration::from_millis(25),
            std::time::Duration::from_millis(25),
        )
        .expect("prove the crash-stale daemon quiescent");

        MacOsTeardownTransaction {
            owner: owner.clone(),
            daemon_quiescence,
        }
        .remove_publisher_record()
        .expect("remove stale command socket and installation record");

        assert!(std::fs::symlink_metadata(command_socket).is_err());
        assert!(std::fs::symlink_metadata(&paths.publisher_installation).is_err());
    }

    #[test]
    fn teardown_rejects_an_active_command_socket_and_preserves_the_installation_record() {
        let (root, owner, paths, _authority) = fixture();
        install_publisher_record(&owner, &paths.publisher_installation).unwrap();
        let command_socket = owner.home.join("locald.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&command_socket)
            .expect("bind active command socket fixture");

        let error = teardown_transaction_with_command_socket(&root, &owner, command_socket.clone())
            .remove_publisher_record()
            .expect_err("an active command listener must fail closed");

        assert!(format!("{error:#}").contains("still has an active listener"));
        assert!(std::fs::symlink_metadata(command_socket).is_ok());
        assert_publisher_installation_record_is_intact(&paths);
    }

    #[test]
    fn teardown_rejects_a_non_socket_command_occupant_and_preserves_the_record() {
        let (root, owner, paths, _authority) = fixture();
        install_publisher_record(&owner, &paths.publisher_installation).unwrap();
        let command_socket = owner.home.join("locald.sock");
        std::fs::write(&command_socket, b"not a socket")
            .expect("create unsafe command socket occupant");

        let error = teardown_transaction_with_command_socket(&root, &owner, command_socket.clone())
            .remove_publisher_record()
            .expect_err("a non-socket command occupant must fail closed");

        assert!(format!("{error:#}").contains("not an owner-controlled Unix socket"));
        assert_eq!(std::fs::read(command_socket).unwrap(), b"not a socket");
        assert_publisher_installation_record_is_intact(&paths);
    }

    #[test]
    fn teardown_rejects_an_active_publisher_socket_and_preserves_the_installation_record() {
        let (root, owner, paths, _authority) = fixture();
        install_publisher_record(&owner, &paths.publisher_installation).unwrap();
        let socket = publisher_socket_fixture(&paths);
        let _listener = std::os::unix::net::UnixListener::bind(&socket)
            .expect("bind active publisher socket fixture");

        let error = teardown_transaction(&root, &owner)
            .remove_publisher_record()
            .expect_err("an active publisher listener must fail closed");

        assert!(format!("{error:#}").contains("still has an active listener"));
        assert!(std::fs::symlink_metadata(&socket).is_ok());
        assert_publisher_installation_record_is_intact(&paths);
    }

    #[test]
    fn teardown_rejects_a_non_socket_occupant_and_preserves_the_installation_record() {
        let (root, owner, paths, _authority) = fixture();
        install_publisher_record(&owner, &paths.publisher_installation).unwrap();
        let socket = publisher_socket_fixture(&paths);
        std::fs::write(&socket, b"not a socket").expect("create unsafe socket occupant");

        let error = teardown_transaction(&root, &owner)
            .remove_publisher_record()
            .expect_err("a non-socket occupant must fail closed");

        assert!(format!("{error:#}").contains("not an owner-controlled Unix socket"));
        assert_eq!(std::fs::read(&socket).unwrap(), b"not a socket");
        assert_publisher_installation_record_is_intact(&paths);
    }

    #[test]
    fn teardown_rejects_a_symlink_socket_occupant_and_preserves_the_installation_record() {
        let (root, owner, paths, _authority) = fixture();
        install_publisher_record(&owner, &paths.publisher_installation).unwrap();
        let socket = publisher_socket_fixture(&paths);
        let outside = root.path().join("outside-socket");
        std::fs::write(&outside, b"outside").expect("create symlink target");
        std::os::unix::fs::symlink(&outside, &socket).expect("create unsafe socket symlink");

        let error = teardown_transaction(&root, &owner)
            .remove_publisher_record()
            .expect_err("a symlinked socket occupant must fail closed");

        assert!(format!("{error:#}").contains("not an owner-controlled Unix socket"));
        assert!(
            std::fs::symlink_metadata(&socket)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(std::fs::read(&outside).unwrap(), b"outside");
        assert_publisher_installation_record_is_intact(&paths);
    }

    #[test]
    fn hosts_cleanup_failure_returns_before_runtime_quiescence() {
        let (_root, owner, paths, authority) = fixture();
        let platform = RecordingPlatform {
            fail_at: vec!["hosts-cleanup"],
            ..RecordingPlatform::default()
        };
        let bundle_v1 = sample_bundle_tar(b"<plist>v1</plist>", b"agent-v1");

        let error = run_setup_with(
            &owner,
            &paths,
            &bundle_v1,
            b"helper-v1",
            &authority,
            &platform,
        )
        .expect_err("hosts cleanup failure must stop before quiescence");

        assert!(
            format!("{error:#}")
                .contains("could not remove redundant .localhost hosts-file entries")
        );
        assert_eq!(
            platform.calls.lock().unwrap().as_slice(),
            ["trust", "hosts-cleanup"]
        );
        assert!(!paths.agent_bundle.exists());
        assert!(!paths.launch_agent.exists());
    }

    #[test]
    fn helper_failure_restarts_the_quiesced_runtime_before_returning() {
        let (_root, owner, paths, authority) = fixture();
        let platform = RecordingPlatform {
            fail_at: vec!["helper"],
            ..RecordingPlatform::default()
        };
        let bundle_v1 = sample_bundle_tar(b"<plist>v1</plist>", b"agent-v1");

        let error = run_setup_with(
            &owner,
            &paths,
            &bundle_v1,
            b"helper-v1",
            &authority,
            &platform,
        )
        .expect_err("helper failure must be reported after runtime restoration");

        assert!(
            format!("{error:#}").contains("could not install the privileged helper transaction")
        );
        assert_eq!(
            platform.calls.lock().unwrap().as_slice(),
            [
                "trust",
                "hosts-cleanup",
                "quiesce",
                "helper",
                "release",
                "agent"
            ]
        );
        assert!(paths.agent_bundle.exists());
        assert!(paths.agent_executable.exists());
        assert!(paths.launch_agent.exists());
    }

    #[test]
    fn setup_reports_both_helper_and_runtime_restoration_failures() {
        let (_root, owner, paths, authority) = fixture();
        let platform = RecordingPlatform {
            fail_at: vec!["helper", "agent"],
            ..RecordingPlatform::default()
        };
        let bundle_v1 = sample_bundle_tar(b"<plist>v1</plist>", b"agent-v1");

        let error = run_setup_with(
            &owner,
            &paths,
            &bundle_v1,
            b"helper-v1",
            &authority,
            &platform,
        )
        .expect_err("both failures must remain visible");
        let error = format!("{error:#}");

        assert!(error.contains("could not install the privileged helper transaction"));
        assert!(error.contains("locald LaunchAgent could not be restored"));
        assert!(error.contains("injected agent failure"));
        assert_eq!(
            platform.calls.lock().unwrap().as_slice(),
            [
                "trust",
                "hosts-cleanup",
                "quiesce",
                "helper",
                "release",
                "agent"
            ]
        );
    }

    #[test]
    fn teardown_restores_the_launch_agent_when_daemon_quiescence_fails() {
        let (_root, owner, paths, _authority) = fixture();
        install_publisher_record(&owner, &paths.publisher_installation).unwrap();
        std::fs::create_dir_all(paths.launch_agent.parent().unwrap())
            .expect("create LaunchAgents directory");
        std::fs::write(&paths.launch_agent, b"installed launch agent")
            .expect("install LaunchAgent plist");
        let calls = Arc::new(Mutex::new(Vec::new()));

        let error = begin_teardown_transaction_with(
            &owner,
            &paths.launch_agent,
            || {
                calls.lock().unwrap().push("bootout");
                Ok(())
            },
            || -> Result<DaemonQuiescence> {
                calls.lock().unwrap().push("stop");
                anyhow::bail!("injected daemon stop failure")
            },
            || {
                calls.lock().unwrap().push("agent");
                Ok(())
            },
        )
        .err()
        .expect("daemon stop failure must abort teardown after restoration");

        assert!(format!("{error:#}").contains("injected daemon stop failure"));
        assert_eq!(
            calls.lock().unwrap().as_slice(),
            ["bootout", "stop", "agent"]
        );
        assert_eq!(
            std::fs::read(&paths.launch_agent).unwrap(),
            b"installed launch agent"
        );
        assert_publisher_installation_record_is_intact(&paths);
    }

    #[test]
    fn partial_runtime_quiescence_restores_the_launch_agent() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let error = quiesce_runtime_transactionally(
            || {
                calls.lock().unwrap().push("bootout");
                Ok(())
            },
            || -> Result<RecordingQuiescence> {
                calls.lock().unwrap().push("stop");
                anyhow::bail!("injected daemon stop failure")
            },
            || {
                calls.lock().unwrap().push("agent");
                Ok(())
            },
        )
        .err()
        .expect("daemon stop failure must be returned after restoration");

        assert!(format!("{error:#}").contains("injected daemon stop failure"));
        assert_eq!(
            calls.lock().unwrap().as_slice(),
            ["bootout", "stop", "agent"]
        );
    }

    #[test]
    fn partial_runtime_quiescence_reports_restoration_failure() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let error = quiesce_runtime_transactionally(
            || {
                calls.lock().unwrap().push("bootout");
                Ok(())
            },
            || -> Result<RecordingQuiescence> {
                calls.lock().unwrap().push("stop");
                anyhow::bail!("injected daemon stop failure")
            },
            || {
                calls.lock().unwrap().push("agent");
                anyhow::bail!("injected agent restoration failure")
            },
        )
        .err()
        .expect("both daemon stop and restoration failures must be reported");
        let error = format!("{error:#}");

        assert!(error.contains("injected daemon stop failure"));
        assert!(error.contains("locald LaunchAgent could not be restored"));
        assert!(error.contains("injected agent restoration failure"));
        assert_eq!(
            calls.lock().unwrap().as_slice(),
            ["bootout", "stop", "agent"]
        );
    }

    #[test]
    fn setup_directory_creation_never_follows_a_symlinked_ancestor() {
        let root = tempfile::tempdir().expect("create installation root");
        let outside = tempfile::tempdir().expect("create symlink target");
        let library = root.path().canonicalize().unwrap().join("Library");
        std::os::unix::fs::symlink(outside.path(), &library)
            .expect("create symlinked installation ancestor");
        let target = library.join("Application Support/locald");

        ensure_directory(
            &target,
            nix::unistd::getuid().as_raw(),
            nix::unistd::getgid().as_raw(),
            0o700,
        )
        .expect_err("symlinked installation ancestor must fail closed");

        assert!(!outside.path().join("Application Support").exists());
    }

    #[test]
    fn atomic_install_remains_anchored_after_a_parent_path_swap() {
        let root = tempfile::tempdir().expect("create installation root");
        let outside = tempfile::tempdir().expect("create swapped target");
        let root_path = root
            .path()
            .canonicalize()
            .expect("canonical installation root");
        let parent = root_path.join("Library/Application Support/locald");
        let owner_uid = nix::unistd::getuid().as_raw();
        let owner_gid = nix::unistd::getgid().as_raw();
        let directory = ensure_directory(&parent, owner_uid, owner_gid, 0o700)
            .expect("create and open installation directory");
        let anchored = root_path.join("anchored-locald");
        std::fs::rename(&parent, &anchored).expect("move opened installation directory");
        std::os::unix::fs::symlink(outside.path(), &parent)
            .expect("replace path with attacker-controlled symlink");
        let apparent_target = parent.join("locald-agent");

        atomic_install_file_at(
            &directory,
            &apparent_target,
            b"agent",
            0o755,
            owner_uid,
            owner_gid,
        )
        .expect("publish through anchored directory descriptor");

        assert_eq!(
            std::fs::read(anchored.join("locald-agent")).unwrap(),
            b"agent"
        );
        assert!(!outside.path().join("locald-agent").exists());
    }

    #[test]
    fn readiness_report_has_stable_ids_and_one_setup_fix() {
        let mut problems = Vec::new();
        push_check(
            &mut problems,
            "macos.helper.probe",
            "helper probe",
            Err(anyhow::anyhow!("unavailable")),
        );
        push_check(
            &mut problems,
            "macos.ca.trust",
            "CA trust",
            Err(anyhow::anyhow!("untrusted")),
        );
        let report = report_from_problems(problems);

        assert!(report.has_critical_failures());
        assert_eq!(report.problems[0].id, "macos.helper.probe");
        assert_eq!(report.problems[1].id, "macos.ca.trust");
        assert_eq!(report.fixes.len(), 1);
        assert_eq!(report.fixes[0].commands, ["sudo locald admin setup"]);
        let json = serde_json::to_value(&report).unwrap();
        assert_eq!(json["problems"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn setup_owner_requires_coherent_account_and_console_identity() {
        validate_setup_owner_identity(501, 20, "owner", 501, 20, "owner", 20, 501)
            .expect("coherent setup owner");
        assert!(
            validate_setup_owner_identity(501, 20, "owner", 502, 20, "owner", 20, 501)
                .unwrap_err()
                .to_string()
                .contains("do not describe the same account")
        );
        assert!(
            validate_setup_owner_identity(501, 20, "owner", 501, 20, "owner", 20, 502)
                .unwrap_err()
                .to_string()
                .contains("does not own /dev/console")
        );
    }

    #[test]
    fn launch_agent_absence_is_a_clean_first_install() {
        assert!(launchctl_service_absent(
            Some(113),
            "Boot-out failed: 113: Could not find specified service"
        ));
        assert!(launchctl_service_absent(
            Some(1),
            "Could not find specified service"
        ));
        assert!(!launchctl_service_absent(Some(1), "permission denied"));
    }

    #[test]
    #[allow(unsafe_code)]
    fn daemon_quiescence_catches_a_late_socket_and_holds_the_writer_lock() {
        use std::io::{Read, Write};
        use std::os::fd::AsRawFd as _;

        let root = tempfile::tempdir().expect("create daemon fixture");
        let root_path = root
            .path()
            .canonicalize()
            .expect("canonicalize daemon fixture");
        let socket = root_path.join("locald.sock");
        let lock = root_path.join("catalog.writer.lock");
        std::fs::write(&lock, []).expect("create catalog writer lock");
        let socket_for_server = socket.clone();
        let server = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(75));
            let listener = std::os::unix::net::UnixListener::bind(&socket_for_server)
                .expect("bind late daemon socket");
            let (mut stream, _) = listener.accept().expect("accept shutdown request");
            let mut request = [0_u8; 1024];
            let count = stream.read(&mut request).expect("read shutdown request");
            let request: locald_core::IpcRequest =
                serde_json::from_slice(&request[..count]).expect("decode shutdown request");
            assert_eq!(request, locald_core::IpcRequest::Shutdown);
            stream
                .write_all(
                    &serde_json::to_vec(&locald_core::IpcResponse::Ok)
                        .expect("encode shutdown response"),
                )
                .expect("write shutdown response");
            drop(stream);
            drop(listener);
            std::fs::remove_file(socket_for_server).expect("remove late daemon socket");
        });

        let guard = stop_user_daemon_at(
            nix::unistd::geteuid().as_raw(),
            nix::unistd::getegid().as_raw(),
            &socket,
            &lock,
            std::time::Duration::from_secs(2),
            std::time::Duration::from_millis(250),
            std::time::Duration::from_millis(250),
        )
        .expect("quiesce late daemon");
        server.join().expect("join late daemon");

        let contender = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&lock)
            .expect("open lock contender");
        let result = unsafe { libc::flock(contender.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        assert_eq!(result, -1);
        assert_eq!(
            std::io::Error::last_os_error().kind(),
            std::io::ErrorKind::WouldBlock
        );

        drop(guard);
        let result = unsafe { libc::flock(contender.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        assert_eq!(result, 0);
    }

    #[test]
    #[allow(unsafe_code)]
    fn daemon_quiescence_waits_for_a_pre_ipc_writer_lock() {
        use std::os::fd::AsRawFd as _;

        let root = tempfile::tempdir().expect("create daemon fixture");
        let root_path = root
            .path()
            .canonicalize()
            .expect("canonicalize daemon fixture");
        let socket = root_path.join("locald.sock");
        let lock = root_path.join("catalog.writer.lock");
        std::fs::write(&lock, []).expect("create catalog writer lock");
        let holder = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&lock)
            .expect("open held writer lock");
        let result = unsafe { libc::flock(holder.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        assert_eq!(result, 0);
        let release = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(150));
            drop(holder);
        });

        let started = std::time::Instant::now();
        let guard = stop_user_daemon_at(
            nix::unistd::geteuid().as_raw(),
            nix::unistd::getegid().as_raw(),
            &socket,
            &lock,
            std::time::Duration::from_secs(2),
            std::time::Duration::from_millis(100),
            std::time::Duration::from_millis(100),
        )
        .expect("wait for pre-IPC daemon lock");
        release.join().expect("release pre-IPC daemon lock");

        assert!(started.elapsed() >= std::time::Duration::from_millis(200));
        assert!(guard._catalog_writer_lock.metadata().is_ok());
    }

    #[test]
    #[allow(unsafe_code)]
    fn daemon_quiescence_creates_and_holds_a_missing_writer_lock() {
        use std::os::fd::AsRawFd as _;

        let root = tempfile::tempdir().expect("create daemon fixture");
        let root_path = root
            .path()
            .canonicalize()
            .expect("canonicalize daemon fixture");
        let socket = root_path.join("locald.sock");
        let lock = root_path.join("catalog.writer.lock");
        assert!(!lock.exists());

        let lock_for_contender = lock.clone();
        let (attempted_tx, attempted_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let contender = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(75));
            let file = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&lock_for_contender)
                .expect("open lock contender");
            let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            assert_eq!(result, -1);
            attempted_tx
                .send(std::io::Error::last_os_error().kind())
                .expect("report blocked contender");

            release_rx.recv().expect("wait for setup guard release");
            unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) }
        });

        let guard = stop_user_daemon_at(
            nix::unistd::geteuid().as_raw(),
            nix::unistd::getegid().as_raw(),
            &socket,
            &lock,
            std::time::Duration::from_secs(2),
            std::time::Duration::from_millis(250),
            std::time::Duration::from_millis(250),
        )
        .expect("quiesce with initially missing daemon lock");

        assert_eq!(
            attempted_rx
                .recv_timeout(std::time::Duration::from_secs(1))
                .expect("late contender attempted the lock"),
            std::io::ErrorKind::WouldBlock
        );
        let metadata = guard
            ._catalog_writer_lock
            .metadata()
            .expect("inspect created daemon lock");
        assert_eq!(metadata.uid(), nix::unistd::geteuid().as_raw());
        assert_eq!(metadata.mode() & 0o7777, 0o600);

        drop(guard);
        release_tx.send(()).expect("release late contender");
        assert_eq!(contender.join().expect("join late contender"), 0);
    }

    #[test]
    fn daemon_quiescence_repairs_an_owner_controlled_group_writable_writer_lock() {
        let root = tempfile::tempdir().expect("create daemon fixture");
        let root_path = root
            .path()
            .canonicalize()
            .expect("canonicalize daemon fixture");
        let socket = root_path.join("locald.sock");
        let lock = root_path.join("catalog.writer.lock");
        std::fs::write(&lock, []).expect("create catalog writer lock");
        std::fs::set_permissions(&lock, std::fs::Permissions::from_mode(0o664))
            .expect("make legacy lock group-writable");

        let guard = stop_user_daemon_at(
            nix::unistd::geteuid().as_raw(),
            nix::unistd::getegid().as_raw(),
            &socket,
            &lock,
            std::time::Duration::from_secs(2),
            std::time::Duration::from_millis(250),
            std::time::Duration::from_millis(250),
        )
        .expect("repair and acquire daemon lock");

        assert_eq!(
            guard
                ._catalog_writer_lock
                .metadata()
                .expect("inspect repaired lock")
                .mode()
                & 0o7777,
            0o600
        );
    }

    #[cfg(unix)]
    #[test]
    fn daemon_quiescence_never_repairs_through_a_writer_lock_symlink() {
        let root = tempfile::tempdir().expect("create daemon fixture");
        let root_path = root
            .path()
            .canonicalize()
            .expect("canonicalize daemon fixture");
        let socket = root_path.join("locald.sock");
        let lock = root_path.join("catalog.writer.lock");
        let target = root_path.join("lock-target");
        std::fs::write(&target, []).expect("create symlink target");
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o664))
            .expect("make symlink target group-writable");
        std::os::unix::fs::symlink(&target, &lock).expect("create writer-lock symlink");

        let error = match stop_user_daemon_at(
            nix::unistd::geteuid().as_raw(),
            nix::unistd::getegid().as_raw(),
            &socket,
            &lock,
            std::time::Duration::from_millis(250),
            std::time::Duration::from_millis(100),
            std::time::Duration::from_millis(100),
        ) {
            Ok(_) => panic!("symlinked daemon lock must fail closed"),
            Err(error) => error,
        };

        assert!(error.to_string().contains("daemon lock"));
        assert_eq!(
            std::fs::metadata(target)
                .expect("inspect untouched symlink target")
                .mode()
                & 0o7777,
            0o664
        );
    }

    #[test]
    fn setup_retires_native_hosts_entries_without_guessing_domain_ownership() {
        let directory = tempfile::tempdir().expect("create hosts fixture directory");
        let path = directory.path().join("hosts");
        let current = "127.0.0.1 localhost\n# BEGIN locald\n127.0.0.1 locald.local\n127.0.0.1 workbench.localhost\n127.0.0.1 frame.turn.v0.localhost\n127.0.0.1 workbench.example.test\n# END locald\n";
        std::fs::write(&path, current).expect("write hosts fixture");

        retire_native_host_entries_at(&path).expect("retire native host entries");
        let updated = std::fs::read_to_string(path).expect("read hosts fixture");
        assert!(updated.contains("127.0.0.1 locald.local"));
        assert!(!updated.contains("workbench.localhost"));
        assert!(!updated.contains("frame.turn.v0.localhost"));
        assert!(updated.contains("127.0.0.1 workbench.example.test"));
    }

    #[test]
    fn setup_leaves_hosts_file_unchanged_without_stale_aliases() {
        let directory = tempfile::tempdir().expect("create hosts fixture directory");
        let path = directory.path().join("hosts");
        let current =
            "127.0.0.1 localhost\n# BEGIN locald\n127.0.0.1 workbench.example.test\n# END locald\n";
        std::fs::write(&path, current).expect("write hosts fixture");
        let before_inode = std::fs::metadata(&path)
            .expect("inspect hosts fixture")
            .ino();

        retire_native_host_entries_at(&path).expect("inspect managed host set");

        assert_eq!(
            std::fs::read_to_string(&path).expect("read hosts fixture"),
            current
        );
        assert_eq!(
            std::fs::metadata(path)
                .expect("reinspect hosts fixture")
                .ino(),
            before_inode
        );
    }

    #[test]
    fn sandbox_report_keeps_stable_checks_but_exempts_privileged_components() {
        let report = sandbox_report();
        assert!(!report.has_critical_failures());
        assert!(report.fixes.is_empty());
        assert_eq!(
            report
                .problems
                .iter()
                .map(|problem| problem.id.as_str())
                .collect::<Vec<_>>(),
            [
                "macos.console_user",
                "macos.publisher.installation",
                "macos.ca.material",
                "macos.ca.permissions",
                "macos.ca.trust",
                "macos.agent.binary",
                "macos.agent.launch_agent",
                "macos.helper.binary",
                "macos.helper.plist",
                "macos.helper.authority",
                "macos.helper.probe",
            ]
        );
        assert!(
            report
                .problems
                .iter()
                .all(|problem| problem.status == Status::Skip)
        );
    }

    #[test]
    fn atomic_bundle_install_creates_swaps_and_removes_legacy_binary() {
        let (_root, owner, paths, _authority) = fixture();
        let parent = paths.agent_bundle.parent().unwrap();
        let dir_fd = ensure_directory(parent, owner.uid, owner.gid, 0o700).unwrap();
        std::fs::write(&paths.legacy_agent_binary, b"legacy binary").unwrap();

        let bundle_v1 = sample_bundle_tar(b"<plist>v1</plist>", b"agent-v1");
        atomic_install_agent_bundle_at(
            &dir_fd,
            &paths.agent_bundle,
            &bundle_v1,
            owner.uid,
            owner.gid,
        )
        .expect("fresh bundle install");
        remove_owner_regular_file_at(
            &dir_fd,
            &paths.legacy_agent_binary,
            owner.uid,
            "legacy menu bar agent",
        )
        .expect("legacy agent removal");

        assert!(!paths.legacy_agent_binary.exists());
        locald_utils::agent::verify_bundle_integrity(
            &paths.agent_bundle,
            &bundle_v1,
            Some((owner.uid, owner.gid)),
        )
        .unwrap();

        let bundle_v2 = sample_bundle_tar(b"<plist>v2</plist>", b"agent-v2");
        atomic_install_agent_bundle_at(
            &dir_fd,
            &paths.agent_bundle,
            &bundle_v2,
            owner.uid,
            owner.gid,
        )
        .expect("atomic swap to v2");
        locald_utils::agent::verify_bundle_integrity(
            &paths.agent_bundle,
            &bundle_v2,
            Some((owner.uid, owner.gid)),
        )
        .unwrap();

        // Ensure no staging temp directories were left behind.
        let leftover_tmps: Vec<_> = std::fs::read_dir(parent)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp."))
            .collect();
        assert!(leftover_tmps.is_empty());
    }

    #[test]
    fn atomic_bundle_install_remains_anchored_after_parent_path_swap() {
        let (root, owner, _paths, _authority) = fixture();
        let outside = tempfile::tempdir().unwrap();
        let parent = root
            .path()
            .canonicalize()
            .unwrap()
            .join("Library/Application Support/locald");
        let dir_fd = ensure_directory(&parent, owner.uid, owner.gid, 0o700).unwrap();
        let anchored = root.path().canonicalize().unwrap().join("anchored-locald");
        std::fs::rename(&parent, &anchored).unwrap();
        std::os::unix::fs::symlink(outside.path(), &parent).unwrap();
        let apparent_bundle = parent.join(locald_utils::agent::AGENT_BUNDLE_NAME);
        let bundle_v1 = sample_bundle_tar(b"<plist>v1</plist>", b"agent-v1");

        atomic_install_agent_bundle_at(&dir_fd, &apparent_bundle, &bundle_v1, owner.uid, owner.gid)
            .expect("publish bundle through anchored directory descriptor");

        assert!(
            anchored
                .join(locald_utils::agent::AGENT_BUNDLE_NAME)
                .exists()
        );
        assert!(
            !outside
                .path()
                .join(locald_utils::agent::AGENT_BUNDLE_NAME)
                .exists()
        );
    }

    #[test]
    fn bundle_doctor_check_detects_tampering_and_extra_files() {
        let (_root, owner, paths, _authority) = fixture();
        let parent = paths.agent_bundle.parent().unwrap();
        let dir_fd = ensure_directory(parent, owner.uid, owner.gid, 0o700).unwrap();
        let bundle_tar = sample_bundle_tar(b"<plist>v1</plist>", b"agent-v1");
        atomic_install_agent_bundle_at(
            &dir_fd,
            &paths.agent_bundle,
            &bundle_tar,
            owner.uid,
            owner.gid,
        )
        .unwrap();

        locald_utils::agent::verify_bundle_integrity(
            &paths.agent_bundle,
            &bundle_tar,
            Some((owner.uid, owner.gid)),
        )
        .unwrap();

        let extra = paths.agent_bundle.join("Contents/rogue");
        std::fs::write(&extra, b"rogue").unwrap();
        assert!(
            locald_utils::agent::verify_bundle_integrity(
                &paths.agent_bundle,
                &bundle_tar,
                Some((owner.uid, owner.gid)),
            )
            .is_err()
        );
        std::fs::remove_file(extra).unwrap();

        std::fs::write(&paths.agent_executable, b"tampered").unwrap();
        assert!(
            locald_utils::agent::verify_bundle_integrity(
                &paths.agent_bundle,
                &bundle_tar,
                Some((owner.uid, owner.gid)),
            )
            .is_err()
        );
    }

    #[test]
    fn launch_agent_plist_targets_bundle_executable() {
        let (_root, owner, paths, _authority) = fixture();
        let plist_contents = render_launch_agent_plist(&paths.agent_executable, &paths.daemon);
        let dir_fd = ensure_directory(
            paths.launch_agent.parent().unwrap(),
            owner.uid,
            owner.gid,
            0o755,
        )
        .unwrap();
        atomic_install_file_at(
            &dir_fd,
            &paths.launch_agent,
            plist_contents.as_bytes(),
            0o644,
            owner.uid,
            owner.gid,
        )
        .unwrap();
        assert!(plist_contents.contains("locald-agent.app/Contents/MacOS/locald-agent"));
        validate_launch_agent(&paths.launch_agent, &paths, Some((owner.uid, owner.gid))).unwrap();
    }

    #[test]
    fn teardown_removes_agent_bundle_and_legacy_binary() {
        let (root, owner, paths, _authority) = fixture();
        let parent = paths.agent_bundle.parent().unwrap();
        let dir_fd = ensure_directory(parent, owner.uid, owner.gid, 0o700).unwrap();
        let bundle_tar = sample_bundle_tar(b"<plist>v1</plist>", b"agent-v1");
        atomic_install_agent_bundle_at(
            &dir_fd,
            &paths.agent_bundle,
            &bundle_tar,
            owner.uid,
            owner.gid,
        )
        .unwrap();
        std::fs::write(&paths.legacy_agent_binary, b"legacy").unwrap();

        teardown_transaction(&root, &owner)
            .remove_agent_binary()
            .expect("teardown removes bundle and legacy binary");

        assert!(!paths.agent_bundle.exists());
        assert!(!paths.legacy_agent_binary.exists());
    }
}
