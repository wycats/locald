use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Result;
use tracing::{error, info, warn};

use super::policy::{
    PublisherWakePolicy, StartupPolicy, publisher_transport_activation_allowed,
    publisher_wake_policy,
};
use crate::ipc::PublisherTransportDiscovery;
use crate::manager::ProcessManager;
use crate::proxy::ProxyManager;
use crate::{publisher_dispatch, publisher_transport, tls};

#[derive(Debug, Clone, Copy)]
pub(super) struct FrontDoorPorts {
    pub(super) http: Option<u16>,
    pub(super) https: Option<u16>,
}

pub(super) struct BoundFrontDoor {
    proxy: Arc<ProxyManager>,
    listener_http: Option<tokio::net::TcpListener>,
    listener_https: Option<std::net::TcpListener>,
    pub(super) ports: FrontDoorPorts,
}

#[allow(clippy::unused_async)]
pub(super) async fn start_notify_server(
    manager: &ProcessManager,
    notify_path: PathBuf,
) -> Result<()> {
    // Notify Server (Linux only - uses Unix datagram sockets with peer credentials)
    #[cfg(target_os = "linux")]
    {
        let (notify_tx, mut notify_rx) = tokio::sync::mpsc::channel(100);
        let notify_server = match locald_utils::notify::NotifyServer::new(notify_path).await {
            Ok(server) => server,
            Err(error) => {
                error!("Failed to bind notify socket: {error}");
                return Err(error);
            }
        };

        tokio::spawn(async move {
            notify_server.run(notify_tx).await;
        });

        let manager_clone = manager.clone();
        tokio::spawn(async move {
            while let Some((pid, _msg)) = notify_rx.recv().await {
                manager_clone.handle_notify(pid).await;
            }
        });
    }
    #[cfg(not(target_os = "linux"))]
    {
        // On non-Linux platforms, the notify server is not available.
        // Services will still work but won't receive systemd-style notifications.
        tracing::debug!("Notify server not available on this platform");
        let _ = (manager, notify_path);
    }
    Ok(())
}

#[allow(clippy::similar_names)]
pub(super) async fn bind_front_door(
    manager: &ProcessManager,
    policy: &StartupPolicy,
    progress: &locald_utils::daemon::Handle,
) -> Result<BoundFrontDoor> {
    progress.stage("loading HTTPS certificates");

    let certificate_domains = manager.domain_index();
    let cert_manager = match locald_utils::startup::measure_async(
        "startup.certificates",
        locald_utils::cert::CertManager::new(move |server_name| {
            tls::owned_server_name(&certificate_domains, server_name)
        }),
    )
    .await
    {
        Ok(cm) => Some(Arc::new(cm)),
        Err(error) => {
            if !policy.sandbox {
                return Err(anyhow::anyhow!(
                    "Failed to initialize HTTPS certificates: {error}\n\
                     Run `sudo locald admin setup` to configure HTTPS trust."
                ));
            }
            warn!("Failed to initialize CertManager: {error}. HTTPS will be disabled.");
            None
        }
    };
    let https_enabled = cert_manager.is_some();
    progress.stage("binding app listeners");

    let api_router = crate::api::router(manager.clone());
    let proxy = Arc::new(ProxyManager::new(
        Arc::new(manager.clone()),
        api_router,
        cert_manager,
    ));

    let listener_http = if let Some(port) = policy.http_port_override {
        info!("Binding HTTP to configured port: {}", port);
        match locald_utils::startup::measure_async("startup.bind_http", proxy.bind_http(port)).await
        {
            Ok(listener) => Some(listener),
            Err(error) => {
                error!("Failed to bind configured port {}: {}", port, error);
                None
            }
        }
    } else if policy.sandbox {
        // Sandbox mode: use high ports, best-effort.
        match locald_utils::startup::measure_async("startup.bind_http", proxy.bind_http(8080)).await
        {
            Ok(listener) => Some(listener),
            Err(error) => {
                warn!("Failed to bind port 8080: {error}. Trying 8081...");
                match locald_utils::startup::measure_async(
                    "startup.bind_http",
                    proxy.bind_http(8081),
                )
                .await
                {
                    Ok(listener) => Some(listener),
                    Err(error) => {
                        error!("Failed to bind port 8081: {error}. Proxy disabled.");
                        None
                    }
                }
            }
        }
    } else {
        // Standard mode: bind privileged port 80.
        // On macOS, the helper binds as root and passes the FD via XPC.
        // On Linux, the shim binds as root and passes the FD via SCM_RIGHTS.
        match locald_utils::startup::measure_async("startup.bind_http", proxy.bind_http(80)).await {
            Ok(listener) => Some(listener),
            Err(error) => {
                error!(
                    "Failed to bind port 80: {error}.\n\
                     Run `sudo locald admin setup` to install the privileged helper."
                );
                return Err(error);
            }
        }
    };

    let advertised_http_port = listener_http.as_ref().map(|listener| {
        listener
            .local_addr()
            .map(|address| address.port())
            .unwrap_or(8080)
    });

    // A bound socket is advertised only when TLS can actually serve it. In
    // sandbox mode certificate initialization may be unavailable; leave HTTPS
    // absent so readiness-aware callers receive a timeout instead of a dead URL.
    let listener_https: Option<std::net::TcpListener> = if !https_enabled {
        None
    } else if let Some(port) = policy.https_port_override {
        info!("Binding HTTPS to configured port: {}", port);
        match locald_utils::startup::measure_async("startup.bind_https", proxy.bind_https(port))
            .await
        {
            Ok(listener) => Some(listener),
            Err(error) => {
                error!("Failed to bind configured port {}: {}", port, error);
                None
            }
        }
    } else if policy.sandbox {
        // Sandbox mode: use high ports, best-effort.
        match locald_utils::startup::measure_async("startup.bind_https", proxy.bind_https(8443))
            .await
        {
            Ok(listener) => Some(listener),
            Err(error) => {
                error!("Failed to bind port 8443: {error}. HTTPS disabled.");
                None
            }
        }
    } else {
        // Standard mode: bind privileged port 443.
        match locald_utils::startup::measure_async("startup.bind_https", proxy.bind_https(443))
            .await
        {
            Ok(listener) => Some(listener),
            Err(error) => {
                error!(
                    "Failed to bind port 443: {error}.\n\
                     Run `sudo locald admin setup` to install the privileged helper."
                );
                return Err(error);
            }
        }
    };

    // A durable published origin is useful only when this daemon can serve the
    // exact HTTPS listener recorded at admission time.
    let advertised_https_port = listener_https.as_ref().map(|listener| {
        listener
            .local_addr()
            .map(|address| address.port())
            .unwrap_or(8443)
    });
    locald_utils::startup::measure_async(
        "startup.validate_origins",
        manager.validate_published_origins_for_https_listener(advertised_https_port),
    )
    .await?;

    // Publish listener identity only after every durable published origin has
    // been validated against the complete bound listener set.
    if let Some(port) = advertised_http_port {
        manager.set_http_port(Some(port)).await;
    }
    if let Some(port) = advertised_https_port {
        manager.set_https_port(Some(port)).await;
    }

    Ok(BoundFrontDoor {
        proxy,
        listener_http,
        listener_https,
        ports: FrontDoorPorts {
            http: advertised_http_port,
            https: advertised_https_port,
        },
    })
}

