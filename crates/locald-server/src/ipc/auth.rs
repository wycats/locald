use std::ffi::{OsStr, OsString};
#[cfg(target_os = "macos")]
use std::os::fd::AsRawFd;
use std::path::Path;

use anyhow::{Context, Result};
use locald_core::project::EditorSession;
use locald_core::{AgentWorkspaceContext, DemandKey, IpcResponse};
use sysinfo::{ProcessRefreshKind, RefreshKind, System, UpdateKind};
use tokio::net::UnixStream;
use tracing::warn;

use crate::agent_context::AgentWorkspaceResolutionError;

pub(super) fn authenticated_peer_pid(stream: &UnixStream) -> Result<u32> {
    let credentials = stream
        .peer_cred()
        .context("failed to read kernel-authenticated IPC peer credentials")?;
    let pid = credentials
        .pid()
        .context("kernel-authenticated IPC peer credentials did not include a process ID")?;
    let pid = u32::try_from(pid).context("kernel-authenticated IPC peer process ID was invalid")?;
    anyhow::ensure!(pid > 0, "kernel-authenticated IPC peer process ID was zero");
    Ok(pid)
}

pub(super) fn ensure_peer_uid_matches_daemon(peer_uid: u32, daemon_uid: u32) -> Result<()> {
    anyhow::ensure!(
        peer_uid == daemon_uid,
        "local IPC peer UID {peer_uid} does not match locald daemon UID {daemon_uid}"
    );
    Ok(())
}

pub(super) fn authenticate_same_daemon_user(stream: &UnixStream) -> Result<()> {
    let credentials = stream
        .peer_cred()
        .context("failed to read kernel-authenticated local IPC peer credentials")?;
    ensure_peer_uid_matches_daemon(credentials.uid(), nix::unistd::geteuid().as_raw())
}

pub(super) fn authenticate_same_daemon_user_with_pid(stream: &UnixStream) -> Result<u32> {
    authenticate_same_daemon_user(stream)?;
    authenticated_peer_pid(stream)
}

pub(super) fn validate_generic_ensure_demand(demand: &DemandKey) -> Result<()> {
    demand
        .validate()
        .map_err(|error| anyhow::anyhow!("invalid EnsureProject demand: {error}"))?;
    anyhow::ensure!(
        !demand.has_owner(),
        "generic EnsureProject IPC accepts only ownerless demands; owner-bearing demands must be derived by an authenticated host adapter"
    );
    Ok(())
}

pub(super) fn authenticate_ensure_launch_path(
    stream: &UnixStream,
    demand: &DemandKey,
    launch_path: Option<String>,
) -> Result<Option<String>> {
    launch_path
        .map(|path| {
            authenticated_peer_pid(stream)?;
            anyhow::ensure!(
                demand.kind() == locald_core::DemandKind::ManualCli,
                "trusted launch PATH is accepted only for an explicit Manual CLI ensure"
            );
            Ok(path)
        })
        .transpose()
}

pub(super) fn validate_and_authenticate_ensure_request(
    stream: &UnixStream,
    demand: &DemandKey,
    launch_path: Option<String>,
) -> Result<Option<String>> {
    validate_generic_ensure_demand(demand)?;
    authenticate_ensure_launch_path(stream, demand, launch_path)
}

fn command_has_arg(command: &[OsString], expected: &str) -> bool {
    command.iter().any(|argument| argument == expected)
}

