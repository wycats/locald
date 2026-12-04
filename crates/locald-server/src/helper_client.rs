//! Authenticated macOS privileged-helper client.

use anyhow::{Context, Result};
use locald_helper_protocol::{
    HelperCommand, HelperErrorCode, HelperStatus, MACH_SERVICE, PROTOCOL_VERSION,
    is_supported_bind_port, validate_complete_host_set,
};
use std::collections::HashMap;
use std::ffi::CString;
use std::os::fd::{AsFd, OwnedFd};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tracing::info;
use xpc_connection::Message;

/// Ask the helper to bind one of locald's privileged listener ports.
pub async fn bind_privileged_port(port: u16) -> Result<std::net::TcpListener> {
    if !is_supported_bind_port(port) {
        anyhow::bail!("privileged helper only supports ports 80 and 443 (requested {port})");
    }
    info!("Requesting privileged port {port} from helper via XPC...");

    let fd = tokio::task::spawn_blocking(move || xpc_request(&HelperRequest::Bind(port)))
        .await
        .context("XPC helper task panicked")??
        .context("helper bind response did not include a listener")?;

    set_cloexec(&fd).context("Failed to set FD_CLOEXEC on helper listener")?;
    let listener = std::net::TcpListener::from(fd);
    info!("Acquired port {port} from helper");
    Ok(listener)
}

/// Verify helper reachability, caller authorization, and protocol agreement.
pub async fn probe_helper() -> Result<()> {
    tokio::task::spawn_blocking(|| xpc_request(&HelperRequest::Probe))
        .await
        .context("XPC helper probe task panicked")??;
    Ok(())
}

/// Atomically replace the complete locald-managed hosts-file section.
///
/// An empty set removes the managed section. Callers must supply canonical,
/// sorted, duplicate-free exact hostnames. The helper independently repeats
/// this validation before performing the privileged mutation.
pub async fn sync_hosts(domains: Vec<String>) -> Result<()> {
    validate_complete_host_set(&domains)
        .context("refused invalid complete host set before contacting privileged helper")?;
    locald_utils::startup::measure_async("helper.hosts_dispatch", async {
        tokio::task::spawn_blocking(move || {
            locald_utils::startup::measure("helper.hosts_request", || {
                xpc_request(&HelperRequest::SyncHosts(domains))
            })
        })
        .await
        .context("XPC helper hosts-sync task panicked")??;
        Ok(())
    })
    .await
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum HelperRequest {
    Probe,
    Bind(u16),
    SyncHosts(Vec<String>),
}

impl HelperRequest {
    #[must_use]
    const fn command(&self) -> HelperCommand {
        match self {
            Self::Probe => HelperCommand::Probe,
            Self::Bind(_) => HelperCommand::Bind,
            Self::SyncHosts(_) => HelperCommand::SyncHosts,
        }
    }
}

fn set_cloexec(fd: &OwnedFd) -> Result<()> {
    let flags = nix::fcntl::fcntl(fd, nix::fcntl::F_GETFD).context("Failed to get FD flags")?;
    nix::fcntl::fcntl(
        fd,
        nix::fcntl::F_SETFD(
            nix::fcntl::FdFlag::from_bits_truncate(flags) | nix::fcntl::FdFlag::FD_CLOEXEC,
        ),
    )
    .context("Failed to set FD_CLOEXEC")?;
    Ok(())
}

fn xpc_request(request: &HelperRequest) -> Result<Option<OwnedFd>> {
    use futures::stream::StreamExt;
    use xpc_connection::XpcClient;

    static NEXT_REQUEST_ID: AtomicU64 = AtomicU64::new(1);
    let request_id = NEXT_REQUEST_ID.fetch_add(1, Ordering::Relaxed);
    let command = request.command();
    let started = Instant::now();
    let progress = |stage: &'static str, stage_started: Instant| {
        info!(
            pid = std::process::id(),
            helper_request_id = request_id,
            operation = command.as_str(),
            stage,
            elapsed_ms = started.elapsed().as_secs_f64() * 1000.0,
            stage_elapsed_ms = stage_started.elapsed().as_secs_f64() * 1000.0,
            "Privileged helper request progress"
        );
    };

    #[allow(clippy::expect_used)]
    let name = CString::new(MACH_SERVICE).expect("static CString");
    let connection_started = Instant::now();
    progress("connection_start", connection_started);
    let mut client = XpcClient::connect(&name);
    progress("connection_complete", connection_started);
    let send_started = Instant::now();
    progress("send_start", send_started);
    client.send_message(request_message(request));
    progress("send_complete", send_started);

    let result = (|| {
        let runtime_started = Instant::now();
        progress("response_runtime_start", runtime_started);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .context("Failed to build tokio runtime for XPC")?;
        progress("response_runtime_ready", runtime_started);
        let response_started = Instant::now();
        progress("response_wait_start", response_started);
        let response = runtime
            .block_on(async {
                tokio::time::timeout(std::time::Duration::from_secs(10), client.next())
                    .await
                    .context("Timed out waiting for helper response")?
                    .context("Helper connection closed without response")
            })
            .map_err(|error| helper_unavailable(&error));
        progress(
            if response.is_ok() {
                "response_received"
            } else {
                "response_wait_failed"
            },
            response_started,
        );

        parse_response(command, &response?)
    })();

    // Observe native cancellation within a separate, explicit budget. Drop is
    // nonblocking even if the native callback has not yet finished. Its captured
    // state remains owned by XPC, and any received descriptors are owned values.
    let cleanup_started = Instant::now();
    progress("client_cleanup_start", cleanup_started);
    let cleanup = client.close(Duration::from_secs(2));
    drop(client);
    progress(
        if cleanup.is_ok() {
            "client_cleanup_complete"
        } else {
            "client_cleanup_incomplete"
        },
        cleanup_started,
    );
    finish_request(result, cleanup)
}