pub(super) fn spawn_front_door_servers(front_door: BoundFrontDoor) {
    if let Some(listener) = front_door.listener_https {
        let proxy = front_door.proxy.clone();
        tokio::spawn(async move {
            if let Err(error) = proxy.serve_https(listener).await {
                error!("HTTPS proxy server error: {error}");
            }
        });
    }

    if let Some(listener) = front_door.listener_http {
        let proxy = front_door.proxy;
        tokio::spawn(async move {
            if let Err(error) = proxy.serve_http(listener).await {
                error!("HTTP proxy server error: {error}");
            }
        });
    }
}

pub(super) async fn activate_publisher_transport(
    manager: &ProcessManager,
    policy: &StartupPolicy,
    front_door_ports: FrontDoorPorts,
    progress: &locald_utils::daemon::Handle,
) -> (
    Option<publisher_transport::PublisherSocketServer>,
    PublisherTransportDiscovery,
) {
    // The dedicated publisher socket becomes discoverable only after catalog
    // recovery, durable origin validation, and all front-door listeners have
    // completed. A bind failure leaves ordinary discovery explicitly inactive
    // so installed publishers fail visibly rather than deriving a socket.
    progress.stage("activating publisher transport");
    let publisher_socket_path = locald_core::storage::data_dir()
        .join(locald_publisher_protocol::PUBLISHER_SOCKET_RELATIVE_PATH);
    let publisher_socket = publisher_socket_path
        .to_str()
        .and_then(|path| locald_publisher_protocol::AbsolutePath::parse(path).ok());

    if !publisher_transport_activation_allowed(policy.sandbox) {
        info!(
            "publisher transport is inactive until this platform has an atomic installation-record lifecycle"
        );
        return (None, PublisherTransportDiscovery::Inactive);
    }

    let Some(publisher_socket) = publisher_socket else {
        error!(
            path = %publisher_socket_path.display(),
            "publisher transport path is not an absolute UTF-8 path"
        );
        return (None, PublisherTransportDiscovery::Inactive);
    };

    let publisher_authority = manager.publisher_authority();
    let wake_activation =
        match publisher_wake_policy(policy.sandbox, policy.explicit_no_host_suspend_guarantee) {
            PublisherWakePolicy::System => publisher_authority.activate_system_wake_monitor(),
            #[cfg(target_os = "linux")]
            PublisherWakePolicy::ExplicitSandboxNoHostSuspendGuarantee => {
                publisher_authority.activate_linux_sandbox_explicit_no_suspend_wake_monitor()
            }
        };
    if let Err(error) = wake_activation {
        error!(
            error = %error,
            "publisher transport wake safety is unavailable"
        );
        return (None, PublisherTransportDiscovery::Inactive);
    }

    let front_door_ports = front_door_ports
        .http
        .into_iter()
        .chain(front_door_ports.https);
    let config = publisher_transport::PublisherSocketConfig::for_current_user(
        publisher_socket_path.clone(),
        front_door_ports,
        publisher_transport::publisher_spawn_barrier(),
    );
    let dispatcher = Arc::new(publisher_dispatch::PublisherDispatcher::new(
        manager.clone(),
    ));
    match locald_utils::startup::measure_async(
        "startup.bind_publisher",
        publisher_transport::PublisherSocketServer::bind(config, dispatcher),
    )
    .await
    {
        Ok(server) => {
            let protocol_info = publisher_authority.protocol_info(publisher_socket).await;
            info!(
                path = %server.socket_path().display(),
                "publisher transport is active"
            );
            (
                Some(server),
                PublisherTransportDiscovery::Active(protocol_info),
            )
        }
        Err(error) => {
            error!(
                path = %publisher_socket_path.display(),
                error = %error,
                "publisher transport is unavailable"
            );
            (None, PublisherTransportDiscovery::Inactive)
        }
    }
}
