use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::Result;
use locald_helper_protocol::HelperAuthority;
use locald_publisher_protocol::{InstallationRecord, PUBLISHER_SOCKET_RELATIVE_PATH};
use locald_utils::privileged::Status;

use super::fs::{
    atomic_install_agent_bundle_at, atomic_install_file_at, ensure_directory,
    remove_owner_regular_file_at, remove_publisher_record_for_owner,
};
use super::launchctl::service_absent as launchctl_service_absent;
use super::paths::{InstallationPaths, SetupOwner};
use super::quiesce::{
    DaemonQuiescence, MacOsTeardownTransaction, begin_teardown_transaction_with,
    quiesce_runtime_transactionally, stop_user_daemon_at,
};
use super::report::{
    push_check, report_from_problems, sandbox_report, skipped_ca_trust_problem,
    validate_launch_agent, validate_publisher_installation_record,
};
use super::setup::{
    RuntimeQuiescence, SetupPlatform, install_publisher_record, render_launch_agent_plist,
    retire_native_host_entries_at, run_setup_with, validate_setup_owner_identity,
};

#[derive(Default)]
struct RecordingPlatform {
    calls: Arc<Mutex<Vec<&'static str>>>,
    fail_at: Vec<&'static str>,
    daemon_was_running: bool,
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
    daemon_was_running: bool,
}

impl RuntimeQuiescence for RecordingQuiescence {
    fn daemon_was_running(&self) -> bool {
        self.daemon_was_running
    }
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
            daemon_was_running: self.daemon_was_running,
        }))
    }

    fn retire_native_host_entries(&self) -> Result<()> {
        self.record("hosts-cleanup")
    }

    fn start_launch_agent(&self, _owner: &SetupOwner, _plist: &Path) -> Result<()> {
        self.record("agent")
    }

    fn restart_user_daemon(&self, _owner: &SetupOwner, _daemon: &Path) -> Result<()> {
        self.record("daemon-restart")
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

fn teardown_transaction(root: &tempfile::TempDir, owner: &SetupOwner) -> MacOsTeardownTransaction {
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
            daemon_was_running: false,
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
fn steady_state_preflight_skipping_ca_trust_still_fails_closed_on_binary_mismatch() {
    let mut healthy_problems = Vec::new();
    push_check(
        &mut healthy_problems,
        "macos.agent.binary",
        "Embedded menu bar agent is installed with exact integrity",
        Ok(()),
    );
    push_check(
        &mut healthy_problems,
        "macos.helper.binary",
        "Privileged helper binary has exact integrity",
        Ok(()),
    );
    healthy_problems.push(skipped_ca_trust_problem());
    let healthy_report = report_from_problems(healthy_problems);
    assert!(!healthy_report.has_critical_failures());
    assert!(healthy_report.fixes.is_empty());
    assert_eq!(
        healthy_report
            .problems
            .iter()
            .find(|p| p.id == "macos.ca.trust")
            .unwrap()
            .status,
        Status::Skip
    );

    let mut mismatched_problems = Vec::new();
    push_check(
        &mut mismatched_problems,
        "macos.helper.binary",
        "Privileged helper binary has exact integrity",
        Err(anyhow::anyhow!(
            "/Library/PrivilegedHelperTools/com.locald.helper does not match the embedded component"
        )),
    );
    mismatched_problems.push(skipped_ca_trust_problem());
    let mismatched_report = report_from_problems(mismatched_problems);
    assert!(mismatched_report.has_critical_failures());
    assert_eq!(mismatched_report.fixes.len(), 1);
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
        format!("{error:#}").contains("could not remove redundant .localhost hosts-file entries")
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

    assert!(format!("{error:#}").contains("could not install the privileged helper transaction"));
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

#[test]
fn setup_restarts_user_daemon_only_when_it_was_running_before_quiescence() {
    let (_root, owner, paths, authority) = fixture();
    let bundle_tar = sample_bundle_tar(b"<plist>v1</plist>", b"agent-v1");

    // When no daemon was running before setup, do not start one automatically.
    let cold_platform = RecordingPlatform::default();
    run_setup_with(
        &owner,
        &paths,
        &bundle_tar,
        b"helper",
        &authority,
        &cold_platform,
    )
    .expect("cold setup succeeds");
    assert!(
        !cold_platform
            .calls
            .lock()
            .unwrap()
            .contains(&"daemon-restart"),
        "cold setup must not start an idle daemon"
    );

    // When a daemon was running before setup quiesced it, restart it after
    // helper probe and LaunchAgent restoration succeed.
    let warm_platform = RecordingPlatform {
        daemon_was_running: true,
        ..RecordingPlatform::default()
    };
    run_setup_with(
        &owner,
        &paths,
        &bundle_tar,
        b"helper",
        &authority,
        &warm_platform,
    )
    .expect("warm setup succeeds");
    let calls = warm_platform.calls.lock().unwrap().clone();
    assert_eq!(
        calls,
        vec![
            "trust",
            "hosts-cleanup",
            "quiesce",
            "helper",
            "probe",
            "release",
            "agent",
            "daemon-restart",
        ]
    );
}
