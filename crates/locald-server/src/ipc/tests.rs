use std::ffi::{OsStr, OsString};
use std::path::Path;

use locald_core::ipc::LogEntry;
use locald_core::project::EditorSession;
use locald_core::{DemandKey, IpcRequest, IpcResponse};
use locald_publisher_protocol::{AbsolutePath, DaemonEpoch, PublishedEndpointProtocolInfo};
use sysinfo::{ProcessRefreshKind, RefreshKind, System};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::sync::broadcast;

use super::PublisherTransportDiscovery;
use super::auth::{
    authenticate_ensure_launch_path, authenticate_same_daemon_user, authenticated_peer_pid,
    ensure_peer_uid_matches_daemon, is_supported_vscode_extension_host,
    validate_editor_process_chain, validate_editor_session_with, validate_generic_ensure_demand,
};
use super::dispatch::publisher_protocol_info_response;
use super::stream::{
    matches_service_filter, project_logs_resolution_error, read_request, subscribe_to_logs,
    write_ndjson_line,
};

fn different_pid(pid: u32) -> u32 {
    pid.wrapping_add(1)
}

fn publisher_protocol_info() -> PublishedEndpointProtocolInfo {
    PublishedEndpointProtocolInfo::v1(
        DaemonEpoch::from_bytes([7; 16]),
        AbsolutePath::parse("/tmp/locald-data/run/publisher-v1.sock")
            .expect("parse publisher socket path"),
    )
}

#[tokio::test]
async fn unix_stream_peer_pid_is_kernel_authenticated() {
    let (_client, server) = UnixStream::pair().expect("create connected IPC pair");

    assert_eq!(
        authenticated_peer_pid(&server).expect("authenticate IPC peer PID"),
        std::process::id()
    );
}

#[tokio::test]
async fn publisher_discovery_accepts_the_same_kernel_authenticated_uid() {
    let (_client, server) = UnixStream::pair().expect("create connected IPC pair");

    authenticate_same_daemon_user(&server)
        .expect("same-user publisher discovery peer authenticates");
}

#[test]
fn publisher_discovery_rejects_a_foreign_uid() {
    let daemon_uid = nix::unistd::geteuid().as_raw();
    let foreign_uid = daemon_uid.wrapping_add(1);

    let error = ensure_peer_uid_matches_daemon(foreign_uid, daemon_uid)
        .expect_err("foreign UID must fail publisher discovery authentication");

    assert!(error.to_string().contains("does not match"));
}

#[test]
fn inactive_publisher_discovery_never_advertises_socket_or_epoch() {
    let response = publisher_protocol_info_response(&PublisherTransportDiscovery::Inactive);
    let encoded = serde_json::to_string(&response).expect("serialize inactive discovery");

    assert_eq!(response, IpcResponse::PublishedEndpointProtocolUnavailable);
    assert!(!encoded.contains("publisher-v1.sock"));
    assert!(!encoded.contains("daemon_epoch"));
}

#[test]
fn active_publisher_discovery_returns_the_exact_bound_transport() {
    let expected = publisher_protocol_info();

    let response =
        publisher_protocol_info_response(&PublisherTransportDiscovery::Active(expected.clone()));

    assert_eq!(
        response,
        IpcResponse::PublishedEndpointProtocolInfo(expected)
    );
}

#[tokio::test]
async fn editor_session_authenticates_the_requested_host_against_the_live_ipc_peer() {
    let (_client, server) = UnixStream::pair().expect("create connected IPC pair");
    let peer_pid = authenticated_peer_pid(&server).expect("authenticate IPC peer PID");
    let host_pid = different_pid(peer_pid);
    let editor =
        EditorSession::new("window-a".to_owned(), host_pid).expect("construct editor session");

    validate_editor_session_with(&server, &editor, |observed_peer, observed_host, uid| {
        assert_eq!(observed_peer, peer_pid);
        assert_eq!(observed_host, host_pid);
        assert_eq!(uid, nix::unistd::geteuid().as_raw());
        Ok(())
    })
    .expect("kernel-authenticated peer and requested host reach process validation");
}

#[test]
fn editor_process_chain_rejects_a_universal_ancestor() {
    let error =
        validate_editor_process_chain(std::process::id(), 1, nix::unistd::geteuid().as_raw())
            .expect_err("PID 1 must not authenticate as a VS Code extension host");

    assert!(
        error
            .to_string()
            .contains("neither the kernel-authenticated IPC peer PID")
    );
}

