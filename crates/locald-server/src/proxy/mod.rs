mod http;
mod pages;
mod published;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::{
    Router,
    body::Body,
    extract::{Request, State},
    handler::Handler,
    http::{Method, Uri, Version},
    response::{IntoResponse, Response},
};
use axum_server::tls_rustls::RustlsConfig;
use hyper::StatusCode;
use hyper_util::rt::TokioIo;
use pages::{
    LoadingPhase, error_response, loading_response, published_service_response,
    unavailable_project_response,
};
use published::{proxy_to_published, published_alias_redirect, published_https_redirect};
use tokio::io::copy_bidirectional;
use tokio::net::TcpListener;
use tower::ServiceExt;
use tower_http::trace::TraceLayer;
use tracing::{error, info};

use self::http::{prepare_upstream_request, request_host, strip_connection_headers};
use crate::assets;
use locald_core::ipc::PublicationState;
use locald_core::resolver::{DomainResolution, ServiceResolver};
use locald_core::state::ServiceState;
use locald_utils::cert::CertManager;

const RESPONSIVE_BACKEND_TTL: Duration = Duration::from_mins(1);

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct ResponsiveBackend {
    port: u16,
    runtime_generation: u64,
}

#[derive(Clone, Debug, Default)]
struct ResponsiveBackends {
    entries: Arc<Mutex<HashMap<ResponsiveBackend, Instant>>>,
}

impl ResponsiveBackends {
    fn observe(&self, backend: ResponsiveBackend) -> Option<Instant> {
        let now = Instant::now();
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        entries.retain(|_, expires_at| *expires_at > now);
        entries.get(&backend).copied()
    }

    fn mark(&self, backend: ResponsiveBackend) {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(backend, Instant::now() + RESPONSIVE_BACKEND_TTL);
    }

    fn forget_if_unchanged(&self, backend: ResponsiveBackend, observed: Option<Instant>) {
        let Some(observed) = observed else {
            return;
        };

        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if entries.get(&backend) == Some(&observed) {
            entries.remove(&backend);
        }
    }
}

/// Manages the reverse proxy for routing requests to services.
///
/// The `ProxyManager` handles:
/// - HTTP and HTTPS binding.
/// - Routing based on the request authority.
/// - WebSocket upgrades.
/// - Serving the dashboard and docs.
#[derive(Debug)]
pub struct ProxyManager {
    resolver: Arc<dyn ServiceResolver>,
    api_router: Router,
    cert_manager: Option<Arc<CertManager>>,
    responsive_backends: ResponsiveBackends,
}

impl ProxyManager {
    /// Create a new `ProxyManager`.
    ///
    /// # Arguments
    ///
    /// * `resolver` - Service resolver to find ports for domains.
    /// * `api_router` - Router for the internal API (`/api`).
    /// * `cert_manager` - Optional certificate manager for HTTPS.
    pub fn new(
        resolver: Arc<dyn ServiceResolver>,
        api_router: Router,
        cert_manager: Option<Arc<CertManager>>,
    ) -> Self {
        Self {
            resolver,
            api_router,
            cert_manager,
            responsive_backends: ResponsiveBackends::default(),
        }
    }

    #[cfg(test)]
    pub(crate) fn make_app(&self) -> Router {
        self.make_app_for_scheme(true)
    }

    pub(crate) fn make_app_for_scheme(&self, is_secure: bool) -> Router {
        let mut connector = hyper_util::client::legacy::connect::HttpConnector::new();
        connector.set_nodelay(true);
        let keepalive_secs = 60;
        connector.set_keepalive(Some(std::time::Duration::from_secs(keepalive_secs)));

        let client =
            hyper_util::client::legacy::Client::builder(hyper_util::rt::TokioExecutor::new())
                .build(connector);

        let state = AppState {
            resolver: self.resolver.clone(),
            client,
            api_router: Router::new().nest("/api", self.api_router.clone()),
            responsive_backends: self.responsive_backends.clone(),
            is_secure,
        };

        Router::new()
            .fallback_service(handle_proxy.with_state(state))
            .layer(TraceLayer::new_for_http())
    }

    async fn bind_std_listener(port: u16) -> anyhow::Result<std::net::TcpListener> {
        let listener = if port != 0 && port < 1024 {
            crate::host_capabilities::bind_privileged_port(port).await?
        } else {
            let addr = SocketAddr::from(([0, 0, 0, 0], port));
            TcpListener::bind(addr).await?.into_std()?
        };
        listener.set_nonblocking(true)?;
        Ok(listener)
    }

