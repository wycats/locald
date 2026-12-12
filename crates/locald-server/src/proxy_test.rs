use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::sync::Mutex;

use axum::{
    Router,
    body::Body,
    http::{HeaderMap, Request, StatusCode},
    routing::{get, post},
};
use locald_core::ipc::{PublicationState, PublicationStatus};
use locald_core::registry::Registry;
use locald_core::resolver::DomainResolution;
use locald_core::state::ServiceState;
use tower::ServiceExt; // for `oneshot`

use crate::{manager::ProcessManager, proxy::ProxyManager, state::StateManager};

#[tokio::test]
async fn test_dashboard_routing() {
    // Setup
    let temp_dir = std::env::temp_dir().join("locald-test-dashboard");
    let _ = std::fs::create_dir_all(&temp_dir);
    let notify_path = temp_dir.join("notify.sock");

    let state_manager = Arc::new(StateManager::with_path(temp_dir.join("state.json")));
    let registry = Arc::new(Mutex::new(Registry::default()));

    let pm = ProcessManager::new(notify_path, state_manager, registry, None)
        .expect("Failed to create ProcessManager");
    let pm = Arc::new(pm);
    let proxy = ProxyManager::new(pm, Router::new(), None);
    let app = proxy.make_app();

    // Test locald.localhost
    let req = Request::builder()
        .uri("/")
        .header("Host", "locald.localhost")
        .body(Body::empty())
        .unwrap();

    let response = app.clone().oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    // Verify content type (should be html)
    let content_type = response.headers().get("content-type").unwrap();
    assert_eq!(content_type, "text/html");

    // Test locald.local alias
    let req = Request::builder()
        .uri("/")
        .header("Host", "locald.local")
        .body(Body::empty())
        .unwrap();

    let response = app.oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn test_docs_routing() {
    // Setup
    let temp_dir = std::env::temp_dir().join("locald-test-docs");
    let _ = std::fs::create_dir_all(&temp_dir);
    let notify_path = temp_dir.join("notify.sock");

    let state_manager = Arc::new(StateManager::with_path(temp_dir.join("state.json")));
    let registry = Arc::new(Mutex::new(Registry::default()));

    let pm = ProcessManager::new(notify_path, state_manager, registry, None)
        .expect("Failed to create ProcessManager");
    let pm = Arc::new(pm);
    let proxy = ProxyManager::new(pm, Router::new(), None);
    let app = proxy.make_app();

    // Test docs.localhost
    let req = Request::builder()
        .uri("/")
        .header("Host", "docs.localhost")
        .body(Body::empty())
        .unwrap();

    let response = app.oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn test_project_service_overrides_platform_fallback() {
    let resolver = Arc::new(MockResolver {
        port: None,
        status: ServiceState::Stopped,
    });
    let proxy = ProxyManager::new(resolver, Router::new(), None);
    let app = proxy.make_app();

    for host in ["locald.localhost", "docs.localhost", "dev.locald.localhost"] {
        let req = Request::builder()
            .uri("/")
            .header("Host", host)
            .body(Body::empty())
            .unwrap();

        let response = app.clone().oneshot(req).await.unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE, "{host}");
    }
}

#[derive(Debug)]
struct MockResolver {
    port: Option<u16>,
    status: ServiceState,
}

#[async_trait::async_trait]
impl locald_core::resolver::ServiceResolver for MockResolver {
    async fn resolve_service_by_domain(&self, _domain: &str) -> Option<DomainResolution> {
        Some(DomainResolution::Service {
            name: "mock-service".to_string(),
            port: self.port,
            status: self.status,
            runtime_generation: 1,
        })
    }
    async fn set_http_port(&self, _port: Option<u16>) {}
    async fn set_https_port(&self, _port: Option<u16>) {}
}

#[derive(Debug)]
struct PublishedResolver {
    state: PublicationState,
}

#[derive(Debug)]
struct OneShotPublishedRouteResolver {
    route: Mutex<Option<locald_core::resolver::PublishedRoute>>,
}

#[async_trait::async_trait]
impl locald_core::resolver::ServiceResolver for OneShotPublishedRouteResolver {
    async fn resolve_service_by_domain(&self, _domain: &str) -> Option<DomainResolution> {
        self.route
            .lock()
            .await
            .take()
            .map(|route| DomainResolution::PublishedReady {
                name: "app:workbench".to_owned(),
                publication: PublicationStatus {
                    state: PublicationState::Ready,
                    origin: "https://workbench.app.localhost".to_owned(),
                    explanation: "ready".to_owned(),
                    next_step: None,
                },
                route,
            })
    }

    async fn set_http_port(&self, _port: Option<u16>) {}
    async fn set_https_port(&self, _port: Option<u16>) {}
}

#[derive(Debug)]
struct DropSignal {
    drops: Arc<AtomicUsize>,
    dropped: Option<tokio::sync::oneshot::Sender<()>>,
}

impl Drop for DropSignal {
    fn drop(&mut self) {
        self.drops.fetch_add(1, Ordering::SeqCst);
        if let Some(dropped) = self.dropped.take() {
            let _ = dropped.send(());
        }
    }
}

#[tokio::test]
async fn published_stream_cancels_and_quiesces_without_downstream_body_polling() {
    let backend = Router::new().route(
        "/",
        get(|| async {
            let stream = async_stream::stream! {
                yield Ok::<_, std::io::Error>(axum::body::Bytes::from_static(b"first"));
                std::future::pending::<()>().await;
            };
            Body::from_stream(stream)
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let backend_task = tokio::spawn(async move { axum::serve(listener, backend).await.unwrap() });
    let (cancellation, receiver) = tokio::sync::watch::channel(false);
    let drops = Arc::new(AtomicUsize::new(0));
    let (dropped, dropped_rx) = tokio::sync::oneshot::channel();
    let guard: Arc<dyn Send + Sync> = Arc::new(DropSignal {
        drops: Arc::clone(&drops),
        dropped: Some(dropped),
    });
    let resolver = Arc::new(OneShotPublishedRouteResolver {
        route: Mutex::new(Some(locald_core::resolver::PublishedRoute {
            port,
            binding_revision: 1,
            traffic_scope_revision: 2,
            semantic_origin: "https://workbench.app.localhost".to_owned(),
            cancellation: receiver,
            capability_guard: guard,
        })),
    });
    let app = ProxyManager::new(resolver, Router::new(), None).make_app();
    let response = app
        .oneshot(
            Request::builder()
                .uri("/")
                .header("Host", "workbench.app.localhost")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    cancellation.send_replace(true);
    tokio::time::timeout(std::time::Duration::from_secs(1), dropped_rx)
        .await
        .expect("cancellation quiesces the upstream pump without body polling")
        .expect("drop signal remains connected");
    assert_eq!(drops.load(Ordering::SeqCst), 1);
    drop(response);
    backend_task.abort();
}

#[tokio::test]
async fn published_proxy_preserves_semantic_origin_and_replaces_forwarding_context() {
    let (observed, observed_rx) = tokio::sync::oneshot::channel();
    let observed = Arc::new(Mutex::new(Some(observed)));
    let backend = Router::new().route(
        "/headers",
        get({
            let observed = Arc::clone(&observed);
            move |headers: HeaderMap| {
                let observed = Arc::clone(&observed);
                async move {
                    if let Some(sender) = observed.lock().await.take() {
                        let _ = sender.send(headers);
                    }
                    "ok"
                }
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let backend_task = tokio::spawn(async move { axum::serve(listener, backend).await.unwrap() });
    let (_cancellation, receiver) = tokio::sync::watch::channel(false);
    let resolver = Arc::new(OneShotPublishedRouteResolver {
        route: Mutex::new(Some(locald_core::resolver::PublishedRoute {
            port,
            binding_revision: 1,
            traffic_scope_revision: 2,
            semantic_origin: "https://workbench.app.localhost".to_owned(),
            cancellation: receiver,
            capability_guard: Arc::new(()),
        })),
    });
    let app = ProxyManager::new(resolver, Router::new(), None).make_app();
    let response = app
        .oneshot(
            Request::builder()
                .uri("/headers")
                .header("Host", "workbench.app.localhost")
                .header("Origin", "https://workbench.app.localhost")
                .header("Forwarded", "for=203.0.113.9;proto=http")
                .header("X-Forwarded-For", "203.0.113.9")
                .header("X-Forwarded-Evil", "attacker")
                .header("X-Real-IP", "203.0.113.9")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response_body(response).await, "ok");
    let headers = observed_rx.await.expect("backend observed headers");
    assert_eq!(headers.get_all("host").iter().count(), 1);
    assert_eq!(headers.get("host").unwrap(), "workbench.app.localhost");
    assert_eq!(
        headers.get("origin").unwrap(),
        "https://workbench.app.localhost"
    );
    assert_eq!(headers.get_all("forwarded").iter().count(), 1);
    assert_eq!(
        headers.get("forwarded").unwrap(),
        "for=127.0.0.1;host=\"workbench.app.localhost\";proto=https"
    );
    assert_eq!(headers.get("x-forwarded-for").unwrap(), "127.0.0.1");
    assert_eq!(
        headers.get("x-forwarded-host").unwrap(),
        "workbench.app.localhost"
    );
    assert_eq!(headers.get("x-forwarded-proto").unwrap(), "https");
    assert_eq!(headers.get("x-forwarded-port").unwrap(), "443");
    assert!(!headers.contains_key("x-forwarded-evil"));
    assert!(!headers.contains_key("x-real-ip"));
    backend_task.abort();
}

#[async_trait::async_trait]
impl locald_core::resolver::ServiceResolver for PublishedResolver {
    async fn resolve_service_by_domain(&self, _domain: &str) -> Option<DomainResolution> {
        Some(DomainResolution::PublishedUnavailable {
            name: "app:workbench".to_owned(),
            publication: PublicationStatus {
                state: self.state,
                origin: "https://workbench.app.localhost".to_owned(),
                explanation: match self.state {
                    PublicationState::WaitingForPublisher => {
                        "The owning workflow has not published an endpoint yet."
                    }
                    PublicationState::RoutePaused => "The project route is paused.",
                    PublicationState::InstanceMissing => "The owning worktree is missing.",
                    _ => "The external endpoint is not currently reachable.",
                }
                .to_owned(),
                next_step: Some(
                    match self.state {
                        PublicationState::WaitingForPublisher => "Start the owning workflow.",
                        PublicationState::RoutePaused => "Resume the project.",
                        PublicationState::InstanceMissing => "Restore or forget the worktree.",
                        _ => "Inspect the owning workflow.",
                    }
                    .to_owned(),
                ),
            },
        })
    }

    async fn set_http_port(&self, _port: Option<u16>) {}
    async fn set_https_port(&self, _port: Option<u16>) {}
}

#[tokio::test]
async fn published_domain_waiting_for_a_publisher_preserves_identity_without_resume() {
    let app = ProxyManager::new(
        Arc::new(PublishedResolver {
            state: PublicationState::WaitingForPublisher,
        }),
        Router::new(),
        None,
    )
    .make_app();
    let response = app
        .oneshot(
            Request::builder()
                .uri("/")
                .header("Host", "workbench.app.localhost")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(!response.headers().contains_key(hyper::header::LOCATION));
    let body = response_body(response).await;
    assert!(body.contains("Published service is Waiting for publisher"));
    assert!(body.contains("The owning workflow has not published an endpoint yet."));
    assert!(body.contains("https://workbench.app.localhost"));
    assert!(!body.contains("Resume project"));
    assert!(!body.contains("/api/projects/resume-domain"));
}

#[tokio::test]
async fn published_aliases_redirect_to_the_canonical_origin_with_path_and_query() {
    let app = ProxyManager::new(
        Arc::new(PublishedResolver {
            state: PublicationState::WaitingForPublisher,
        }),
        Router::new(),
        None,
    )
    .make_app();

    for host in ["alias.app.localhost", "tenant.preview.app.localhost"] {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/session%2Ftoken?mode=demo%20value")
                    .header("Host", host)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::PERMANENT_REDIRECT, "{host}");
        assert_eq!(
            response
                .headers()
                .get(hyper::header::LOCATION)
                .and_then(|value| value.to_str().ok()),
            Some("https://workbench.app.localhost/api/session%2Ftoken?mode=demo%20value"),
            "{host}"
        );
    }
}

#[tokio::test]
async fn published_primary_http_front_door_redirects_to_exact_https_before_routing() {
    let app = ProxyManager::new(
        Arc::new(PublishedResolver {
            state: PublicationState::Ready,
        }),
        Router::new(),
        None,
    )
    .make_app_for_scheme(false);
    let response = app
        .oneshot(
            Request::builder()
                .uri("/socket?workspace=one")
                .header("Host", "workbench.app.localhost")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::PERMANENT_REDIRECT);
    assert_eq!(
        response
            .headers()
            .get(hyper::header::LOCATION)
            .and_then(|value| value.to_str().ok()),
        Some("https://workbench.app.localhost/socket?workspace=one")
    );
}

#[tokio::test]
async fn paused_published_alias_redirects_before_the_resume_api_is_selected() {
    let api = Router::new().route(
        "/projects/resume-domain",
        post(|| async { StatusCode::NO_CONTENT }),
    );
    let app = ProxyManager::new(
        Arc::new(PublishedResolver {
            state: PublicationState::RoutePaused,
        }),
        api,
        None,
    )
    .make_app();
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(hyper::Method::POST)
                .uri("/api/projects/resume-domain?source=alias")
                .header("Host", "alias.app.localhost")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::PERMANENT_REDIRECT);
    assert_eq!(
        response
            .headers()
            .get(hyper::header::LOCATION)
            .and_then(|value| value.to_str().ok()),
        Some("https://workbench.app.localhost/api/projects/resume-domain?source=alias")
    );

    let canonical_response = app
        .oneshot(
            Request::builder()
                .method(hyper::Method::POST)
                .uri("/api/projects/resume-domain")
                .header("Host", "workbench.app.localhost")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(canonical_response.status(), StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn paused_published_domain_offers_only_the_project_resume_control() {
    let app = ProxyManager::new(
        Arc::new(PublishedResolver {
            state: PublicationState::RoutePaused,
        }),
        Router::new(),
        None,
    )
    .make_app();
    let response = app
        .oneshot(
            Request::builder()
                .uri("/")
                .header("Host", "workbench.app.localhost")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    let body = response_body(response).await;
    assert!(body.contains("Published service is Route paused"));
    assert!(body.contains("Resume project"));
    assert!(body.contains("/api/projects/resume-domain"));
    assert!(!body.contains("/api/services/"));
}

#[derive(Debug)]
struct UnknownDomainResolver;

#[async_trait::async_trait]
impl locald_core::resolver::ServiceResolver for UnknownDomainResolver {
    async fn resolve_service_by_domain(&self, _domain: &str) -> Option<DomainResolution> {
        None
    }

    async fn set_http_port(&self, _port: Option<u16>) {}
    async fn set_https_port(&self, _port: Option<u16>) {}
}

async fn response_body(response: axum::response::Response) -> String {
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    String::from_utf8(body.to_vec()).unwrap()
}

#[tokio::test]
async fn test_active_service_owns_its_api_paths() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let response = "HTTP/1.1 200 OK\r\nContent-Length: 11\r\n\r\nservice-api";
        tokio::io::AsyncWriteExt::write_all(&mut socket, response.as_bytes())
            .await
            .unwrap();
    });

    let resolver = Arc::new(MockResolver {
        port: Some(port),
        status: ServiceState::Running,
    });
    let api = Router::new().route("/session-token", get(|| async { "locald-api" }));
    let app = ProxyManager::new(resolver, api, None).make_app();
    let req = Request::builder()
        .uri("/api/session-token")
        .header("Host", "workbench.agent-lab.localhost")
        .body(Body::empty())
        .unwrap();

    let response = app.oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response_body(response).await, "service-api");
}

#[tokio::test]
async fn test_dashboard_hosts_serve_locald_api() {
    let api = Router::new().route("/state", get(|| async { "locald-api" }));
    let app = ProxyManager::new(Arc::new(UnknownDomainResolver), api, None).make_app();

    for host in [
        "locald.localhost",
        "locald.local",
        "localhost",
        "dev.locald.localhost",
    ] {
        let req = Request::builder()
            .uri("/api/state")
            .header("Host", host)
            .body(Body::empty())
            .unwrap();
        let response = app.clone().oneshot(req).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{host}");
        assert_eq!(response_body(response).await, "locald-api", "{host}");
    }
}

#[tokio::test]
async fn test_non_dashboard_hosts_cannot_reach_locald_api() {
    let api = Router::new().route("/state", get(|| async { "locald-api" }));
    let app = ProxyManager::new(Arc::new(UnknownDomainResolver), api, None).make_app();

    for host in ["docs.localhost", "docs.local", "unknown.localhost"] {
        let req = Request::builder()
            .uri("/api/state")
            .header("Host", host)
            .body(Body::empty())
            .unwrap();

        let response = app.clone().oneshot(req).await.unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{host}");
        assert!(
            !response_body(response).await.contains("locald-api"),
            "{host}"
        );
    }
}

#[tokio::test]
async fn test_stopped_project_domain_exposes_only_resume_api() {
    let resolver = Arc::new(MockResolver {
        port: None,
        status: ServiceState::Stopped,
    });
    let api = Router::new()
        .route("/projects/resume-domain", post(|| async { "resumed" }))
        .route("/state", get(|| async { "locald-api" }));
    let app = ProxyManager::new(resolver, api, None).make_app();

    let resume = Request::builder()
        .method("POST")
        .uri("/api/projects/resume-domain")
        .header("Host", "paused.localhost")
        .body(Body::empty())
        .unwrap();
    let response = app.clone().oneshot(resume).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response_body(response).await, "resumed");

    let state = Request::builder()
        .uri("/api/state")
        .header("Host", "paused.localhost")
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(state).await.unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(!response_body(response).await.contains("locald-api"));
}

#[tokio::test]
async fn test_proxy_error_page() {
    // Setup with a mock resolver that returns a port where nothing is listening
    let resolver = Arc::new(MockResolver {
        port: Some(12345),
        status: ServiceState::Running,
    });
    let proxy = ProxyManager::new(resolver, Router::new(), None);
    let app = proxy.make_app();

    // Request to a domain that resolves to the closed port
    let req = Request::builder()
        .uri("/")
        .header("Host", "broken.localhost")
        .header("Accept", "text/html")
        .body(Body::empty())
        .unwrap();

    let response = app.oneshot(req).await.unwrap();

    // Should be 502 Bad Gateway
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    // Should be HTML
    let content_type = response.headers().get("content-type").unwrap();
    assert_eq!(content_type, "text/html; charset=utf-8");

    // Body should contain the error message
    let body_bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let body_str = String::from_utf8(body_bytes.to_vec()).unwrap();

    assert!(body_str.contains("Proxy Error"));
    assert!(body_str.contains("locald could not connect"));
}

#[tokio::test]
async fn test_disabled_service_page() {
    let resolver = Arc::new(MockResolver {
        port: None,
        status: ServiceState::Stopped,
    });
    let proxy = ProxyManager::new(resolver, Router::new(), None);
    let app = proxy.make_app();

    let req = Request::builder()
        .uri("/")
        .header("Host", "disabled.localhost")
        .body(Body::empty())
        .unwrap();

    let response = app.oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);

    let content_type = response.headers().get("content-type").unwrap();
    assert_eq!(content_type, "text/html; charset=utf-8");
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let body = String::from_utf8(body.to_vec()).unwrap();
    assert!(body.contains("Resume project"));
    assert!(body.contains("/api/projects/resume-domain"));
    assert!(body.contains("disabled.localhost"));
    assert!(body.contains("https://locald.localhost"));
    assert!(!body.contains("/api/services/"));
}

#[derive(Debug)]
struct OwnershipOnlyResolver {
    state: locald_core::ProjectLifecycleState,
}

#[async_trait::async_trait]
impl locald_core::resolver::ServiceResolver for OwnershipOnlyResolver {
    async fn resolve_service_by_domain(&self, _domain: &str) -> Option<DomainResolution> {
        Some(DomainResolution::OwnershipOnly)
    }

    async fn project_availability_by_domain(
        &self,
        _domain: &str,
    ) -> Option<locald_core::ProjectAvailabilityStatus> {
        Some(locald_core::ProjectAvailabilityStatus {
            desired: matches!(
                self.state,
                locald_core::ProjectLifecycleState::Starting
                    | locald_core::ProjectLifecycleState::Ready
                    | locald_core::ProjectLifecycleState::Degraded
                    | locald_core::ProjectLifecycleState::Failed
            ),
            state: self.state,
            always_on: true,
            paused: self.state == locald_core::ProjectLifecycleState::Paused,
            reasons: match self.state {
                locald_core::ProjectLifecycleState::Paused => {
                    vec![locald_core::AvailabilityReason {
                        code: "paused".to_owned(),
                        message: "Paused until meaningful activity resumes the project.".to_owned(),
                    }]
                }
                locald_core::ProjectLifecycleState::Missing => {
                    vec![locald_core::AvailabilityReason {
                        code: "missing".to_owned(),
                        message: "The project worktree is missing.".to_owned(),
                    }]
                }
                _ => Vec::new(),
            },
            demands: Vec::new(),
            next_transition_at: None,
            last_error: None,
        })
    }

    async fn set_http_port(&self, _port: Option<u16>) {}
    async fn set_https_port(&self, _port: Option<u16>) {}
}

#[tokio::test]
async fn test_legacy_owned_domain_has_a_project_resume_surface() {
    let proxy = ProxyManager::new(
        Arc::new(OwnershipOnlyResolver {
            state: locald_core::ProjectLifecycleState::Paused,
        }),
        Router::new(),
        None,
    );
    let app = proxy.make_app();

    for host in ["legacy.localhost", "docs.localhost"] {
        let req = Request::builder()
            .uri("/")
            .header("Host", host)
            .body(Body::empty())
            .unwrap();

        let response = app.clone().oneshot(req).await.unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE, "{host}");

        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body = String::from_utf8(body.to_vec()).unwrap();
        assert!(body.contains("Project is Paused"));
        assert!(body.contains("Paused until meaningful activity resumes the project."));
        assert!(body.contains("Always On remains enabled"));
        assert!(body.contains("locald up"));
        assert!(body.contains("Resume project"));
        assert!(body.contains("/api/projects/resume-domain"));
        assert!(!body.contains("/api/services/"));
    }
}

#[tokio::test]
async fn test_missing_owned_domain_explains_how_to_restore_the_worktree() {
    let proxy = ProxyManager::new(
        Arc::new(OwnershipOnlyResolver {
            state: locald_core::ProjectLifecycleState::Missing,
        }),
        Router::new(),
        None,
    );
    let app = proxy.make_app();

    let req = Request::builder()
        .uri("/")
        .header("Host", "missing.localhost")
        .body(Body::empty())
        .unwrap();

    let response = app.oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);

    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let body = String::from_utf8(body.to_vec()).unwrap();
    assert!(body.contains("Project is Missing"));
    assert!(body.contains("Restore the project worktree"));
    assert!(body.contains("locald up"));
    assert!(!body.contains("Resume project"));
    assert!(!body.contains("resume-btn"));
    assert!(!body.contains("/api/projects/resume-domain"));
}

#[tokio::test]
async fn test_available_owned_domain_directs_user_to_service_diagnostics() {
    for state in [
        locald_core::ProjectLifecycleState::Starting,
        locald_core::ProjectLifecycleState::Ready,
    ] {
        let proxy = ProxyManager::new(
            Arc::new(OwnershipOnlyResolver { state }),
            Router::new(),
            None,
        );
        let app = proxy.make_app();

        let req = Request::builder()
            .uri("/")
            .header("Host", "worker.localhost")
            .body(Body::empty())
            .unwrap();

        let response = app.oneshot(req).await.unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);

        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body = String::from_utf8(body.to_vec()).unwrap();
        assert!(body.contains(&format!("Project is {state}")));
        assert!(body.contains("service status and logs") || body.contains("status and logs"));
        assert!(body.contains("Open dashboard"));
        assert!(!body.contains("Resume project"));
        assert!(!body.contains("resume-btn"));
        assert!(!body.contains("/api/projects/resume-domain"));
    }
}

#[tokio::test]
async fn test_proxy_connection_success() {
    // 1. Start a dummy backend server
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();

    tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        // Simple HTTP response
        let response = "HTTP/1.1 200 OK\r\nContent-Length: 12\r\n\r\nHello World!";
        use tokio::io::AsyncWriteExt;
        socket.write_all(response.as_bytes()).await.unwrap();
    });

    // 2. Setup Proxy with MockResolver pointing to that port
    let resolver = Arc::new(MockResolver {
        port: Some(port),
        status: ServiceState::Running,
    });
    let proxy = ProxyManager::new(resolver, Router::new(), None);
    let app = proxy.make_app();

    // 3. Send request
    let req = Request::builder()
        .uri("/")
        .header("Host", "test.localhost")
        .body(Body::empty())
        .unwrap();

    let response = app.oneshot(req).await.unwrap();

    // 4. Verify success
    assert_eq!(response.status(), StatusCode::OK);

    let body_bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(&body_bytes[..], b"Hello World!");
}

#[tokio::test]
async fn test_loading_passthrough_hands_slow_warm_pages_to_the_browser() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen_cookies = Arc::new(Mutex::new(Vec::<Option<String>>::new()));
    let backend_cookies = seen_cookies.clone();
    let backend = Router::new().fallback(move |headers: HeaderMap| {
        let backend_cookies = backend_cookies.clone();
        async move {
            backend_cookies.lock().await.push(
                headers
                    .get(hyper::header::COOKIE)
                    .and_then(|value| value.to_str().ok())
                    .map(str::to_owned),
            );
            tokio::time::sleep(std::time::Duration::from_millis(700)).await;
            "slow-app"
        }
    });
    tokio::spawn(async move {
        axum::serve(listener, backend).await.unwrap();
    });

    let resolver = Arc::new(MockResolver {
        port: Some(port),
        status: ServiceState::Running,
    });
    let app = ProxyManager::new(resolver, Router::new(), None).make_app();

    let initial = Request::builder()
        .uri("/")
        .header("Host", "slow.localhost")
        .header("Accept", "text/html")
        .body(Body::empty())
        .unwrap();
    let response = app.clone().oneshot(initial).await.unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        response
            .headers()
            .get("x-locald-interstitial")
            .and_then(|v| v.to_str().ok()),
        Some("loading")
    );
    let loading_page = response_body(response).await;
    assert!(loading_page.contains("Waiting for first response"));
    assert!(
        loading_page.contains("redirect: 'manual'"),
        "the readiness poll must stop at redirects so top-level navigation can follow them"
    );

    let poll = Request::builder()
        .uri("/")
        .header("Host", "slow.localhost")
        .header("X-Locald-Passthrough", "true")
        .body(Body::empty())
        .unwrap();
    let response = app.clone().oneshot(poll).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    let reload = Request::builder()
        .uri("/")
        .header("Host", "slow.localhost")
        .header("Accept", "text/html")
        .header("Cookie", "session=abc; theme=dark")
        .body(Body::empty())
        .unwrap();
    let response = app.clone().oneshot(reload).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response_body(response).await, "slow-app");

    {
        let seen_cookies = seen_cookies.lock().await;
        assert_eq!(
            seen_cookies.last().and_then(Option::as_deref),
            Some("session=abc; theme=dark")
        );
    }

    let later_navigation = Request::builder()
        .uri("/another-slow-page")
        .header("Host", "slow.localhost")
        .header("Accept", "text/html")
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(later_navigation).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response_body(response).await, "slow-app");
}

