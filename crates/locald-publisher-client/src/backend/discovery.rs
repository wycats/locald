//! Authenticated ordinary daemon discovery over the locald command socket.

use super::unix_io::{
    COMMAND_IO, authenticate_peer_uid, connect_unix_before, poll_fd_before, write_all_before,
};
use super::{
    AuthenticatedDaemonDiscovery, AuthenticatedValue, BackendError, BackendErrorKind,
    COMMAND_EXCHANGE_TIMEOUT, MAX_COMMAND_RESPONSE_BYTES,
};
use locald_core::{IpcRequest, IpcResponse};
use locald_publisher_protocol::{AbsolutePath, ProjectInstanceId, PublishedEndpointProtocolInfo};
use nix::poll::PollFlags;
use std::io::Read as _;
use std::net::Shutdown;
use std::os::fd::AsFd as _;
use std::time::Instant;

/// Ordinary command-socket discovery backend used by the supported client.
#[derive(Debug, Clone, Copy, Default)]
pub struct UnixCommandSocketDiscovery;

impl AuthenticatedDaemonDiscovery for UnixCommandSocketDiscovery {
    fn protocol_info(
        &self,
        command_socket: &AbsolutePath,
    ) -> Result<AuthenticatedValue<PublishedEndpointProtocolInfo>, BackendError> {
        let (peer_uid, response) = exchange_command(
            command_socket,
            &IpcRequest::GetPublishedEndpointProtocolInfo,
        )?;
        match response {
            IpcResponse::PublishedEndpointProtocolInfo(info) => {
                info.validate().map_err(|error| {
                    BackendError::new(
                        BackendErrorKind::Protocol,
                        format!("daemon returned incompatible publisher policy: {error}"),
                    )
                })?;
                Ok(AuthenticatedValue {
                    peer_uid,
                    value: info,
                })
            }
            IpcResponse::PublishedEndpointProtocolUnavailable => Err(BackendError::new(
                BackendErrorKind::ProtocolUnavailable,
                "locald is not advertising the complete publisher transport; upgrade or restart locald",
            )),
            IpcResponse::Error(message) => Err(BackendError::new(
                BackendErrorKind::Protocol,
                format!("locald rejected publisher discovery: {message}"),
            )),
            _ => Err(BackendError::new(
                BackendErrorKind::Protocol,
                "locald returned an unexpected publisher discovery response variant",
            )),
        }
    }

    fn resolve_project(
        &self,
        command_socket: &AbsolutePath,
        project_locator: &AbsolutePath,
    ) -> Result<AuthenticatedValue<ProjectInstanceId>, BackendError> {
        let (peer_uid, response) = exchange_command(
            command_socket,
            &IpcRequest::ResolvePublishedEndpointProject {
                project_locator: project_locator.to_path_buf(),
            },
        )?;
        match response {
            IpcResponse::PublishedEndpointProject(instance) => {
                let value = instance.to_string().parse().map_err(|error| {
                    BackendError::new(
                        BackendErrorKind::Protocol,
                        format!("daemon returned an invalid project instance identity: {error}"),
                    )
                })?;
                Ok(AuthenticatedValue { peer_uid, value })
            }
            IpcResponse::Error(message) => Err(BackendError::new(
                BackendErrorKind::Protocol,
                format!("locald could not resolve the publisher project: {message}"),
            )),
            _ => Err(BackendError::new(
                BackendErrorKind::Protocol,
                "locald returned an unexpected project-resolution response variant",
            )),
        }
    }
}

fn exchange_command(
    command_socket: &AbsolutePath,
    request: &IpcRequest,
) -> Result<(u32, IpcResponse), BackendError> {
    let deadline = Instant::now()
        .checked_add(COMMAND_EXCHANGE_TIMEOUT)
        .ok_or_else(|| BackendError::new(BackendErrorKind::Io, "command deadline overflowed"))?;
    let mut stream = connect_unix_before(command_socket, deadline, &COMMAND_IO)?;
    let peer_uid = authenticate_peer_uid(&stream)?;
    let request = serde_json::to_vec(request).map_err(|error| {
        BackendError::new(
            BackendErrorKind::Protocol,
            format!("cannot encode locald discovery request: {error}"),
        )
    })?;
    if request.len() > MAX_COMMAND_RESPONSE_BYTES {
        return Err(BackendError::new(
            BackendErrorKind::Protocol,
            "locald discovery request exceeds the command IPC bound",
        ));
    }
    write_all_before(&mut stream, &request, deadline)?;
    stream.shutdown(Shutdown::Write).map_err(|error| {
        BackendError::new(
            BackendErrorKind::Unreachable,
            format!("cannot finish locald discovery request: {error}"),
        )
    })?;

    let mut response = Vec::new();
    loop {
        let mut chunk = [0_u8; 4096];
        let count = match stream.read(&mut chunk) {
            Ok(count) => count,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                poll_fd_before(stream.as_fd(), PollFlags::POLLIN, deadline, &COMMAND_IO)?;
                continue;
            }
            Err(error) => {
                return Err(BackendError::new(
                    BackendErrorKind::Unreachable,
                    format!("cannot read locald discovery response: {error}"),
                ));
            }
        };
        if count == 0 {
            break;
        }
        response.extend_from_slice(&chunk[..count]);
        if response.len() > MAX_COMMAND_RESPONSE_BYTES {
            return Err(BackendError::new(
                BackendErrorKind::Protocol,
                "locald discovery response exceeds the command IPC bound",
            ));
        }
    }
    if response.is_empty() {
        return Err(BackendError::new(
            BackendErrorKind::Unreachable,
            "locald closed discovery without a response",
        ));
    }
    serde_json::from_slice(&response)
        .map(|response| (peer_uid, response))
        .map_err(|error| {
            BackendError::new(
                BackendErrorKind::Protocol,
                format!("cannot decode locald discovery response: {error}"),
            )
        })
}
