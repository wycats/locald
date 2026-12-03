//! The launch supervisor: the process that owns a daemon launch whenever the
//! daemon cannot answer for itself.
//!
//! The supervisor is a forked copy of the launcher that never execs. It is
//! therefore already running, and already answering lifecycle control, while
//! the operating system is still validating or loading the candidate image. It
//! is the candidate's parent, so it alone can wait for it, and an unreaped
//! child's PID cannot be reused. That parenthood is the only termination
//! authority used here.
//!
//! It holds that authority exactly while its own listener is the control
//! endpoint: from the launch until the daemon takes the endpoint, and again
//! from the moment a daemon that has stopped its services gives the launch
//! back, before replacing its own image, until the new image takes it. In
//! between it only waits, as the daemon's parent.
//!
//! The launcher may be multithreaded (a CLI spinner, the menu-bar agent's
//! `AppKit` threads). After `fork` only the calling thread exists, and a lock
//! another thread held stays locked forever. Everything reachable from [`run`]
//! therefore keeps to async-signal-safe system calls on memory prepared before
//! the fork: no allocation, no formatting machinery, no std I/O, and nothing
//! that can panic.
#![allow(unsafe_code)]

use super::record::{Line, Record, monotonic_us};
use nix::libc;
use std::ffi::{CStr, CString, c_char, c_int};
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::sync::atomic::{AtomicBool, Ordering};

/// Descriptor numbers in the supervisor and the candidate.
///
/// The launcher's descriptors are moved to these slots and everything else it
/// had open is closed: a process that never execs would otherwise keep the
/// launcher's unrelated files, sockets and locks open for as long as it lives.
pub(super) mod slot {
    use std::os::fd::RawFd;

    /// The lifetime lease. Crosses the candidate's exec.
    pub const LEASE: RawFd = 3;
    /// The candidate's end of the handoff channel. Crosses its exec.
    pub const DAEMON_HANDOFF: RawFd = 4;
    /// The launch's lifecycle control listener.
    pub const LISTENER: RawFd = 5;
    /// The supervisor's end of the handoff channel.
    pub const HANDOFF: RawFd = 6;
    /// The retained launch log.
    pub const LOG: RawFd = 7;
    /// Holds a test candidate before its exec.
    pub const EXEC_GATE: RawFd = 8;
    /// Everything from here up belonged to the launcher and is closed.
    pub const FIRST_UNOWNED: RawFd = 9;
}

/// The supervisor's exit status tells its launcher how launch ownership ended.
pub(super) mod exit {
    use std::ffi::c_int;

    /// The daemon answers for itself and can no longer give the launch back.
    pub const DAEMON_IN_CONTROL: c_int = 0;
    /// The candidate, or the daemon it became, exited and was reaped.
    pub const EXITED: c_int = 64;
    /// A Stop accepted here terminated the candidate, which was reaped.
    pub const STOPPED: c_int = 65;
    pub const FAILED: c_int = 70;
}

/// The handoff channel: one byte from the daemon, one line in answer.
pub(super) mod handoff {
    /// The daemon's control endpoint is answering; release the launch.
    pub const ANNOUNCE: u8 = b'H';
    /// The daemon stopped its services and is about to replace its own image;
    /// take the launch back.
    pub const RETURN: u8 = b'R';
    /// As RETURN, with one `SCM_RIGHTS` catalog descriptor. The candidate keeps
    /// its own copy close-on-exec; only an announced successor can use it again.
    pub const RETURN_WITH_CATALOG: u8 = b'C';
    /// The supervisor will not signal this daemon unless the launch returns.
    pub const RELEASED: &[u8] = b"A\n";
    /// A Stop was accepted first; the daemon must not take control.
    pub const STOPPED: &[u8] = b"S\n";
    /// The supervisor answers for the launch again.
    pub const RETURNED: &[u8] = b"T\n";
    /// The supervisor could not take the control endpoint back.
    pub const REFUSED: &[u8] = b"E\n";
}

/// Set by a terminating signal to the supervisor; see `hear_signal`.
static STOP_SIGNALLED: AtomicBool = AtomicBool::new(false);

extern "C" fn stop_signalled(_: c_int) {
    STOP_SIGNALLED.store(true, Ordering::Relaxed);
}

const LOG: Option<RawFd> = Some(slot::LOG);
const REQUEST_TIMEOUT_US: u64 = 500_000;
/// How long a candidate may take to honor SIGTERM before SIGKILL.
const TERMINATE_GRACE_US: u64 = 1_000_000;
const IDLE_POLL_MS: c_int = 250;
/// While the daemon answers for itself, its exit normally closes the channel
/// at once. This interval only bounds the wait if a descendant kept it open.
const PARENT_POLL_MS: c_int = 1_000;
/// While an exit is expected: after a Stop, or once the candidate has closed
/// its end of the handoff channel, which precedes its becoming reapable.
const EXITING_POLL_MS: c_int = 10;
const EXITING_WINDOW_US: u64 = 1_000_000;

