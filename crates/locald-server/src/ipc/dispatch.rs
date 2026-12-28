use std::path::Path;
use std::sync::Arc;

use anyhow::Result;
use locald_core::ipc::{DaemonIdentity, EnsureProjectResult, IpcError, IpcErrorCode};
use locald_core::{IpcRequest, IpcResponse};
use tokio::net::UnixStream;
use tokio::sync::mpsc::Sender;

use super::PublisherTransportDiscovery;
use super::auth;
use super::stream;
use crate::ShutdownReason;
use crate::container::ContainerManager;
use crate::manager::{
    AmbiguousSelectorError, ExternallyManagedServiceError, ProcessManager, ServiceNotFoundError,
    VerificationBusyError,
};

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

pub(super) fn classify_ipc_error(error: &anyhow::Error) -> IpcError {
    let code = if error
        .chain()
        .any(<dyn std::error::Error>::is::<ServiceNotFoundError>)
    {
        IpcErrorCode::ServiceNotFound
    } else if error
        .chain()
        .any(<dyn std::error::Error>::is::<AmbiguousSelectorError>)
    {
        IpcErrorCode::AmbiguousSelector
    } else if error
        .chain()
        .any(<dyn std::error::Error>::is::<ExternallyManagedServiceError>)
    {
        IpcErrorCode::ExternallyManaged
    } else if error
        .chain()
        .any(<dyn std::error::Error>::is::<VerificationBusyError>)
    {
        IpcErrorCode::Busy
    } else {
        IpcErrorCode::Internal
    };
    IpcError::new(code, format!("{error:#}"))
}

pub(super) fn unauthorized_error(error: &anyhow::Error) -> IpcResponse {
    IpcResponse::Error(IpcError::new(
        IpcErrorCode::Unauthorized,
        format!("{error:#}"),
    ))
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
            Ok(None) => IpcResponse::Error(classify_ipc_error(&error)),
            Err(projection_error) => IpcResponse::Error(IpcError::internal(format!(
                "{error:#}; failed to project the superseding lifecycle state: {projection_error:#}"
            ))),
        },
    }
}

fn ok_or_error(result: Result<()>) -> IpcResponse {
    map_or_error(result, |()| IpcResponse::Ok)
}

fn map_or_error<T>(result: Result<T>, map: impl FnOnce(T) -> IpcResponse) -> IpcResponse {
    match result {
        Ok(value) => map(value),
        Err(error) => IpcResponse::Error(classify_ipc_error(&error)),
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
            Err(error) => unauthorized_error(&error),
        },
        IpcRequest::TryProject {
            project_path,
            command,
            name,
            launch_path,
        } => match auth::authenticate_same_daemon_user_with_pid(&stream) {
            Err(error) => unauthorized_error(&error),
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
            Err(error) => unauthorized_error(&error),
            Ok(_) => ok_or_error(manager.save_draft(project_path, &configuration).await),
        },
        IpcRequest::DiscardDraft { project_path } => {
            match auth::authenticate_same_daemon_user_with_pid(&stream) {
                Err(error) => unauthorized_error(&error),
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
            Err(error) => IpcResponse::Error(IpcError::internal(format!(
                "failed to resolve daemon executable: {error}"
            ))),
        },
        IpcRequest::Stop { name, project_path } => ok_or_error(
            manager
                .stop_for_project(project_path.as_deref(), &name)
                .await,
        ),
        IpcRequest::Restart { name, project_path } => ok_or_error(
            manager
                .restart_for_project(project_path.as_deref(), &name)
                .await,
        ),
        IpcRequest::Reset { name, project_path } => ok_or_error(
            manager
                .reset_for_project(project_path.as_deref(), &name)
                .await,
        ),
        IpcRequest::StopAll => ok_or_error(manager.stop_all().await),
        IpcRequest::RestartAll => ok_or_error(manager.restart_all().await),
        IpcRequest::Status => IpcResponse::Status(manager.list().await),
        IpcRequest::SyncHosts => ok_or_error(manager.sync_hosts().await),
        IpcRequest::Shutdown => {
            let _ = shutdown_tx.send(ShutdownReason::Stop).await;
            IpcResponse::Ok
        }
        IpcRequest::AiSchema => {
            let schema_json = crate::config_loader::ConfigLoader::compiled_capabilities()
                .project_config_schema_json()?;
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
        IpcRequest::RegistryForget { instance_id } => ok_or_error(
            manager
                .registry_forget(instance_id)
                .await
                .and_then(|removed| {
                    anyhow::ensure!(
                        removed,
                        "project instance {instance_id} was not found in the catalog"
                    );
                    Ok(())
                }),
        ),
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
            respect_pause,
        } => match auth::validate_editor_session(&stream, &editor).await {
            Ok(()) => {
                let result = if respect_pause {
                    manager
                        .editor_ensure_project_respecting_pause(project_path.clone(), &editor)
                        .await
                } else {
                    manager
                        .editor_ensure_project(project_path.clone(), &editor)
                        .await
                };
                ensure_project_response(&manager, &project_path, result).await
            }
            Err(error) => unauthorized_error(&error),
        },
        IpcRequest::EditorRenewProject {
            project_path,
            editor,
        } => match auth::validate_editor_session(&stream, &editor).await {
            Ok(()) => map_or_error(
                manager.editor_renew_project(&project_path, &editor).await,
                |renewed| {
                    if renewed {
                        IpcResponse::Ok
                    } else {
                        IpcResponse::Error(IpcError::internal(
                            "the VS Code window demand is no longer live; refocus the window or explicitly resume the project",
                        ))
                    }
                },
            ),
            Err(error) => unauthorized_error(&error),
        },
        IpcRequest::EditorReleaseProject {
            project_path,
            editor,
        } => match auth::validate_editor_session(&stream, &editor).await {
            Ok(()) => ok_or_error(manager.editor_release_project(project_path, &editor).await),
            Err(error) => unauthorized_error(&error),
        },
        IpcRequest::ResolvePublishedEndpointProject { project_locator } => {
            match auth::authenticate_same_daemon_user(&stream) {
                Ok(()) => map_or_error(
                    manager
                        .resolve_published_endpoint_project_instance(&project_locator)
                        .await,
                    IpcResponse::PublishedEndpointProject,
                ),
                Err(error) => unauthorized_error(&error),
            }
        }
        IpcRequest::GetPublishedEndpointProtocolInfo => {
            match auth::authenticate_same_daemon_user(&stream) {
                Ok(()) => publisher_protocol_info_response(&publisher_transport),
                Err(error) => unauthorized_error(&error),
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
                        IpcResponse::Error(IpcError::internal(
                            "the project demand is no longer live; run `locald up` again",
                        ))
                    }
                },
            ),
            Err(error) => unauthorized_error(&error),
        },
        IpcRequest::PauseProject { project_path } => map_or_error(
            manager.project_pause_availability(&project_path).await,
            |_| IpcResponse::Ok,
        ),
        IpcRequest::SetAlwaysOn {
            project_path,
            enabled,
        } => ok_or_error(manager.project_set_always_on(&project_path, enabled).await),
        IpcRequest::GetServiceEnv { name, project_path } => map_or_error(
            manager
                .get_service_env_for_project(project_path.as_deref(), &name)
                .await,
            IpcResponse::ServiceEnv,
        ),
    };

    stream::write_json(&mut stream, &response).await
}
