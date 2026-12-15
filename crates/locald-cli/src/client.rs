use crossterm::style::{Color, Stylize};
use locald_core::{
    IpcRequest, IpcResponse,
    ipc::{LogEntry, LogStream, MAX_IPC_REQUEST_BYTES},
};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;

use crate::error::{CliError, CliResult, DaemonError};

fn connect_to_daemon() -> Result<(UnixStream, String), DaemonError> {
    let socket_path = locald_utils::ipc::socket_path().map_err(DaemonError::from)?;
    let socket_display = socket_path.display().to_string();
    let stream = locald_utils::ipc::connect_before(
        &socket_path,
        std::time::Instant::now() + std::time::Duration::from_secs(2),
    )
    .map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => DaemonError::NotRunning {
            socket_path: socket_display.clone(),
        },
        std::io::ErrorKind::ConnectionRefused => DaemonError::ConnectionRefused {
            socket_path: socket_display.clone(),
        },
        std::io::ErrorKind::PermissionDenied => DaemonError::PermissionDenied {
            socket_path: socket_display.clone(),
        },
        _ => DaemonError::ConnectionFailed {
            socket_path: socket_display.clone(),
            source: e,
        },
    })?;
    Ok((stream, socket_display))
}

pub fn send_request(request: &IpcRequest) -> CliResult<IpcResponse> {
    let (mut stream, _socket_display) = connect_to_daemon()?;
    send_request_on_stream(&mut stream, request)
}

/// Bound readiness/identity probes without changing long-running operations.
pub fn probe(request: &IpcRequest) -> CliResult<IpcResponse> {
    let (mut stream, _) = connect_to_daemon()?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(500);
    send_request_on_stream_before(&mut stream, request, deadline)
}

/// Unwrap an IPC response expecting `IpcResponse::Ok`, mapping `IpcResponse::Error`
/// through `on_error` and any other variant to an unexpected-response error.
pub fn expect_ok_response(
    response: IpcResponse,
    on_error: impl FnOnce(String) -> CliError,
) -> CliResult<()> {
    match response {
        IpcResponse::Ok => Ok(()),
        IpcResponse::Error(error) => Err(on_error(error.to_string())),
        other => Err(unexpected_response(other)),
    }
}

/// Send an IPC request and expect `IpcResponse::Ok`.
///
/// When `error_context` is `Some(context)`, daemon `IpcResponse::Error(msg)` is formatted
/// as `"{CROSS} {context}: {msg}"`; when `None`, the daemon error message is returned as-is.
pub fn send_ok(request: &IpcRequest, error_context: Option<&str>) -> CliResult<()> {
    let response = send_request(request)?;
    expect_ok_response(response, |message| {
        format_ipc_error(error_context, &message)
    })
}

/// Send an IPC request and extract the expected response variant.
///
/// Handles `IpcResponse::Error` and unexpected variants uniformly.
pub fn send_expect<T>(
    request: &IpcRequest,
    error_context: Option<&str>,
    extract: impl FnOnce(IpcResponse) -> CliResult<T>,
) -> CliResult<T> {
    match send_request(request)? {
        IpcResponse::Error(error) => Err(format_ipc_error(error_context, &error.to_string())),
        other => extract(other),
    }
}

fn format_ipc_error(error_context: Option<&str>, message: &str) -> CliError {
    error_context.map_or_else(
        || CliError::message(message.to_owned()),
        |context| CliError::message(format!("{} {context}: {message}", crate::style::CROSS)),
    )
}

pub fn unexpected_response(response: IpcResponse) -> CliError {
    CliError::message(format!("Unexpected response: {response:?}"))
}

#[cfg(target_os = "macos")]
fn verify_peer_uid(stream: &UnixStream, expected_uid: u32, socket_display: &str) -> CliResult<()> {
    let (peer_uid, _) = nix::unistd::getpeereid(stream).map_err(|error| {
        CliError::message(format!(
            "Failed to authenticate locald at {socket_display}: {error}"
        ))
    })?;
    if peer_uid.as_raw() != expected_uid {
        return Err(CliError::message(format!(
            "Refusing privileged locald operation: daemon at {socket_display} belongs to uid {}, expected uid {expected_uid}.",
            peer_uid.as_raw()
        )));
    }
    Ok(())
}

