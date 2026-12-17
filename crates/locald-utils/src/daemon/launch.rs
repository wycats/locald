//! Launch ownership, from before the candidate's exec until the daemon answers
//! for itself.
//!
//! A launcher that holds only a child handle loses its authority when it
//! exits, and has no handle at all while the operating system is still
//! executing the candidate. [`launch`] instead forks a supervisor (see
//! `supervisor`) that owns the reservation, answers lifecycle control for the
//! launch and is the candidate's parent. The launcher gets its [`Launch`] back
//! as soon as that fork returns; it never waits for the candidate's exec.
//!
//! From reservation onward one listener always answers `control.sock`: the
//! supervisor's while no daemon endpoint exists, the daemon's otherwise. Each
//! takes the endpoint by renaming a bound socket over the other's, so there is
//! no moment without one. Both answer to the same instance, the launch
//! identity, so a Stop aimed at an observed launch follows it across every
//! handoff and reaches no other launch.
//!
//! The supervisor's authority is to terminate and reap its own child. It holds
//! that authority only while it answers. The daemon takes the endpoint, then
//! asks for release, and proceeds only once the supervisor has given the
//! authority up; a Stop the supervisor accepted first wins instead. From then
//! on Stop is the daemon's managed shutdown. A daemon that has stopped its
//! services and is about to replace its own image gives the launch back the
//! same way, so the new image's entry is owned like the first.

mod record;
mod supervisor;
#[cfg(test)]
mod tests;

use super::{LEASE_FD_ENV, LOG_ENV, Lease, bind_control_socket, inheritable, next_control_socket};
use crate::process_spawn::ProcessSpawnBarrier;
use anyhow::{Context, Result, ensure};
use nix::libc;
use nix::sys::wait::{WaitPidFlag, WaitStatus, waitpid};
use nix::unistd::Pid;
use record::{Record, monotonic_us};
use std::ffi::CString;
use std::fs::OpenOptions;
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use supervisor::{Endpoint, Plan, Strings, exit, handoff, slot};

/// Private `<descriptor>:<launch identity>` marker for a launched daemon.
pub(super) const HANDOFF_ENV: &str = "LOCALD_INTERNAL_DAEMON_LAUNCH";
/// How long a daemon waits for its supervisor to release the launch.
const HANDOFF_TIMEOUT: Duration = Duration::from_secs(5);
const DESCRIPTOR_TIMEOUT: Duration = Duration::from_secs(2);

/// How a launch's supervisor gave up ownership.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaunchOutcome {
    /// The daemon answers for itself and has parted from its supervisor.
    DaemonInControl,
    /// The candidate, or the daemon it became, exited and was reaped.
    Exited,
    /// A Stop to the supervisor terminated and reaped the candidate.
    Stopped,
    /// The supervisor ended without reporting; only the lease shows ownership.
    SupervisorLost,
}

impl std::fmt::Display for LaunchOutcome {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::DaemonInControl => "the daemon answers for itself",
            Self::Exited => "locald exited",
            Self::Stopped => "the launch was stopped by its supervisor",
            Self::SupervisorLost => "the launch supervisor ended without reporting",
        })
    }
}

/// A launcher's view of the launch it started.
///
/// Dropping this, or exiting, gives up nothing: the supervisor keeps owning
/// the launch and any same-user Stop can still reach it. The supervisor
/// normally lasts as long as the daemon does.
#[derive(Debug)]
pub struct Launch {
    supervisor: Pid,
    outcome: Option<LaunchOutcome>,
    id: String,
    log: PathBuf,
}

impl Launch {
    /// The launch identity: the control instance of this launch's supervisor
    /// and of every daemon image it hands off to.
    #[must_use]
    pub fn id(&self) -> &str {
        &self.id
    }

    #[cfg(test)]
    const fn supervisor(&self) -> Pid {
        self.supervisor
    }

    /// Retained output and launch records for this attempt.
    #[must_use]
    pub fn log(&self) -> &Path {
        &self.log
    }

