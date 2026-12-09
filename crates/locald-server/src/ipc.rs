mod auth;
mod dispatch;
mod stream;
#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests;

use std::sync::Arc;

use anyhow::Result;
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::mpsc::Sender;
use tracing::{error, info};

use crate::ShutdownReason;
use crate::container::ContainerManager;
use crate::manager::ProcessManager;

/// Discovery state for the dedicated external-publisher transport.
///
/// `Active` is supplied only after binding and validating the dedicated
/// publisher socket.
#[derive(Debug, Clone)]
pub(crate) enum PublisherTransportDiscovery {
    Inactive,
    Active(locald_publisher_protocol::PublishedEndpointProtocolInfo),
}

pub(crate) async fn run_ipc_server(
    manager: ProcessManager,
    container_manager: Arc<ContainerManager>,
    shutdown_tx: Sender<ShutdownReason>,
    version: String,
    publisher_transport: PublisherTransportDiscovery,
    progress: locald_utils::daemon::Handle,
) -> Result<()> {
    let (socket_path, listener) = locald_utils::startup::measure_async("startup.bind_ipc", async {
        let socket_path = locald_utils::ipc::socket_path()?;

        if tokio::fs::metadata(&socket_path).await.is_ok() {
            // Try to connect to see if it's alive.
            if UnixStream::connect(&socket_path).await.is_ok() {
                anyhow::bail!(
                    "Socket {} is already in use. Is locald-server already running?",
                    socket_path.display()
                );
            }
            // If we can't connect, it's likely a stale socket.
            tokio::fs::remove_file(&socket_path).await?;
        }

        let listener = UnixListener::bind(&socket_path)?;
        Ok::<_, anyhow::Error>((socket_path, listener))
    })
    .await?;
    progress.ready();
    info!("IPC server listening on {:?}", socket_path);

    loop {
        match listener.accept().await {
            Ok((stream, _addr)) => {
                let manager = manager.clone();
                let container_manager = container_manager.clone();
                let shutdown_tx = shutdown_tx.clone();
                let version = version.clone();
                let publisher_transport = publisher_transport.clone();
                tokio::spawn(handle_connection_task(
                    stream,
                    manager,
                    container_manager,
                    shutdown_tx,
                    version,
                    publisher_transport,
                ));
            }
            Err(error) => {
                error!("Error accepting connection: {}", error);
            }
        }
    }
}

// Keep the spawned connection boundary named so the accept loop and its
// per-connection error reporting remain explicit.
#[allow(clippy::large_futures)]
async fn handle_connection_task(
    stream: UnixStream,
    manager: ProcessManager,
    container_manager: Arc<ContainerManager>,
    shutdown_tx: Sender<ShutdownReason>,
    version: String,
    publisher_transport: PublisherTransportDiscovery,
) {
    if let Err(error) = dispatch::handle_connection(
        stream,
        manager,
        container_manager,
        shutdown_tx,
        version,
        publisher_transport,
    )
    .await
    {
        error!("Error handling connection: {}", error);
    }
}