const LAUNCHING: &[u8] = b"launching process";
const RESTARTING: &[u8] = b"restarting in place";
const STOPPING: &[u8] = b"stopping launch";
const KILLING: &[u8] = b"stopping launch; kill sent, awaiting exit";
const CATALOG_OWNED: &[u8] =
    b"stop refused: candidate owns the project catalog without lifecycle control";

/// What the control endpoint's path named when a listener last took it.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Endpoint {
    device: libc::dev_t,
    inode: libc::ino_t,
    changed: libc::time_t,
    changed_ns: libc::c_long,
}

impl Endpoint {
    /// `None` if the path names nothing that can be inspected.
    pub(super) fn at(socket: &CStr) -> Option<Self> {
        // SAFETY: the path is a valid C string and `metadata` a valid buffer.
        unsafe {
            let mut metadata: libc::stat = std::mem::zeroed();
            (libc::lstat(socket.as_ptr(), &raw mut metadata) == 0).then_some(Self {
                device: metadata.st_dev,
                inode: metadata.st_ino,
                changed: metadata.st_ctime,
                changed_ns: metadata.st_ctime_nsec,
            })
        }
    }
}

/// Owned C strings with the null-terminated pointer array `execve` expects.
pub(super) struct Strings {
    #[allow(dead_code)] // Keeps the pointed-to strings alive.
    owned: Vec<CString>,
    pointers: Vec<*const c_char>,
}

impl Strings {
    pub(super) fn new(owned: Vec<CString>) -> Self {
        let pointers = owned
            .iter()
            .map(|string| string.as_ptr())
            .chain(std::iter::once(std::ptr::null()))
            .collect();
        Self { owned, pointers }
    }

    const fn as_ptr(&self) -> *const *const c_char {
        self.pointers.as_ptr()
    }
}

/// Everything the supervisor and candidate need, prepared before the fork.
pub(super) struct Plan {
    // The launcher's descriptors. Each is numbered at or above
    // `slot::FIRST_UNOWNED`, so moving one into its slot cannot overwrite
    // another that has yet to be moved.
    pub lease: OwnedFd,
    pub daemon_handoff: OwnedFd,
    pub listener: OwnedFd,
    pub handoff: OwnedFd,
    pub log: OwnedFd,
    #[cfg(test)]
    pub exec_gate: Option<OwnedFd>,
    /// No descriptor of the launcher is numbered at or above this.
    pub descriptor_limit: RawFd,

    pub executable: CString,
    pub arguments: Strings,
    pub environment: Strings,

    /// The user allowed to control this launch.
    pub uid: libc::uid_t,
    /// The launch identity: this launch's control instance.
    pub launch: Vec<u8>,
    /// The only Stop this supervisor honors: `stop <launch>`.
    pub stop_request: Vec<u8>,
    /// Status JSON from the instance up to the opening quote of the stage.
    pub status_identity: Vec<u8>,
    /// Status JSON from the log path to the closing newline.
    pub status_log: Vec<u8>,
    /// The control endpoint. Removed once the candidate has been reaped.
    pub socket: CString,
    /// The launcher's listener, as bound at `socket`.
    pub endpoint: Option<Endpoint>,
    /// Where a fresh listener is bound before it replaces `socket` by rename,
    /// so the endpoint never lacks a listener.
    pub next_socket: CString,
    pub next_address: libc::sockaddr_un,
    pub next_address_len: libc::socklen_t,
    /// The legacy project catalog lock, which an older daemon takes without
    /// ever announcing lifecycle control.
    pub catalog_lock: CString,
}

/// Become the launch supervisor.
///
/// # Safety
/// Call only in a freshly forked child. This closes every descriptor the
/// process does not own under `plan` and never returns.
pub(super) unsafe fn run(plan: &Plan) -> ! {
    // A session of our own: the launcher's terminal, job control and exit no
    // longer reach this process.
    // SAFETY: setsid has no preconditions.
    unsafe { libc::setsid() };
    standardize_signals();
    if !adopt_descriptors(plan) {
        exit_now(exit::FAILED);
    }
    Record::note(b"launch.supervisor", b"entered")
        .text(b"launch", &plan.launch)
        .write(LOG);

    Record::start(b"launch.candidate_fork")
        .text(b"launch", &plan.launch)
        .write(LOG);
    let started_us = monotonic_us();
    // SAFETY: this process is single-threaded; the child only execs.
    let candidate = unsafe { libc::fork() };
    if candidate == 0 {
        exec_candidate(plan);
    }
    Record::finish(b"launch.candidate_fork", started_us, candidate > 0)
        .text(b"launch", &plan.launch)
        .number(b"candidate", candidate.max(0) as u64)
        .write(LOG);
    if candidate < 0 {
        release(plan, exit::FAILED);
    }
    // Only the candidate keeps its end of the handoff channel, so its exit is
    // visible as end-of-file on ours.
    // SAFETY: these slots are ours and no longer used by this process.
    unsafe {
        libc::close(slot::DAEMON_HANDOFF);
        libc::close(slot::EXEC_GATE);
    }
    Supervision {
        plan,
        candidate,
        authority: Authority::Supervisor,
        endpoint: plan.endpoint,
        catalog: -1,
        stage: LAUNCHING,
        stage_since_us: monotonic_us(),
        stop: Stop::NotRequested,
        handoff_open: true,
        exit_expected_until_us: 0,
    }
    .supervise()
}