pub(super) fn is_supported_vscode_extension_host(
    name: &OsStr,
    executable: Option<&Path>,
    command: &[OsString],
) -> bool {
    if !command_has_arg(command, "--type=utility")
        || !command_has_arg(command, "--utility-sub-type=node.mojom.NodeService")
        || !command_has_arg(command, "--service-sandbox-type=none")
    {
        return false;
    }

    let Some(executable) = executable else {
        return false;
    };

    #[cfg(target_os = "macos")]
    {
        const HOSTS: [(&str, &str); 3] = [
            (
                "Code Helper (Plugin)",
                "/Applications/Visual Studio Code.app/Contents/Frameworks/Code Helper (Plugin).app/Contents/MacOS/Code Helper (Plugin)",
            ),
            (
                "Code - Insiders Helper (Plugin)",
                "/Applications/Visual Studio Code - Insiders.app/Contents/Frameworks/Code - Insiders Helper (Plugin).app/Contents/MacOS/Code - Insiders Helper (Plugin)",
            ),
            (
                "VSCodium Helper (Plugin)",
                "/Applications/VSCodium.app/Contents/Frameworks/VSCodium Helper (Plugin).app/Contents/MacOS/VSCodium Helper (Plugin)",
            ),
        ];
        HOSTS.iter().any(|(expected_name, expected_path)| {
            name == *expected_name && executable == Path::new(expected_path)
        })
    }

    #[cfg(target_os = "linux")]
    {
        const HOSTS: [(&str, &str); 5] = [
            ("code", "/usr/share/code/code"),
            ("code", "/usr/lib/code/code"),
            ("code-insiders", "/usr/share/code-insiders/code-insiders"),
            ("codium", "/usr/share/codium/codium"),
            ("code", "/opt/visual-studio-code/code"),
        ];
        HOSTS.iter().any(|(expected_name, expected_path)| {
            name == *expected_name && executable == Path::new(expected_path)
        })
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (name, executable);
        false
    }
}

pub(super) fn validate_editor_process_chain(
    peer_pid: u32,
    host_pid: u32,
    expected_uid: u32,
) -> Result<()> {
    let system = System::new_with_specifics(
        RefreshKind::nothing().with_processes(
            ProcessRefreshKind::nothing()
                .with_user(UpdateKind::OnlyIfNotSet)
                .with_cmd(UpdateKind::OnlyIfNotSet)
                .with_exe(UpdateKind::OnlyIfNotSet),
        ),
    );
    let peer = sysinfo::Pid::from_u32(peer_pid);
    let host = sysinfo::Pid::from_u32(host_pid);
    let peer_process = system
        .process(peer)
        .context("kernel-authenticated editor IPC peer process was no longer live")?;
    anyhow::ensure!(
        peer_process.parent() == Some(host),
        "VS Code host PID {host_pid} is not the direct parent of kernel-authenticated IPC peer PID {peer_pid}"
    );
    let host_process = system
        .process(host)
        .context("declared VS Code host process was no longer live")?;
    let declared_owner = host_process
        .user_id()
        .context("declared VS Code host process owner was unavailable")?;
    anyhow::ensure!(
        declared_owner.to_string() == expected_uid.to_string(),
        "VS Code host PID {host_pid} does not belong to locald daemon UID {expected_uid}"
    );
    anyhow::ensure!(
        is_supported_vscode_extension_host(
            host_process.name(),
            host_process.exe(),
            host_process.cmd()
        ),
        "VS Code host PID {host_pid} is not a supported VS Code extension-host process"
    );
    Ok(())
}

pub(super) fn validate_editor_session_with<ValidateProcess>(
    stream: &UnixStream,
    editor: &EditorSession,
    validate_process: ValidateProcess,
) -> Result<()>
where
    ValidateProcess: FnOnce(u32, u32, u32) -> Result<()>,
{
    editor.validate()?;
    let socket_owner_uid = stream
        .peer_cred()
        .context("failed to read kernel-authenticated editor IPC credentials")?
        .uid();
    let daemon_uid = nix::unistd::geteuid().as_raw();
    anyhow::ensure!(
        socket_owner_uid == daemon_uid,
        "VS Code adapter UID {socket_owner_uid} does not match locald daemon UID {daemon_uid}"
    );
    let cli_process_id = authenticated_peer_pid(stream)?;
    validate_process(cli_process_id, editor.host_pid(), daemon_uid)?;
    Ok(())
}

