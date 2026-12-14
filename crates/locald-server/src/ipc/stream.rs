use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result};
use locald_core::ipc::{Event, LogEntry, LogMode, LogStream, MAX_IPC_REQUEST_BYTES};
use locald_core::{DemandKey, IpcRequest, IpcResponse, ProjectInstanceId};
use serde::Serialize;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::sync::broadcast;
use tracing::{error, info};

use super::auth;
use super::dispatch;
use crate::container::ContainerManager;
use crate::manager::{InstanceLogEntry, ProcessManager};

pub(super) async fn read_request(stream: &mut UnixStream) -> Result<Option<IpcRequest>> {
    let mut request_bytes = Vec::with_capacity(4096);
    let mut chunk = [0_u8; 4096];

    loop {
        let remaining = MAX_IPC_REQUEST_BYTES + 1 - request_bytes.len();
        let read_limit = remaining.min(chunk.len());
        let bytes_read = stream.read(&mut chunk[..read_limit]).await?;
        if bytes_read == 0 {
            if request_bytes.is_empty() {
                return Ok(None);
            }
            return serde_json::from_slice(&request_bytes)
                .context("daemon IPC request ended before a complete JSON value")
                .map(Some);
        }

        request_bytes.extend_from_slice(&chunk[..bytes_read]);
        anyhow::ensure!(
            request_bytes.len() <= MAX_IPC_REQUEST_BYTES,
            "daemon IPC request exceeds the {MAX_IPC_REQUEST_BYTES}-byte limit"
        );

        match serde_json::from_slice(&request_bytes) {
            Ok(request) => return Ok(Some(request)),
            Err(error) if error.is_eof() => {}
            Err(error) => return Err(error).context("invalid daemon IPC request"),
        }
    }
}

pub(super) async fn write_json(
    stream: &mut UnixStream,
    value: &(impl Serialize + Sync),
) -> Result<()> {
    let bytes = serde_json::to_vec(value)?;
    stream.write_all(&bytes).await?;
    Ok(())
}

pub(super) async fn write_ndjson_line(
    stream: &mut UnixStream,
    value: &(impl Serialize + Sync),
) -> Result<()> {
    let mut bytes = serde_json::to_vec(value)?;
    bytes.push(b'\n');
    stream.write_all(&bytes).await?;
    Ok(())
}

pub(super) async fn handle_run_container(
    stream: &mut UnixStream,
    container_manager: Arc<ContainerManager>,
    image: String,
    command: Option<Vec<String>>,
    interactive: bool,
    detached: bool,
) -> Result<()> {
    info!("Handling RunContainer: image={}", image);

    let (tx, mut rx) = tokio::sync::mpsc::channel(100);

    // Spawn the container run in a separate task so we can stream logs.
    let handle = tokio::spawn(async move {
        container_manager
            .run(&image, command, interactive, detached, Some(tx))
            .await
    });

    while let Some((line, is_stderr)) = rx.recv().await {
        let stream_type = if is_stderr {
            LogStream::Stderr
        } else {
            LogStream::Stdout
        };
        let event = Event::Log(LogEntry {
            timestamp: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs() as i64,
            service: "container".to_string(),
            instance_id: None,
            service_name: None,
            service_domain: None,
            stream: stream_type,
            message: line,
        });
        write_ndjson_line(stream, &event).await?;
    }

    let response = match handle.await? {
        Ok(()) => {
            info!("RunContainer succeeded");
            IpcResponse::Ok
        }
        Err(error) => {
            error!("RunContainer failed: {:?}", error);
            IpcResponse::Error(dispatch::classify_ipc_error(&error))
        }
    };
    write_ndjson_line(stream, &response).await
}