/// The candidate: a second fork that becomes the daemon image.
fn exec_candidate(plan: &Plan) -> ! {
    // SAFETY: plain system calls on this process's own state.
    unsafe {
        // The daemon leads its own session, as it always has, and starts from
        // default dispositions rather than the supervisor's.
        libc::setsid();
        for signal in [libc::SIGPIPE, libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
            libc::signal(signal, libc::SIG_DFL);
        }
    }
    // Ownership and the handoff channel are all that cross exec.
    if !(inherit(slot::LEASE) && inherit(slot::DAEMON_HANDOFF)) {
        let errno = errno();
        Record::note(b"launch.candidate_exec", b"failed")
            .text(b"launch", &plan.launch)
            .number(b"errno", errno as u64)
            .write(LOG);
        exit_now(126);
    }
    #[cfg(test)]
    wait_at_exec_gate(plan);
    // Exec has no return to record. Success is the new image's `daemon.entry`
    // under this PID; failure is the `failed` note below.
    Record::note(b"launch.candidate_exec", b"attempt")
        .text(b"launch", &plan.launch)
        .write(LOG);
    // SAFETY: the plan's strings and null-terminated arrays outlive this call.
    unsafe {
        libc::execve(
            plan.executable.as_ptr(),
            plan.arguments.as_ptr(),
            plan.environment.as_ptr(),
        );
    }
    let errno = errno();
    Record::note(b"launch.candidate_exec", b"failed")
        .text(b"launch", &plan.launch)
        .number(b"errno", errno as u64)
        .write(LOG);
    exit_now(127)
}

/// Hold a test candidate, alive and not yet exec'd, until its gate opens.
#[cfg(test)]
fn wait_at_exec_gate(plan: &Plan) {
    if plan.exec_gate.is_none() {
        return;
    }
    let mut byte = 0_u8;
    loop {
        // SAFETY: `byte` is valid for one byte.
        let read = unsafe { libc::read(slot::EXEC_GATE, (&raw mut byte).cast(), 1) };
        if read >= 0 || errno() != libc::EINTR {
            break;
        }
    }
}

#[derive(Clone, Copy)]
enum Stop {
    NotRequested,
    Terminating { since_us: u64 },
    Killing,
}

/// Which process answers for the launch.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Authority {
    /// No daemon control endpoint exists: the candidate has not bound one, or
    /// the daemon gave the launch back before replacing its own image. We
    /// answer `control.sock` and may terminate the candidate.
    Supervisor,
    /// The daemon answers for itself. We keep only parenthood: we wait for
    /// its exit, or for it to give the launch back.
    Daemon,
}

struct Supervision<'plan> {
    plan: &'plan Plan,
    /// Our direct child. Not reaped until `reap`, which then exits, so this
    /// PID names the candidate for as long as we can signal it.
    candidate: libc::pid_t,
    authority: Authority,
    /// Our listener's socket, while we answer.
    endpoint: Option<Endpoint>,
    /// A duplicate of the stopped daemon's catalog writer lock, held across
    /// exec so an unannounced legacy replacement cannot start any apps.
    /// This is raised above reserved slots and never inherited by a candidate.
    catalog: RawFd,
    stage: &'static [u8],
    stage_since_us: u64,
    stop: Stop,
    handoff_open: bool,
    /// Check for the candidate's exit at short intervals until then.
    exit_expected_until_us: u64,
}