#[tokio::test]
async fn test_loading_handoff_is_shared_across_service_aliases_and_redirects() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let backend = Router::new()
        .route(
            "/",
            get(|| async { axum::response::Redirect::temporary("/final") }),
        )
        .route("/cached", get(|| async { StatusCode::NOT_MODIFIED }))
        .route(
            "/final",
            get(|| async {
                tokio::time::sleep(std::time::Duration::from_millis(700)).await;
                "redirected-slow-app"
            }),
        );
    tokio::spawn(async move {
        axum::serve(listener, backend).await.unwrap();
    });

    let resolver = Arc::new(MockResolver {
        port: Some(port),
        status: ServiceState::Running,
    });
    let app = ProxyManager::new(resolver, Router::new(), None).make_app();

    let redirect = Request::builder()
        .uri("/")
        .header("Host", "alias.localhost")
        .header("X-Locald-Passthrough", "true")
        .body(Body::empty())
        .unwrap();
    let response = app.clone().oneshot(redirect).await.unwrap();
    assert_eq!(response.status(), StatusCode::TEMPORARY_REDIRECT);
    assert_eq!(
        response
            .headers()
            .get(hyper::header::LOCATION)
            .and_then(|value| value.to_str().ok()),
        Some("/final")
    );

    let final_navigation = Request::builder()
        .uri("/final")
        .header("Host", "canonical.localhost")
        .header("Accept", "text/html")
        .body(Body::empty())
        .unwrap();
    let response = app.clone().oneshot(final_navigation).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response_body(response).await, "redirected-slow-app");

    let cached_navigation = Request::builder()
        .uri("/cached")
        .header("Host", "canonical.localhost")
        .header("Accept", "text/html")
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(cached_navigation).await.unwrap();
    assert_eq!(response.status(), StatusCode::NOT_MODIFIED);
}

