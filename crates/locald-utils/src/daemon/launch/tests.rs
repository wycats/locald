//! Launch ownership exercised with living, disposable processes.
//!
//! Every candidate here is a real process that stays alive until it is
//! stopped, and ends by itself after two minutes if a test is interrupted.
//! Each test owns a private data directory, reaches its processes only through
//! that directory's lifecycle control, and keeps an unrelated sentinel process
//! to show that nothing else was signalled. The only PID a test signals is
//! its own unreaped child: the supervisor it forked.
#![allow(clippy::disallowed_methods, unsafe_code)]

use super::super::{
    Control, Observation, Status, assert_released, directory, legacy_catalog_owned, lock, observe,
    request, stop,
};
use super::*;
use std::ffi::CString;
use std::io::Write;
use std::os::fd::AsFd;
use std::os::unix::fs::PermissionsExt;
use std::process::{Child, Command, Stdio};

/// The external bound on every wait in these tests.
const BOUND: Duration = Duration::from_secs(10);
/// Long enough for a signal or an exec to have taken visible effect.
const SETTLE: Duration = Duration::from_millis(300);

const DAEMON_FIXTURE: &str = "LOCALD_TEST_DAEMON_FIXTURE";
const RESTARTED: &str = "LOCALD_TEST_DAEMON_RESTARTED";
const LEGACY_FIXTURE: &str = "LOCALD_TEST_LEGACY_FIXTURE";
const LAUNCHER_FIXTURE: &str = "LOCALD_TEST_LAUNCHER_FIXTURE";
const LAUNCHER_CANDIDATE: &str = "LOCALD_TEST_LAUNCHER_CANDIDATE";

fn uid() -> u32 {
    nix::unistd::geteuid().as_raw()
}