fn finish_request(
    result: Result<Option<OwnedFd>>,
    cleanup: std::io::Result<()>,
) -> Result<Option<OwnedFd>> {
    match (result, cleanup) {
        (result, Ok(())) => result,
        (Ok(_owned_reply), Err(error)) => Err(anyhow::anyhow!(
            "helper replied, but connection cleanup did not complete: {error}; \
             the request was not retried"
        )),
        (Err(error), Err(cleanup_error)) => Err(error.context(format!(
            "helper connection cleanup also did not complete: {cleanup_error}; \
             the request was not retried"
        ))),
    }
}

fn request_message(request: &HelperRequest) -> Message {
    let mut dict = HashMap::new();
    insert_int(&mut dict, "protocol_version", i64::from(PROTOCOL_VERSION));
    insert_string(&mut dict, "command", request.command().as_str());
    match request {
        HelperRequest::Probe => {}
        HelperRequest::Bind(port) => insert_int(&mut dict, "port", i64::from(*port)),
        HelperRequest::SyncHosts(domains) => {
            insert_strings(&mut dict, "domains", domains);
        }
    }
    Message::Dictionary(dict)
}

fn parse_response(command: HelperCommand, response: &Message) -> Result<Option<OwnedFd>> {
    let Message::Dictionary(dict) = response else {
        return Err(setup_required("helper returned an unexpected XPC response"));
    };

    let protocol_version = response_int(dict, "protocol_version")
        .ok_or_else(|| setup_required("helper response omitted protocol_version"))?;
    if protocol_version != i64::from(PROTOCOL_VERSION) {
        return Err(setup_required(&format!(
            "helper protocol mismatch (client {PROTOCOL_VERSION}, helper {protocol_version})"
        )));
    }

    let status = response_string(dict, "status")
        .ok_or_else(|| setup_required("helper response omitted status"))?;
    if status == HelperStatus::Error.as_str() {
        let raw_code = response_string(dict, "error_code")
            .unwrap_or_else(|| HelperErrorCode::InternalError.as_str().to_string());
        let code = HelperErrorCode::parse(&raw_code).unwrap_or(HelperErrorCode::InternalError);
        let message = response_string(dict, "message").unwrap_or_else(|| "no detail".to_string());
        return Err(helper_rejection(command, code, &raw_code, &message));
    }
    if status != HelperStatus::Success.as_str() {
        return Err(setup_required(&format!(
            "helper returned unknown status {status:?}"
        )));
    }

    match command {
        HelperCommand::Probe | HelperCommand::SyncHosts => Ok(None),
        HelperCommand::Bind => response_fd(dict, "fd")
            .context("Failed to take ownership of helper listener")?
            .map(Some)
            .ok_or_else(|| setup_required("helper bind response omitted fd")),
    }
}