#[cfg(target_os = "macos")]
pub fn send_request_from_uid(request: &IpcRequest, expected_uid: u32) -> CliResult<IpcResponse> {
    let (mut stream, socket_display) = connect_to_daemon()?;
    send_request_on_verified_stream(&mut stream, request, expected_uid, &socket_display)
}

#[cfg(target_os = "macos")]
fn send_request_on_verified_stream(
    stream: &mut UnixStream,
    request: &IpcRequest,
    expected_uid: u32,
    socket_display: &str,
) -> CliResult<IpcResponse> {
    verify_peer_uid(stream, expected_uid, socket_display)?;
    send_request_on_stream(stream, request)
}

#[cfg(target_os = "macos")]
pub fn send_request_on_verified_stream_with_timeout(
    stream: &mut UnixStream,
    request: &IpcRequest,
    expected_uid: u32,
    socket_display: &str,
    timeout: std::time::Duration,
) -> CliResult<IpcResponse> {
    verify_peer_uid(stream, expected_uid, socket_display)?;
    let deadline = std::time::Instant::now() + timeout;
    send_request_on_stream_before(stream, request, deadline)
}

fn send_request_on_stream_before(
    stream: &mut UnixStream,
    request: &IpcRequest,
    deadline: std::time::Instant,
) -> CliResult<IpcResponse> {
    let request_bytes = serialize_request(request)?;
    locald_utils::ipc::write_before(stream, &request_bytes, deadline)?;
    let response_bytes =
        locald_utils::ipc::read_before(stream, deadline, MAX_IPC_REQUEST_BYTES, false)?;
    if response_bytes.is_empty() {
        return Err(DaemonError::RequestFailed {
            message: "daemon closed the connection without a response".to_owned(),
        }
        .into());
    }
    Ok(serde_json::from_slice(&response_bytes)?)
}

fn send_request_on_stream(stream: &mut UnixStream, request: &IpcRequest) -> CliResult<IpcResponse> {
    let request_bytes = serialize_request(request)?;
    stream.write_all(&request_bytes)?;

    let mut response_bytes = Vec::new();
    stream.read_to_end(&mut response_bytes)?;
    if response_bytes.is_empty() {
        return Err(DaemonError::RequestFailed {
            message: "daemon closed the connection without a response".to_string(),
        }
        .into());
    }

    let response: IpcResponse = serde_json::from_slice(&response_bytes)?;
    Ok(response)
}

pub fn serialize_request(request: &IpcRequest) -> CliResult<Vec<u8>> {
    let request_bytes = serde_json::to_vec(request)?;
    if request_bytes.len() > MAX_IPC_REQUEST_BYTES {
        return Err(CliError::message(format!(
            "locald request is too large ({} bytes; maximum is {MAX_IPC_REQUEST_BYTES})",
            request_bytes.len()
        )));
    }
    Ok(request_bytes)
}

pub fn stream_logs(
    service: Option<String>,
    project_path: Option<std::path::PathBuf>,
    follow: bool,
) -> CliResult<()> {
    stream_logs_with_options(service, project_path, follow, None, false)
}