    /// How the supervisor ended, once it has. Never blocks. `None` means the
    /// launch is still supervised, whether or not the daemon is in control.
    ///
    /// # Errors
    /// Returns an operating-system error other than the supervisor having
    /// already been collected.
    pub fn try_outcome(&mut self) -> Result<Option<LaunchOutcome>> {
        if self.outcome.is_none() {
            self.outcome = match waitpid(self.supervisor, Some(WaitPidFlag::WNOHANG)) {
                Ok(WaitStatus::StillAlive) => None,
                Ok(WaitStatus::Exited(_, exit::DAEMON_IN_CONTROL)) => {
                    Some(LaunchOutcome::DaemonInControl)
                }
                Ok(WaitStatus::Exited(_, exit::EXITED)) => Some(LaunchOutcome::Exited),
                Ok(WaitStatus::Exited(_, exit::STOPPED)) => Some(LaunchOutcome::Stopped),
                // A launcher that ignores SIGCHLD has its children collected.
                Ok(_) | Err(nix::errno::Errno::ECHILD) => Some(LaunchOutcome::SupervisorLost),
                Err(error) => return Err(error.into()),
            };
        }
        Ok(self.outcome)
    }
}

/// Reserve and launch once, under a supervisor that outlives the caller.
///
/// `None` is an existing owner. Otherwise this returns as soon as the
/// supervisor exists, before the candidate's exec, with the launch already
/// answering lifecycle control. Output and launch records are retained
/// separately for each attempt.
///
/// # Errors
/// Returns ownership, transport, or operating-system errors; never assumes absence on failure.
pub fn launch(data: &Path, executable: &Path) -> Result<Option<Launch>> {
    Prepared::reserve(data, executable)?
        .map(Prepared::start)
        .transpose()
}

/// A reserved launch whose supervisor has not been forked yet.
struct Prepared {
    plan: Plan,
    id: String,
    log: PathBuf,
    socket: PathBuf,
}

impl Prepared {
    /// Reserve the launch and prepare everything its supervisor will need.
    /// `None` is an existing owner.
    fn reserve(data: &Path, executable: &Path) -> Result<Option<Self>> {
        let reserving_us = monotonic_us();
        let Some(lease) = Lease::reserve(data)? else {
            return Ok(None);
        };
        let id = uuid::Uuid::new_v4().to_string();
        let log = lease.dir.join(format!("launch-{id}.log"));
        let output = OpenOptions::new()
            .append(true)
            .create_new(true)
            .mode(0o600)
            .open(&log)?;
        // Best-effort bounded retention for older launch logs once the current
        // launch file exists (never removes the newly created log).
        prune_old_launch_logs(&lease.dir, &log, MAX_RETAINED_LAUNCH_LOGS);
        Record::completed(b"launch.reserve", reserving_us)
            .text(b"launch", id.as_bytes())
            .write(Some(output.as_raw_fd()));

        // Checked here so that a missing executable fails in the caller, with
        // nothing left running. A later exec failure is reported by the
        // supervisor instead.
        let metadata = std::fs::metadata(executable)
            .with_context(|| format!("cannot launch {}", executable.display()))?;
        ensure!(
            metadata.is_file() && metadata.mode() & 0o111 != 0,
            "cannot launch {}: not an executable file",
            executable.display()
        );
        let socket = lease.dir.join("control.sock");
        let next_socket = next_control_socket(&lease.dir);
        let (next_address, next_address_len) = socket_address(&next_socket)?;
        let next_socket = c_string(next_socket.as_os_str().as_bytes())?;
        let executable = c_string(executable.as_os_str().as_bytes())?;
        let arguments = Strings::new(vec![
            executable.clone(),
            c"server".to_owned(),
            c"start".to_owned(),
        ]);
        let environment = candidate_environment(&id, &log)?;
        let status_log = format!(",\"log\":{}}}\n", serde_json::to_string(&log)?);
        let socket_path = c_string(socket.as_os_str().as_bytes())?;
        let catalog_lock = c_string(data.join("catalog.writer.lock").as_os_str().as_bytes())?;

        // No other thread may spawn a child while these descriptors exist
        // without close-on-exec.
        let acquiring = ProcessSpawnBarrier::global()
            .enter_descriptor_acquisition_before(Instant::now() + DESCRIPTOR_TIMEOUT)
            .context("could not prepare launch descriptors")?;
        let (handoff, daemon_handoff) = handoff_channel()?;
        let lease_descriptor = raised(&lease.file)?;
        let log_descriptor = raised(&output)?;
        // Last, because it leaves a socket file behind.
        let listener = raised(&bind_control_socket(&lease.dir)?);
        drop(acquiring);
        // The supervisor keeps its authority only while the endpoint is this
        // socket, so it must be able to tell.
        let endpoint = Endpoint::at(&socket_path);
        let listener = match listener {
            Ok(listener) if endpoint.is_some() => listener,
            unusable => {
                drop(std::fs::remove_file(&socket));
                return Err(unusable.err().unwrap_or_else(|| {
                    anyhow::anyhow!("could not inspect the daemon control endpoint")
                }));
            }
        };

        let plan = Plan {
            lease: lease_descriptor,
            daemon_handoff,
            listener,
            handoff,
            log: log_descriptor,
            #[cfg(test)]
            exec_gate: None,
            descriptor_limit: descriptor_limit(),
            executable,
            arguments,
            environment,
            uid: nix::unistd::geteuid().as_raw(),
            launch: id.clone().into_bytes(),
            stop_request: format!("stop {id}").into_bytes(),
            status_identity: format!(",\"instance\":\"{id}\",\"stage\":\"").into_bytes(),
            status_log: status_log.into_bytes(),
            endpoint,
            socket: socket_path,
            next_socket,
            next_address,
            next_address_len,
            catalog_lock,
        };
        Ok(Some(Self {
            plan,
            id,
            log,
            socket,
        }))
    }