pub(super) async fn handle_logs(
    stream: &mut UnixStream,
    manager: &ProcessManager,
    service: Option<String>,
    project_path: Option<PathBuf>,
    mode: LogMode,
) -> Result<()> {
    let project_instance_id = match project_path {
        Some(project_path) => match manager.project_instance_for_logs(&project_path).await {
            Ok(instance_id) => Some(instance_id),
            Err(error) => {
                let message = project_logs_resolution_error(&project_path, &error);
                write_ndjson_line(
                    stream,
                    &IpcResponse::Error(locald_core::IpcError::internal(message)),
                )
                .await?;
                return Ok(());
            }
        },
        None => None,
    };

    if let Some(service_name) = service.as_deref()
        && let Err(error) = manager
            .reject_published_service_logs(project_instance_id, service_name)
            .await
    {
        write_ndjson_line(
            stream,
            &IpcResponse::Error(dispatch::classify_ipc_error(&error)),
        )
        .await?;
        return Ok(());
    }

    let mut subscription = subscribe_to_logs(
        project_instance_id,
        manager.log_sender(),
        manager.instance_log_sender(),
    );
    let recent = manager.get_recent_logs_for_instance(project_instance_id);

    for entry in recent {
        if !matches_service_filter(service.as_deref(), &entry) {
            continue;
        }
        write_ndjson_line(stream, &entry).await?;
    }

    if matches!(mode, LogMode::Snapshot) {
        return Ok(());
    }

    loop {
        match subscription.recv().await {
            Ok(entry) => {
                if !matches_service_filter(service.as_deref(), &entry) {
                    continue;
                }
                if write_ndjson_line(stream, &entry).await.is_err() {
                    break;
                }
            }
            Err(broadcast::error::RecvError::Lagged(_)) => {}
            Err(broadcast::error::RecvError::Closed) => break,
        }
    }
    Ok(())
}

pub(super) async fn handle_ensure_project_stream(
    stream: &mut UnixStream,
    manager: &ProcessManager,
    project_path: PathBuf,
    demand: DemandKey,
    launch_path: Option<String>,
) -> Result<()> {
    let launch_path =
        match auth::validate_and_authenticate_ensure_request(stream, &demand, launch_path) {
            Ok(launch_path) => launch_path,
            Err(error) => {
                write_ndjson_line(stream, &dispatch::unauthorized_error(&error)).await?;
                return Ok(());
            }
        };

    let (tx, mut rx) = tokio::sync::mpsc::channel(100);
    let task_manager = manager.clone();
    let response_project_path = project_path.clone();
    let handle = tokio::spawn(async move {
        task_manager
            .ensure_project_from_ipc_with_events(project_path, demand, launch_path, tx)
            .await
    });

    while let Some(event) = rx.recv().await {
        write_ndjson_line(stream, &event).await?;
    }

    let response =
        dispatch::ensure_project_response(manager, &response_project_path, handle.await?).await;
    write_ndjson_line(stream, &response).await
}

pub(super) fn matches_service_filter(filter: Option<&str>, entry: &LogEntry) -> bool {
    filter.is_none_or(|expected| {
        entry.service == expected
            || entry
                .service
                .strip_prefix(expected)
                .is_some_and(|suffix| suffix == ":build")
            || entry.service_name.as_deref() == Some(expected)
            || entry
                .service_name
                .as_deref()
                .and_then(|name| name.strip_prefix(expected))
                .is_some_and(|suffix| suffix == ":build")
    })
}

pub(super) fn project_logs_resolution_error(path: &Path, error: &anyhow::Error) -> String {
    format!(
        "project-scoped logs are unavailable for `{}`: {error:#}; run `locald up` from that project first, or run `locald logs` outside a locald project to inspect all daemon logs",
        path.display()
    )
}

pub(super) enum LogSubscription {
    Global(broadcast::Receiver<LogEntry>),
    Project {
        instance_id: ProjectInstanceId,
        receiver: broadcast::Receiver<InstanceLogEntry>,
    },
}

impl LogSubscription {
    pub(super) async fn recv(&mut self) -> Result<LogEntry, broadcast::error::RecvError> {
        match self {
            Self::Global(receiver) => receiver.recv().await,
            Self::Project {
                instance_id,
                receiver,
            } => loop {
                match receiver.recv().await {
                    Ok(scoped_entry) if scoped_entry.instance_id == *instance_id => {
                        return Ok(scoped_entry.entry);
                    }
                    Ok(_) => {}
                    Err(error) => return Err(error),
                }
            },
        }
    }
}

pub(super) fn subscribe_to_logs(
    project_instance_id: Option<ProjectInstanceId>,
    global_sender: &broadcast::Sender<LogEntry>,
    instance_sender: &broadcast::Sender<InstanceLogEntry>,
) -> LogSubscription {
    project_instance_id.map_or_else(
        || LogSubscription::Global(global_sender.subscribe()),
        |instance_id| LogSubscription::Project {
            instance_id,
            receiver: instance_sender.subscribe(),
        },
    )
}
