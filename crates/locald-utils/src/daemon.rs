//! Daemon process ownership, independent of application IPC readiness.
//!
//! A launcher reserves the lifetime lease before spawn and passes that open
//! file description to its child. A failed Ping is therefore never evidence
//! that another launch is safe. The daemon exposes a small control endpoint
//! before initialization; stopping it does not require the project API.

use anyhow::{Context, Result, bail, ensure};
use nix::libc;
use serde::{Deserialize, Serialize};
use std::fs::{File, OpenOptions};
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};
use tokio::sync::watch;

/// Private descriptor transferred only by locald launch/restart paths.
pub const LEASE_FD_ENV: &str = "LOCALD_INTERNAL_DAEMON_LEASE_FD";
const LOG_ENV: &str = "LOCALD_INTERNAL_DAEMON_LOG";
const CONTROL_TIMEOUT: Duration = Duration::from_millis(500);

/// The process can exist before its application API or any project is ready.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Status {
    /// Informational identity; callers never use it as signal authority.
    pub pid: u32,
    /// Unique for this process image's control endpoint.
    pub instance: String,
    /// Current initialization or shutdown step.
    pub stage: String,
    /// Time spent in the current step.
    pub stage_elapsed_ms: u128,
    /// True only once ordinary IPC has bound its listener.
    pub ready: bool,
    /// An explicit stop has been accepted.
    pub stopping: bool,
    /// Retained output for this launch, when started by a locald launcher.
    pub log: Option<PathBuf>,
}

/// Observation of ownership, without equating readiness with existence.
#[derive(Debug)]
pub enum Observation {
    /// No process or launcher holds the lifetime lease.
    Absent,
    /// A verified control endpoint answered.
    Present(Status),
    /// The lease is held, but control is not yet available. Never launch again.
    Unresponsive(String),
}

fn directory(data: &Path) -> PathBuf {
    data.join("daemon")
}

fn check_directory(dir: &Path, uid: u32) -> Result<()> {
    let m = std::fs::symlink_metadata(dir)?;
    ensure!(
        m.is_dir() && m.uid() == uid && m.mode() & 0o022 == 0,
        "daemon control directory must be owned by uid {uid} and not writable by other users: {}",
        dir.display()
    );
    Ok(())
}

#[allow(clippy::verbose_bit_mask)] // Unix permission bits are clearer in octal.
fn open_lease(dir: &Path, uid: u32, create: bool) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(create)
        .create(create)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(dir.join("owner.lock"))?;
    let m = file.metadata()?;
    ensure!(
        m.is_file() && m.uid() == uid && m.mode() & 0o077 == 0,
        "invalid daemon lifetime lease ownership or permissions"
    );
    Ok(file)
}

#[allow(unsafe_code)]
fn lock(file: &File) -> Result<bool> {
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
        return Ok(true);
    }
    let error = std::io::Error::last_os_error();
    if error.kind() == std::io::ErrorKind::WouldBlock {
        return Ok(false);
    }
    Err(error.into())
}

// A read-only probe must explicitly unlock. Merely closing our descriptor can
// leave the probe lock held by a concurrent fork until that child execs.
#[allow(unsafe_code)]
fn busy(file: &File) -> Result<bool> {
    if !lock(file)? {
        return Ok(true);
    }
    ensure!(
        unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN) } == 0,
        "could not release daemon ownership probe"
    );
    Ok(false)
}

#[allow(unsafe_code)]
fn inheritable(fd: RawFd, value: bool) -> std::io::Result<()> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags == -1 {
        return Err(std::io::Error::last_os_error());
    }
    let next = if value {
        flags & !libc::FD_CLOEXEC
    } else {
        flags | libc::FD_CLOEXEC
    };
    if unsafe { libc::fcntl(fd, libc::F_SETFD, next) } == -1 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// Exclusive ownership follows an open file description, including across exec.
#[derive(Debug)]
pub struct Lease {
    file: File,
    dir: PathBuf,
}