fn setup_required(detail: &str) -> anyhow::Error {
    anyhow::anyhow!("{detail}. Run `sudo locald admin setup` to repair the installation.")
}

fn helper_unavailable(error: &anyhow::Error) -> anyhow::Error {
    setup_required(&format!("privileged helper is unavailable: {error}"))
}

fn helper_rejection(
    command: HelperCommand,
    code: HelperErrorCode,
    raw_code: &str,
    message: &str,
) -> anyhow::Error {
    let detail = format!(
        "helper rejected {} ({}): {message}",
        command.as_str(),
        raw_code
    );
    match code {
        HelperErrorCode::ProtocolMismatch
        | HelperErrorCode::AuthorityUnavailable
        | HelperErrorCode::AuthorityInvalid
        | HelperErrorCode::AuthenticationFailed => setup_required(&detail),
        HelperErrorCode::RootBindDenied | HelperErrorCode::RootHostsMutationDenied => {
            anyhow::anyhow!("{detail}. Run locald without sudo as the configured user.")
        }
        HelperErrorCode::CallerUserMismatch => anyhow::anyhow!(
            "{detail}. Run locald as the configured user, or rerun `sudo locald admin setup` from the intended console-user session."
        ),
        HelperErrorCode::ConsoleUserMismatch => anyhow::anyhow!(
            "{detail}. Run locald from the configured user's active console session."
        ),
        HelperErrorCode::InvalidRequest
        | HelperErrorCode::UnknownCommand
        | HelperErrorCode::UnsupportedPort
        | HelperErrorCode::BindFailed
        | HelperErrorCode::InvalidHostSet
        | HelperErrorCode::HostsReadFailed
        | HelperErrorCode::HostsWriteFailed
        | HelperErrorCode::InternalError => anyhow::anyhow!(detail),
    }
}

fn insert_string(dict: &mut HashMap<CString, Message>, key: &str, value: &str) {
    #[allow(clippy::expect_used)]
    dict.insert(
        CString::new(key).expect("static CString"),
        Message::String(CString::new(value).expect("static CString")),
    );
}

fn insert_int(dict: &mut HashMap<CString, Message>, key: &str, value: i64) {
    #[allow(clippy::expect_used)]
    dict.insert(
        CString::new(key).expect("static CString"),
        Message::Int64(value),
    );
}

fn insert_strings(dict: &mut HashMap<CString, Message>, key: &str, values: &[String]) {
    #[allow(clippy::expect_used)]
    dict.insert(
        CString::new(key).expect("static CString"),
        Message::Array(
            values
                .iter()
                .map(|value| {
                    Message::String(
                        CString::new(value.as_str()).expect("validated hostname CString"),
                    )
                })
                .collect(),
        ),
    );
}

fn response_string(dict: &HashMap<CString, Message>, field: &str) -> Option<String> {
    let key = CString::new(field).ok()?;
    match dict.get(&key) {
        Some(Message::String(value)) => Some(value.to_string_lossy().to_string()),
        _ => None,
    }
}

fn response_int(dict: &HashMap<CString, Message>, field: &str) -> Option<i64> {
    let key = CString::new(field).ok()?;
    match dict.get(&key) {
        Some(Message::Int64(value)) => Some(*value),
        _ => None,
    }
}

fn response_fd(dict: &HashMap<CString, Message>, field: &str) -> std::io::Result<Option<OwnedFd>> {
    let Ok(key) = CString::new(field) else {
        return Ok(None);
    };
    match dict.get(&key) {
        Some(Message::ReceivedFd(fd)) => fd.as_fd().try_clone_to_owned().map(Some),
        _ => Ok(None),
    }
}

#[cfg(test)]
#[allow(clippy::panic)]
mod tests {
    use super::*;

    fn response(status: HelperStatus) -> HashMap<CString, Message> {
        let mut dict = HashMap::new();
        insert_int(&mut dict, "protocol_version", i64::from(PROTOCOL_VERSION));
        insert_string(&mut dict, "status", status.as_str());
        dict
    }

