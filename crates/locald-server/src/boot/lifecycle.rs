use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Result;
use tracing::{error, info, warn};

use super::ShutdownReason;
use super::catalog_lock::{self, CatalogWriterLock};
use super::{listeners, policy, recovery};
use crate::container::ContainerManager;
use crate::ipc;

pub(super) async fn async_main(
    version: String,
    log_tx: tokio::sync::broadcast::Sender<locald_core::ipc::LogEntry>,
    catalog_writer_lock: CatalogWriterLock,
    control: Arc<locald_utils::daemon::Control>,
) -> Result<()> {
    let progress = control.handle();
    let executable = std::env::current_exe().ok();
    info!(
        "locald-server starting... (version: {}, pid: {}, executable: {})",
        version,
        std::process::id(),
        executable
            .as_ref()
            .map_or_else(|| "<unknown>".into(), |path| path.display().to_string())
    );

    let startup_policy = policy::load_startup_policy(&progress).await?;
    let (manager, notify_path) =
        recovery::recover_catalog_and_manager(startup_policy.sandbox, log_tx, &progress).await?;
    manager.spawn_metrics_collector();

    let data_dir = directories::ProjectDirs::from("com", "locald", "locald")
        .map(|dirs| dirs.data_local_dir().to_path_buf())
        .unwrap_or_else(|| PathBuf::from(".locald"));
    let container_manager = Arc::new(ContainerManager::new(&data_dir));

    listeners::start_notify_server(&manager, notify_path).await?;

    let restore_plan = recovery::recover_previous_runtime(&manager, &progress).await?;
    let front_door = listeners::bind_front_door(&manager, &startup_policy, &progress).await?;
    let front_door_ports = front_door.ports;

    // From this point every cancellation must clean up managed services: HTTP
    // and publisher requests can activate a project before ordinary IPC binds.
    progress.stage("starting request service");
    progress.begin_activation()?;

    listeners::spawn_front_door_servers(front_door);

    let (mut publisher_server, publisher_discovery) = listeners::activate_publisher_transport(
        &manager,
        &startup_policy,
        front_door_ports,
        &progress,
    )
    .await;

    let mut publisher_changes = manager.publisher_authority().subscribe_changes();
    let publisher_event_sender = manager.event_sender.clone();
    let publisher_projection_handle = tokio::spawn(async move {
        while publisher_changes.changed().await.is_ok() {
            let _ = publisher_event_sender.send(locald_core::ipc::Event::ServiceListChanged);
        }
    });

    // Only after catalogued origins agree with the bound listeners may any
    // lifecycle request, policy restoration, or background convergence run.
    // Serialize activation with lifecycle Stop before any request handler,
    // restoration task or maintenance worker can launch a project child.
    let (shutdown_tx, mut shutdown_rx) = tokio::sync::mpsc::channel::<ShutdownReason>(1);
    let mut ipc_handle = tokio::spawn({
        let manager = manager.clone();
        let container_manager = container_manager.clone();
        let shutdown_tx = shutdown_tx.clone();
        let version = version.clone();
        let progress = progress.clone();
        async move {
            ipc::run_ipc_server(
                manager,
                container_manager,
                shutdown_tx,
                version,
                publisher_discovery,
                progress,
            )
            .await
        }
    });

    let restore_manager = manager.clone();
    tokio::spawn(async move {
        restore_manager
            .restore_policy_owned_projects(restore_plan)
            .await;
    });

    let manager_reaper = manager.clone();
    tokio::spawn(async move {
        loop {
            manager_reaper.wait_for_availability_maintenance().await;
            if manager_reaper.is_shutting_down() {
                break;
            }
            let retry_dispatch = manager_reaper
                .converge_due_project_availability_retries()
                .await;
            if manager_reaper.is_shutting_down() {
                break;
            }
            // Keep retry claims withheld through the global sweep. This keeps
            // later queued retries from becoming due again while an earlier
            // ordinary lifecycle convergence is still running.
            manager_reaper
                .converge_all_project_availability_after_retry_dispatch(retry_dispatch)
                .await;
        }
    });

    tokio::spawn({
        let container_manager = container_manager.clone();
        let shutdown_tx = shutdown_tx.clone();
        async move {
            watch_for_upgrade(container_manager, shutdown_tx).await;
        }
    });

    let (reason, ipc_joined) = tokio::select! {
        () = progress.stopped() => {
            info!("Lifecycle control requested shutdown");
            (ShutdownReason::Stop, false)
        },
        _ = tokio::signal::ctrl_c() => {
            info!("Received Ctrl+C, shutting down");
            (ShutdownReason::Stop, false)
        },
        r = shutdown_rx.recv() => {
            info!("Received shutdown signal");
            (r.unwrap_or(ShutdownReason::Stop), false)
        },
        result = &mut ipc_handle => {
            match result {
                Ok(Err(error)) => error!("IPC server failed: {error}"),
                Ok(Ok(())) => info!("IPC server exited normally"),
                Err(error) => error!("IPC server task panicked: {error}"),
            }
            (ShutdownReason::Stop, true)
        }
    };

    if !ipc_joined {
        ipc_handle.abort();
        let _ = ipc_handle.await;
    }
    // An already-accepted connection can still be waiting to start its run.
    // Close admission before draining; retained tasks must finish before exec.
    container_manager.begin_shutdown();
    // Retire publisher authority before waiting for accepted publisher
    // connections. This wakes readiness/preparation waiters and prevents a
    // request already admitted by the socket from committing after shutdown.
    manager.publisher_authority().shutdown().await;
    if let Some(server) = publisher_server.take()
        && let Err(error) = server.shutdown().await
    {
        warn!(error = %error, "failed to stop publisher transport cleanly");
    }
    publisher_projection_handle.abort();
    let _ = publisher_projection_handle.await;

    info!("Stopping all services...");
    loop {
        // Subscribe before attempting cleanup so an explicit retry cannot get
        // lost between a failed attempt and the wait below. Retain the manager,
        // catalog and lifecycle lease while any app's exit remains unconfirmed.
        let retry = progress.next_stop_request();
        let (services, containers) = tokio::join!(
            locald_utils::startup::measure_async("shutdown.managed_services", manager.shutdown()),
            locald_utils::startup::measure_async(
                "shutdown.ad_hoc_containers",
                container_manager.shutdown()
            ),
        );
        let shutdown = match (services, containers) {
            (Ok(()), Ok(())) => Ok(()),
            (Err(services), Err(containers)) => Err(services.context(format!(
                "ad hoc container shutdown also incomplete: {containers:#}"
            ))),
            (Err(error), _) | (_, Err(error)) => Err(error),
        };
        match shutdown {
            Ok(()) => break,
            Err(error) => {
                progress.shutdown_blocked();
                error!(
                    error = %error,
                    "App shutdown is incomplete. locald is retaining ownership and will not restart. Resolve the reported error, then run `locald server shutdown` to retry."
                );
                retry.await;
            }
        }
    }

    if let Ok(path) = locald_utils::ipc::socket_path() {
        let _ = tokio::fs::remove_file(path).await;
    }

    if matches!(reason, ShutdownReason::Restart) {
        catalog_lock::exec_restart(&catalog_writer_lock, &control, &progress)?;
    }

    info!("locald-server stopped");
    Ok(())
}

async fn watch_for_upgrade(
    container_manager: Arc<ContainerManager>,
    shutdown_tx: tokio::sync::mpsc::Sender<ShutdownReason>,
) {
    let exe_path = match std::env::current_exe() {
        Ok(path) => path,
        Err(error) => {
            error!("Failed to get current exe path: {}", error);
            return;
        }
    };

    let initial_mtime = match std::fs::metadata(&exe_path).and_then(|meta| meta.modified()) {
        Ok(mtime) => mtime,
        Err(error) => {
            error!("Failed to get exe metadata: {}", error);
            return;
        }
    };

    let mut interval = tokio::time::interval(std::time::Duration::from_secs(5));

    loop {
        interval.tick().await;

        let current_mtime = match std::fs::metadata(&exe_path).and_then(|meta| meta.modified()) {
            Ok(mtime) => mtime,
            Err(_) => continue,
        };

        if current_mtime != initial_mtime {
            info!("Detected binary upgrade.");

            let active = container_manager.active_count();
            if active == 0 {
                info!("No active ephemeral tasks. Initiating restart...");
                let _ = shutdown_tx.send(ShutdownReason::Restart).await;
                break;
            }
            info!("Deferring restart: {} active ephemeral tasks.", active);
        }
    }
}