/// Receive one private handoff byte and at most one catalog descriptor.
/// Every installed descriptor is closed or raised into owned supervisor state,
/// even when ancillary data is malformed or truncated. No allocation or Rust
/// I/O runs in this post-fork process.
fn receive_handoff(plan: &Plan) -> (isize, u8, RawFd, bool) {
    #[repr(C, align(16))]
    struct Ancillary([u8; 256]);
    let mut ancillary = Ancillary([0; 256]);
    let mut byte = 0_u8;
    let mut io = libc::iovec {
        iov_base: (&raw mut byte).cast(),
        iov_len: 1,
    };
    // SAFETY: all message buffers are live and have the lengths below.
    unsafe {
        let mut message: libc::msghdr = std::mem::zeroed();
        message.msg_iov = &raw mut io;
        message.msg_iovlen = 1;
        message.msg_control = ancillary.0.as_mut_ptr().cast();
        message.msg_controllen = ancillary.0.len() as _;
        let read = libc::recvmsg(slot::HANDOFF, &raw mut message, libc::MSG_DONTWAIT);
        if read < 0 {
            return (read, byte, -1, false);
        }
        let mut valid = message.msg_flags & libc::MSG_CTRUNC == 0;
        let mut catalog = -1;
        let mut count = 0;
        let mut header = libc::CMSG_FIRSTHDR(&raw const message);
        while !header.is_null() {
            let length = (*header).cmsg_len as usize;
            let base = libc::CMSG_LEN(0) as usize;
            if length < base {
                valid = false;
                break;
            }
            if (*header).cmsg_level == libc::SOL_SOCKET && (*header).cmsg_type == libc::SCM_RIGHTS {
                let bytes = length - base;
                if !bytes.is_multiple_of(size_of::<RawFd>()) {
                    valid = false;
                }
                let descriptors = libc::CMSG_DATA(header).cast::<RawFd>();
                for index in 0..bytes / size_of::<RawFd>() {
                    let received = std::ptr::read_unaligned(descriptors.add(index));
                    count += 1;
                    if count == 1
                        && byte == handoff::RETURN_WITH_CATALOG
                        && valid_catalog_descriptor(plan, received)
                    {
                        catalog = libc::fcntl(received, libc::F_DUPFD_CLOEXEC, slot::FIRST_UNOWNED);
                        valid &= catalog >= 0;
                    } else {
                        valid = false;
                    }
                    libc::close(received);
                }
            } else {
                valid = false;
            }
            header = libc::CMSG_NXTHDR(&raw const message, header);
        }
        valid &= read == 1
            && match byte {
                handoff::RETURN_WITH_CATALOG => count == 1 && catalog >= 0,
                handoff::ANNOUNCE | handoff::RETURN => count == 0,
                _ => false,
            };
        if !valid && catalog >= 0 {
            libc::close(catalog);
            catalog = -1;
        }
        (read, byte, catalog, valid)
    }
}

/// The descriptor must name this launch's ordinary catalog writer lock. Taking
/// its exclusive lock is nonblocking and either retains the transferred open
/// description or refuses a foreign owner. Only a trusted stopped daemon sends
/// this private message; it is not an authority derived from a PID or pathname.
fn valid_catalog_descriptor(plan: &Plan, descriptor: RawFd) -> bool {
    // SAFETY: plain system calls with valid stat buffers and a prepared path.
    unsafe {
        let mut actual: libc::stat = std::mem::zeroed();
        let mut expected: libc::stat = std::mem::zeroed();
        libc::fstat(descriptor, &raw mut actual) == 0
            && libc::lstat(plan.catalog_lock.as_ptr(), &raw mut expected) == 0
            && actual.st_mode & libc::S_IFMT == libc::S_IFREG
            && expected.st_mode & libc::S_IFMT == libc::S_IFREG
            && actual.st_uid == plan.uid
            && actual.st_dev == expected.st_dev
            && actual.st_ino == expected.st_ino
            && libc::flock(descriptor, libc::LOCK_EX | libc::LOCK_NB) == 0
    }
}