impl Lease {
    /// Reserve a launch. `None` means one is already owned, even without IPC.
    ///
    /// # Errors
    /// Returns ownership, transport, or operating-system errors; never assumes absence on failure.
    #[allow(clippy::disallowed_methods)] // Bounded synchronous launch reservation.
    pub fn reserve(data: &Path) -> Result<Option<Self>> {
        let uid = nix::unistd::geteuid().as_raw();
        let dir = directory(data);
        std::fs::create_dir_all(data)?;
        match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.into()),
        }
        check_directory(&dir, uid)?;
        let file = open_lease(&dir, uid, true)?;
        // A lock observer can briefly own an otherwise free lock while testing
        // it. Wait a bounded interval for that contention; never launch while
        // another owner still holds either lock.
        let deadline = Instant::now() + Duration::from_millis(100);
        loop {
            if lock(&file)? && !legacy_catalog_owned(data, uid)? {
                return Ok(Some(Self { file, dir }));
            }
            if Instant::now() >= deadline {
                return Ok(None);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Enter the daemon, adopting only the descriptor for its exact lease file.
    /// Called before starting any threads.
    #[allow(unsafe_code)]
    ///
    /// # Errors
    /// Returns ownership, transport, or operating-system errors; never assumes absence on failure.
    pub fn enter(data: &Path) -> Result<Self> {
        let marker = std::env::var_os(LEASE_FD_ENV);
        // SAFETY: the daemon calls this before its runtime/control threads exist.
        unsafe { std::env::remove_var(LEASE_FD_ENV) };
        let Some(marker) = marker else {
            return Self::reserve(data)?.context("locald already owns a daemon launch; inspect its startup status instead of launching another copy");
        };
        let fd: RawFd = marker
            .to_str()
            .context("invalid daemon lease marker")?
            .parse()?;
        ensure!(fd >= 0, "invalid daemon lease descriptor");
        let dir = directory(data);
        check_directory(&dir, nix::unistd::geteuid().as_raw())?;
        // Duplicate first: invalid private input must not claim an unrelated FD.
        let duplicate = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
        ensure!(duplicate >= 0, "could not inspect inherited daemon lease");
        let probe = unsafe { File::from_raw_fd(duplicate) };
        let expected = open_lease(&dir, nix::unistd::geteuid().as_raw(), false)?;
        let a = probe.metadata()?;
        let b = expected.metadata()?;
        ensure!(
            a.dev() == b.dev() && a.ino() == b.ino(),
            "inherited descriptor does not name this daemon lease"
        );
        ensure!(
            lock(&probe)?,
            "inherited daemon lease is not exclusively owned"
        );
        // SAFETY: private launch/restart contract transfers this validated FD.
        let file = unsafe { File::from_raw_fd(fd) };
        inheritable(fd, false)?;
        Ok(Self { file, dir })
    }

    /// Preserve lifetime ownership across an in-place daemon exec.
    ///
    /// # Errors
    /// Returns ownership, transport, or operating-system errors; never assumes absence on failure.
    pub fn prepare_exec(&self) -> Result<RawFd> {
        inheritable(self.file.as_raw_fd(), true)?;
        Ok(self.file.as_raw_fd())
    }

    /// Restore close-on-exec if replacement failed.
    ///
    /// # Errors
    /// Returns ownership, transport, or operating-system errors; never assumes absence on failure.
    pub fn cancel_exec(&self) -> Result<()> {
        Ok(inheritable(self.file.as_raw_fd(), false)?)
    }
}

use std::os::unix::fs::DirBuilderExt;

/// Reserve and launch once, retaining output independently for each attempt.
/// The caller should retain/reap the returned child; `None` is an existing owner.
#[allow(unsafe_code, clippy::disallowed_methods)]
///
/// # Errors
/// Returns ownership, transport, or operating-system errors; never assumes absence on failure.
pub fn launch(data: &Path, executable: &Path) -> Result<Option<Child>> {
    let Some(lease) = Lease::reserve(data)? else {
        return Ok(None);
    };
    let log = lease
        .dir
        .join(format!("launch-{}.log", uuid::Uuid::new_v4()));
    let output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&log)?;
    let fd = lease.file.as_raw_fd();
    let mut command = Command::new(executable);
    command
        .args(["server", "start"])
        .env(LEASE_FD_ENV, fd.to_string())
        .env(LOG_ENV, &log)
        .stdout(output.try_clone()?)
        .stderr(output);
    // SAFETY: only async-signal-safe fcntl/setsid run between fork and exec.
    unsafe {
        command.pre_exec(move || {
            inheritable(fd, true)?;
            nix::unistd::setsid().map_err(std::io::Error::other)?;
            Ok(())
        });
    }
    let child =
        crate::process_spawn::ProcessSpawnBarrier::global().spawn_std_command(&mut command)?;
    // Closing our copy does not unlock the child's inherited open description.
    Ok(Some(child))
}