    pub async fn bind_http(&self, port: u16) -> anyhow::Result<TcpListener> {
        let listener = TcpListener::from_std(Self::bind_std_listener(port).await?)?;
        let addr = listener.local_addr()?;
        info!("Proxy bound to http://{addr}");
        Ok(listener)
    }

    pub async fn serve_http(&self, listener: TcpListener) -> anyhow::Result<()> {
        let app = self.make_app_for_scheme(false);
        axum::serve(listener, app).await?;
        Ok(())
    }

    pub async fn bind_https(&self, port: u16) -> anyhow::Result<std::net::TcpListener> {
        Self::bind_std_listener(port).await
    }

    pub async fn serve_https(&self, listener: std::net::TcpListener) -> anyhow::Result<()> {
        let Some(cert_manager) = &self.cert_manager else {
            return Ok(());
        };

        // Note: advertised port is set in lib.rs, not here.
        if let Ok(addr) = listener.local_addr() {
            info!("Proxy bound to https://{addr}");
        }

        let mut config = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_cert_resolver(cert_manager.clone());
        config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];

        let rustls_config = RustlsConfig::from_config(Arc::new(config));
        let app = self.make_app_for_scheme(true);

        axum_server::from_tcp_rustls(listener, rustls_config)
            .serve(app.into_make_service())
            .await?;
        Ok(())
    }
}

#[derive(Clone)]
struct AppState {
    resolver: Arc<dyn ServiceResolver>,
    client: hyper_util::client::legacy::Client<
        hyper_util::client::legacy::connect::HttpConnector,
        Body,
    >,
    api_router: Router,
    responsive_backends: ResponsiveBackends,
    is_secure: bool,
}

pub(super) fn is_websocket_upgrade(req: &Request) -> bool {
    req.version() == Version::HTTP_11
        && req
            .headers()
            .get(hyper::header::UPGRADE)
            .is_some_and(|v| v.as_bytes().eq_ignore_ascii_case(b"websocket"))
}

async fn handle_websocket_upgrade(state: AppState, mut req: Request, backend_uri: Uri) -> Response {
    let mut backend_req_builder = Request::builder()
        .uri(backend_uri)
        .method(req.method().clone());

    if let Some(headers) = backend_req_builder.headers_mut() {
        *headers = req.headers().clone();
    }

    let backend_req = match backend_req_builder.body(Body::empty()) {
        Ok(req) => req,
        Err(e) => {
            error!("Failed to build backend request: {e}");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to build backend request",
            )
                .into_response();
        }
    };

    let client_upgrade_fut = hyper::upgrade::on(&mut req);

    match state.client.request(backend_req).await {
        Ok(mut backend_response) => {
            if backend_response.status() == StatusCode::SWITCHING_PROTOCOLS {
                let backend_upgrade_fut = hyper::upgrade::on(&mut backend_response);

                tokio::spawn(async move {
                    match tokio::try_join!(client_upgrade_fut, backend_upgrade_fut) {
                        Ok((client_io, backend_io)) => {
                            let mut client_io = TokioIo::new(client_io);
                            let mut backend_io = TokioIo::new(backend_io);

                            if let Err(e) =
                                copy_bidirectional(&mut client_io, &mut backend_io).await
                            {
                                error!("WebSocket bridge error: {e}");
                            }
                        }
                        Err(e) => error!("WebSocket upgrade error: {e}"),
                    }
                });

                let mut res = Response::new(Body::empty());
                *res.status_mut() = StatusCode::SWITCHING_PROTOCOLS;
                *res.headers_mut() = backend_response.headers().clone();
                res
            } else {
                backend_response.into_response()
            }
        }
        Err(e) => {
            error!("Proxy error: {e}");
            error_response(StatusCode::BAD_GATEWAY, format!("Proxy error: {e}"))
        }
    }
}

async fn handle_proxy(State(state): State<AppState>, req: Request) -> Response {
    let is_http2 = req.version() == Version::HTTP_2;
    let mut response = route_request(state, req).await;
    if is_http2 {
        strip_connection_headers(response.headers_mut());
    }
    response
}