impl Supervision<'_> {
    fn supervise(mut self) -> ! {
        loop {
            self.hear_signal();
            self.hear_daemon();
            self.reap();
            self.yield_if_displaced();
            self.escalate();
            self.detach_from_unreachable_daemon();
            self.wait();
        }
    }

    /// A terminating signal to the owner of a launch is a Stop of that launch,
    /// so that ownership never lapses by leaving the candidate behind. While
    /// the daemon answers for itself there is nothing here to stop.
    fn hear_signal(&mut self) {
        if STOP_SIGNALLED.swap(false, Ordering::Relaxed) && self.authority == Authority::Supervisor
        {
            Record::note(b"launch.stop", b"signalled")
                .text(b"launch", &self.plan.launch)
                .write(LOG);
            self.begin_stop();
        }
    }

    fn hear_daemon(&mut self) {
        if !self.handoff_open {
            return;
        }
        let (read, byte, catalog, valid) = receive_handoff(self.plan);
        if read == 0 {
            // The candidate closed its end or is exiting; `reap` decides which.
            self.handoff_open = false;
            self.exit_expected_until_us = monotonic_us().saturating_add(EXITING_WINDOW_US);
        }
        if read != 1 {
            return;
        }
        let deadline_us = monotonic_us().saturating_add(REQUEST_TIMEOUT_US);
        if !valid {
            send(slot::HANDOFF, handoff::REFUSED, deadline_us);
            return;
        }
        match byte {
            handoff::ANNOUNCE => self.release_to_daemon(deadline_us),
            handoff::RETURN | handoff::RETURN_WITH_CATALOG => self.take_back(deadline_us, catalog),
            _ => {}
        }
    }

    /// The daemon's own endpoint has replaced ours and is answering. Give up
    /// the authority to signal before saying so; a Stop accepted earlier wins
    /// instead, and the daemon is told to exit.
    fn release_to_daemon(&mut self, deadline_us: u64) {
        if !matches!(self.stop, Stop::NotRequested) {
            send(slot::HANDOFF, handoff::STOPPED, deadline_us);
            return;
        }
        self.relinquish(b"released");
        if self.catalog >= 0 {
            // Termination authority is gone before the catalog becomes
            // acquirable. The successor is still waiting for our answer.
            unsafe { libc::close(self.catalog) };
            self.catalog = -1;
        }
        send(slot::HANDOFF, handoff::RELEASED, deadline_us);
    }

    /// Our authority lasts only while the endpoint is the socket we bound. An
    /// image that replaced it without announcing itself, as an older build
    /// does, has taken control all the same; so has anything we cannot see.
    /// This alone does not release a retained catalog: an old image may answer
    /// Stop but must not start apps before an explicit compatible handoff.
    fn yield_if_displaced(&mut self) {
        if self.authority == Authority::Supervisor
            && Endpoint::at(&self.plan.socket) != self.endpoint
        {
            self.relinquish(b"displaced");
        }
    }

    fn relinquish(&mut self, event: &[u8]) {
        if self.authority == Authority::Daemon {
            return;
        }
        self.authority = Authority::Daemon;
        // Our listener lost its name when the daemon's replaced it.
        // SAFETY: the slot is ours and no longer used.
        unsafe { libc::close(slot::LISTENER) };
        Record::note(b"launch.handoff", event)
            .text(b"launch", &self.plan.launch)
            .number(b"candidate", self.candidate as u64)
            .write(LOG);
    }

    /// The daemon has stopped its services and is about to replace its own
    /// image, which closes its endpoint. Answer for the launch again first.
    fn take_back(&mut self, deadline_us: u64, catalog: RawFd) {
        // A plain return cannot justify raw termination while any catalog
        // owner may start apps. Nor may a repeated return replace retained
        // ownership without a new daemon handoff.
        if self.authority != Authority::Daemon
            || self.catalog >= 0
            || (catalog < 0 && catalog_owned(&self.plan.catalog_lock))
            || !retake_endpoint(self.plan)
        {
            if catalog >= 0 {
                unsafe { libc::close(catalog) };
            }
            send(slot::HANDOFF, handoff::REFUSED, deadline_us);
            return;
        }
        self.catalog = catalog;
        self.authority = Authority::Supervisor;
        self.endpoint = Endpoint::at(&self.plan.socket);
        self.stage = RESTARTING;
        self.stage_since_us = monotonic_us();
        Record::note(b"launch.handoff", b"returned")
            .text(b"launch", &self.plan.launch)
            .number(b"candidate", self.candidate as u64)
            .write(LOG);
        send(slot::HANDOFF, handoff::RETURNED, deadline_us);
    }

    /// End with the candidate: reaping it is what ends this launch's ownership.
    fn reap(&self) {
        let mut status: c_int = 0;
        // SAFETY: `status` is valid; the candidate is our unreaped child.
        let reaped = unsafe { libc::waitpid(self.candidate, &raw mut status, libc::WNOHANG) };
        if reaped == 0 || (reaped < 0 && errno() == libc::EINTR) {
            return;
        }
        let event: &[u8] = if reaped > 0 { b"reaped" } else { b"lost" };
        let record = Record::note(b"launch.candidate", event)
            .text(b"launch", &self.plan.launch)
            .number(b"candidate", self.candidate as u64);
        let signal = status & 0x7f;
        let record = if reaped < 0 {
            record
        } else if signal == 0 {
            record.number(b"exit", ((status >> 8) & 0xff) as u64)
        } else {
            record.number(b"signal", signal as u64)
        };
        record.write(LOG);
        release(
            self.plan,
            if reaped < 0 {
                exit::FAILED
            } else if matches!(self.stop, Stop::NotRequested) {
                exit::EXITED
            } else {
                exit::STOPPED
            },
        )
    }

    /// Follow an unanswered SIGTERM with SIGKILL. Exit is still only reported
    /// by `reap`: a process the kernel cannot yet deliver the signal to stays
    /// owned, and visibly stopping, until it is gone.
    fn escalate(&mut self) {
        let Stop::Terminating { since_us } = self.stop else {
            return;
        };
        if self.authority == Authority::Daemon
            || monotonic_us().saturating_sub(since_us) < TERMINATE_GRACE_US
        {
            return;
        }
        // SAFETY: the candidate is our unreaped child, so the PID is exact.
        unsafe { libc::kill(self.candidate, libc::SIGKILL) };
        self.stop = Stop::Killing;
        self.enter(KILLING);
        Record::note(b"launch.stop", b"sigkill")
            .text(b"launch", &self.plan.launch)
            .number(b"candidate", self.candidate as u64)
            .write(LOG);
    }

    /// A daemon that closed the channel while it lives on can never give the
    /// launch back, and we hold no authority over it. Nothing is left to do.
    fn detach_from_unreachable_daemon(&self) {
        if self.authority == Authority::Daemon
            && !self.handoff_open
            && monotonic_us() >= self.exit_expected_until_us
        {
            Record::note(b"launch.supervisor", b"detached")
                .text(b"launch", &self.plan.launch)
                .number(b"candidate", self.candidate as u64)
                .write(LOG);
            exit_now(exit::DAEMON_IN_CONTROL);
        }
    }

    /// Wait for a control client, the daemon, a signal or the next check.
    fn wait(&mut self) {
        let answering = self.authority == Authority::Supervisor;
        let mut waits = [
            libc::pollfd {
                fd: if answering { slot::LISTENER } else { -1 },
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: if self.handoff_open { slot::HANDOFF } else { -1 },
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let exit_expected = !matches!(self.stop, Stop::NotRequested)
            || monotonic_us() < self.exit_expected_until_us;
        let timeout_ms = if exit_expected {
            EXITING_POLL_MS
        } else if answering || !self.handoff_open {
            IDLE_POLL_MS
        } else {
            PARENT_POLL_MS
        };
        // SAFETY: `waits` is valid for its two entries.
        let ready = unsafe { libc::poll(waits.as_mut_ptr(), 2, timeout_ms) };
        let [listener, _] = waits;
        if ready <= 0 || listener.revents & libc::POLLIN == 0 {
            return;
        }
        // SAFETY: plain system calls on descriptors this process owns.
        unsafe {
            let client = libc::accept(slot::LISTENER, std::ptr::null_mut(), std::ptr::null_mut());
            if client < 0 {
                return;
            }
            nonblocking(client);
            self.answer(client);
            libc::close(client);
        }
    }

    /// The daemon's own control protocol, for the same user, for this launch.
    fn answer(&mut self, client: RawFd) {
        let deadline_us = monotonic_us().saturating_add(REQUEST_TIMEOUT_US);
        let trusted = peer_uid(client).is_some_and(|uid| uid == self.plan.uid || uid == 0);
        if !trusted {
            return;
        }
        let mut buffer = [0_u8; 128];
        let request = read_request(client, &mut buffer, deadline_us);
        if request == self.plan.stop_request.as_slice() {
            self.begin_stop();
            if self.authority == Authority::Daemon {
                // The daemon took over meanwhile and answers the retry itself.
                return;
            }
        } else if request != b"status" {
            return;
        }
        self.report(client, deadline_us);
    }

    fn begin_stop(&mut self) {
        if !matches!(self.stop, Stop::NotRequested) {
            return;
        }
        // A daemon that announced control while this request was in flight
        // answers it itself, under the same launch identity.
        self.hear_daemon();
        self.yield_if_displaced();
        if self.authority == Authority::Daemon {
            return;
        }
        // An older daemon takes the catalog, and may start services, without
        // announcing control. Terminating it here would orphan them.
        if self.catalog < 0 && catalog_owned(&self.plan.catalog_lock) {
            if self.stage != CATALOG_OWNED {
                Record::note(b"launch.stop", b"refused")
                    .text(b"launch", &self.plan.launch)
                    .write(LOG);
            }
            self.enter(CATALOG_OWNED);
            return;
        }
        // SAFETY: the candidate is our unreaped child, so the PID is exact.
        unsafe { libc::kill(self.candidate, libc::SIGTERM) };
        self.stop = Stop::Terminating {
            since_us: monotonic_us(),
        };
        self.enter(STOPPING);
        Record::note(b"launch.stop", b"sigterm")
            .text(b"launch", &self.plan.launch)
            .number(b"candidate", self.candidate as u64)
            .write(LOG);
    }

    fn enter(&mut self, stage: &'static [u8]) {
        if self.stage != stage {
            self.stage = stage;
            self.stage_since_us = monotonic_us();
        }
    }

    /// A `daemon::Status`, naming both the candidate and this supervisor.
    fn report(&self, client: RawFd, deadline_us: u64) {
        let stopping: &[u8] = if matches!(self.stop, Stop::NotRequested) {
            b"false"
        } else {
            b"true"
        };
        let mut head = Line::<512>::new();
        head.push(b"{\"pid\":");
        head.push_number(self.candidate as u64);
        head.push(b",\"supervisor\":");
        // SAFETY: getpid has no preconditions.
        head.push_number(unsafe { libc::getpid() } as u64);
        head.push(&self.plan.status_identity);
        head.push(self.stage);
        head.push(b"\",\"stage_elapsed_ms\":");
        head.push_number(monotonic_us().saturating_sub(self.stage_since_us) / 1_000);
        head.push(b",\"ready\":false,\"stopping\":");
        head.push(stopping);
        if send(client, head.as_bytes(), deadline_us) {
            send(client, &self.plan.status_log, deadline_us);
        }
    }
}

/// Bind a fresh listener and move it over the control endpoint by rename, so
/// that clients always find one listener or the other.
fn retake_endpoint(plan: &Plan) -> bool {
    // SAFETY: plain system calls on a new descriptor and prepared C strings;
    // the address is valid for the length passed.
    unsafe {
        let listener = libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0);
        if listener < 0 {
            return false;
        }
        libc::unlink(plan.next_socket.as_ptr());
        let bound = libc::bind(
            listener,
            (&raw const plan.next_address).cast(),
            plan.next_address_len,
        ) == 0
            && libc::chmod(plan.next_socket.as_ptr(), 0o600) == 0
            && libc::listen(listener, 16) == 0
            && nonblocking(listener)
            && libc::rename(plan.next_socket.as_ptr(), plan.socket.as_ptr()) == 0;
        let placed = bound && (listener == slot::LISTENER || place(listener, slot::LISTENER));
        if listener != slot::LISTENER {
            libc::close(listener);
        }
        placed
    }
}