pub fn stream_logs_with_options(
    service: Option<String>,
    project_path: Option<std::path::PathBuf>,
    follow: bool,
    max_lines: Option<usize>,
    json: bool,
) -> CliResult<()> {
    let (mut stream, _socket_display) = connect_to_daemon()?;
    let mode = if follow {
        locald_core::ipc::LogMode::Follow
    } else {
        locald_core::ipc::LogMode::Snapshot
    };
    let request = IpcRequest::Logs {
        service,
        project_path,
        mode,
    };
    let request_bytes = serialize_request(&request)?;
    stream.write_all(&request_bytes)?;

    let reader = BufReader::new(stream);
    if !follow && (max_lines.is_some() || json) {
        let mut entries: std::collections::VecDeque<LogEntry> = std::collections::VecDeque::new();
        for line in reader.lines() {
            let line = line?;
            if line.is_empty() {
                continue;
            }
            if let Ok(entry) = serde_json::from_str::<LogEntry>(&line) {
                if let Some(limit) = max_lines {
                    if limit == 0 {
                        continue;
                    }
                    if entries.len() == limit {
                        entries.pop_front();
                    }
                }
                entries.push_back(entry);
            } else if let Ok(IpcResponse::Error(error)) = serde_json::from_str(&line) {
                return Err(DaemonError::RequestFailed {
                    message: error.to_string(),
                }
                .into());
            }
        }
        if json {
            let list: Vec<LogEntry> = entries.into_iter().collect();
            println!("{}", serde_json::to_string_pretty(&list)?);
        } else {
            for entry in entries {
                print_log_entry(&entry);
            }
        }
        return Ok(());
    }

    for line in reader.lines() {
        let line = line?;
        if line.is_empty() {
            continue;
        }

        if let Ok(entry) = serde_json::from_str::<LogEntry>(&line) {
            if json {
                println!("{}", serde_json::to_string(&entry)?);
            } else {
                print_log_entry(&entry);
            }
        } else if let Ok(IpcResponse::Error(error)) = serde_json::from_str(&line) {
            return Err(DaemonError::RequestFailed {
                message: error.to_string(),
            }
            .into());
        }
    }
    Ok(())
}

fn print_log_entry(entry: &LogEntry) {
    let timestamp = chrono::DateTime::from_timestamp(entry.timestamp, 0).map_or_else(
        || entry.timestamp.to_string(),
        |dt| dt.format("%H:%M:%S").to_string(),
    );

    let stream_style = if entry.stream == LogStream::Stderr {
        "ERR".with(Color::Red)
    } else {
        "OUT".with(Color::Green)
    };

    println!(
        "{} {} {} | {}",
        timestamp.with(Color::DarkGrey),
        entry.service.as_str().cyan().bold(),
        stream_style,
        entry.message
    );
}

pub fn stream_project_ensure(request: &IpcRequest) -> CliResult<IpcResponse> {
    let (mut stream, _socket_display) = connect_to_daemon()?;
    stream_boot_events_response_on_stream(&mut stream, request)
}

fn stream_boot_events_response_on_stream(
    stream: &mut UnixStream,
    request: &IpcRequest,
) -> CliResult<IpcResponse> {
    let request_bytes = serialize_request(request)?;
    stream.write_all(&request_bytes)?;

    let mut renderer = crate::progress::ProgressRenderer::new();
    let reader = BufReader::new(stream);

    for line in reader.lines() {
        let line = line?;
        if line.is_empty() {
            continue;
        }

        // Check if it's a BootEvent
        if let Ok(event) = serde_json::from_str::<locald_core::ipc::BootEvent>(&line) {
            renderer.handle_event(event);
        } else if let Ok(response) = serde_json::from_str::<IpcResponse>(&line) {
            return Ok(response);
        }
    }
    Err(DaemonError::RequestFailed {
        message: "daemon closed the connection before reporting the start result".to_owned(),
    }
    .into())
}

#[cfg(test)]
mod tests {
    use super::{
        expect_ok_response, format_ipc_error, send_request_on_stream,
        send_request_on_stream_before, serialize_request, stream_boot_events_response_on_stream,
    };
    #[cfg(target_os = "macos")]
    use super::{send_request_on_verified_stream, send_request_on_verified_stream_with_timeout};
    use locald_core::{
        AvailabilityReason, IpcRequest, IpcResponse, ProjectLifecycleState,
        ipc::{BootEvent, EnsureProjectResult, EnsureProjectState, EnsureProjectSuperseded},
    };
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;
    use std::thread;