#[test]
fn editor_process_chain_allows_direct_peer_equal_to_host_before_executable_check() {
    let peer_pid = std::process::id();
    let error = validate_editor_process_chain(peer_pid, peer_pid, nix::unistd::geteuid().as_raw())
        .expect_err("test binary is not a supported VS Code extension host");

    assert!(
        error
            .to_string()
            .contains("is not a supported VS Code extension-host process")
    );
}

#[test]
fn editor_process_chain_rejects_an_unrelated_direct_parent() {
    let peer_pid = std::process::id();
    let system = System::new_with_specifics(
        RefreshKind::nothing().with_processes(ProcessRefreshKind::nothing()),
    );
    let parent_pid = system
        .process(sysinfo::Pid::from_u32(peer_pid))
        .and_then(sysinfo::Process::parent)
        .map(sysinfo::Pid::as_u32)
        .expect("test process has a live direct parent");

    let error =
        validate_editor_process_chain(peer_pid, parent_pid, nix::unistd::geteuid().as_raw())
            .expect_err("an unrelated same-user parent must not authenticate as VS Code");

    assert!(
        error
            .to_string()
            .contains("is not a supported VS Code extension-host process")
    );
}

#[test]
fn vscode_extension_host_requires_supported_install_and_extension_host_flags() {
    let command = [
        "--type=utility",
        "--utility-sub-type=node.mojom.NodeService",
        "--service-sandbox-type=none",
    ]
    .map(OsString::from);

    #[cfg(target_os = "macos")]
    let (name, path) = (
        OsStr::new("Code Helper (Plugin)"),
        Path::new(
            "/Applications/Visual Studio Code.app/Contents/Frameworks/Code Helper (Plugin).app/Contents/MacOS/Code Helper (Plugin)",
        ),
    );
    #[cfg(target_os = "linux")]
    let (name, path) = (OsStr::new("code"), Path::new("/usr/share/code/code"));

    assert!(is_supported_vscode_extension_host(
        name,
        Some(path),
        &command
    ));
    assert!(!is_supported_vscode_extension_host(
        name,
        Some(Path::new("/tmp/code")),
        &command
    ));
    assert!(!is_supported_vscode_extension_host(
        name,
        Some(path),
        &command[..2]
    ));
}

#[test]
fn generic_ensure_rejects_caller_supplied_owner_identity() {
    let demand = DemandKey::manual_cli_session("caller-selected-session")
        .expect("construct owner-bearing Manual CLI demand");

    let error = validate_generic_ensure_demand(&demand)
        .expect_err("generic IPC must reject caller-supplied demand owners");

    assert!(error.to_string().contains("accepts only ownerless demands"));
    validate_generic_ensure_demand(&DemandKey::manual_cli())
        .expect("generic IPC accepts ownerless Manual CLI demand");
}

#[test]
fn scoped_log_resolution_failure_explains_both_recovery_paths() {
    let error = anyhow::anyhow!("project is not registered in the identity catalog");
    let message = project_logs_resolution_error(Path::new("/tmp/example"), &error);

    assert!(message.contains("project-scoped logs are unavailable for `/tmp/example`"));
    assert!(message.contains("run `locald up` from that project first"));
    assert!(message.contains("run `locald logs` outside a locald project"));
    assert!(message.contains("not registered in the identity catalog"));
}

#[test]
fn log_service_filter_matches_exact_service_and_build_suffix() {
    let entry = |service: &str, service_name: Option<&str>| locald_core::ipc::LogEntry {
        timestamp: 0,
        service: service.to_owned(),
        instance_id: None,
        service_name: service_name.map(str::to_owned),
        service_domain: None,
        stream: locald_core::ipc::LogStream::Stdout,
        message: String::new(),
    };
    assert!(matches_service_filter(None, &entry("app:web", Some("web"))));
    assert!(matches_service_filter(
        Some("app:web"),
        &entry("app:web", Some("web"))
    ));
    assert!(matches_service_filter(
        Some("web"),
        &entry("app:web", Some("web"))
    ));
    assert!(matches_service_filter(
        Some("app:web"),
        &entry("app:web:build", Some("web:build"))
    ));
    assert!(matches_service_filter(
        Some("web"),
        &entry("app:web:build", Some("web:build"))
    ));
    assert!(!matches_service_filter(
        Some("app:web"),
        &entry("app:web:worker", Some("web:worker"))
    ));
    assert!(!matches_service_filter(
        Some("app:web"),
        &entry("app:api", Some("api"))
    ));
}