    #[test]
    fn requests_always_include_protocol_and_supported_command() {
        let Message::Dictionary(probe) = request_message(&HelperRequest::Probe) else {
            panic!("probe request must be a dictionary");
        };
        assert_eq!(
            response_int(&probe, "protocol_version"),
            Some(i64::from(PROTOCOL_VERSION))
        );
        assert_eq!(response_string(&probe, "command").as_deref(), Some("probe"));
        assert_eq!(response_int(&probe, "port"), None);

        let Message::Dictionary(bind) = request_message(&HelperRequest::Bind(443)) else {
            panic!("bind request must be a dictionary");
        };
        assert_eq!(response_string(&bind, "command").as_deref(), Some("bind"));
        assert_eq!(response_int(&bind, "port"), Some(443));

        let Message::Dictionary(sync) = request_message(&HelperRequest::SyncHosts(vec![
            "api.example.test".to_owned(),
            "web.example.test".to_owned(),
        ])) else {
            panic!("sync-hosts request must be a dictionary");
        };
        assert_eq!(
            response_string(&sync, "command").as_deref(),
            Some("sync_hosts")
        );
        let domains_key = CString::new("domains").expect("static");
        let Some(Message::Array(domains)) = sync.get(&domains_key) else {
            panic!("sync-hosts request must carry a domain array");
        };
        assert_eq!(domains.len(), 2);
    }

    #[test]
    fn probe_accepts_current_success_response_without_fd() {
        let message = Message::Dictionary(response(HelperStatus::Success));
        assert!(
            parse_response(HelperCommand::Probe, &message)
                .expect("probe success")
                .is_none()
        );
        assert!(
            parse_response(HelperCommand::SyncHosts, &message)
                .expect("host sync success")
                .is_none()
        );
    }