async fn route_request(state: AppState, mut req: Request) -> Response {
    let host = match request_host(&mut req, state.is_secure) {
        Ok(host) => host,
        Err(error) => return (StatusCode::BAD_REQUEST, error).into_response(),
    };
    let host = host.as_str();

    // Project services override platform fallbacks so locald can develop its
    // own dashboard and docs through the same managed-domain workflow.
    let resolution = state.resolver.resolve_service_by_domain(host).await;
    if let Some(resolution) = resolution {
        if let DomainResolution::PublishedUnavailable { publication, .. }
        | DomainResolution::PublishedReady { publication, .. } = &resolution
        {
            if let Some(response) = published_alias_redirect(req.uri(), host, publication) {
                return response;
            }
            if !state.is_secure {
                return published_https_redirect(req.uri(), publication);
            }
        }
        if domain_resolution_supports_resume(&resolution) && is_resume_api_request(&req) {
            return route_locald_api(&state, req).await;
        }
        return proxy_to_domain_resolution(&state, req, host, resolution).await;
    }

    if is_dashboard_host(host) && is_api_request(&req) {
        return route_locald_api(&state, req).await;
    }

    // Dev UI fallback: support standalone Vite/Astro development when no
    // locald-managed project currently owns the dev domain.
    if dev_ui_enabled() {
        if host == "dev.locald.localhost" {
            let port = dev_ui_port("LOCALD_DASHBOARD_DEV_PORT", 5173);
            return proxy_to_local_port(state, req, port, "dashboard").await;
        }

        if host == "dev.docs.locald.localhost" || host == "dev.docs.localhost" {
            let port = dev_ui_port("LOCALD_DOCS_DEV_PORT", 4321);
            return proxy_to_local_port(state, req, port, "docs").await;
        }
    }

    if host == "docs.locald.localhost" || host == "docs.localhost" {
        return assets::handle_docs(req.uri()).into_response();
    }

    // Fallback to embedded dashboard if no service claims the domain
    if host == "locald.localhost" || host == "localhost" {
        return assets::handle_dashboard(req.uri()).into_response();
    }

    (StatusCode::NOT_FOUND, format!("Domain {host} not found")).into_response()
}

fn domain_resolution_supports_resume(resolution: &DomainResolution) -> bool {
    match resolution {
        DomainResolution::Service { port, .. } => port.is_none(),
        DomainResolution::PublishedUnavailable { publication, .. } => {
            publication.state == PublicationState::RoutePaused
        }
        DomainResolution::PublishedReady { .. } => false,
        DomainResolution::OwnershipOnly => true,
    }
}

fn is_resume_api_request(req: &Request) -> bool {
    req.method() == Method::POST && req.uri().path() == "/api/projects/resume-domain"
}

fn is_api_request(req: &Request) -> bool {
    let path = req.uri().path();
    path == "/api" || path.starts_with("/api/")
}

fn is_dashboard_host(host: &str) -> bool {
    matches!(host, "locald.localhost" | "localhost")
        || (dev_ui_enabled() && host == "dev.locald.localhost")
}

async fn route_locald_api(state: &AppState, req: Request) -> Response {
    state
        .api_router
        .clone()
        .oneshot(req)
        .await
        .unwrap_or_else(|error| match error {})
}

async fn proxy_to_domain_resolution(
    state: &AppState,
    mut req: Request,
    host: &str,
    resolution: DomainResolution,
) -> Response {
    if let DomainResolution::PublishedUnavailable { name, publication } = &resolution {
        return published_service_response(host, name, publication);
    }
    if let DomainResolution::PublishedReady {
        name,
        publication: _,
        route,
    } = resolution
    {
        return proxy_to_published(req, &name, route).await;
    }
    let DomainResolution::Service {
        name: service_name,
        port,
        status,
        runtime_generation,
    } = resolution
    else {
        let availability = state.resolver.project_availability_by_domain(host).await;
        return unavailable_project_response(
            host,
            None,
            "locald has preserved this project domain, but its service mapping is not currently loaded.",
            availability.as_ref(),
        );
    };

    if port.is_none() {
        if matches!(status, ServiceState::Building) {
            return loading_response(host, &service_name, LoadingPhase::Building);
        }

        let availability = state.resolver.project_availability_by_domain(host).await;
        return unavailable_project_response(
            host,
            Some(&service_name),
            "The project is known to locald, but this service is not currently available.",
            availability.as_ref(),
        );
    }

    let port = port.unwrap_or_default();
    let backend = ResponsiveBackend {
        port,
        runtime_generation,
    };
    let uri_string = format!(
        "http://localhost:{port}{}",
        req.uri().path_and_query().map_or("", |x| x.as_str())
    );
    let uri: Uri = match uri_string.parse() {
        Ok(u) => u,
        Err(_) => return (StatusCode::INTERNAL_SERVER_ERROR, "Invalid URI").into_response(),
    };

    tracing::debug!("Proxying to: {}", uri);

    // Check for WebSocket upgrade
    if is_websocket_upgrade(&req) {
        return handle_websocket_upgrade(state.clone(), req, uri).await;
    }

    let header_passthrough = req.headers().get("x-locald-passthrough").is_some();
    let is_get = req.method() == Method::GET;
    let accepts_html = req
        .headers()
        .get(hyper::header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.contains("text/html"))
        .unwrap_or(false);
    let responsive_observation = state.responsive_backends.observe(backend);
    let backend_is_responsive = accepts_html && responsive_observation.is_some();
    let is_passthrough = header_passthrough || backend_is_responsive || !is_get;

    prepare_upstream_request(&mut req, uri);

    let backend_future = state.client.request(req);

    if is_passthrough || !accepts_html {
        return match backend_future.await {
            Ok(res) => {
                if header_passthrough {
                    state.responsive_backends.mark(backend);
                }
                res.into_response()
            }
            Err(e) => {
                error!("Proxy error: {e}");
                state
                    .responsive_backends
                    .forget_if_unchanged(backend, responsive_observation);
                error_response(StatusCode::BAD_GATEWAY, format!("Proxy error: {e}"))
            }
        };
    }

    tokio::select! {
        res = backend_future => {
            match res {
                Ok(res) => {
                    state.responsive_backends.mark(backend);
                    res.into_response()
                }
                Err(e) => {
                    error!("Proxy error: {e}");
                    error_response(StatusCode::BAD_GATEWAY, format!("Proxy error: {e}"))
                }
            }
        }
        () = tokio::time::sleep(std::time::Duration::from_millis(500)) => {
            loading_response(host, &service_name, LoadingPhase::Starting)
        }
    }
}