pub(super) fn validate_editor_session(stream: &UnixStream, editor: &EditorSession) -> Result<()> {
    validate_editor_session_with(stream, editor, validate_editor_process_chain)
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
fn authenticated_peer_audit_token(stream: &UnixStream) -> Result<[u8; 32]> {
    let mut token = [0_u8; 32];
    let mut length =
        libc::socklen_t::try_from(token.len()).context("audit token length was invalid")?;
    let result = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_LOCAL,
            libc::LOCAL_PEERTOKEN,
            token.as_mut_ptr().cast(),
            &raw mut length,
        )
    };
    if result == -1 {
        return Err(std::io::Error::last_os_error())
            .context("failed to read kernel-authenticated agent-adapter audit token");
    }
    anyhow::ensure!(
        usize::try_from(length).ok() == Some(token.len()),
        "kernel-authenticated agent-adapter audit token had an invalid length"
    );
    Ok(token)
}

#[cfg(target_os = "macos")]
pub(super) fn validate_agent_adapter_credential(
    stream: &UnixStream,
    daemon_executable: &Path,
) -> Result<()> {
    let requirement =
        locald_helper_protocol::code_signing::designated_requirement_for_path(daemon_executable)
            .context("failed to derive the running locald code requirement")?;
    let audit_token = authenticated_peer_audit_token(stream)?;
    locald_helper_protocol::code_signing::audit_token_satisfies_requirement(
        &audit_token,
        &requirement,
    )
    .context("agent adapter does not satisfy the running locald code requirement")
}

#[cfg(not(target_os = "macos"))]
pub(super) fn validate_agent_adapter_credential(
    _stream: &UnixStream,
    _daemon_executable: &Path,
) -> Result<()> {
    // Executable-path equality is not an authentication boundary on platforms
    // where same-UID callers can inject code into an otherwise approved image.
    anyhow::bail!(
        "ambient agent adapter authentication requires macOS audit-token code signing in this release"
    )
}

pub(super) fn validate_agent_adapter_with<ValidateProcess>(
    stream: &UnixStream,
    context: &AgentWorkspaceContext,
    validate_process: ValidateProcess,
) -> Result<()>
where
    ValidateProcess: FnOnce(u32, u32, &Path) -> Result<()>,
{
    context.validate().map_err(anyhow::Error::new)?;
    let credentials = stream
        .peer_cred()
        .context("failed to read kernel-authenticated agent-adapter IPC credentials")?;
    let daemon_uid = nix::unistd::geteuid().as_raw();
    anyhow::ensure!(
        credentials.uid() == daemon_uid,
        "agent adapter UID {} does not match locald daemon UID {daemon_uid}",
        credentials.uid()
    );
    let peer_pid = authenticated_peer_pid(stream)?;
    let daemon_executable =
        std::env::current_exe().context("failed to resolve the running locald executable")?;
    validate_process(peer_pid, daemon_uid, &daemon_executable)
}

pub(super) fn validate_agent_adapter(
    stream: &UnixStream,
    context: &AgentWorkspaceContext,
) -> Result<()> {
    validate_agent_adapter_with(stream, context, |_, _, daemon_executable| {
        validate_agent_adapter_credential(stream, daemon_executable)
    })
}

pub(super) fn agent_authentication_error(error: &anyhow::Error) -> IpcResponse {
    warn!("Rejected ambient agent adapter: {error:#}");
    IpcResponse::Error(
        "locald rejected the agent adapter; restart it from the installed locald executable"
            .to_owned(),
    )
}

pub(super) fn agent_operation_error(operation: &str, error: &anyhow::Error) -> IpcResponse {
    warn!("Ambient agent {operation} failed: {error:#}");
    if let Some(resolution) = error.downcast_ref::<AgentWorkspaceResolutionError>() {
        return IpcResponse::Error(format!(
            "ambient project {operation} failed: {}",
            resolution.safe_message()
        ));
    }
    IpcResponse::Error(format!(
        "ambient project {operation} failed; inspect `locald status` and project logs for details"
    ))
}