    /// Fork the supervisor and return without waiting for anything it does.
    #[allow(unsafe_code)]
    fn start(self) -> Result<Launch> {
        let log = Some(self.plan.log.as_raw_fd());
        Record::start(b"launch.supervisor_fork")
            .text(b"launch", self.id.as_bytes())
            .write(log);
        let started_us = monotonic_us();
        let permit = ProcessSpawnBarrier::global().enter_spawn();
        // SAFETY: the child goes straight to `supervisor::run`, which keeps to
        // async-signal-safe operations on the plan prepared above.
        let supervisor = unsafe { libc::fork() };
        if supervisor == 0 {
            // SAFETY: this is the freshly forked child.
            unsafe { supervisor::run(&self.plan) }
        }
        let failure = (supervisor < 0).then(std::io::Error::last_os_error);
        drop(permit);
        Record::finish(b"launch.supervisor_fork", started_us, failure.is_none())
            .text(b"launch", self.id.as_bytes())
            .number(b"supervisor", supervisor.max(0) as u64)
            .write(log);
        if let Some(failure) = failure {
            drop(std::fs::remove_file(&self.socket));
            return Err(failure).context("could not create the launch supervisor");
        }
        // Dropping the plan closes this process's copies: the supervisor and
        // candidate now hold the lease, and only the supervisor listens.
        Ok(Launch {
            supervisor: Pid::from_raw(supervisor),
            outcome: None,
            id: self.id,
            log: self.log,
        })
    }
}

fn c_string(bytes: &[u8]) -> Result<CString> {
    CString::new(bytes).context("launch input contains a NUL byte")
}

/// The launcher's environment, with this launch's private markers.
fn candidate_environment(id: &str, log: &Path) -> Result<Strings> {
    let mut environment = std::env::vars_os()
        .filter(|(name, _)| name != LEASE_FD_ENV && name != LOG_ENV && name != HANDOFF_ENV)
        .map(|(name, value)| {
            let mut entry = name.into_vec();
            entry.push(b'=');
            entry.extend(value.into_vec());
            c_string(&entry)
        })
        .collect::<Result<Vec<_>>>()?;
    environment.push(c_string(
        format!("{LEASE_FD_ENV}={}", slot::LEASE).as_bytes(),
    )?);
    environment.push(c_string(
        format!("{HANDOFF_ENV}={}:{id}", slot::DAEMON_HANDOFF).as_bytes(),
    )?);
    let mut log_entry = format!("{LOG_ENV}=").into_bytes();
    log_entry.extend(log.as_os_str().as_bytes());
    environment.push(c_string(&log_entry)?);
    Ok(Strings::new(environment))
}