    fn bind_reply() -> (Message, std::net::SocketAddr) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("disposable listener");
        let address = listener.local_addr().expect("listener address");
        let mut dict = response(HelperStatus::Success);
        dict.insert(
            CString::new("fd").expect("static"),
            Message::ReceivedFd(xpc_connection::ReceivedFd::from(OwnedFd::from(listener))),
        );
        (Message::Dictionary(dict), address)
    }

    #[test]
    fn bind_reply_remains_owned_after_response_is_dropped() {
        let (message, address) = bind_reply();
        let fd = parse_response(HelperCommand::Bind, &message)
            .expect("valid response")
            .expect("owned listener");
        drop(message);
        let listener = std::net::TcpListener::from(fd);
        assert_eq!(listener.local_addr().expect("still open"), address);
    }

    #[test]
    fn cleanup_failure_releases_successful_bind_reply() {
        let (message, address) = bind_reply();
        let result = parse_response(HelperCommand::Bind, &message);
        drop(message);
        let error = finish_request(
            result,
            Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "late cancellation",
            )),
        )
        .expect_err("incomplete cleanup must be visible");
        assert!(error.to_string().contains("request was not retried"));
        let _rebound = std::net::TcpListener::bind(address).expect("reply descriptor was closed");
    }

    #[test]
    fn rejected_response_does_not_leak_received_descriptor() {
        let (mut message, address) = bind_reply();
        let Message::Dictionary(ref mut dict) = message else {
            unreachable!()
        };
        insert_int(dict, "protocol_version", i64::from(PROTOCOL_VERSION + 1));
        assert!(parse_response(HelperCommand::Bind, &message).is_err());
        drop(message);
        let _rebound =
            std::net::TcpListener::bind(address).expect("rejected descriptor was closed");
    }

    #[test]
    fn response_and_cleanup_failures_are_both_retained() {
        let error = finish_request(
            Err(anyhow::anyhow!("original helper rejection")),
            Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "late cancellation",
            )),
        )
        .expect_err("both errors");
        let chain = format!("{error:#}");
        assert!(chain.contains("original helper rejection"));
        assert!(chain.contains("late cancellation"));
    }

    #[test]
    fn wrong_or_missing_protocol_requires_setup() {
        let mut wrong = response(HelperStatus::Success);
        insert_int(
            &mut wrong,
            "protocol_version",
            i64::from(PROTOCOL_VERSION + 1),
        );
        let error = parse_response(HelperCommand::Probe, &Message::Dictionary(wrong))
            .expect_err("wrong protocol must fail");
        assert!(error.to_string().contains("protocol mismatch"));
        assert!(error.to_string().contains("sudo locald admin setup"));

        let mut missing = response(HelperStatus::Success);
        missing.remove(&CString::new("protocol_version").expect("static"));
        assert!(
            parse_response(HelperCommand::Probe, &Message::Dictionary(missing))
                .expect_err("missing protocol must fail")
                .to_string()
                .contains("sudo locald admin setup")
        );
    }

    #[test]
    fn authentication_error_is_actionable() {
        let mut dict = response(HelperStatus::Error);
        insert_string(
            &mut dict,
            "error_code",
            HelperErrorCode::AuthenticationFailed.as_str(),
        );
        insert_string(&mut dict, "message", "code requirement mismatch");
        let error = parse_response(HelperCommand::Probe, &Message::Dictionary(dict))
            .expect_err("authentication must fail");
        assert!(error.to_string().contains("authentication_failed"));
        assert!(error.to_string().contains("sudo locald admin setup"));
    }

    #[test]
    fn unknown_error_code_is_preserved_for_diagnostics() {
        let mut dict = response(HelperStatus::Error);
        insert_string(&mut dict, "error_code", "future_policy_failure");
        insert_string(&mut dict, "message", "future helper detail");

        let error = parse_response(HelperCommand::Probe, &Message::Dictionary(dict))
            .expect_err("unknown helper error code must fail");

        assert!(error.to_string().contains("future_policy_failure"));
        assert!(error.to_string().contains("future helper detail"));
    }

    #[test]
    fn unavailable_helper_requires_setup() {
        let error = helper_unavailable(&anyhow::anyhow!("connection closed"));
        assert!(error.to_string().contains("connection closed"));
        assert!(error.to_string().contains("sudo locald admin setup"));
    }

    #[test]
    fn policy_and_mutation_errors_have_specific_remediation() {
        for (code, expected, excludes_setup) in [
            (
                HelperErrorCode::RootBindDenied,
                "without sudo as the configured user",
                true,
            ),
            (
                HelperErrorCode::CallerUserMismatch,
                "intended console-user session",
                false,
            ),
            (
                HelperErrorCode::ConsoleUserMismatch,
                "active console session",
                true,
            ),
            (HelperErrorCode::BindFailed, "address already in use", true),
        ] {
            let mut dict = response(HelperStatus::Error);
            insert_string(&mut dict, "error_code", code.as_str());
            insert_string(&mut dict, "message", "address already in use");
            let error = parse_response(HelperCommand::Bind, &Message::Dictionary(dict))
                .expect_err("helper rejection must fail");
            assert!(error.to_string().contains(expected));
            if excludes_setup {
                assert!(!error.to_string().contains("sudo locald admin setup"));
            }
        }
    }

    #[test]
    fn invalid_complete_host_set_is_rejected_before_xpc() {
        let error =
            validate_complete_host_set(&["z.example.test".to_owned(), "a.example.test".to_owned()])
                .expect_err("out-of-order complete set must fail");
        assert!(error.to_string().contains("sorted and unique"));

        let mut root = response(HelperStatus::Error);
        insert_string(
            &mut root,
            "error_code",
            HelperErrorCode::RootHostsMutationDenied.as_str(),
        );
        insert_string(&mut root, "message", "root cannot mutate managed hosts");
        let error = parse_response(HelperCommand::SyncHosts, &Message::Dictionary(root))
            .expect_err("root host mutation must fail");
        assert!(error.to_string().contains("without sudo"));

        for code in [
            HelperErrorCode::InvalidHostSet,
            HelperErrorCode::HostsReadFailed,
            HelperErrorCode::HostsWriteFailed,
        ] {
            let mut dict = response(HelperStatus::Error);
            insert_string(&mut dict, "error_code", code.as_str());
            insert_string(&mut dict, "message", "injected host operation failure");
            let error = parse_response(HelperCommand::SyncHosts, &Message::Dictionary(dict))
                .expect_err("host operation rejection must fail");
            assert!(error.to_string().contains(code.as_str()));
            assert!(
                error
                    .to_string()
                    .contains("injected host operation failure")
            );
        }
    }
}
