//! Daemon process ownership, independent of application IPC readiness.
//!
//! A launcher reserves the lifetime lease before spawn and passes that open
//! file description to its child. A failed Ping is therefore never evidence
//! that another launch is safe. The daemon exposes a small control endpoint
//! before initialization; stopping it does not require the project API.
//!
//! Whenever the daemon has no endpoint of its own, a launch supervisor answers
//! in its place (see `launch`). The supervisor owns the candidate process from
//! before its exec and outlives the launcher, so a launch can be stopped at
//! any point from reservation onward by the same request that later stops the
//! daemon.

use anyhow::{Context, Result, bail, ensure};
use nix::libc;
use serde::{Deserialize, Serialize};
use std::fs::{File, OpenOptions};
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, RawFd};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};
use tokio::sync::watch;

mod launch;
pub use launch::{Launch, LaunchOutcome, launch};

/// Private descriptor transferred only by locald launch/restart paths.
pub const LEASE_FD_ENV: &str = "LOCALD_INTERNAL_DAEMON_LEASE_FD";
const LOG_ENV: &str = "LOCALD_INTERNAL_DAEMON_LOG";
const CONTROL_TIMEOUT: Duration = Duration::from_millis(500);

/// The process can exist before its application API or any project is ready.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Status {
    /// The daemon process, or the candidate that has yet to become it.
    /// Informational identity; callers never use it as signal authority.
    pub pid: u32,
    /// Present while a launch supervisor, not the daemon, is answering: the
    /// supervisor's own PID. `pid` is then the candidate it owns, which may
    /// not have completed exec.
    #[serde(default)]
    pub supervisor: Option<u32>,
    /// What a Stop must name. A launched daemon and its supervisor answer to
    /// the launch identity; a daemon started directly, or a later image that
    /// parted from its supervisor, has an identity of its own.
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
    // Shared probes do not mistake another observer for the exclusive owner.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) } != 0 {
        let error = std::io::Error::last_os_error();
        if error.kind() == std::io::ErrorKind::WouldBlock {
            return Ok(true);
        }
        return Err(error.into());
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
    /// The supervisor this daemon was launched under, until control is bound.
    handoff: Option<launch::Handoff>,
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
            if lock(&file)? {
                if !legacy_catalog_owned(data, uid)? {
                    return Ok(Some(Self {
                        file,
                        dir,
                        handoff: None,
                    }));
                }
                // This reservation cannot own a legacy daemon. Do not leave
                // a transient lifetime owner visible while waiting to retry.
                #[allow(unsafe_code)]
                let released = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN) } == 0;
                ensure!(released, "could not release declined launch reservation");
            }
            if Instant::now() >= deadline {
                return Ok(None);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Enter the daemon, adopting only the descriptor for its exact lease file.
    /// Called before starting any threads.
    ///
    /// # Errors
    /// Returns ownership, transport, or operating-system errors; never assumes absence on failure.
    pub fn enter(data: &Path) -> Result<Self> {
        launch::recorded("daemon.entry", Self::launch, || Self::adopt(data))
    }

    #[allow(unsafe_code)]
    fn adopt(data: &Path) -> Result<Self> {
        let marker = std::env::var_os(LEASE_FD_ENV);
        // SAFETY: the daemon calls this before its runtime/control threads exist.
        unsafe { std::env::remove_var(LEASE_FD_ENV) };
        let handoff = launch::Handoff::adopt()?;
        let Some(marker) = marker else {
            ensure!(
                handoff.is_none(),
                "launch handoff without an inherited daemon lease"
            );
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
        Ok(Self { file, dir, handoff })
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

    fn launch(&self) -> Option<&str> {
        self.handoff.as_ref().map(launch::Handoff::launch)
    }
}

use std::os::unix::fs::DirBuilderExt;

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
    request_socket_before(&dir.join("control.sock"), uid, command, deadline)
}

fn request_socket_before(
    socket: &Path,
    uid: u32,
    command: &str,
    deadline: Instant,
) -> Result<Status> {
    let mut stream = crate::ipc::connect_before(socket, deadline)?;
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
/// The request goes to whichever process answers for the observed launch: its
/// supervisor, which terminates and reaps the candidate it owns, or the daemon
/// itself. Success means the lifetime lease was released, so nothing of that
/// launch is left alive holding it.
///
/// Returns false when lifecycle control cannot stop the owner and the caller
/// should use authenticated legacy IPC: there is no lifetime owner, or the
/// launch's supervisor declined because its candidate is an older daemon that
/// took the project catalog without ever taking control.
/// Never signals a PID read from disk or scans for processes by name.
#[allow(clippy::disallowed_methods)]
///
/// # Errors
/// Returns ownership, transport, or operating-system errors; never assumes absence on failure.
pub fn stop(data: &Path, uid: u32, timeout: Duration) -> Result<bool> {
    if !owned(&directory(data), uid)? {
        return Ok(false);
    }
    stop_matching(data, uid, None, timeout)
}

/// Stop only an already observed launch. A successor with a different identity
/// is an error, never a replacement target or permission to use legacy shutdown.
///
/// # Errors
/// Returns identity, transport, or deadline errors without signalling a guessed PID.
pub fn stop_instance(data: &Path, uid: u32, expected: &str, timeout: Duration) -> Result<bool> {
    stop_matching(data, uid, Some(expected), timeout)
}

#[allow(clippy::disallowed_methods)]
fn stop_matching(data: &Path, uid: u32, expected: Option<&str>, timeout: Duration) -> Result<bool> {
    let dir = directory(data);
    let deadline = Instant::now() + timeout;
    let mut last = String::new();
    let mut instance = expected.map(str::to_owned);
    let mut sent = false;
    loop {
        if !owned(&dir, uid)? && !legacy_catalog_owned(data, uid)? {
            return Ok(true);
        }
        if Instant::now() >= deadline {
            bail!("daemon still owns its process or catalog after Stop; {last}");
        }
        match request_before(&dir, uid, "status", deadline) {
            Ok(status) => {
                let target = instance.get_or_insert_with(|| status.instance.clone());
                // Do not swallow this as a retryable connection error.
                ensure!(
                    *target == status.instance,
                    "daemon was replaced during Stop; replacement was not stopped"
                );
                last = format!("last observed: {}", status.stage);
                // One request per invocation also permits an explicit retry
                // after cleanup failed, when stopping was already latched.
                if !sent {
                    // Dispatch may be accepted even if its reply is lost. Do
                    // not turn one invocation into another cleanup attempt.
                    sent = true;
                    match request_before(&dir, uid, &format!("stop {target}"), deadline) {
                        Ok(answer) => {
                            ensure!(
                                answer.instance == *target,
                                "daemon was replaced during Stop; replacement was not stopped"
                            );
                            if !answer.stopping && answer.supervisor.is_some() {
                                ensure!(
                                    expected.is_none(),
                                    "target launch declined Stop; legacy shutdown needs separate authority"
                                );
                                return Ok(false);
                            }
                            last = format!("last observed: {}", answer.stage);
                        }
                        Err(error) => last = error.to_string(),
                    }
                }
            }
            Err(error) => last = error.to_string(),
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
    /// Retain ownership after incomplete app cleanup, with an actionable status.
    /// This does not synthesize another request or permit a pending restart.
    pub fn shutdown_blocked(&self) {
        let mut progress = self
            .0
            .progress
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        progress.stopping = true;
        progress.ready = false;
        progress.stage = "shutdown needs attention; see retained logs".into();
        progress.since = Instant::now();
    }
    /// Subscribe now to the next explicit Stop, even when Stop is already
    /// latched. Used to retry failed cleanup without an automatic retry loop.
    pub fn next_stop_request(&self) -> impl std::future::Future<Output = ()> + Send + 'static {
        let mut receiver = self.0.stop.subscribe();
        async move {
            drop(receiver.changed().await);
        }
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
            supervisor: None,
            instance: self.0.instance.clone(),
            stage: p.stage.clone(),
            stage_elapsed_ms: p.since.elapsed().as_millis(),
            ready: p.ready,
            stopping: p.stopping,
            log: self.0.log.clone(),
        }
    }
}

/// Where a listener is bound before it becomes the control endpoint.
fn next_control_socket(dir: &Path) -> PathBuf {
    dir.join("control.next")
}

/// Prepare a private listener without displacing the current control endpoint.
///
/// The daemon publishes it only after its worker answers. The launcher can
/// publish immediately because its prepared supervisor serves that listener.
/// Only a holder of the exclusive lease may prepare or publish a replacement.
fn prepare_control_socket(dir: &Path) -> Result<PreparedControlSocket> {
    let next = next_control_socket(dir);
    match std::fs::remove_file(&next) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    let listener = UnixListener::bind(&next)?;
    std::fs::set_permissions(&next, std::fs::Permissions::from_mode(0o600))?;
    listener.set_nonblocking(true)?;
    let identity = std::fs::symlink_metadata(&next)?;
    Ok(PreparedControlSocket {
        listener,
        path: next,
        identity,
    })
}

struct PreparedControlSocket {
    listener: UnixListener,
    path: PathBuf,
    identity: std::fs::Metadata,
}

impl PreparedControlSocket {
    fn publish(&self, dir: &Path) -> Result<()> {
        Ok(std::fs::rename(&self.path, dir.join("control.sock"))?)
    }
}

impl Drop for PreparedControlSocket {
    fn drop(&mut self) {
        if std::fs::symlink_metadata(&self.path).is_ok_and(|current| {
            current.dev() == self.identity.dev() && current.ino() == self.identity.ino()
        }) {
            drop(std::fs::remove_file(&self.path));
        }
    }
}

fn bind_control_socket(dir: &Path) -> Result<UnixListener> {
    let prepared = prepare_control_socket(dir)?;
    let listener = prepared.listener.try_clone()?;
    prepared.publish(dir)?;
    Ok(listener)
}

/// Early lifecycle control, independent of the Tokio startup task and project IPC.
#[derive(Debug)]
pub struct Control {
    lease: Lease,
    handle: Handle,
    done: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
    /// The supervisor of this daemon's launch, which can take it back.
    handoff: Option<launch::Handoff>,
}

/// Ownership established before replacing a daemon image.
#[derive(Debug)]
pub struct ExecEnvironment {
    /// Private launch markers required by the next image.
    pub markers: Vec<(&'static str, String)>,
    /// The supervisor holds the catalog until the next image takes control.
    /// Keep the caller's descriptor close-on-exec and omit its inheritance
    /// marker when this is true. Otherwise preserve it through the legacy path.
    pub catalog_retained_by_supervisor: bool,
}
impl Control {
    /// Bind before any slow startup work. The exclusive lease permits stale-socket removal.
    ///
    /// A launched daemon takes the endpoint from its launch supervisor, under
    /// the same launch identity, and returns only once that supervisor has
    /// given up its authority to terminate this process.
    ///
    /// # Errors
    /// Returns ownership, transport, or operating-system errors; never assumes absence on failure.
    /// A launch that was stopped before this point is also an error.
    pub fn bind(lease: Lease) -> Result<Self> {
        Self::bind_with_worker(lease, || {})
    }

    fn bind_with_worker(
        mut lease: Lease,
        before_serve: impl FnOnce() + Send + 'static,
    ) -> Result<Self> {
        let handoff = lease.handoff.take();
        launch::recorded("daemon.control_bind", Self::launch, || {
            let control = Self::serve(lease, handoff, before_serve)?;
            // The endpoint is answering. A supervisor that accepted a Stop
            // before this moment refuses, and dropping the control retires it.
            if let Some(handoff) = &control.handoff {
                handoff.take_control()?;
            }
            Ok(control)
        })
    }

    fn launch(&self) -> Option<&str> {
        self.handoff.as_ref().map(launch::Handoff::launch)
    }

    #[allow(clippy::disallowed_methods)]
    fn serve(
        lease: Lease,
        handoff: Option<launch::Handoff>,
        before_serve: impl FnOnce() + Send + 'static,
    ) -> Result<Self> {
        let socket = lease.dir.join("control.sock");
        let prepared = prepare_control_socket(&lease.dir)?;
        let listener = prepared.listener.try_clone()?;
        let socket_identity = prepared.identity.clone();
        // Only the supervisor can safely retire a supervised endpoint: a late
        // handback can replace it even after this daemon's request timed out.
        let retire_endpoint = handoff.is_none();
        let instance = handoff.as_ref().map_or_else(
            || uuid::Uuid::new_v4().to_string(),
            |handoff| handoff.launch().to_owned(),
        );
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
            instance,
            log: std::env::var_os(LOG_ENV).map(PathBuf::from),
        }));
        let done = Arc::new(AtomicBool::new(false));
        let worker_done = done.clone();
        let worker_handle = handle.clone();
        let thread = std::thread::Builder::new()
            .name("locald-control".into())
            .spawn(move || {
                before_serve();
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
                // A restart may already have replaced this endpoint with the
                // supervisor's. Retire only the socket this thread created.
                if retire_endpoint
                    && std::fs::symlink_metadata(&socket).is_ok_and(|current| {
                        current.dev() == socket_identity.dev()
                            && current.ino() == socket_identity.ino()
                    })
                {
                    drop(std::fs::remove_file(socket));
                }
            })?;
        let control = Self {
            lease,
            handle,
            done,
            thread: Some(thread),
            handoff,
        };
        // Do not replace the supervisor's endpoint merely because bind or
        // thread creation returned. Prove the worker can answer first. If
        // worker startup stalls, the supervisor still owns and stops us.
        let answering = request_socket_before(
            &prepared.path,
            uid,
            "status",
            Instant::now() + CONTROL_TIMEOUT,
        )?;
        ensure!(
            answering.instance == control.handle.0.instance,
            "unexpected prepared control endpoint"
        );
        prepared.publish(&control.lease.dir)?;
        Ok(control)
    }
    /// Progress/cancellation handle for initialization and managed shutdown.
    #[must_use]
    pub fn handle(&self) -> Handle {
        self.handle.clone()
    }
    /// Preserve the launch lease across daemon exec; endpoint itself closes.
    ///
    /// Nothing answers for the daemon from the exec until the new image binds
    /// control, and a supervised launch parts from its supervisor. Prefer
    /// [`Self::exec_environment`], which leaves no such gap.
    ///
    /// # Errors
    /// Returns ownership, transport, or operating-system errors; never assumes absence on failure.
    pub fn prepare_exec(&self) -> Result<RawFd> {
        self.lease.prepare_exec()
    }
    /// Preserve the launch across daemon exec, giving it back to its
    /// supervisor until the new image takes control.
    ///
    /// Returns the private environment markers the new image must be given.
    /// Call only after this daemon's services have stopped: from here until the
    /// new image binds control, the supervisor answers for the launch and a
    /// Stop terminates this process outright. Unlike [`Self::prepare_exec`],
    /// this leaves no part of the restart without an owner that can stop it.
    ///
    /// # Errors
    /// Returns ownership, transport, or operating-system errors; never assumes absence on failure.
    pub fn exec_environment(&self) -> Result<Vec<(&'static str, String)>> {
        Ok(self.prepare_restart(None)?.markers)
    }

    /// Retain the catalog in the supervisor until the next image takes control.
    ///
    /// This prevents an older replacement from using an inherited catalog lock
    /// to start apps while the supervisor still has raw termination authority.
    /// The supplied descriptor is made close-on-exec before transfer. Only an
    /// explicit supervisor acknowledgement establishes retention; callers must
    /// preserve legacy inheritance when the returned flag is false.
    /// Call with the process-spawn descriptor guard held, after apps stop.
    ///
    /// # Errors
    /// Returns descriptor or handoff errors without permitting replacement.
    pub fn exec_environment_with_catalog(
        &self,
        catalog: BorrowedFd<'_>,
    ) -> Result<ExecEnvironment> {
        inheritable(catalog.as_raw_fd(), false)?;
        self.prepare_restart(Some(catalog))
    }

    fn prepare_restart(&self, catalog: Option<BorrowedFd<'_>>) -> Result<ExecEnvironment> {
        let mut markers = vec![(LEASE_FD_ENV, self.lease.prepare_exec()?.to_string())];
        let mut catalog_retained_by_supervisor = false;
        if let Some(handoff) = &self.handoff {
            match handoff.return_launch(catalog) {
                Ok(Some(marker)) => {
                    markers.push((launch::HANDOFF_ENV, marker));
                    catalog_retained_by_supervisor = catalog.is_some();
                }
                Ok(None) => {}
                Err(error) => {
                    if let Err(restore) = self.lease.cancel_exec() {
                        return Err(error.context(format!(
                            "also failed to restore lease descriptor: {restore:#}"
                        )));
                    }
                    return Err(error);
                }
            }
        }
        Ok(ExecEnvironment {
            markers,
            catalog_retained_by_supervisor,
        })
    }
    /// Restore close-on-exec if replacement failed. A launch already given
    /// back stays with its supervisor; this daemon should exit.
    ///
    /// # Errors
    /// Returns ownership, transport, or operating-system errors; never assumes absence on failure.
    pub fn cancel_exec(&self) -> Result<()> {
        let handoff = self.handoff.as_ref().map(launch::Handoff::keep).transpose();
        let lease = self.lease.cancel_exec();
        match (handoff, lease) {
            (Err(error), Err(restore)) => Err(error.context(format!(
                "also failed to restore lease descriptor: {restore:#}"
            ))),
            (Err(error), _) | (_, Err(error)) => Err(error),
            _ => Ok(()),
        }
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

/// Wait, within a bound, for a released lease to be observable as absence.
///
/// Release is exact but not instantaneous inside one test process: a child
/// that another test is forking holds a copy of every descriptor, this lease
/// included, until its exec or its own cleanup. A lease that stays held past
/// the bound is a real owner, and still fails the test.
#[cfg(test)]
#[allow(clippy::disallowed_methods)]
fn assert_released(data: &Path, uid: u32) {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let observed = observe(data, uid).unwrap();
        if matches!(observed, Observation::Absent) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "daemon ownership was not released: {observed:?}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_lost_stop_response_does_not_dispatch_another_cleanup_attempt() {
        let dir = tempfile::tempdir().unwrap();
        let lease = Lease::reserve(dir.path()).unwrap().unwrap();
        let listener = bind_control_socket(&directory(dir.path())).unwrap();
        let requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = requests.clone();
        let done = Arc::new(AtomicBool::new(false));
        let finished = done.clone();
        let worker = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(3);
            while !finished.load(Ordering::Acquire) && Instant::now() < deadline {
                let Ok((mut stream, _)) = listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                let exchange = Instant::now() + Duration::from_millis(200);
                let request = crate::ipc::read_before(&mut stream, exchange, 128, true).unwrap();
                if request.starts_with(b"stop ") {
                    seen.fetch_add(1, Ordering::SeqCst);
                    // Accepted, but close the connection without a reply.
                    continue;
                }
                let status = serde_json::json!({
                    "pid": std::process::id(), "instance": "lost-reply",
                    "stage": "shutdown needs attention", "stage_elapsed_ms": 0,
                    "ready": false, "stopping": seen.load(Ordering::SeqCst) > 0,
                    "supervisor": null, "log": null,
                });
                let response = format!("{status}\n");
                let _ = crate::ipc::write_before(&mut stream, response.as_bytes(), exchange);
            }
            drop(lease);
        });
        let result = stop_instance(
            dir.path(),
            nix::unistd::geteuid().as_raw(),
            "lost-reply",
            Duration::from_millis(200),
        );
        done.store(true, Ordering::Release);
        worker.join().unwrap();
        assert!(
            result.is_err(),
            "lost reply does not establish successful cleanup"
        );
        assert_eq!(requests.load(Ordering::SeqCst), 1);
    }
    #[test]
    fn targeted_stop_rejects_a_successor_without_waiting_or_stopping_it() {
        let dir = tempfile::tempdir().unwrap();
        let control = Control::bind(Lease::reserve(dir.path()).unwrap().unwrap()).unwrap();
        let started = Instant::now();
        let error = stop_instance(
            dir.path(),
            nix::unistd::geteuid().as_raw(),
            "old-launch",
            Duration::from_secs(3),
        )
        .unwrap_err();
        assert!(error.to_string().contains("replacement was not stopped"));
        assert!(started.elapsed() < Duration::from_secs(1));
        assert!(!control.handle.status().stopping);
    }

    #[test]
    fn retiring_control_preserves_a_replacement_listener() {
        let dir = tempfile::tempdir().unwrap();
        let control = Control::bind(Lease::reserve(dir.path()).unwrap().unwrap()).unwrap();
        let socket = directory(dir.path()).join("control.sock");
        let replacement = bind_control_socket(&directory(dir.path())).unwrap();
        let identity = std::fs::symlink_metadata(&socket).unwrap();
        drop(control);
        let current = std::fs::symlink_metadata(&socket).unwrap();
        assert_eq!(
            (identity.dev(), identity.ino()),
            (current.dev(), current.ino())
        );
        drop(replacement);
    }

    #[test]
    #[allow(unsafe_code)]
    fn concurrent_read_only_probe_is_not_a_daemon_owner() {
        let dir = tempfile::tempdir().unwrap();
        drop(Lease::reserve(dir.path()).unwrap().unwrap());
        let uid = nix::unistd::geteuid().as_raw();
        let observer = open_lease(&directory(dir.path()), uid, false).unwrap();
        assert_eq!(
            unsafe { libc::flock(observer.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) },
            0
        );
        assert!(matches!(
            observe(dir.path(), uid).unwrap(),
            Observation::Absent
        ));
        assert!(!stop(dir.path(), uid, Duration::from_millis(100)).unwrap());
        assert_eq!(
            unsafe { libc::flock(observer.as_raw_fd(), libc::LOCK_UN) },
            0
        );
    }

    #[test]
    fn stop_does_not_report_success_while_catalog_ownership_remains() {
        let dir = tempfile::tempdir().unwrap();
        let control = Control::bind(Lease::reserve(dir.path()).unwrap().unwrap()).unwrap();
        let id = control.handle.status().instance;
        let handle = control.handle();
        let uid = nix::unistd::geteuid().as_raw();
        let catalog = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(dir.path().join("catalog.writer.lock"))
            .unwrap();
        assert!(lock(&catalog).unwrap());
        let (control_dropped_tx, control_dropped_rx) = std::sync::mpsc::channel();
        let (release_catalog_tx, release_catalog_rx) = std::sync::mpsc::channel::<()>();
        let worker = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap();
            runtime.block_on(control.handle().stopped());
            drop(control);
            let _ = control_dropped_tx.send(());
            let _ = release_catalog_rx.recv();
            drop(catalog);
        });
        let result = stop_instance(dir.path(), uid, &id, Duration::from_millis(500));
        let dropped = control_dropped_rx.recv_timeout(Duration::from_secs(5));
        handle.request_stop();
        drop(release_catalog_tx);
        worker.join().unwrap();
        dropped.expect("worker must release control lease while catalog lock remains held");
        let error = result.unwrap_err();
        assert!(error.to_string().contains("process or catalog"));
        assert_released(dir.path(), uid);
    }

    #[test]
    fn stop_instance_fails_closed_when_only_catalog_lock_remains() {
        let dir = tempfile::tempdir().unwrap();
        let uid = nix::unistd::geteuid().as_raw();
        let catalog = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(dir.path().join("catalog.writer.lock"))
            .unwrap();
        assert!(lock(&catalog).unwrap());
        let error =
            stop_instance(dir.path(), uid, "catalog-only", Duration::from_millis(50)).unwrap_err();
        assert!(error.to_string().contains("process or catalog"));
        drop(catalog);
        assert_released(dir.path(), uid);
    }

    #[test]
    fn explicit_stop_retries_failed_cleanup_without_an_automatic_retry_loop() {
        let dir = tempfile::tempdir().unwrap();
        let control = Control::bind(Lease::reserve(dir.path()).unwrap().unwrap()).unwrap();
        let id = control.handle.status().instance;
        let uid = nix::unistd::geteuid().as_raw();
        let (blocked_tx, blocked_rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async {
                let handle = control.handle();
                handle.stopped().await;
                let retry = handle.next_stop_request();
                handle.shutdown_blocked();
                let _ = blocked_tx.send(());
                tokio::time::timeout(Duration::from_secs(3), retry)
                    .await
                    .unwrap();
            });
            drop(control);
        });
        assert!(stop_instance(dir.path(), uid, &id, Duration::from_millis(500)).is_err());
        blocked_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("worker must reach shutdown_blocked");
        let Observation::Present(status) = observe(dir.path(), uid).unwrap() else {
            panic!("failed cleanup must retain ownership")
        };
        assert!(status.stage.contains("needs attention"));
        assert!(status.stopping && !status.ready);
        assert!(stop_instance(dir.path(), uid, &id, Duration::from_secs(3)).unwrap());
        worker.join().unwrap();
        assert_released(dir.path(), uid);
    }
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
        assert_released(dir.path(), uid);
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
        assert_released(dir.path(), uid);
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
        assert_released(dir.path(), uid);
        let control = Control::bind(Lease::reserve(dir.path()).unwrap().unwrap()).unwrap();
        assert!(matches!(
            observe(dir.path(), uid).unwrap(),
            Observation::Present(_)
        ));
        drop(control);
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