#[tokio::test]
async fn ndjson_framing_writes_a_newline_terminated_json_record() {
    let (mut client, mut server) = UnixStream::pair().expect("create connected IPC pair");
    write_ndjson_line(&mut server, &IpcResponse::Ok)
        .await
        .expect("write NDJSON response");
    drop(server);

    let mut received = String::new();
    client
        .read_to_string(&mut received)
        .await
        .expect("read NDJSON line");
    assert_eq!(received, "\"Ok\"\n");
}

#[tokio::test]
async fn unscoped_logs_subscribe_to_the_global_daemon_stream() {
    let (global_sender, _) = broadcast::channel(4);
    let (instance_sender, _) = broadcast::channel(4);
    let mut subscription = subscribe_to_logs(None, &global_sender, &instance_sender);
    let entry = LogEntry {
        timestamp: 0,
        service: "locald".to_owned(),
        instance_id: None,
        service_name: None,
        service_domain: None,
        stream: locald_core::ipc::LogStream::Stdout,
        message: "daemon diagnostic".to_owned(),
    };

    global_sender
        .send(entry.clone())
        .expect("publish daemon log");

    assert_eq!(
        subscription.recv().await.expect("receive daemon log"),
        entry
    );
}

#[tokio::test]
async fn trusted_launch_path_requires_an_explicit_authenticated_cli_ensure() {
    let (_client, server) = UnixStream::pair().expect("create connected IPC pair");
    let path = "/opt/homebrew/bin:/usr/bin".to_owned();

    assert_eq!(
        authenticate_ensure_launch_path(&server, &DemandKey::manual_cli(), Some(path.clone()),)
            .expect("authenticate explicit CLI launch context"),
        Some(path)
    );

    let error = authenticate_ensure_launch_path(
        &server,
        &DemandKey::stopped_page_resume(),
        Some("/usr/bin".to_owned()),
    )
    .expect_err("non-CLI ensure must not replace trusted launch context");
    assert!(
        error
            .to_string()
            .contains("accepted only for an explicit Manual CLI ensure")
    );
}

#[tokio::test]
async fn ipc_reader_accepts_a_request_larger_than_one_read_buffer() {
    let (mut client, mut server) = UnixStream::pair().expect("create connected IPC pair");
    let request = IpcRequest::EnsureProject {
        project_path: "/tmp/project".into(),
        demand: DemandKey::manual_cli(),
        verbose: false,
        launch_path: Some("x".repeat(8192)),
    };
    let request_bytes = serde_json::to_vec(&request).expect("encode large request");
    assert!(request_bytes.len() > 4096);

    let writer = tokio::spawn(async move {
        client
            .write_all(&request_bytes)
            .await
            .expect("write complete large request");
    });
    let decoded = read_request(&mut server)
        .await
        .expect("read large request")
        .expect("request is present");
    writer.await.expect("writer joins");

    assert_eq!(decoded, request);
}

#[test]
fn classify_ipc_error_maps_domain_errors_to_typed_codes() {
    use super::dispatch::classify_ipc_error;
    use crate::manager::{
        AmbiguousSelectorError, ExternallyManagedServiceError, ServiceNotFoundError,
        VerificationBusyError,
    };
    use locald_core::IpcErrorCode;

    let not_found = anyhow::Error::new(ServiceNotFoundError).context("Service web not found");
    assert_eq!(
        classify_ipc_error(&not_found).code,
        IpcErrorCode::ServiceNotFound
    );

    let ambiguous: anyhow::Error = AmbiguousSelectorError("ambiguous".to_owned()).into();
    assert_eq!(
        classify_ipc_error(&ambiguous).code,
        IpcErrorCode::AmbiguousSelector
    );

    let external: anyhow::Error = ExternallyManagedServiceError("external".to_owned()).into();
    assert_eq!(
        classify_ipc_error(&external).code,
        IpcErrorCode::ExternallyManaged
    );

    let busy: anyhow::Error = VerificationBusyError("busy").into();
    assert_eq!(classify_ipc_error(&busy).code, IpcErrorCode::Busy);

    let generic = anyhow::anyhow!("unexpected failure");
    assert_eq!(classify_ipc_error(&generic).code, IpcErrorCode::Internal);
}
