use std::path::Path;
use std::sync::Arc;

use anyhow::Result;
use locald_core::config::LocaldConfig;
use locald_core::ipc::{DaemonIdentity, EnsureProjectResult};
use locald_core::{IpcRequest, IpcResponse};
use tokio::net::UnixStream;
use tokio::sync::mpsc::Sender;

use super::PublisherTransportDiscovery;
use super::auth;
use super::stream;
use crate::ShutdownReason;
use crate::container::ContainerManager;
use crate::manager::ProcessManager;

pub(super) fn publisher_protocol_info_response(
    discovery: &PublisherTransportDiscovery,
) -> IpcResponse {
    match discovery {
        PublisherTransportDiscovery::Inactive => IpcResponse::PublishedEndpointProtocolUnavailable,
        PublisherTransportDiscovery::Active(info) => {
            IpcResponse::PublishedEndpointProtocolInfo(info.clone())
        }
    }
}

pub(super) async fn ensure_project_response(
    manager: &ProcessManager,
    project_path: &Path,
    result: Result<EnsureProjectResult>,
) -> IpcResponse {
    match result {
        Ok(result) => IpcResponse::ProjectEnsured(result),
        Err(error) => match manager
            .ensure_project_superseded_result(project_path, &error)
            .await
        {
            Ok(Some(result)) => IpcResponse::ProjectEnsureSuperseded(result),
            Ok(None) => IpcResponse::Error(format!("{error:#}")),
            Err(projection_error) => IpcResponse::Error(format!(
                "{error:#}; failed to project the superseding lifecycle state: {projection_error:#}"
            )),
        },
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) enum RetiredRequest {
    Start,
    RegistryPin,
    RegistryUnpin,
    ProjectAttach,
    ProjectDetach,
    ProjectForceStart,
    ProjectForceStop,
}

pub(super) fn retired_request_error(retired: RetiredRequest) -> IpcResponse {
    let message = match retired {
        RetiredRequest::Start => {
            "`start` has been retired; use `locald up` (EnsureProject) instead"
        }
        RetiredRequest::RegistryPin => {
            "`registry pin` has been retired; use `locald pin` (SetAlwaysOn) instead"
        }
        RetiredRequest::RegistryUnpin => {
            "`registry unpin` has been retired; use `locald unpin` (SetAlwaysOn) instead"
        }
        RetiredRequest::ProjectAttach => {
            "`project attach` has been retired; use `locald up` (EnsureProject) or `locald project editor ensure` instead"
        }
        RetiredRequest::ProjectDetach => {
            "`project detach` has been retired; use `locald stop` (PauseProject) or `locald project editor release` instead"
        }
        RetiredRequest::ProjectForceStart => {
            "`project start` has been retired; use `locald up` (EnsureProject) instead"
        }
        RetiredRequest::ProjectForceStop => {
            "`project stop` has been retired; use `locald stop` (PauseProject) instead"
        }
    };
    IpcResponse::Error(message.to_owned())
}

fn ok_or_error(result: Result<()>) -> IpcResponse {
    map_or_error(result, |()| IpcResponse::Ok)
}

fn map_or_error<T>(result: Result<T>, map: impl FnOnce(T) -> IpcResponse) -> IpcResponse {
    match result {
        Ok(value) => map(value),
        Err(error) => IpcResponse::Error(format!("{error:#}")),
    }
}

#[allow(clippy::large_futures, clippy::large_stack_frames)]
pub(super) async fn handle_connection(
    mut stream: UnixStream,
    manager: ProcessManager,
    container_manager: Arc<ContainerManager>,
    shutdown_tx: Sender<ShutdownReason>,
    version: String,
    publisher_transport: PublisherTransportDiscovery,
) -> Result<()> {
    let Some(request) = stream::read_request(&mut stream).await? else {
        return Ok(());
    };
    tracing::debug!("Received request: {:?}", request);

    let response = match request {
        IpcRequest::RunContainer {
            image,
            command,
            interactive,
            detached,
        } => {
            return stream::handle_run_container(
                &mut stream,
                container_manager,
                image,
                command,
                interactive,
                detached,
            )
            .await;
        }
        IpcRequest::Logs {
            service,
            project_path,
            mode,
        } => {
            return stream::handle_logs(&mut stream, &manager, service, project_path, mode).await;
        }
        IpcRequest::EnsureProject {
            project_path,
            demand,
            verbose: true,
            launch_path,
        } => {
            return stream::handle_ensure_project_stream(
                &mut stream,
                &manager,
                project_path,
                demand,
                launch_path,
            )
            .await;
        }
        IpcRequest::EnsureProject {
            project_path,
            demand,
            verbose: false,
            launch_path,
        } => match auth::validate_and_authenticate_ensure_request(&stream, &demand, launch_path) {
            Ok(launch_path) => {
                let result = manager
                    .ensure_project_from_ipc(project_path.clone(), demand, launch_path)
                    .await;
                ensure_project_response(&manager, &project_path, result).await
            }
            Err(error) => IpcResponse::Error(format!("{error:#}")),
        },
        IpcRequest::TryProject {
            project_path,
            command,
            name,
            launch_path,
        } => match auth::authenticate_same_daemon_user_with_pid(&stream) {
            Err(error) => IpcResponse::Error(format!("{error:#}")),
            Ok(_) => {
                let manager = manager.clone();
                // The accepted start continues even if its CLI disconnects.
                let result = tokio::spawn(async move {
                    manager
                        .try_project(project_path, command, name, launch_path)
                        .await
                })
                .await?;
                map_or_error(result, IpcResponse::ProjectEnsured)
            }
        },
        IpcRequest::SaveDraft {
            project_path,
            configuration,
        } => match auth::authenticate_same_daemon_user_with_pid(&stream) {
            Err(error) => IpcResponse::Error(format!("{error:#}")),
            Ok(_) => ok_or_error(manager.save_draft(project_path, &configuration).await),
        },
        IpcRequest::DiscardDraft { project_path } => {
            match auth::authenticate_same_daemon_user_with_pid(&stream) {
                Err(error) => IpcResponse::Error(format!("{error:#}")),
                Ok(_) => ok_or_error(manager.discard_draft(project_path).await),
            }
        }
        IpcRequest::Ping => IpcResponse::Pong,
        IpcRequest::GetVersion => IpcResponse::Version(version),
        IpcRequest::GetDaemonIdentity => match std::env::current_exe() {
            Ok(executable) => IpcResponse::DaemonIdentity(DaemonIdentity {
                version,
                pid: std::process::id(),
                executable,
            }),
            Err(error) => {
                IpcResponse::Error(format!("failed to resolve daemon executable: {error}"))
            }
        },
        IpcRequest::Stop { name } => ok_or_error(manager.stop(&name).await),
        IpcRequest::Restart { name } => ok_or_error(manager.restart(&name).await),
        IpcRequest::Reset { name } => ok_or_error(manager.reset(&name).await),
        IpcRequest::StopAll => ok_or_error(manager.stop_all().await),
        IpcRequest::RestartAll => ok_or_error(manager.restart_all().await),
        IpcRequest::Status => IpcResponse::Status(manager.list().await),
        IpcRequest::SyncHosts => ok_or_error(manager.sync_hosts().await),
        IpcRequest::Shutdown => {
            let _ = shutdown_tx.send(ShutdownReason::Stop).await;
            IpcResponse::Ok
        }
        IpcRequest::AiSchema => {
            let schema = schemars::schema_for!(LocaldConfig);
            let schema_json = serde_json::to_string_pretty(&schema)?;
            IpcResponse::AiSchema(schema_json)
        }
        IpcRequest::AiContext => {
            let status = manager.list().await;
            let context = serde_json::to_string_pretty(&status)?;
            IpcResponse::AiContext(context)
        }
        IpcRequest::RegistryList => {
            map_or_error(manager.registry_list().await, IpcResponse::RegistryList)
        }
        IpcRequest::RegistryClean => {
            map_or_error(manager.registry_clean().await, IpcResponse::RegistryCleaned)
        }
        IpcRequest::ProjectStatus { project_path } => map_or_error(
            manager.project_status(&project_path).await,
            IpcResponse::ProjectStatus,
        ),
        IpcRequest::ProjectRestart { project_path } => {
            ok_or_error(manager.restart_project(&project_path).await)
        }
        IpcRequest::ProjectList { filter } => {
            map_or_error(manager.project_list(filter).await, IpcResponse::ProjectList)
        }
        IpcRequest::EditorEnsureProject {
            project_path,
            editor,
        } => match auth::validate_editor_session(&stream, &editor) {
            Ok(()) => {
                let result = manager
                    .editor_ensure_project(project_path.clone(), &editor)
                    .await;
                ensure_project_response(&manager, &project_path, result).await
            }
            Err(error) => IpcResponse::Error(format!("{error:#}")),
        },
        IpcRequest::EditorRenewProject {
            project_path,
            editor,
        } => match auth::validate_editor_session(&stream, &editor) {
            Ok(()) => map_or_error(
                manager.editor_renew_project(&project_path, &editor).await,
                |renewed| {
                    if renewed {
                        IpcResponse::Ok
                    } else {
                        IpcResponse::Error(
                            "the VS Code window demand is no longer live; refocus the window or explicitly resume the project"
                                .to_owned(),
                        )
                    }
                },
            ),
            Err(error) => IpcResponse::Error(format!("{error:#}")),
        },
        IpcRequest::EditorReleaseProject {
            project_path,
            editor,
        } => match auth::validate_editor_session(&stream, &editor) {
            Ok(()) => ok_or_error(manager.editor_release_project(project_path, &editor).await),
            Err(error) => IpcResponse::Error(format!("{error:#}")),
        },
        IpcRequest::AgentInspectProject { context } => {
            match auth::validate_agent_adapter(&stream, &context) {
                Ok(()) => match manager.agent_inspect_project(&context).await {
                    Ok(status) => IpcResponse::AgentProject(status),
                    Err(error) => auth::agent_operation_error("inspection", &error),
                },
                Err(error) => auth::agent_authentication_error(&error),
            }
        }
        IpcRequest::AgentEnsureProject {
            context,
            launch_path,
        } => match auth::validate_agent_adapter(&stream, &context) {
            Ok(()) => match manager.agent_ensure_project(&context, launch_path).await {
                Ok(status) => IpcResponse::AgentProject(status),
                Err(error) => auth::agent_operation_error("ensure", &error),
            },
            Err(error) => auth::agent_authentication_error(&error),
        },
        IpcRequest::ResolvePublishedEndpointProject { project_locator } => {
            match auth::authenticate_same_daemon_user(&stream) {
                Ok(()) => map_or_error(
                    manager
                        .resolve_published_endpoint_project_instance(&project_locator)
                        .await,
                    IpcResponse::PublishedEndpointProject,
                ),
                Err(error) => IpcResponse::Error(format!("{error:#}")),
            }
        }
        IpcRequest::GetPublishedEndpointProtocolInfo => {
            match auth::authenticate_same_daemon_user(&stream) {
                Ok(()) => publisher_protocol_info_response(&publisher_transport),
                Err(error) => IpcResponse::Error(format!("{error:#}")),
            }
        }
        IpcRequest::RenewProjectDemand {
            project_path,
            demand,
        } => match auth::validate_generic_ensure_demand(&demand) {
            Ok(()) => map_or_error(
                manager
                    .project_renew_availability(&project_path, &demand)
                    .await,
                |renewed| {
                    if renewed {
                        IpcResponse::Ok
                    } else {
                        IpcResponse::Error(
                            "the project demand is no longer live; run `locald up` again"
                                .to_owned(),
                        )
                    }
                },
            ),
            Err(error) => IpcResponse::Error(format!("{error:#}")),
        },
        IpcRequest::PauseProject { project_path } => map_or_error(
            manager.project_pause_availability(&project_path).await,
            |_| IpcResponse::Ok,
        ),
        IpcRequest::SetAlwaysOn {
            project_path,
            enabled,
        } => ok_or_error(manager.project_set_always_on(&project_path, enabled).await),
        IpcRequest::GetServiceEnv { name } => map_or_error(
            manager.get_service_env(&name).await,
            IpcResponse::ServiceEnv,
        ),
        IpcRequest::Start { .. } => retired_request_error(RetiredRequest::Start),
        IpcRequest::RegistryPin { .. } => retired_request_error(RetiredRequest::RegistryPin),
        IpcRequest::RegistryUnpin { .. } => retired_request_error(RetiredRequest::RegistryUnpin),
        IpcRequest::ProjectAttach { .. } => retired_request_error(RetiredRequest::ProjectAttach),
        IpcRequest::ProjectDetach { .. } => retired_request_error(RetiredRequest::ProjectDetach),
        IpcRequest::ProjectForceStart { .. } => {
            retired_request_error(RetiredRequest::ProjectForceStart)
        }
        IpcRequest::ProjectForceStop { .. } => {
            retired_request_error(RetiredRequest::ProjectForceStop)
        }
    };

    stream::write_json(&mut stream, &response).await
}