/// The address a supervisor binds without being able to build one itself.
#[allow(unsafe_code)]
fn socket_address(path: &Path) -> Result<(libc::sockaddr_un, libc::socklen_t)> {
    let bytes = path.as_os_str().as_bytes();
    // SAFETY: an all-zero sockaddr_un is a valid value.
    let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    ensure!(
        bytes.len() < address.sun_path.len() && !bytes.contains(&0),
        "daemon control socket path is too long: {}",
        path.display()
    );
    address.sun_family = libc::AF_UNIX as libc::sa_family_t;
    for (slot, byte) in address.sun_path.iter_mut().zip(bytes) {
        *slot = *byte as libc::c_char;
    }
    Ok((address, size_of::<libc::sockaddr_un>() as libc::socklen_t))
}

/// Duplicate a descriptor above every supervisor slot, close-on-exec, so that
/// placing one slot can never overwrite a descriptor still to be placed.
#[allow(unsafe_code)]
fn raised(descriptor: &impl AsRawFd) -> Result<OwnedFd> {
    // SAFETY: fcntl accepts any descriptor number.
    let raised = unsafe {
        libc::fcntl(
            descriptor.as_raw_fd(),
            libc::F_DUPFD_CLOEXEC,
            slot::FIRST_UNOWNED,
        )
    };
    ensure!(
        raised >= 0,
        "could not prepare a launch descriptor: {}",
        std::io::Error::last_os_error()
    );
    // SAFETY: `raised` is a new descriptor that nothing else owns.
    Ok(unsafe { OwnedFd::from_raw_fd(raised) })
}

/// The supervisor's and the daemon's ends of the handoff channel.
#[allow(unsafe_code)]
fn handoff_channel() -> Result<(OwnedFd, OwnedFd)> {
    let mut ends = [-1; 2];
    // SAFETY: `ends` is valid for two descriptors.
    let created =
        unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, ends.as_mut_ptr()) };
    ensure!(
        created == 0,
        "could not create the launch handoff channel: {}",
        std::io::Error::last_os_error()
    );
    // SAFETY: socketpair returned two new descriptors that nothing else owns.
    let [supervisor, daemon] = ends.map(|end| unsafe { OwnedFd::from_raw_fd(end) });
    Ok((raised(&supervisor)?, raised(&daemon)?))
}

/// An upper bound on this process's descriptor numbers.
///
/// Where the supervisor has to close each number in turn, the bound is capped
/// so that an unlimited descriptor limit cannot delay the candidate. A launcher
/// with a descriptor numbered above the cap would leave it open there.
#[allow(unsafe_code)]
fn descriptor_limit() -> RawFd {
    const CEILING: libc::rlim_t = 1 << 16;
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `limit` is a valid rlimit.
    let known = unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &raw mut limit) } == 0;
    let limit = if known { limit.rlim_cur } else { CEILING };
    limit.min(CEILING) as RawFd
}

/// The launch log a launched daemon writes its own pre-tracing records to: its
/// inherited standard error.
pub(super) fn inherited_log() -> Option<RawFd> {
    std::env::var_os(LOG_ENV).map(|_| libc::STDERR_FILENO)
}

/// Record a daemon operation in the retained launch log, with the launch it
/// turned out to belong to. Durable where tracing may not yet be.
pub(super) fn recorded<T>(
    operation: &'static str,
    launch: impl FnOnce(&T) -> Option<&str>,
    work: impl FnOnce() -> Result<T>,
) -> Result<T> {
    let log = inherited_log();
    Record::start(operation.as_bytes()).write(log);
    let started_us = monotonic_us();
    let result = work();
    let record = Record::finish(operation.as_bytes(), started_us, result.is_ok());
    match result.as_ref().ok().and_then(launch) {
        Some(launch) => record.text(b"launch", launch.as_bytes()),
        None => record,
    }
    .write(log);
    result
}

/// A launched daemon's channel to the supervisor of its launch.
#[derive(Debug)]
pub(super) struct Handoff {
    channel: UnixStream,
    launch: String,
}