    #[test]
    fn send_request_reports_empty_response() {
        let (mut client, server) = UnixStream::pair().unwrap();
        let server_thread = thread::spawn(move || {
            let mut server = server;
            let mut request = [0; 1024];
            let _ = server.read(&mut request).unwrap();
        });

        let err = send_request_on_stream(&mut client, &IpcRequest::Ping).unwrap_err();
        server_thread.join().unwrap();

        assert!(
            err.to_string()
                .contains("daemon closed the connection without a response")
        );
    }

    #[test]
    fn oversized_request_is_rejected_before_writing() {
        let request = IpcRequest::EnsureProject {
            project_path: "/tmp/project".into(),
            demand: locald_core::DemandKey::manual_cli(),
            verbose: false,
            launch_path: Some("x".repeat(locald_core::ipc::MAX_IPC_REQUEST_BYTES)),
        };

        let error = serialize_request(&request).expect_err("oversized IPC request must fail");

        assert!(error.to_string().contains("request is too large"));
    }

    #[test]
    fn streamed_start_reports_eof_before_final_response() {
        let (mut client, server) = UnixStream::pair().unwrap();
        let server_thread = thread::spawn(move || {
            let mut server = server;
            let mut request = [0; 1024];
            let _ = server.read(&mut request).unwrap();
        });

        let error = stream_boot_events_response_on_stream(&mut client, &IpcRequest::Ping)
            .expect_err("EOF before a final response must fail");
        server_thread.join().unwrap();

        assert!(
            error
                .to_string()
                .contains("closed the connection before reporting the start result")
        );
    }

    #[test]
    fn streamed_ensure_preserves_boot_events_and_final_readiness_response() {
        let (mut client, server) = UnixStream::pair().unwrap();
        let final_response = IpcResponse::ProjectEnsured(EnsureProjectResult {
            project_path: "/tmp/project".into(),
            project_name: Some("project".to_owned()),
            state: EnsureProjectState::Ready,
            services: Vec::new(),
            urls: vec!["https://project.localhost".to_owned()],
        });
        let expected = final_response.clone();
        let server_thread = thread::spawn(move || {
            let mut server = server;
            let mut request = [0; 1024];
            let _ = server.read(&mut request).unwrap();
            for payload in [
                serde_json::to_vec(&BootEvent::StepProgress {
                    id: "project".to_owned(),
                    message: "waiting for readiness".to_owned(),
                })
                .unwrap(),
                serde_json::to_vec(&final_response).unwrap(),
            ] {
                server.write_all(&payload).unwrap();
                server.write_all(b"\n").unwrap();
            }
        });

        let response =
            stream_boot_events_response_on_stream(&mut client, &IpcRequest::Ping).unwrap();
        server_thread.join().unwrap();

        assert_eq!(response, expected);
    }

    fn superseded_response() -> IpcResponse {
        IpcResponse::ProjectEnsureSuperseded(EnsureProjectSuperseded {
            project_path: "/tmp/project".into(),
            project_name: Some("project".to_owned()),
            state: ProjectLifecycleState::Paused,
            reasons: vec![AvailabilityReason {
                code: "paused".to_owned(),
                message: "The project is paused.".to_owned(),
            }],
        })
    }

    #[test]
    fn quiet_ensure_preserves_structured_supersession_response() {
        let (mut client, server) = UnixStream::pair().unwrap();
        let expected = superseded_response();
        let response = expected.clone();
        let server_thread = thread::spawn(move || {
            let mut server = server;
            let mut request = [0; 1024];
            let _ = server.read(&mut request).unwrap();
            server
                .write_all(&serde_json::to_vec(&response).unwrap())
                .unwrap();
        });

        let response = send_request_on_stream(&mut client, &IpcRequest::Ping).unwrap();
        server_thread.join().unwrap();

        assert_eq!(response, expected);
    }