async fn proxy_to_local_port(
    state: AppState,
    mut req: Request,
    port: u16,
    label: &str,
) -> Response {
    let uri_string = format!(
        "http://127.0.0.1:{port}{}",
        req.uri().path_and_query().map_or("", |x| x.as_str())
    );
    let uri: Uri = match uri_string.parse() {
        Ok(u) => u,
        Err(_) => return (StatusCode::INTERNAL_SERVER_ERROR, "Invalid URI").into_response(),
    };

    // WebSocket upgrade (needed for Vite HMR)
    if is_websocket_upgrade(&req) {
        return handle_websocket_upgrade(state, req, uri).await;
    }

    prepare_upstream_request(&mut req, uri);
    match state.client.request(req).await {
        Ok(res) => res.into_response(),
        Err(e) => error_response(
            StatusCode::BAD_GATEWAY,
            format!("Dev {label} proxy failed: {e}. Is the dev server running on port {port}?"),
        ),
    }
}

fn dev_ui_enabled() -> bool {
    if cfg!(debug_assertions) {
        return true;
    }

    std::env::var("LOCALD_DEV_UI").is_ok_and(|v| v != "0" && v.to_lowercase() != "false")
}

fn dev_ui_port(var: &str, default: u16) -> u16 {
    std::env::var(var)
        .ok()
        .and_then(|v| v.parse::<u16>().ok())
        .unwrap_or(default)
}

#[cfg(test)]
mod responsive_backend_tests {
    use super::*;

    #[test]
    fn websocket_upgrade_requires_http11() {
        let h1 = Request::builder()
            .version(Version::HTTP_11)
            .header(hyper::header::UPGRADE, "websocket")
            .body(Body::empty())
            .unwrap();
        assert!(is_websocket_upgrade(&h1));

        let h2 = Request::builder()
            .version(Version::HTTP_2)
            .header(hyper::header::UPGRADE, "websocket")
            .body(Body::empty())
            .unwrap();
        assert!(!is_websocket_upgrade(&h2));
    }

    #[test]
    fn replacement_controller_does_not_inherit_responsiveness() {
        let responsive = ResponsiveBackends::default();
        let original = ResponsiveBackend {
            port: 4_242,
            runtime_generation: 7,
        };
        let replacement = ResponsiveBackend {
            runtime_generation: 8,
            ..original
        };

        responsive.mark(original);

        assert!(responsive.observe(original).is_some());
        assert!(responsive.observe(replacement).is_none());
    }

    #[test]
    fn older_failure_does_not_clear_a_newer_observation() {
        let responsive = ResponsiveBackends::default();
        let backend = ResponsiveBackend {
            port: 4_242,
            runtime_generation: 7,
        };
        let first_deadline = Instant::now() + Duration::from_secs(10);
        let newer_deadline = Instant::now() + Duration::from_secs(20);

        responsive
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(backend, first_deadline);
        let observed = responsive.observe(backend);
        responsive
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(backend, newer_deadline);

        responsive.forget_if_unchanged(backend, observed);

        assert_eq!(responsive.observe(backend), Some(newer_deadline));
    }
}