impl Handoff {
    /// Consume the private launch marker. Called before the daemon has threads.
    #[allow(unsafe_code)]
    pub(super) fn adopt() -> Result<Option<Self>> {
        let marker = std::env::var_os(HANDOFF_ENV);
        // SAFETY: as for the lease marker, no other thread exists yet.
        unsafe { std::env::remove_var(HANDOFF_ENV) };
        let Some(marker) = marker else {
            return Ok(None);
        };
        let (descriptor, launch) = marker
            .to_str()
            .and_then(|marker| marker.split_once(':'))
            .context("invalid launch handoff marker")?;
        let descriptor: RawFd = descriptor
            .parse()
            .context("invalid launch handoff marker")?;
        let identity = launch.len() == 36
            && launch
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() || byte == b'-');
        ensure!(
            descriptor > libc::STDERR_FILENO && identity,
            "invalid launch handoff marker"
        );
        // Inspect first: invalid private input must not claim an unrelated FD.
        // SAFETY: `metadata` is a valid stat buffer.
        let is_socket = unsafe {
            let mut metadata: libc::stat = std::mem::zeroed();
            libc::fstat(descriptor, &raw mut metadata) == 0
                && metadata.st_mode & libc::S_IFMT == libc::S_IFSOCK
        };
        ensure!(is_socket, "inherited launch handoff is not a socket");
        inheritable(descriptor, false)?;
        Ok(Some(Self {
            // SAFETY: the private launch contract transfers this validated FD.
            channel: UnixStream::from(unsafe { OwnedFd::from_raw_fd(descriptor) }),
            launch: launch.to_owned(),
        }))
    }

    /// The launch identity, which the daemon answers to.
    pub(super) fn launch(&self) -> &str {
        &self.launch
    }

    /// Ask the supervisor to give up its authority over this process, once
    /// the daemon's own endpoint is answering.
    ///
    /// A supervisor that is gone can no longer signal anything. One that
    /// accepted a Stop first says so, and one that does not answer may still
    /// terminate this process: in both cases the daemon must not proceed.
    pub(super) fn take_control(&self) -> Result<()> {
        let log = inherited_log();
        Record::start(b"daemon.handoff")
            .text(b"launch", self.launch.as_bytes())
            .write(log);
        let started_us = monotonic_us();
        let result = match self.ask(handoff::ANNOUNCE, None) {
            Ok(answer) if answer.is_empty() || answer == handoff::RELEASED => Ok(()),
            Ok(answer) if answer == handoff::STOPPED => Err(anyhow::anyhow!(
                "this launch was stopped before the daemon took lifecycle control"
            )),
            Ok(_) => Err(anyhow::anyhow!(
                "unrecognized answer from the launch supervisor"
            )),
            Err(error) => Err(error.context(
                "the launch supervisor did not release this launch; refusing daemon control while it can still terminate this process",
            )),
        };
        Record::finish(b"daemon.handoff", started_us, result.is_ok())
            .text(b"launch", self.launch.as_bytes())
            .write(log);
        result
    }

    /// Give the launch back before this image is replaced, and let the channel
    /// cross the exec. Returns the marker for the new image, or `None` if the
    /// supervisor is gone and the new image will be on its own.
    ///
    /// Call only once this daemon's services have stopped: until the new image
    /// takes control, a Stop terminates this process outright.
    pub(super) fn return_launch(&self, catalog: Option<BorrowedFd<'_>>) -> Result<Option<String>> {
        let log = inherited_log();
        Record::start(b"daemon.return_launch")
            .text(b"launch", self.launch.as_bytes())
            .write(log);
        let started_us = monotonic_us();
        let request = if catalog.is_some() {
            handoff::RETURN_WITH_CATALOG
        } else {
            handoff::RETURN
        };
        let result = match self.ask(request, catalog) {
            Ok(answer) if answer == handoff::RETURNED => {
                inheritable(self.channel.as_raw_fd(), true)
                    .map(|()| Some(format!("{}:{}", self.channel.as_raw_fd(), self.launch)))
                    .map_err(Into::into)
            }
            Ok(answer) if answer.is_empty() => Ok(None),
            Ok(_) => Err(anyhow::anyhow!(
                "the launch supervisor could not take this launch back"
            )),
            Err(error) => Err(error.context("the launch supervisor did not take this launch back")),
        };
        Record::finish(b"daemon.return_launch", started_us, result.is_ok())
            .text(b"launch", self.launch.as_bytes())
            .write(log);
        result
    }

    /// The exec did not happen: the channel stays in this process.
    pub(super) fn keep(&self) -> Result<()> {
        Ok(inheritable(self.channel.as_raw_fd(), false)?)
    }

    /// One request byte and its answer line. An empty answer means the
    /// supervisor is gone.
    fn ask(&self, request: u8, catalog: Option<BorrowedFd<'_>>) -> Result<Vec<u8>> {
        use std::io::ErrorKind::{BrokenPipe, ConnectionReset};
        let mut channel = self.channel.try_clone()?;
        let deadline = Instant::now() + HANDOFF_TIMEOUT;
        let written = if let Some(catalog) = catalog {
            use nix::sys::socket::{ControlMessage, MsgFlags, sendmsg};
            #[cfg(target_os = "macos")]
            {
                let enabled: libc::c_int = 1;
                // SAFETY: the socket and option buffer are live; this changes
                // only this private channel, never process signal policy.
                #[allow(unsafe_code)]
                let result = unsafe {
                    libc::setsockopt(
                        channel.as_raw_fd(),
                        libc::SOL_SOCKET,
                        libc::SO_NOSIGPIPE,
                        (&raw const enabled).cast(),
                        size_of::<libc::c_int>() as libc::socklen_t,
                    )
                };
                if result != 0 {
                    return Err(std::io::Error::last_os_error().into());
                }
            }
            #[cfg(target_os = "macos")]
            let flags = MsgFlags::MSG_DONTWAIT;
            #[cfg(not(target_os = "macos"))]
            let flags = MsgFlags::MSG_DONTWAIT | MsgFlags::MSG_NOSIGNAL;
            let descriptors = [catalog.as_raw_fd()];
            sendmsg::<nix::sys::socket::UnixAddr>(
                channel.as_raw_fd(),
                &[std::io::IoSlice::new(&[request])],
                &[ControlMessage::ScmRights(&descriptors)],
                flags,
                None,
            )
            .map_err(std::io::Error::from)
            .and_then(|sent| {
                if sent == 1 {
                    Ok(())
                } else {
                    Err(std::io::ErrorKind::WriteZero.into())
                }
            })
        } else {
            crate::ipc::write_before(&mut channel, &[request], deadline)
        };
        match written {
            Ok(()) => {}
            Err(error) if matches!(error.kind(), BrokenPipe | ConnectionReset) => {
                return Ok(Vec::new());
            }
            Err(error) => return Err(error.into()),
        }
        match crate::ipc::read_before(&mut channel, deadline, 2, true) {
            Ok(answer) => Ok(answer),
            Err(error) if error.kind() == ConnectionReset => Ok(Vec::new()),
            Err(error) => Err(error.into()),
        }
    }
}

/// Maximum number of `launch-*.log` files retained in `<data>/daemon/`.
const MAX_RETAINED_LAUNCH_LOGS: usize = 20;

/// Best-effort bounded retention for daemon launch logs: keeps `keep_path` plus
/// the newest older `launch-*.log` files up to `max_retained` total.
pub(super) fn prune_old_launch_logs(dir: &Path, keep_path: &Path, max_retained: usize) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut others: Vec<(std::time::SystemTime, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path == keep_path {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !(name.starts_with("launch-")
            && path
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("log")))
        {
            continue;
        }
        let modified = entry
            .metadata()
            .and_then(|m| m.modified())
            .unwrap_or(std::time::UNIX_EPOCH);
        others.push((modified, path));
    }

    let keep_others = max_retained.saturating_sub(1);
    if others.len() <= keep_others {
        return;
    }

    // Sort newest first; break ties deterministically by path.
    others.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    for (_, stale) in others.into_iter().skip(keep_others) {
        drop(std::fs::remove_file(stale));
    }
}