    #[test]
    fn verbose_ensure_preserves_boot_events_and_structured_supersession_response() {
        let (mut client, server) = UnixStream::pair().unwrap();
        let expected = superseded_response();
        let response = expected.clone();
        let server_thread = thread::spawn(move || {
            let mut server = server;
            let mut request = [0; 1024];
            let _ = server.read(&mut request).unwrap();
            for payload in [
                serde_json::to_vec(&BootEvent::StepProgress {
                    id: "project".to_owned(),
                    message: "waiting for readiness".to_owned(),
                })
                .unwrap(),
                serde_json::to_vec(&response).unwrap(),
            ] {
                server.write_all(&payload).unwrap();
                server.write_all(b"\n").unwrap();
            }
        });

        let response =
            stream_boot_events_response_on_stream(&mut client, &IpcRequest::Ping).unwrap();
        server_thread.join().unwrap();

        assert_eq!(response, expected);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn privileged_request_rejects_a_foreign_peer_uid() {
        let (mut client, _server) = UnixStream::pair().unwrap();
        let current_uid = nix::unistd::geteuid().as_raw();
        let foreign_uid = if current_uid == u32::MAX {
            current_uid - 1
        } else {
            current_uid + 1
        };

        let error = send_request_on_verified_stream(
            &mut client,
            &IpcRequest::SyncHosts,
            foreign_uid,
            "test socket",
        )
        .expect_err("foreign peer must be rejected before the request is sent");

        assert!(error.to_string().contains("belongs to uid"));
        assert!(error.to_string().contains("expected uid"));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn privileged_request_times_out_when_an_authenticated_daemon_never_responds() {
        let (mut client, mut server) = UnixStream::pair().unwrap();
        let server_thread = thread::spawn(move || {
            let mut request = [0; 1024];
            let _ = server.read(&mut request).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(200));
        });

        let started = std::time::Instant::now();
        let current_uid = nix::unistd::geteuid().as_raw();
        let error = send_request_on_verified_stream_with_timeout(
            &mut client,
            &IpcRequest::Shutdown,
            current_uid,
            "test socket",
            std::time::Duration::from_millis(25),
        )
        .expect_err("an authenticated non-responsive daemon must time out");
        let elapsed = started.elapsed();
        server_thread.join().unwrap();

        assert!(
            elapsed < std::time::Duration::from_secs(1),
            "bounded shutdown request took {elapsed:?}"
        );
        assert!(
            error.to_string().contains("timed out")
                || error.to_string().contains("temporarily unavailable"),
            "unexpected timeout error: {error}"
        );
    }

    #[test]
    fn expect_ok_response_maps_errors_and_unexpected_variants() {
        expect_ok_response(IpcResponse::Ok, crate::error::CliError::message)
            .expect("Ok response succeeds");

        let with_context = expect_ok_response(
            IpcResponse::Error(locald_core::IpcError::internal("boom")),
            |msg| format_ipc_error(Some("Failed to pause project"), &msg),
        )
        .expect_err("Error response fails");
        assert!(
            with_context
                .to_string()
                .contains("Failed to pause project: boom")
        );

        let raw = expect_ok_response(
            IpcResponse::Error(locald_core::IpcError::internal("boom")),
            |msg| format_ipc_error(None, &msg),
        )
        .expect_err("Error response fails");
        assert_eq!(raw.to_string(), "boom");

        let unexpected = expect_ok_response(IpcResponse::Pong, crate::error::CliError::message)
            .expect_err("Non-Ok variant fails");
        assert!(unexpected.to_string().contains("Unexpected response: Pong"));
    }

    #[test]
    fn bounded_stream_request_reports_empty_response() {
        let (mut client, server) = UnixStream::pair().unwrap();
        let server_thread = thread::spawn(move || {
            let mut server = server;
            let mut request = [0; 1024];
            let _ = server.read(&mut request).unwrap();
        });

        let err = send_request_on_stream_before(
            &mut client,
            &IpcRequest::Ping,
            std::time::Instant::now() + std::time::Duration::from_secs(1),
        )
        .expect_err("EOF without response must fail");
        server_thread.join().unwrap();

        assert!(
            err.to_string()
                .contains("daemon closed the connection without a response")
        );
    }
}