// Older installed releases have no lifetime lease. Their existing catalog lock
// still prevents a new launcher from treating failed IPC as absence. This is
// observation only: it grants no PID-based shutdown authority.
fn legacy_catalog_owned(data: &Path, uid: u32) -> Result<bool> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(data.join("catalog.writer.lock"))
    {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    let m = file.metadata()?;
    ensure!(
        m.is_file() && m.uid() == uid && m.mode() & 0o022 == 0,
        "invalid catalog lock ownership or permissions"
    );
    busy(&file)
}

fn owned(dir: &Path, uid: u32) -> Result<bool> {
    match check_directory(dir, uid) {
        Err(error)
            if error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
        {
            return Ok(false);
        }
        result => result?,
    }
    let file = match open_lease(dir, uid, false) {
        Err(error)
            if error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
        {
            return Ok(false);
        }
        result => result?,
    };
    busy(&file)
}

#[allow(unsafe_code)]
fn peer_uid(stream: &UnixStream) -> Result<u32> {
    #[cfg(target_os = "macos")]
    {
        let mut uid = 0;
        let mut gid = 0;
        ensure!(
            unsafe { libc::getpeereid(stream.as_raw_fd(), &raw mut uid, &raw mut gid) } == 0,
            "could not verify daemon control peer"
        );
        Ok(uid)
    }
    #[cfg(target_os = "linux")]
    {
        Ok(nix::sys::socket::getsockopt(stream, nix::sys::socket::sockopt::PeerCredentials)?.uid())
    }
}

fn request(dir: &Path, uid: u32, command: &str) -> Result<Status> {
    request_before(dir, uid, command, Instant::now() + CONTROL_TIMEOUT)
}

fn request_before(dir: &Path, uid: u32, command: &str, deadline: Instant) -> Result<Status> {
    let mut stream = crate::ipc::connect_before(&dir.join("control.sock"), deadline)?;
    ensure!(
        peer_uid(&stream)? == uid,
        "daemon control belongs to another user"
    );
    crate::ipc::write_before(&mut stream, format!("{command}\n").as_bytes(), deadline)?;
    let line = crate::ipc::read_before(&mut stream, deadline, 65536, true)?;
    Ok(serde_json::from_slice(&line)?)
}

/// Observe a user-owned daemon without starting or repairing anything.
///
/// # Errors
/// Returns ownership, transport, or operating-system errors; never assumes absence on failure.
pub fn observe(data: &Path, uid: u32) -> Result<Observation> {
    let dir = directory(data);
    if !owned(&dir, uid)? {
        return Ok(if legacy_catalog_owned(data, uid)? {
            Observation::Unresponsive(
                "an older daemon owns the project catalog; early lifecycle control is unavailable"
                    .into(),
            )
        } else {
            Observation::Absent
        });
    }
    Ok(match request(&dir, uid, "status") {
        Ok(status) => Observation::Present(status),
        Err(error) => Observation::Unresponsive(error.to_string()),
    })
}