fn nonblocking(descriptor: RawFd) -> bool {
    // SAFETY: fcntl accepts any descriptor number.
    unsafe {
        let flags = libc::fcntl(descriptor, libc::F_GETFL);
        flags >= 0 && libc::fcntl(descriptor, libc::F_SETFL, flags | libc::O_NONBLOCK) == 0
    }
}

/// The candidate is gone: retire this launch's endpoint.
fn release(plan: &Plan, status: c_int) -> ! {
    // We still hold the lease, so no other launch can have bound this path:
    // it names our own socket or the dead daemon's.
    // SAFETY: the path is a valid C string.
    unsafe { libc::unlink(plan.socket.as_ptr()) };
    exit_now(status)
}

fn exit_now(status: c_int) -> ! {
    // SAFETY: _exit never returns and runs none of the launcher's exit hooks.
    unsafe { libc::_exit(status) }
}

fn errno() -> c_int {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

/// Start from default dispositions and an empty mask rather than the
/// launcher's handlers, which refer to launcher state this process closed.
fn standardize_signals() {
    // SAFETY: signal, sigemptyset and sigprocmask are async-signal-safe;
    // numbers that name no signal are rejected.
    unsafe {
        for signal in 1..=64 {
            libc::signal(signal, libc::SIG_DFL);
        }
        // A control client that disconnects must not end the supervisor.
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
        let stop = stop_signalled as extern "C" fn(c_int) as libc::sighandler_t;
        libc::signal(libc::SIGTERM, stop);
        libc::signal(libc::SIGINT, stop);
        libc::signal(libc::SIGHUP, stop);
        let mut none: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&raw mut none);
        libc::sigprocmask(libc::SIG_SETMASK, &raw const none, std::ptr::null_mut());
    }
}