fn eventually<T>(what: &str, mut probe: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + BOUND;
    loop {
        if let Some(found) = probe() {
            return found;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn status(data: &Path) -> Option<Status> {
    request(&directory(data), uid(), "status").ok()
}

fn outcome(attempt: &mut Launch) -> LaunchOutcome {
    eventually("the supervisor to give up ownership", || {
        attempt.try_outcome().unwrap()
    })
}

fn log_of(attempt: &Launch) -> String {
    std::fs::read_to_string(attempt.log()).unwrap()
}

/// Whether one launch record carries the operation and every given field.
fn recorded(log: &str, operation: &str, fields: &[&str]) -> bool {
    log.lines().any(|line| {
        let line = format!("{line} ");
        line.starts_with("locald_startup ")
            && line.contains(&format!(" operation={operation} "))
            && fields
                .iter()
                .all(|field| line.contains(&format!(" {field} ")))
    })
}

/// Whether the supervisor recorded reaping `candidate` with this ending.
fn reaped(log: &str, candidate: u32, ending: &str) -> bool {
    recorded(
        log,
        "launch.candidate",
        &["event=reaped", &format!("candidate={candidate}"), ending],
    )
}

fn pipe() -> (OwnedFd, OwnedFd) {
    let mut ends = [-1; 2];
    assert_eq!(unsafe { libc::pipe(ends.as_mut_ptr()) }, 0);
    let [read, write] = ends.map(|end| unsafe { OwnedFd::from_raw_fd(end) });
    (raised(&read).unwrap(), raised(&write).unwrap())
}

/// Spawn through the barrier that also guards fixture writes, so no child of
/// this module can hold a script open for writing while another execs it.
fn spawn(command: &mut Command) -> Child {
    ProcessSpawnBarrier::global()
        .spawn_std_command(command)
        .unwrap()
}

/// A live process no launch owns. It must survive everything a test does.
struct Sentinel(Child);

impl Sentinel {
    fn start() -> Self {
        Self(spawn(
            Command::new("/bin/sleep")
                .arg("120")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null()),
        ))
    }

    fn assert_alive(&mut self) {
        assert!(
            self.0.try_wait().unwrap().is_none(),
            "an unrelated process was terminated"
        );
    }
}

impl Drop for Sentinel {
    fn drop(&mut self) {
        drop(self.0.kill());
        drop(self.0.wait());
    }
}

/// A private data directory and the candidates launched against it.
struct Fixture {
    root: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        Self {
            root: tempfile::tempdir().unwrap(),
        }
    }

    fn data(&self) -> PathBuf {
        self.root.path().join("data")
    }

    fn path(&self, name: &str) -> PathBuf {
        self.root.path().join(name)
    }

    /// The PID a candidate script reported before becoming `sleep`.
    fn candidate(&self) -> Option<u32> {
        std::fs::read_to_string(self.path("candidate.pid"))
            .ok()?
            .trim()
            .parse()
            .ok()
    }

    fn script(&self, name: &str, body: &str) -> PathBuf {
        let path = self.path(name);
        let writing = ProcessSpawnBarrier::global()
            .enter_descriptor_acquisition_before(Instant::now() + BOUND)
            .unwrap();
        std::fs::write(&path, body).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        drop(writing);
        path
    }

    /// Enters and then never reaches daemon control. One process throughout:
    /// the shell reports its PID and becomes `sleep`.
    fn stalled(&self) -> PathBuf {
        self.script(
            "stalled",
            &format!(
                "#!/bin/sh\necho $$ > '{}'\nexec /bin/sleep 120\n",
                self.path("candidate.pid").display()
            ),
        )
    }

    /// As `stalled`, but ignores SIGTERM across its exec.
    fn term_resistant(&self) -> PathBuf {
        self.script(
            "term-resistant",
            &format!(
                "#!/bin/sh\ntrap '' TERM\necho $$ > '{}'\nexec /bin/sleep 120\n",
                self.path("candidate.pid").display()
            ),
        )
    }

    /// Becomes this test binary running one of the fixtures below.
    fn fixture(&self, name: &str, variable: &str, preamble: &str) -> PathBuf {
        self.script(
            name,
            &format!(
                "#!/bin/sh\n{preamble}{variable}='{}'\nexport {variable}\nexec '{}' --exact daemon::launch::tests::{name} --nocapture\n",
                self.root.path().display(),
                std::env::current_exe().unwrap().display()
            ),
        )
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        // A failed test must not leave its launch behind. This reaches only
        // the processes behind this directory's own control endpoint.
        drop(stop(&self.data(), uid(), Duration::from_secs(5)));
        drop(std::fs::write(self.path("release"), b""));
    }
}

/// A daemon that enters slowly, takes lifecycle control and waits for Stop.
/// Asked to, it restarts in place; its new image enters only when allowed.
#[test]
fn daemon_fixture() {
    let Some(root) = std::env::var_os(DAEMON_FIXTURE) else {
        return;
    };
    let root = Path::new(&root);
    let deadline = Instant::now() + Duration::from_secs(60);
    let restarted = std::env::var_os(RESTARTED).is_some();
    if restarted {
        std::fs::write(root.join("reentered"), b"").unwrap();
        while !root.join("enter").exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
    } else {
        std::thread::sleep(SETTLE);
    }
    let control = Lease::enter(&root.join("data"))
        .and_then(Control::bind)
        .unwrap();
    let handle = control.handle();
    while !handle.status().stopping && Instant::now() < deadline {
        if root.join("retire-control").exists() {
            control.exec_environment().unwrap();
            control.cancel_exec().unwrap();
            drop(control);
            std::fs::write(root.join("control-retired"), b"").unwrap();
            // A failed exec may tear down the old control before the process
            // exits. The supervisor must still answer and own this process.
            while Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            return;
        }
        if !restarted && root.join("restart").exists() {
            restart_in_place(&control);
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    drop(control);
}

/// A live candidate whose control worker never begins serving requests.
#[test]
fn blocked_control_worker_fixture() {
    let Some(root) = std::env::var_os(DAEMON_FIXTURE) else {
        return;
    };
    unsafe { libc::alarm(120) };
    let root = PathBuf::from(root);
    let lease = Lease::enter(&root.join("data")).unwrap();
    let _control = Control::bind_with_worker(lease, move || {
        std::fs::write(root.join("worker-starting"), b"").unwrap();
        loop {
            std::thread::sleep(Duration::from_secs(1));
        }
    })
    .unwrap();
}

#[test]
fn a_stalled_control_worker_does_not_replace_the_supervisors_endpoint() {
    let fixture = Fixture::new();
    let data = fixture.data();
    let mut sentinel = Sentinel::start();
    let executable = fixture.fixture("blocked_control_worker_fixture", DAEMON_FIXTURE, "");
    let mut attempt = launch(&data, &executable).unwrap().unwrap();
    eventually("the blocked worker", || {
        fixture.path("worker-starting").exists().then_some(())
    });
    // Also cover a timed-out private probe waiting for its worker to retire.
    std::thread::sleep(super::super::CONTROL_TIMEOUT + SETTLE);
    let observed = status(&data).expect("supervisor must still answer");
    assert_eq!(
        observed.supervisor,
        Some(attempt.supervisor().as_raw() as u32)
    );
    assert_eq!(observed.instance, attempt.id());
    assert!(stop(&data, uid(), BOUND).unwrap());
    assert_eq!(outcome(&mut attempt), LaunchOutcome::Stopped);
    assert_released(&data, uid());
    assert!(reaped(&log_of(&attempt), observed.pid, "signal=15"));
    sentinel.assert_alive();
}

#[test]
fn retiring_daemon_control_does_not_unlink_the_supervisors_replacement() {
    let fixture = Fixture::new();
    let data = fixture.data();
    let daemon = fixture.fixture("daemon_fixture", DAEMON_FIXTURE, "");
    let mut attempt = launch(&data, &daemon).unwrap().unwrap();
    eventually("daemon control", || {
        status(&data).filter(|s| s.supervisor.is_none())
    });
    std::fs::write(fixture.path("retire-control"), b"").unwrap();
    eventually("retired control", || {
        fixture.path("control-retired").exists().then_some(())
    });
    let supervisor = eventually("supervisor replacement", || {
        status(&data).filter(|s| s.supervisor.is_some())
    });
    assert_eq!(supervisor.instance, attempt.id());
    assert!(stop(&data, uid(), BOUND).unwrap());
    assert_eq!(outcome(&mut attempt), LaunchOutcome::Stopped);
    assert_released(&data, uid());
}

/// What a daemon does once its services have stopped: give the launch back
/// and replace its own image, keeping its PID, lease and log.
fn restart_in_place(control: &Control) -> ! {
    let mut environment: Vec<CString> = std::env::vars_os()
        .map(|(name, value)| {
            let mut entry = name.into_vec();
            entry.push(b'=');
            entry.extend(value.into_vec());
            CString::new(entry).unwrap()
        })
        .collect();
    for (name, value) in control.exec_environment().unwrap() {
        environment.push(CString::new(format!("{name}={value}")).unwrap());
    }
    environment.push(CString::new(format!("{RESTARTED}=1")).unwrap());
    let arguments: Vec<CString> = std::env::args()
        .map(|argument| CString::new(argument).unwrap())
        .collect();
    let executable = CString::new(std::env::current_exe().unwrap().as_os_str().as_bytes()).unwrap();
    let error = nix::unistd::execve(&executable, &arguments, &environment).unwrap_err();
    panic!("exec failed: {error}");
}

/// An older daemon: it inherits the lease without adopting it, never
/// announces control, and takes the project catalog.
#[test]
fn legacy_fixture() {
    let Some(root) = std::env::var_os(LEGACY_FIXTURE) else {
        return;
    };
    let root = Path::new(&root);
    let catalog = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(root.join("data/catalog.writer.lock"))
        .unwrap();
    assert!(lock(&catalog).unwrap());
    let deadline = Instant::now() + Duration::from_secs(60);
    while !root.join("release").exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// A daemon with a real catalog lock that replaces itself after handing the
/// lock to its supervisor. The replacement either follows the new handoff or
/// acts like a legacy image that tries to acquire the catalog without it.
#[test]
fn catalog_restart_fixture() {
    let Some(root) = std::env::var_os(DAEMON_FIXTURE) else {
        return;
    };
    unsafe { libc::alarm(120) };
    let root = PathBuf::from(root);
    let restarted = std::env::var_os(RESTARTED).is_some();
    if restarted && root.join("legacy").exists() {
        let catalog = OpenOptions::new()
            .read(true)
            .write(true)
            .open(root.join("data/catalog.writer.lock"))
            .unwrap();
        loop {
            if lock(&catalog).unwrap() {
                std::fs::write(root.join("legacy-apps-started"), b"").unwrap();
                loop {
                    std::thread::sleep(Duration::from_secs(1));
                }
            }
            std::fs::write(root.join("legacy-catalog-blocked"), b"").unwrap();
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    let control = Control::bind(Lease::enter(&root.join("data")).unwrap()).unwrap();
    let catalog = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(root.join("data/catalog.writer.lock"))
        .unwrap();
    assert!(
        lock(&catalog).unwrap(),
        "announced daemon can acquire its catalog"
    );
    if restarted {
        std::fs::write(root.join("catalog-resumed"), b"").unwrap();
        while !control.handle().status().stopping {
            std::thread::sleep(Duration::from_millis(10));
        }
        return;
    }
    std::fs::write(root.join("catalog-ready"), b"").unwrap();
    while !root.join("restart").exists() {
        std::thread::sleep(Duration::from_millis(10));
    }
    let guard = ProcessSpawnBarrier::global()
        .enter_descriptor_acquisition_before(Instant::now() + BOUND)
        .unwrap();
    // A forgotten catalog transfer must fail before granting raw authority.
    assert!(control.exec_environment().is_err());
    let transfer = control
        .exec_environment_with_catalog(catalog.as_fd())
        .unwrap();
    assert!(transfer.catalog_retained_by_supervisor);
    let mut environment: Vec<CString> = std::env::vars_os()
        .map(|(name, value)| {
            let mut entry = name.into_vec();
            entry.push(b'=');
            entry.extend(value.into_vec());
            CString::new(entry).unwrap()
        })
        .collect();
    for (name, value) in transfer.markers {
        environment.push(CString::new(format!("{name}={value}")).unwrap());
    }
    environment.push(CString::new(format!("{RESTARTED}=1")).unwrap());
    let arguments: Vec<CString> = std::env::args()
        .map(|argument| CString::new(argument).unwrap())
        .collect();
    let executable = CString::new(std::env::current_exe().unwrap().as_os_str().as_bytes()).unwrap();
    let error = nix::unistd::execve(&executable, &arguments, &environment).unwrap_err();
    drop(guard);
    panic!("catalog restart exec failed: {error}");
}

#[test]
fn an_unannounced_replacement_cannot_start_apps_before_a_supervised_stop() {
    let fixture = Fixture::new();
    let data = fixture.data();
    let mut sentinel = Sentinel::start();
    std::fs::write(fixture.path("legacy"), b"").unwrap();
    let executable = fixture.fixture("catalog_restart_fixture", DAEMON_FIXTURE, "");
    let mut attempt = launch(&data, &executable).unwrap().unwrap();
    eventually("catalog-ready daemon", || {
        fixture.path("catalog-ready").exists().then_some(())
    });
    std::fs::write(fixture.path("restart"), b"").unwrap();
    eventually("legacy image blocked on catalog", || {
        fixture
            .path("legacy-catalog-blocked")
            .exists()
            .then_some(())
    });
    let observed = status(&data).unwrap();
    assert_eq!(observed.instance, attempt.id());
    assert!(observed.supervisor.is_some());
    assert!(legacy_catalog_owned(&data, uid()).unwrap());
    assert!(!fixture.path("legacy-apps-started").exists());
    assert!(stop(&data, uid(), BOUND).unwrap());
    assert_eq!(outcome(&mut attempt), LaunchOutcome::Stopped);
    assert_released(&data, uid());
    assert!(!fixture.path("legacy-apps-started").exists());
    assert!(reaped(&log_of(&attempt), observed.pid, "signal=15"));
    sentinel.assert_alive();
}

#[test]
fn an_announced_replacement_reacquires_the_supervisors_retained_catalog() {
    let fixture = Fixture::new();
    let data = fixture.data();
    let executable = fixture.fixture("catalog_restart_fixture", DAEMON_FIXTURE, "");
    let mut attempt = launch(&data, &executable).unwrap().unwrap();
    eventually("catalog-ready daemon", || {
        fixture.path("catalog-ready").exists().then_some(())
    });
    let original = status(&data).unwrap();
    std::fs::write(fixture.path("restart"), b"").unwrap();
    eventually("successor catalog acquisition", || {
        fixture.path("catalog-resumed").exists().then_some(())
    });
    let successor = status(&data).unwrap();
    assert_eq!(successor.pid, original.pid);
    assert_eq!(successor.instance, original.instance);
    assert!(successor.supervisor.is_none());
    assert!(stop(&data, uid(), BOUND).unwrap());
    assert_eq!(outcome(&mut attempt), LaunchOutcome::Exited);
    assert_released(&data, uid());
}

/// A launcher that gives up at once, like a CLI whose readiness wait failed.
#[test]
fn launcher_fixture() {
    let (Some(root), Some(candidate)) = (
        std::env::var_os(LAUNCHER_FIXTURE),
        std::env::var_os(LAUNCHER_CANDIDATE),
    ) else {
        return;
    };
    launch(&Path::new(&root).join("data"), Path::new(&candidate))
        .unwrap()
        .unwrap();
    std::process::exit(0);
}

#[test]
fn a_candidate_that_never_reaches_daemon_control_is_stopped_reaped_and_replaced() {
    let fixture = Fixture::new();
    let data = fixture.data();
    let mut sentinel = Sentinel::start();

    let mut attempt = launch(&data, &fixture.stalled()).unwrap().unwrap();
    let candidate = eventually("the candidate to enter", || fixture.candidate());
    let observed = eventually("launch control", || status(&data));
    assert_eq!(observed.pid, candidate);
    assert!(
        observed
            .supervisor
            .is_some_and(|supervisor| supervisor != candidate),
        "the supervisor must be named apart from the candidate"
    );
    assert_eq!(observed.instance, attempt.id());
    assert_eq!(observed.stage, "launching process");
    assert!(!observed.ready && !observed.stopping);
    assert_eq!(observed.log.as_deref(), Some(attempt.log()));

    assert!(launch(&data, &fixture.stalled()).unwrap().is_none());
    assert!(Lease::reserve(&data).unwrap().is_none());
    assert!(attempt.try_outcome().unwrap().is_none());

    let stopping = Instant::now();
    assert!(stop(&data, uid(), BOUND).unwrap());
    assert!(stopping.elapsed() < Duration::from_secs(5));
    assert_eq!(outcome(&mut attempt), LaunchOutcome::Stopped);
    assert_released(&data, uid());
    assert!(!directory(&data).join("control.sock").exists());
    let log = log_of(&attempt);
    assert!(recorded(&log, "launch.stop", &["event=sigterm"]));
    assert!(!log.contains("event=sigkill"));
    assert!(reaped(&log, candidate, "signal=15"), "{log}");
    sentinel.assert_alive();

    // Nothing is left to stop, and the released launch can be replaced.
    assert!(!stop(&data, uid(), BOUND).unwrap());
    let mut next = launch(&data, &fixture.stalled()).unwrap().unwrap();
    assert_ne!(next.id(), attempt.id());
    let replacement = eventually("the replacement's control", || status(&data));
    assert_eq!(replacement.instance, next.id());
    assert!(stop(&data, uid(), BOUND).unwrap());
    assert_eq!(outcome(&mut next), LaunchOutcome::Stopped);
    assert_released(&data, uid());
    sentinel.assert_alive();
}

#[test]
fn a_candidate_stalled_before_exec_is_owned_and_stoppable() {
    let fixture = Fixture::new();
    let data = fixture.data();
    let mut sentinel = Sentinel::start();
    let (gate, hold) = pipe();

    let mut prepared = Prepared::reserve(&data, &fixture.stalled())
        .unwrap()
        .unwrap();
    prepared.plan.exec_gate = Some(gate);
    let returning = Instant::now();
    let mut attempt = prepared.start().unwrap();
    assert!(
        returning.elapsed() < Duration::from_secs(2),
        "launch must return without waiting for the candidate's exec"
    );

    // Alive and owned, with control answering, while its image has not run.
    let observed = eventually("launch control", || status(&data));
    assert!(observed.supervisor.is_some());
    std::thread::sleep(SETTLE);
    assert!(fixture.candidate().is_none());
    let log = log_of(&attempt);
    assert!(recorded(
        &log,
        "launch.candidate_fork",
        &[
            "event=return",
            "outcome=ok",
            &format!("candidate={}", observed.pid)
        ]
    ));
    assert!(!log.contains("operation=launch.candidate_exec"));
    assert!(launch(&data, &fixture.stalled()).unwrap().is_none());
    assert!(attempt.try_outcome().unwrap().is_none());

    assert!(stop(&data, uid(), BOUND).unwrap());
    assert_eq!(outcome(&mut attempt), LaunchOutcome::Stopped);
    assert_released(&data, uid());
    let log = log_of(&attempt);
    assert!(reaped(&log, observed.pid, "signal=15"), "{log}");
    assert!(!log.contains("operation=launch.candidate_exec"));
    assert!(fixture.candidate().is_none());
    sentinel.assert_alive();
    drop(hold);

    let mut next = launch(&data, &fixture.stalled()).unwrap().unwrap();
    eventually("the replacement to enter", || fixture.candidate());
    assert!(stop(&data, uid(), BOUND).unwrap());
    assert_eq!(outcome(&mut next), LaunchOutcome::Stopped);
}

#[test]
fn the_owned_process_is_the_candidate_before_and_after_its_exec() {
    let fixture = Fixture::new();
    let data = fixture.data();
    let (gate, hold) = pipe();

    let mut prepared = Prepared::reserve(&data, &fixture.stalled())
        .unwrap()
        .unwrap();
    prepared.plan.exec_gate = Some(gate);
    let mut attempt = prepared.start().unwrap();
    let before = eventually("launch control", || status(&data));
    assert!(fixture.candidate().is_none());

    std::fs::File::from(hold).write_all(b"x").unwrap();
    let entered = eventually("the candidate to enter", || fixture.candidate());
    assert_eq!(entered, before.pid);
    assert!(recorded(
        &log_of(&attempt),
        "launch.candidate_exec",
        &["event=attempt"]
    ));

    assert!(stop(&data, uid(), BOUND).unwrap());
    assert_eq!(outcome(&mut attempt), LaunchOutcome::Stopped);
    assert!(reaped(&log_of(&attempt), entered, "signal=15"));
}

#[test]
fn stop_escalates_to_kill_for_the_owned_candidate_and_stays_owned_meanwhile() {
    let fixture = Fixture::new();
    let data = fixture.data();
    let mut sentinel = Sentinel::start();

    let mut attempt = launch(&data, &fixture.term_resistant()).unwrap().unwrap();
    let candidate = eventually("the candidate to enter", || fixture.candidate());
    // Let the shell install its trap and become `sleep`.
    std::thread::sleep(SETTLE);

    let stopper = {
        let data = data.clone();
        std::thread::spawn(move || stop(&data, uid(), BOUND))
    };
    let stopping = eventually("the accepted Stop", || {
        status(&data).filter(|observed| observed.stopping)
    });
    assert_eq!(stopping.instance, attempt.id());
    assert!(launch(&data, &fixture.stalled()).unwrap().is_none());
    assert!(attempt.try_outcome().unwrap().is_none());

    assert!(stopper.join().unwrap().unwrap());
    assert_eq!(outcome(&mut attempt), LaunchOutcome::Stopped);
    assert_released(&data, uid());
    let log = log_of(&attempt);
    assert!(recorded(&log, "launch.stop", &["event=sigterm"]));
    assert!(recorded(&log, "launch.stop", &["event=sigkill"]));
    assert!(reaped(&log, candidate, "signal=9"), "{log}");
    sentinel.assert_alive();
}

#[test]
fn a_stop_for_an_earlier_launch_does_not_stop_its_successor() {
    let fixture = Fixture::new();
    let data = fixture.data();

    let mut earlier = launch(&data, &fixture.stalled()).unwrap().unwrap();
    eventually("launch control", || status(&data));
    assert!(stop(&data, uid(), BOUND).unwrap());
    assert_eq!(outcome(&mut earlier), LaunchOutcome::Stopped);
    assert_released(&data, uid());
    // It may have been stopped before it reported itself.
    drop(std::fs::remove_file(fixture.path("candidate.pid")));

    let mut successor = launch(&data, &fixture.stalled()).unwrap().unwrap();
    let candidate = eventually("the successor to enter", || fixture.candidate());
    eventually("the successor's control", || status(&data));
    let stale = request(&directory(&data), uid(), &format!("stop {}", earlier.id()));
    assert!(stale.is_err(), "a stale Stop must get no answer");

    std::thread::sleep(SETTLE);
    let observed = status(&data).unwrap();
    assert_eq!(observed.instance, successor.id());
    assert_eq!(observed.pid, candidate);
    assert!(!observed.stopping);
    assert!(successor.try_outcome().unwrap().is_none());
    assert!(!log_of(&successor).contains("operation=launch.stop"));

    assert!(stop(&data, uid(), BOUND).unwrap());
    assert_eq!(outcome(&mut successor), LaunchOutcome::Stopped);
}

#[test]
fn a_launch_outlives_the_launcher_that_gave_up_on_it() {
    let fixture = Fixture::new();
    let data = fixture.data();
    let mut sentinel = Sentinel::start();

    let mut launcher = spawn(
        Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "daemon::launch::tests::launcher_fixture",
                "--nocapture",
            ])
            .env(LAUNCHER_FIXTURE, fixture.root.path())
            .env(LAUNCHER_CANDIDATE, fixture.stalled())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null()),
    );
    let exited = eventually("the launcher to exit", || launcher.try_wait().unwrap());
    assert!(exited.success());

    // The launcher is gone, and with it every handle it held. The launch is
    // still owned, still answers, and can still be stopped by anyone entitled.
    let candidate = eventually("the candidate to enter", || fixture.candidate());
    let observed = eventually("launch control", || status(&data));
    assert_eq!(observed.pid, candidate);
    assert!(observed.supervisor.is_some());
    assert!(launch(&data, &fixture.stalled()).unwrap().is_none());

    assert!(stop(&data, uid(), BOUND).unwrap());
    assert_released(&data, uid());
    let log = std::fs::read_to_string(observed.log.unwrap()).unwrap();
    assert!(reaped(&log, candidate, "signal=15"), "{log}");
    sentinel.assert_alive();

    let mut next = launch(&data, &fixture.stalled()).unwrap().unwrap();
    eventually("the replacement's control", || status(&data));
    assert!(stop(&data, uid(), BOUND).unwrap());
    assert_eq!(outcome(&mut next), LaunchOutcome::Stopped);
}

#[test]
fn only_one_of_two_simultaneous_launchers_owns_the_launch() {
    let fixture = Fixture::new();
    let data = fixture.data();
    let candidate = fixture.stalled();
    let together = std::sync::Barrier::new(2);

    let mut attempts: Vec<Launch> = std::thread::scope(|scope| {
        let launchers = [(); 2].map(|()| {
            scope.spawn(|| {
                together.wait();
                launch(&data, &candidate).unwrap()
            })
        });
        launchers
            .into_iter()
            .filter_map(|launcher| launcher.join().unwrap())
            .collect()
    });
    assert_eq!(attempts.len(), 1);
    let observed = eventually("launch control", || status(&data));
    assert_eq!(observed.instance, attempts[0].id());

    assert!(stop(&data, uid(), BOUND).unwrap());
    assert_eq!(outcome(&mut attempts[0]), LaunchOutcome::Stopped);
    assert_released(&data, uid());
}

#[test]
fn the_daemon_takes_over_the_launch_under_the_same_identity() {
    let fixture = Fixture::new();
    let data = fixture.data();
    let daemon = fixture.fixture("daemon_fixture", DAEMON_FIXTURE, "");

    let mut attempt = launch(&data, &daemon).unwrap().unwrap();
    let supervised = eventually("launch control", || status(&data));
    assert!(supervised.supervisor.is_some());
    assert_eq!(supervised.instance, attempt.id());

    let controlling = eventually("daemon control", || {
        status(&data).filter(|observed| observed.supervisor.is_none())
    });
    assert_eq!(controlling.instance, attempt.id());
    assert_eq!(controlling.pid, supervised.pid);
    assert_eq!(controlling.log.as_deref(), Some(attempt.log()));
    assert!(launch(&data, &daemon).unwrap().is_none());

    // The supervisor stays, as the daemon's parent, with nothing to stop: a
    // terminating signal to it no longer reaches the daemon.
    nix::sys::signal::kill(attempt.supervisor(), nix::sys::signal::Signal::SIGTERM).unwrap();
    std::thread::sleep(SETTLE);
    assert!(attempt.try_outcome().unwrap().is_none());
    let undisturbed = status(&data).unwrap();
    assert!(undisturbed.supervisor.is_none() && !undisturbed.stopping);
    let log = log_of(&attempt);
    for (operation, fields) in [
        ("launch.reserve", ["event=completed", "event=completed"]),
        ("launch.supervisor_fork", ["event=return", "outcome=ok"]),
        ("launch.candidate_fork", ["event=return", "outcome=ok"]),
        ("launch.candidate_exec", ["event=attempt", "event=attempt"]),
        ("daemon.entry", ["event=return", "outcome=ok"]),
        ("daemon.handoff", ["event=return", "outcome=ok"]),
        ("daemon.control_bind", ["event=return", "outcome=ok"]),
    ] {
        assert!(
            recorded(&log, operation, &fields),
            "missing {operation} {fields:?} in:\n{log}"
        );
    }

    assert!(
        recorded(&log, "launch.handoff", &["event=released"])
            || recorded(&log, "launch.handoff", &["event=displaced"]),
        "{log}"
    );

    // Stop now reaches the daemon, which ends itself. Its supervisor signals
    // nothing and only collects the exit.
    assert!(stop(&data, uid(), BOUND).unwrap());
    assert_eq!(outcome(&mut attempt), LaunchOutcome::Exited);
    assert_released(&data, uid());
    let log = log_of(&attempt);
    assert!(!log.contains("operation=launch.stop"), "{log}");
    assert!(reaped(&log, controlling.pid, "exit=0"), "{log}");
}

#[test]
fn a_restart_stalled_before_control_is_owned_again_and_stoppable() {
    let fixture = Fixture::new();
    let data = fixture.data();
    let mut sentinel = Sentinel::start();
    let daemon = fixture.fixture("daemon_fixture", DAEMON_FIXTURE, "");

    let mut attempt = launch(&data, &daemon).unwrap().unwrap();
    let controlling = eventually("daemon control", || {
        status(&data).filter(|observed| observed.supervisor.is_none())
    });

    // The daemon gives the launch back and replaces its image. The new image
    // is alive under the same PID and has no control endpoint of its own.
    std::fs::write(fixture.path("restart"), b"").unwrap();
    eventually("the new image to enter", || {
        fixture.path("reentered").exists().then_some(())
    });
    let returned = status(&data).unwrap();
    assert!(returned.supervisor.is_some());
    assert_eq!(returned.pid, controlling.pid);
    assert_eq!(returned.instance, attempt.id());
    assert_eq!(returned.stage, "restarting in place");
    assert!(launch(&data, &daemon).unwrap().is_none());
    assert!(attempt.try_outcome().unwrap().is_none());

    assert!(stop(&data, uid(), BOUND).unwrap());
    assert_eq!(outcome(&mut attempt), LaunchOutcome::Stopped);
    assert_released(&data, uid());
    let log = log_of(&attempt);
    assert!(
        recorded(&log, "launch.handoff", &["event=returned"]),
        "{log}"
    );
    assert!(reaped(&log, controlling.pid, "signal=15"), "{log}");
    sentinel.assert_alive();
}

#[test]
fn a_restart_in_place_passes_the_launch_back_and_forth() {
    let fixture = Fixture::new();
    let data = fixture.data();
    let daemon = fixture.fixture("daemon_fixture", DAEMON_FIXTURE, "");
    std::fs::write(fixture.path("enter"), b"").unwrap();

    let mut attempt = launch(&data, &daemon).unwrap().unwrap();
    let first = eventually("daemon control", || {
        status(&data).filter(|observed| observed.supervisor.is_none())
    });
    std::fs::write(fixture.path("restart"), b"").unwrap();
    eventually("the new image to enter", || {
        fixture.path("reentered").exists().then_some(())
    });
    let second = eventually("the new image's control", || {
        status(&data).filter(|observed| observed.supervisor.is_none())
    });
    assert_eq!(second.pid, first.pid);
    assert_eq!(second.instance, attempt.id());
    assert!(attempt.try_outcome().unwrap().is_none());
    let log = log_of(&attempt);
    let handoffs = |event: &str| {
        log.lines()
            .filter(|line| line.contains(&format!("operation=launch.handoff event={event} ")))
            .count()
    };
    // Each image took the endpoint; the supervisor may notice that before it
    // hears the announcement.
    assert_eq!(handoffs("released") + handoffs("displaced"), 2, "{log}");
    assert_eq!(handoffs("returned"), 1, "{log}");

    assert!(stop(&data, uid(), BOUND).unwrap());
    assert_eq!(outcome(&mut attempt), LaunchOutcome::Exited);
    assert_released(&data, uid());
}

#[test]
fn a_terminating_signal_to_the_supervisor_stops_its_launch() {
    let fixture = Fixture::new();
    let data = fixture.data();
    let mut sentinel = Sentinel::start();

    let mut attempt = launch(&data, &fixture.stalled()).unwrap().unwrap();
    let candidate = eventually("the candidate to enter", || fixture.candidate());
    eventually("launch control", || status(&data));

    // The supervisor is this process's own unreaped child.
    nix::sys::signal::kill(attempt.supervisor(), nix::sys::signal::Signal::SIGTERM).unwrap();
    assert_eq!(outcome(&mut attempt), LaunchOutcome::Stopped);
    assert_released(&data, uid());
    let log = log_of(&attempt);
    assert!(recorded(&log, "launch.stop", &["event=signalled"]), "{log}");
    assert!(reaped(&log, candidate, "signal=15"), "{log}");
    sentinel.assert_alive();
}

#[test]
fn a_daemon_that_takes_the_endpoint_unannounced_ends_the_supervisors_authority() {
    let fixture = Fixture::new();
    let data = fixture.data();
    // An older build adopts the lease and binds control, but knows nothing of
    // the handoff channel it inherited.
    let older = fixture.fixture(
        "daemon_fixture",
        DAEMON_FIXTURE,
        &format!("unset {HANDOFF_ENV}\n"),
    );

    let mut attempt = launch(&data, &older).unwrap().unwrap();
    let controlling = eventually("daemon control", || {
        status(&data).filter(|observed| observed.supervisor.is_none())
    });
    assert_ne!(controlling.instance, attempt.id());
    eventually("the supervisor to notice", || {
        recorded(&log_of(&attempt), "launch.handoff", &["event=displaced"]).then_some(())
    });

    // The supervisor no longer answers, so it no longer terminates.
    nix::sys::signal::kill(attempt.supervisor(), nix::sys::signal::Signal::SIGTERM).unwrap();
    std::thread::sleep(SETTLE);
    assert!(attempt.try_outcome().unwrap().is_none());
    assert!(!status(&data).unwrap().stopping);
    assert!(!log_of(&attempt).contains("operation=launch.stop"));

    assert!(stop(&data, uid(), BOUND).unwrap());
    assert_eq!(outcome(&mut attempt), LaunchOutcome::Exited);
    assert_released(&data, uid());
    assert!(reaped(&log_of(&attempt), controlling.pid, "exit=0"));
}

#[test]
fn a_stop_accepted_before_handoff_keeps_the_daemon_from_taking_control() {
    let fixture = Fixture::new();
    let data = fixture.data();
    // Ignoring SIGTERM lets this daemon reach its handoff after the Stop.
    let trapped = fixture.path("trapped");
    let daemon = fixture.fixture(
        "daemon_fixture",
        DAEMON_FIXTURE,
        &format!("trap '' TERM\n: > '{}'\n", trapped.display()),
    );

    let mut attempt = launch(&data, &daemon).unwrap().unwrap();
    eventually("the candidate to ignore SIGTERM", || {
        trapped.exists().then_some(())
    });
    assert!(stop(&data, uid(), BOUND).unwrap());
    assert_eq!(outcome(&mut attempt), LaunchOutcome::Stopped);
    assert_released(&data, uid());

    let log = log_of(&attempt);
    assert!(recorded(&log, "launch.stop", &["event=sigterm"]), "{log}");
    assert!(
        !recorded(&log, "launch.handoff", &["event=released"]),
        "{log}"
    );
    assert!(
        !recorded(&log, "daemon.control_bind", &["outcome=ok"]),
        "{log}"
    );
    assert!(
        recorded(&log, "launch.candidate", &["event=reaped"]),
        "{log}"
    );
    // Either the daemon announced itself and was told the launch had been
    // stopped, or the grace period ended first. It never took control.
    assert!(
        recorded(&log, "daemon.handoff", &["event=return", "outcome=error"])
            || recorded(&log, "launch.stop", &["event=sigkill"]),
        "{log}"
    );
}

#[test]
fn an_older_daemon_that_owns_the_catalog_is_left_to_its_own_shutdown() {
    let fixture = Fixture::new();
    let data = fixture.data();
    let legacy = fixture.fixture("legacy_fixture", LEGACY_FIXTURE, "");

    let mut attempt = launch(&data, &legacy).unwrap().unwrap();
    eventually("the older daemon to take the catalog", || {
        legacy_catalog_owned(&data, uid()).unwrap().then_some(())
    });
    let observed = eventually("launch control", || status(&data));
    assert!(observed.supervisor.is_some());

    // Lifecycle control declines, so the caller falls back to legacy IPC.
    let stopping = Instant::now();
    assert!(!stop(&data, uid(), BOUND).unwrap());
    assert!(stopping.elapsed() < Duration::from_secs(2));
    // A direct request is refused by the supervisor itself.
    let refused = request(&directory(&data), uid(), &format!("stop {}", attempt.id())).unwrap();
    assert!(!refused.stopping);
    assert!(refused.stage.starts_with("stop refused"), "{refused:?}");
    std::thread::sleep(SETTLE);
    assert!(attempt.try_outcome().unwrap().is_none());
    assert!(matches!(
        observe(&data, uid()).unwrap(),
        Observation::Present(_)
    ));
    let log = log_of(&attempt);
    assert!(recorded(&log, "launch.stop", &["event=refused"]), "{log}");
    assert!(!log.contains("event=sigterm") && !log.contains("event=sigkill"));

    // Its own shutdown ends the launch.
    std::fs::write(fixture.path("release"), b"").unwrap();
    assert_eq!(outcome(&mut attempt), LaunchOutcome::Exited);
    assert_released(&data, uid());
    assert!(reaped(&log_of(&attempt), observed.pid, "exit=0"));
}

#[test]
fn a_candidate_that_exits_before_control_releases_the_launch_and_keeps_each_log() {
    let fixture = Fixture::new();
    let data = fixture.data();
    let exits = fixture.script("exits", "#!/bin/sh\necho retained-output\nexit 3\n");

    let mut logs = Vec::new();
    for _ in 0..2 {
        let mut attempt = launch(&data, &exits).unwrap().unwrap();
        assert_eq!(outcome(&mut attempt), LaunchOutcome::Exited);
        assert_released(&data, uid());
        assert!(!directory(&data).join("control.sock").exists());
        let log = log_of(&attempt);
        assert!(log.contains("retained-output\n"), "{log}");
        assert!(
            recorded(&log, "launch.candidate", &["event=reaped", "exit=3"]),
            "{log}"
        );
        logs.push(attempt.log().to_owned());
    }
    assert_ne!(logs[0], logs[1]);
    let retained = std::fs::read_dir(directory(&data))
        .unwrap()
        .map(Result::unwrap)
        .filter(|entry| entry.file_name().to_string_lossy().starts_with("launch-"))
        .count();
    assert_eq!(retained, 2);
}

#[test]
fn an_exec_that_fails_is_reported_and_releases_the_launch() {
    let fixture = Fixture::new();
    let data = fixture.data();

    // A missing executable fails in the caller, with nothing left behind.
    assert!(launch(&data, &fixture.path("missing")).is_err());
    assert_released(&data, uid());
    assert!(!directory(&data).join("control.sock").exists());

    // One the kernel refuses is reported by the supervisor.
    let broken = fixture.script("broken", "#!/nonexistent/locald-test-interpreter\n");
    let mut attempt = launch(&data, &broken).unwrap().unwrap();
    assert_eq!(outcome(&mut attempt), LaunchOutcome::Exited);
    assert_released(&data, uid());
    let log = log_of(&attempt);
    assert!(
        recorded(
            &log,
            "launch.candidate_exec",
            &["event=failed", &format!("errno={}", libc::ENOENT)]
        ),
        "{log}"
    );
    assert!(
        recorded(&log, "launch.candidate", &["event=reaped", "exit=127"]),
        "{log}"
    );
}

#[test]
fn prune_old_launch_logs_retains_current_and_newest_entries() {
    let dir = tempfile::tempdir().unwrap();
    let keep = dir.path().join("launch-current.log");
    std::fs::write(&keep, b"current").unwrap();

    // Non-launch files must be untouched.
    let unrelated = dir.path().join("owner.lock");
    std::fs::write(&unrelated, b"lock").unwrap();

    let base = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    for i in 0..8u64 {
        let path = dir.path().join(format!("launch-old-{i:02}.log"));
        std::fs::write(&path, format!("log-{i}")).unwrap();
        let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        file.set_modified(base + Duration::from_secs(i * 10))
            .unwrap();
    }

    super::prune_old_launch_logs(dir.path(), &keep, 4);

    assert!(keep.exists(), "active launch log must always be retained");
    assert!(unrelated.exists(), "non-launch files must not be pruned");

    let mut remaining: Vec<String> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with("launch-"))
        .collect();
    remaining.sort();
    assert_eq!(
        remaining,
        vec![
            "launch-current.log",
            "launch-old-05.log",
            "launch-old-06.log",
            "launch-old-07.log",
        ]
    );
}