/// Wait for process ownership to end after a legacy shutdown acknowledgement.
/// An unavailable request socket alone is not proof that services have stopped.
#[allow(clippy::disallowed_methods)] // Synchronous CLI/setup boundary.
///
/// # Errors
/// Returns ownership, transport, or operating-system errors; never assumes absence on failure.
pub fn wait_for_release(data: &Path, uid: u32, deadline: Instant) -> Result<()> {
    while owned(&directory(data), uid)? || legacy_catalog_owned(data, uid)? {
        ensure!(
            Instant::now() < deadline,
            "daemon still owns its process or catalog after shutdown acknowledgement"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}

/// Request shutdown through lifecycle control and wait for ownership release.
///
/// Returns false only when there is no lifetime owner (e.g. a legacy daemon).
/// Never signals a PID read from disk or scans for processes by name.
#[allow(clippy::disallowed_methods)]
///
/// # Errors
/// Returns ownership, transport, or operating-system errors; never assumes absence on failure.
pub fn stop(data: &Path, uid: u32, timeout: Duration) -> Result<bool> {
    let dir = directory(data);
    if !owned(&dir, uid)? {
        return Ok(false);
    }
    let deadline = Instant::now() + timeout;
    let mut last = String::new();
    let mut instance = None;
    loop {
        if !owned(&dir, uid)? {
            return Ok(true);
        }
        if Instant::now() >= deadline {
            bail!("daemon still owns its lifetime lease after Stop; {last}");
        }
        let result = (|| -> Result<()> {
            let status = request_before(&dir, uid, "status", deadline)?;
            let expected = instance.get_or_insert_with(|| status.instance.clone());
            ensure!(
                *expected == status.instance,
                "daemon was replaced during Stop; replacement was not stopped"
            );
            if !status.stopping {
                request_before(&dir, uid, &format!("stop {expected}"), deadline)?;
            }
            Ok(())
        })();
        if let Err(error) = result {
            last = error.to_string();
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

#[derive(Debug)]
struct Progress {
    stage: String,
    since: Instant,
    ready: bool,
    stopping: bool,
    activated: bool,
}
#[derive(Debug)]
struct Shared {
    progress: Mutex<Progress>,
    stop: watch::Sender<bool>,
    instance: String,
    log: Option<PathBuf>,
}

/// Cloneable progress/cancellation handle; the owning control retains the lease.
#[derive(Debug, Clone)]
pub struct Handle(Arc<Shared>);
impl Handle {
    /// Record the operation currently delaying startup, without declaring Ready.
    pub fn stage(&self, step: &str) {
        let mut p = self
            .0
            .progress
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if p.stopping {
            return;
        }
        let previous = std::mem::replace(&mut p.stage, step.to_owned());
        let elapsed_ms = p.since.elapsed().as_millis();
        p.since = Instant::now();
        drop(p);
        tracing::info!(stage = %previous, elapsed_ms, next = step, "daemon startup progress");
    }
    /// Serialize an exec decision against accepted Stop. A Stop acknowledged
    /// before the decision always wins, including during managed shutdown.
    ///
    /// # Errors
    /// Returns ownership, transport, or operating-system errors; never assumes absence on failure.
    pub fn restart_unless_stopping(&self, restart: impl FnOnce() -> Result<()>) -> Result<()> {
        let p = self
            .0
            .progress
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if p.stopping {
            return Ok(());
        }
        let result = restart();
        drop(p);
        result
    }
    /// Gate all child activation against an already accepted Stop.
    ///
    /// # Errors
    /// Returns ownership, transport, or operating-system errors; never assumes absence on failure.
    pub fn begin_activation(&self) -> Result<()> {
        let mut p = self
            .0
            .progress
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        ensure!(!p.stopping, "daemon stopped before project activation");
        p.activated = true;
        drop(p);
        Ok(())
    }
    /// Whether cancellation now needs managed-service cleanup.
    #[must_use]
    pub fn activated(&self) -> bool {
        self.0
            .progress
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .activated
    }
    /// Ordinary IPC has bound its listener; project readiness remains separate.
    pub fn ready(&self) {
        let mut p = self
            .0
            .progress
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if p.stopping {
            return;
        }
        p.ready = true;
        p.stage = "ready".into();
        p.since = Instant::now();
    }
    /// Latch Stop, including when it arrives before a waiter is registered.
    pub fn request_stop(&self) {
        let mut p = self
            .0
            .progress
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !p.stopping {
            p.since = Instant::now();
        }
        p.stopping = true;
        p.stage = "stopping".into();
        drop(p);
        self.0.stop.send_replace(true);
    }
    /// Wait for an explicit stop without depending on application IPC.
    pub async fn stopped(&self) {
        let mut rx = self.0.stop.subscribe();
        while !*rx.borrow_and_update() {
            if rx.changed().await.is_err() {
                break;
            }
        }
    }
    fn status(&self) -> Status {
        let p = self
            .0
            .progress
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Status {
            pid: std::process::id(),
            instance: self.0.instance.clone(),
            stage: p.stage.clone(),
            stage_elapsed_ms: p.since.elapsed().as_millis(),
            ready: p.ready,
            stopping: p.stopping,
            log: self.0.log.clone(),
        }
    }
}

/// Early lifecycle control, independent of the Tokio startup task and project IPC.
#[derive(Debug)]
pub struct Control {
    lease: Lease,
    handle: Handle,
    done: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}
impl Control {
    /// Bind before any slow startup work. The exclusive lease permits stale-socket removal.
    #[allow(clippy::disallowed_methods)]
    ///
    /// # Errors
    /// Returns ownership, transport, or operating-system errors; never assumes absence on failure.
    pub fn bind(lease: Lease) -> Result<Self> {
        let socket = lease.dir.join("control.sock");
        match std::fs::remove_file(&socket) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        let listener = UnixListener::bind(&socket)?;
        std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600))?;
        listener.set_nonblocking(true)?;
        let uid = nix::unistd::geteuid().as_raw();
        let (stop, _) = watch::channel(false);
        let handle = Handle(Arc::new(Shared {
            progress: Mutex::new(Progress {
                stage: "initializing".into(),
                since: Instant::now(),
                ready: false,
                stopping: false,
                activated: false,
            }),
            stop,
            instance: uuid::Uuid::new_v4().to_string(),
            log: std::env::var_os(LOG_ENV).map(PathBuf::from),
        }));
        let done = Arc::new(AtomicBool::new(false));
        let worker_done = done.clone();
        let worker_handle = handle.clone();
        let thread = std::thread::Builder::new()
            .name("locald-control".into())
            .spawn(move || {
                while !worker_done.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            let result = (|| -> Result<()> {
                                let peer = peer_uid(&stream)?;
                                ensure!(peer == uid || peer == 0, "foreign control peer");
                                let deadline = Instant::now() + CONTROL_TIMEOUT;
                                let bytes =
                                    crate::ipc::read_before(&mut stream, deadline, 128, true)?;
                                let command = std::str::from_utf8(&bytes)?.trim();
                                match command {
                                    "status" => {}
                                    command
                                        if command.strip_prefix("stop ")
                                            == Some(&worker_handle.0.instance) =>
                                    {
                                        worker_handle.request_stop();
                                    }
                                    _ => bail!("unknown or outdated lifecycle request"),
                                }
                                let response = format!(
                                    "{}\n",
                                    serde_json::to_string(&worker_handle.status())?
                                );
                                crate::ipc::write_before(
                                    &mut stream,
                                    response.as_bytes(),
                                    deadline,
                                )?;
                                Ok(())
                            })();
                            drop(result);
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(10));
                        }
                        Err(_) => break,
                    }
                }
                drop(std::fs::remove_file(socket));
            })?;
        Ok(Self {
            lease,
            handle,
            done,
            thread: Some(thread),
        })
    }
    /// Progress/cancellation handle for initialization and managed shutdown.
    #[must_use]
    pub fn handle(&self) -> Handle {
        self.handle.clone()
    }
    /// Preserve the launch lease across daemon exec; endpoint itself closes.
    ///
    /// # Errors
    /// Returns ownership, transport, or operating-system errors; never assumes absence on failure.
    pub fn prepare_exec(&self) -> Result<RawFd> {
        self.lease.prepare_exec()
    }
    /// Restore close-on-exec if replacement failed.
    ///
    /// # Errors
    /// Returns ownership, transport, or operating-system errors; never assumes absence on failure.
    pub fn cancel_exec(&self) -> Result<()> {
        self.lease.cancel_exec()
    }
}
impl Drop for Control {
    fn drop(&mut self) {
        self.done.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            drop(thread.join());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn lease_distinguishes_unreachable_owner_from_absence() {
        let dir = tempfile::tempdir().unwrap();
        let uid = nix::unistd::geteuid().as_raw();
        assert!(matches!(
            observe(dir.path(), uid).unwrap(),
            Observation::Absent
        ));
        let lease = Lease::reserve(dir.path()).unwrap().unwrap();
        assert!(matches!(
            observe(dir.path(), uid).unwrap(),
            Observation::Unresponsive(_)
        ));
        assert!(Lease::reserve(dir.path()).unwrap().is_none());
        drop(lease);
        // A concurrent fork can briefly retain a CLOEXEC descriptor until exec.
        let deadline = Instant::now() + Duration::from_secs(2);
        while !matches!(observe(dir.path(), uid).unwrap(), Observation::Absent) {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    #[tokio::test]
    async fn control_can_stop_before_application_ipc_and_blocks_activation() {
        let dir = tempfile::tempdir().unwrap();
        let uid = nix::unistd::geteuid().as_raw();
        let control = Control::bind(Lease::reserve(dir.path()).unwrap().unwrap()).unwrap();
        let handle = control.handle();
        handle.stage("waiting for native helper");
        let status = request(&directory(dir.path()), uid, "status").unwrap();
        assert_eq!(status.stage, "waiting for native helper");
        assert!(!status.ready);
        assert!(
            request(
                &directory(dir.path()),
                uid,
                &format!("stop {}", status.instance)
            )
            .unwrap()
            .stopping
        );
        tokio::time::timeout(Duration::from_secs(1), handle.stopped())
            .await
            .unwrap();
        assert!(handle.begin_activation().is_err());
        handle
            .restart_unless_stopping(|| panic!("accepted Stop must veto restart"))
            .unwrap();
        drop(control);
        assert!(matches!(
            observe(dir.path(), uid).unwrap(),
            Observation::Absent
        ));
    }
    #[test]
    fn a_stale_control_socket_never_counts_as_a_live_owner() {
        let dir = tempfile::tempdir().unwrap();
        let uid = nix::unistd::geteuid().as_raw();
        let lease = Lease::reserve(dir.path()).unwrap().unwrap();
        let path = directory(dir.path()).join("control.sock");
        let stale = UnixListener::bind(&path).unwrap();
        drop(stale);
        drop(lease);
        assert!(matches!(
            observe(dir.path(), uid).unwrap(),
            Observation::Absent
        ));
        let control = Control::bind(Lease::reserve(dir.path()).unwrap().unwrap()).unwrap();
        assert!(matches!(
            observe(dir.path(), uid).unwrap(),
            Observation::Present(_)
        ));
        drop(control);
    }

    #[test]
    fn launch_reservation_survives_parent_close_and_keeps_each_log() {
        let dir = tempfile::tempdir().unwrap();
        let program = dir.path().join("slow-entry");
        std::fs::write(
            &program,
            "#!/bin/sh\necho retained-output\nexec /bin/sleep 0.2\n",
        )
        .unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut first = launch(dir.path(), &program).unwrap().unwrap();
        assert!(launch(dir.path(), &program).unwrap().is_none());
        first.wait().unwrap();
        let mut second = launch(dir.path(), &program).unwrap().unwrap();
        second.wait().unwrap();
        let logs: Vec<_> = std::fs::read_dir(directory(dir.path()))
            .unwrap()
            .map(Result::unwrap)
            .filter(|e| e.file_name().to_string_lossy().starts_with("launch-"))
            .collect();
        assert_eq!(logs.len(), 2);
        for log in logs {
            assert_eq!(
                std::fs::read_to_string(log.path()).unwrap(),
                "retained-output\n"
            );
        }
    }

    #[test]
    fn legacy_catalog_owner_also_suppresses_launch() {
        let dir = tempfile::tempdir().unwrap();
        let catalog = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(dir.path().join("catalog.writer.lock"))
            .unwrap();
        assert!(lock(&catalog).unwrap());
        assert!(matches!(
            observe(dir.path(), nix::unistd::geteuid().as_raw()).unwrap(),
            Observation::Unresponsive(_)
        ));
        assert!(
            launch(dir.path(), Path::new("/does-not-exist"))
                .unwrap()
                .is_none()
        );
        drop(catalog);
        let deadline = Instant::now() + Duration::from_secs(2);
        while Lease::reserve(dir.path()).unwrap().is_none() {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn legacy_shutdown_acknowledgement_is_not_ownership_release() {
        let dir = tempfile::tempdir().unwrap();
        let catalog = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(dir.path().join("catalog.writer.lock"))
            .unwrap();
        assert!(lock(&catalog).unwrap());
        let uid = nix::unistd::geteuid().as_raw();
        assert!(
            wait_for_release(dir.path(), uid, Instant::now() + Duration::from_millis(30)).is_err()
        );
        let worker = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            drop(catalog);
        });
        let started = Instant::now();
        wait_for_release(dir.path(), uid, started + Duration::from_secs(2)).unwrap();
        assert!(started.elapsed() >= Duration::from_millis(80));
        worker.join().unwrap();
    }

    #[test]
    fn unsafe_lease_path_is_rejected_instead_of_declared_absent() {
        let dir = tempfile::tempdir().unwrap();
        let lease = Lease::reserve(dir.path()).unwrap().unwrap();
        drop(lease);
        std::fs::set_permissions(
            directory(dir.path()).join("owner.lock"),
            std::fs::Permissions::from_mode(0o666),
        )
        .unwrap();
        assert!(observe(dir.path(), nix::unistd::geteuid().as_raw()).is_err());
        assert!(Lease::reserve(dir.path()).is_err());
    }
}