/// Keep only what this launch owns: standard streams on the launch log, the
/// planned descriptors in their slots, and nothing else of the launcher's.
fn adopt_descriptors(plan: &Plan) -> bool {
    // SAFETY: plain system calls; standard streams are replaced, not read.
    unsafe {
        let null = libc::open(c"/dev/null".as_ptr(), libc::O_RDWR);
        if null >= 0 {
            libc::dup2(null, libc::STDIN_FILENO);
            if null > libc::STDERR_FILENO {
                libc::close(null);
            }
        }
    }
    let placed = place(plan.lease.as_raw_fd(), slot::LEASE)
        && place(plan.daemon_handoff.as_raw_fd(), slot::DAEMON_HANDOFF)
        && place(plan.listener.as_raw_fd(), slot::LISTENER)
        && place(plan.handoff.as_raw_fd(), slot::HANDOFF)
        && place(plan.log.as_raw_fd(), slot::LOG);
    if !placed {
        return false;
    }
    #[cfg(test)]
    let gated = plan
        .exec_gate
        .as_ref()
        .is_some_and(|gate| place(gate.as_raw_fd(), slot::EXEC_GATE));
    #[cfg(not(test))]
    let gated = false;
    // SAFETY: plain system calls on this process's own descriptors.
    unsafe {
        if !gated {
            libc::close(slot::EXEC_GATE);
        }
        libc::dup2(slot::LOG, libc::STDOUT_FILENO);
        libc::dup2(slot::LOG, libc::STDERR_FILENO);
    }
    nonblocking(slot::HANDOFF);
    close_unowned(plan.descriptor_limit);
    true
}