#[tokio::test]
async fn test_post_requests_bypass_loading_race_and_fast_get_marks_backend_responsive() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let backend = Router::new()
        .route(
            "/submit",
            axum::routing::post(|| async {
                tokio::time::sleep(std::time::Duration::from_millis(650)).await;
                "post-committed"
            }),
        )
        .route("/fast", get(|| async { "fast-home" }))
        .route(
            "/slow-ssr",
            get(|| async {
                tokio::time::sleep(std::time::Duration::from_millis(650)).await;
                "slow-ssr-page"
            }),
        );
    tokio::spawn(async move {
        axum::serve(listener, backend).await.unwrap();
    });

    let resolver = Arc::new(MockResolver {
        port: Some(port),
        status: ServiceState::Running,
    });
    let app = ProxyManager::new(resolver, Router::new(), None).make_app();

    // A slow POST with Accept: text/html must never be aborted by the 500ms loading race.
    let post_req = Request::builder()
        .method(axum::http::Method::POST)
        .uri("/submit")
        .header("Host", "app.localhost")
        .header("Accept", "text/html")
        .body(Body::empty())
        .unwrap();
    let response = app.clone().oneshot(post_req).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response_body(response).await, "post-committed");

    // A fast (<500ms) GET marks the backend responsive so a subsequent slow SSR GET is not intercepted.
    let fast_req = Request::builder()
        .uri("/fast")
        .header("Host", "app.localhost")
        .header("Accept", "text/html")
        .body(Body::empty())
        .unwrap();
    let response = app.clone().oneshot(fast_req).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response_body(response).await, "fast-home");

    let slow_ssr_req = Request::builder()
        .uri("/slow-ssr")
        .header("Host", "app.localhost")
        .header("Accept", "text/html")
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(slow_ssr_req).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response_body(response).await, "slow-ssr-page");
}