/// Move a launcher descriptor into its slot, closed again on any exec.
fn place(source: RawFd, slot: RawFd) -> bool {
    // SAFETY: dup2 and fcntl accept any descriptor numbers.
    unsafe {
        libc::dup2(source, slot) == slot && libc::fcntl(slot, libc::F_SETFD, libc::FD_CLOEXEC) == 0
    }
}

/// Let a slot cross the candidate's exec.
fn inherit(slot: RawFd) -> bool {
    // SAFETY: fcntl accepts any descriptor number.
    unsafe { libc::fcntl(slot, libc::F_SETFD, 0) == 0 }
}

fn close_unowned(limit: RawFd) {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: close_range takes three integers and touches no memory.
        let closed = unsafe {
            libc::syscall(
                libc::SYS_close_range,
                slot::FIRST_UNOWNED as libc::c_uint,
                libc::c_uint::MAX,
                0_u32,
            )
        };
        if closed == 0 {
            return;
        }
    }
    for descriptor in slot::FIRST_UNOWNED..limit {
        // SAFETY: closing a number that names no descriptor is harmless.
        unsafe { libc::close(descriptor) };
    }
}

#[cfg(target_os = "macos")]
fn peer_uid(client: RawFd) -> Option<libc::uid_t> {
    let mut uid = 0;
    let mut gid = 0;
    // SAFETY: both out-parameters are valid.
    (unsafe { libc::getpeereid(client, &raw mut uid, &raw mut gid) } == 0).then_some(uid)
}

#[cfg(target_os = "linux")]
fn peer_uid(client: RawFd) -> Option<libc::uid_t> {
    let mut peer = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut length = size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: `peer` is valid for `length` bytes.
    let known = unsafe {
        libc::getsockopt(
            client,
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut peer).cast(),
            &raw mut length,
        )
    } == 0;
    known.then_some(peer.uid)
}

/// Whether some process holds the legacy project catalog lock. Anything short
/// of a lock we could take ourselves counts as owned.
fn catalog_owned(lock: &CStr) -> bool {
    // SAFETY: the path is a valid C string; the probe lock is released before
    // the descriptor is closed.
    unsafe {
        let descriptor = libc::open(
            lock.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        );
        if descriptor < 0 {
            return errno() != libc::ENOENT;
        }
        let free = libc::flock(descriptor, libc::LOCK_SH | libc::LOCK_NB) == 0;
        if free {
            libc::flock(descriptor, libc::LOCK_UN);
        }
        libc::close(descriptor);
        !free
    }
}

/// After a failed read or write: retry at once, wait for readiness, or stop.
fn retry(descriptor: RawFd, events: libc::c_short, deadline_us: u64) -> bool {
    match errno() {
        libc::EINTR => true,
        libc::EAGAIN => wait_until(descriptor, events, deadline_us),
        _ => false,
    }
}

fn wait_until(descriptor: RawFd, events: libc::c_short, deadline_us: u64) -> bool {
    loop {
        let remaining_us = deadline_us.saturating_sub(monotonic_us());
        if remaining_us == 0 {
            return false;
        }
        let mut wait = libc::pollfd {
            fd: descriptor,
            events,
            revents: 0,
        };
        let timeout_ms = (remaining_us / 1_000).clamp(1, 1_000) as c_int;
        // SAFETY: `wait` is valid for one entry.
        let ready = unsafe { libc::poll(&raw mut wait, 1, timeout_ms) };
        if ready > 0 {
            return true;
        }
        if ready < 0 && errno() != libc::EINTR {
            return false;
        }
    }
}

/// One request line, without its surrounding whitespace.
fn read_request(client: RawFd, buffer: &mut [u8], deadline_us: u64) -> &[u8] {
    let mut len = 0_usize;
    while let Some(free) = buffer.get_mut(len..).filter(|free| !free.is_empty()) {
        // SAFETY: `free` is valid for `free.len()` bytes.
        let read = unsafe { libc::read(client, free.as_mut_ptr().cast(), free.len()) };
        if read > 0 {
            len = len.saturating_add(read as usize);
            if buffer.get(..len).is_some_and(|seen| seen.contains(&b'\n')) {
                break;
            }
        } else if read == 0 || !retry(client, libc::POLLIN, deadline_us) {
            break;
        }
    }
    buffer.get(..len).unwrap_or(&[]).trim_ascii()
}

fn send(descriptor: RawFd, mut bytes: &[u8], deadline_us: u64) -> bool {
    while !bytes.is_empty() {
        // SAFETY: `bytes` is valid for `bytes.len()` bytes.
        let written = unsafe { libc::write(descriptor, bytes.as_ptr().cast(), bytes.len()) };
        if written > 0 {
            bytes = bytes.get(written as usize..).unwrap_or(&[]);
        } else if written == 0 || !retry(descriptor, libc::POLLOUT, deadline_us) {
            return false;
        }
    }
    true
}
