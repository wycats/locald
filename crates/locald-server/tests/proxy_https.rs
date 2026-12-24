//! Exercise the HTTPS listener with verified TLS and real HTTP/1.1 upstreams.

use std::{net::SocketAddr, sync::Arc, time::Duration};

use anyhow::{Context, Result};
use axum::{
    Router,
    body::{Body, Bytes},
    extract::{Request, WebSocketUpgrade},
    http::{StatusCode, Version},
    response::{IntoResponse, Response},
    routing::get,
};
use futures_util::{SinkExt, StreamExt};
use http_body_util::BodyExt;
use hyper::client::conn::http2;
use hyper_util::rt::{TokioExecutor, TokioIo};
use locald_core::{
    catalog::ProjectCatalog,
    ipc::{PublicationState, PublicationStatus},
    resolver::{DomainResolution, PublishedRoute, ServiceResolver},
    state::ServiceState,
};
use locald_server::{api, manager::ProcessManager, proxy::ProxyManager, state::StateManager};
use locald_utils::cert::CertManager;
use rustls::{
    ClientConfig, RootCertStore,
    pki_types::{CertificateDer, ServerName, pem::PemObject},
};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::{Mutex, watch},
    time::timeout,
};
use tokio_rustls::{TlsConnector, client::TlsStream};
use tokio_tungstenite::{client_async, tungstenite::Message};

const MANAGED: &str = "app.localhost";
const PUBLISHED: &str = "published.localhost";
const DASHBOARD: &str = "locald.localhost";
const DEADLINE: Duration = Duration::from_secs(10);

#[derive(Debug)]
struct Routes {
    port: u16,
    lease: watch::Sender<bool>,
}

#[async_trait::async_trait]
impl ServiceResolver for Routes {
    async fn resolve_service_by_domain(&self, domain: &str) -> Option<DomainResolution> {
        match domain {
            MANAGED => Some(DomainResolution::Service {
                name: "app".into(),
                port: Some(self.port),
                status: ServiceState::Running,
                runtime_generation: 1,
            }),
            PUBLISHED => {
                let origin = format!("https://{PUBLISHED}");
                Some(DomainResolution::PublishedReady {
                    name: "published".into(),
                    publication: PublicationStatus {
                        state: PublicationState::Ready,
                        origin: origin.clone(),
                        explanation: "ready".into(),
                        next_step: None,
                    },
                    route: PublishedRoute {
                        port: self.port,
                        binding_revision: 1,
                        traffic_scope_revision: 1,
                        semantic_origin: origin,
                        cancellation: self.lease.subscribe(),
                        capability_guard: Arc::new(()),
                    },
                })
            }
            _ => None,
        }
    }

    async fn set_http_port(&self, _: Option<u16>) {}
    async fn set_https_port(&self, _: Option<u16>) {}
}

struct Proxy {
    addr: SocketAddr,
    roots: RootCertStore,
}

impl Proxy {
    async fn start(backend: Router) -> Result<Self> {
        Self::start_with_api(backend, Router::new()).await
    }

    async fn start_with_api(backend: Router, api_router: Router) -> Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        tokio::spawn(async move { axum::serve(listener, backend).await });

        let _ = rustls::crypto::ring::default_provider().install_default();
        let sandbox = tempfile::tempdir()?;
        let certs = CertManager::new_in_dir(sandbox.path(), |name| {
            matches!(name, MANAGED | PUBLISHED | DASHBOARD).then(|| name.to_owned())
        })
        .await?;
        let mut roots = RootCertStore::empty();
        roots.add(CertificateDer::from_pem_file(
            sandbox.path().join("rootCA.pem"),
        )?)?;
        let routes = Arc::new(Routes {
            port,
            lease: watch::Sender::new(false),
        });
        let proxy = ProxyManager::new(routes, api_router, Some(Arc::new(certs)));
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let listener = listener.into_std()?;
        tokio::spawn(async move { proxy.serve_https(listener).await });
        Ok(Self { addr, roots })
    }

    async fn connect(
        &self,
        host: &'static str,
        protocols: &[&[u8]],
    ) -> Result<TlsStream<TcpStream>> {
        let mut tls = ClientConfig::builder()
            .with_root_certificates(self.roots.clone())
            .with_no_client_auth();
        tls.alpn_protocols = protocols.iter().map(|p| p.to_vec()).collect();
        let stream = TlsConnector::from(Arc::new(tls))
            .connect(
                ServerName::try_from(host)?,
                TcpStream::connect(self.addr).await?,
            )
            .await?;
        assert_eq!(stream.get_ref().1.alpn_protocol(), Some(protocols[0]));
        Ok(stream)
    }

    async fn h2(&self, host: &'static str) -> Result<http2::SendRequest<Body>> {
        let stream = self.connect(host, &[b"h2", b"http/1.1"]).await?;
        let (sender, connection) =
            http2::handshake(TokioExecutor::new(), TokioIo::new(stream)).await?;
        tokio::spawn(connection);
        Ok(sender)
    }
}

async fn upstream_headers(req: Request) -> Response {
    let host = req.headers()["host"].to_str().unwrap();
    let observation = format!("{:?} {host} {}", req.version(), req.uri());
    assert!(!req.headers().contains_key("te"));
    let stream =
        futures_util::stream::once(
            async move { Ok::<_, std::io::Error>(Bytes::from(observation)) },
        );
    let mut response = Body::from_stream(stream).into_response();
    for (name, value) in [
        ("connection", "keep-alive, X-First"),
        ("connection", "X-Second"),
        ("keep-alive", "timeout=30"),
        ("proxy-connection", "keep-alive"),
        ("upgrade", "example"),
        ("transfer-encoding", "chunked"),
        ("x-first", "private"),
        ("x-second", "private"),
        ("x-end-to-end", "public"),
    ] {
        response.headers_mut().append(name, value.parse().unwrap());
    }
    response
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn h2_routes_by_authority_and_translates_both_hops() -> Result<()> {
    let proxy = Proxy::start(Router::new().route("/headers", get(upstream_headers))).await?;
    for host in [MANAGED, PUBLISHED] {
        let mut client = proxy.h2(host).await?;
        let authority = format!("{host}:{}", proxy.addr.port());
        let request = Request::get(format!("https://{authority}/headers?q=1"))
            .version(Version::HTTP_2)
            .header("te", "trailers")
            .body(Body::empty())?;
        assert!(!request.headers().contains_key("host"));
        let response = timeout(DEADLINE, client.send_request(request)).await??;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.version(), Version::HTTP_2);
        assert_eq!(response.headers()["x-end-to-end"], "public");
        for name in [
            "connection",
            "keep-alive",
            "proxy-connection",
            "transfer-encoding",
            "upgrade",
            "x-first",
            "x-second",
        ] {
            assert!(!response.headers().contains_key(name), "{host}: {name}");
        }
        let body = response.into_body().collect().await?.to_bytes();
        let expected_host = if host == PUBLISHED {
            PUBLISHED
        } else {
            &authority
        };
        assert_eq!(
            &body[..],
            format!("HTTP/1.1 {expected_host} /headers?q=1").as_bytes()
        );
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn h2_serves_another_request_while_seven_streams_remain_open() -> Result<()> {
    let backend = Router::new()
        .route(
            "/hold",
            get(|| async {
                Body::from_stream(async_stream::stream! {
                    yield Ok::<_, std::io::Error>(Bytes::from_static(b"open"));
                    std::future::pending::<()>().await;
                })
            }),
        )
        .route("/next", get(|| async { "ready" }));
    let proxy = Proxy::start(backend).await?;
    let mut client = proxy.h2(MANAGED).await?;
    timeout(DEADLINE, async {
        let mut held = Vec::new();
        for _ in 0..7 {
            let req = Request::get(format!("https://{MANAGED}/hold"))
                .version(Version::HTTP_2)
                .body(Body::empty())?;
            let mut body = client.send_request(req).await?.into_body();
            let first = body
                .frame()
                .await
                .context("stream closed before first frame")??;
            assert_eq!(first.data_ref().context("expected data")?, "open");
            held.push(body);
        }
        let req = Request::get(format!("https://{MANAGED}/next"))
            .version(Version::HTTP_2)
            .body(Body::empty())?;
        let body = client
            .send_request(req)
            .await?
            .into_body()
            .collect()
            .await?
            .to_bytes();
        assert_eq!(body, "ready");
        drop(held);
        Ok::<_, anyhow::Error>(())
    })
    .await?
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http11_alpn_fallback_tunnels_websocket_frames() -> Result<()> {
    let backend = Router::new().route(
        "/ws",
        get(|ws: WebSocketUpgrade| async {
            ws.on_upgrade(|mut socket| async move {
                if let Some(Ok(message)) = socket.recv().await {
                    socket.send(message).await.unwrap();
                }
            })
        }),
    );
    let proxy = Proxy::start(backend).await?;
    for host in [MANAGED, PUBLISHED] {
        let tls = proxy.connect(host, &[b"http/1.1"]).await?;
        timeout(DEADLINE, async {
            let (mut socket, response) = client_async(format!("wss://{host}/ws"), tls).await?;
            assert_eq!(response.status(), StatusCode::SWITCHING_PROTOCOLS);
            let message = Message::Text("hot reload".into());
            socket.send(message.clone()).await?;
            assert_eq!(socket.next().await.context("tunnel closed")??, message);
            Ok::<_, anyhow::Error>(())
        })
        .await??;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn h2_coalesces_split_cookie_headers_for_http11_upstreams() -> Result<()> {
    let backend = Router::new().route(
        "/cookies",
        get(|req: Request| async move {
            let cookies: Vec<&str> = req
                .headers()
                .get_all("cookie")
                .iter()
                .map(|v| v.to_str().unwrap())
                .collect();
            format!("{}|{}", cookies.len(), cookies.join("||"))
        }),
    );
    let proxy = Proxy::start(backend).await?;
    for host in [MANAGED, PUBLISHED] {
        let mut client = proxy.h2(host).await?;
        let request = Request::get(format!("https://{host}/cookies"))
            .version(Version::HTTP_2)
            .header("cookie", "session=abc")
            .header("cookie", "theme=dark")
            .body(Body::empty())?;
        let response = timeout(DEADLINE, client.send_request(request)).await??;
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await?.to_bytes();
        assert_eq!(body, "1|session=abc; theme=dark", "{host}");
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn h2_serves_dashboard_api_sse_and_enforces_same_origin_mutations() -> Result<()> {
    let sandbox = tempfile::tempdir()?;
    let state = Arc::new(StateManager::with_path(sandbox.path().join("state.json")));
    let pm = ProcessManager::new_in_dir(
        sandbox.path().join("notify.sock"),
        state,
        Arc::new(Mutex::new(ProjectCatalog::default())),
        None,
        sandbox.path().join("data"),
    )?;
    let proxy = Proxy::start_with_api(Router::new(), api::router(pm)).await?;
    let mut client = proxy.h2(DASHBOARD).await?;

    timeout(DEADLINE, async {
        let sse_req = Request::get(format!("https://{DASHBOARD}/api/events"))
            .version(Version::HTTP_2)
            .body(Body::empty())?;
        let sse_res = client.send_request(sse_req).await?;
        assert_eq!(sse_res.status(), StatusCode::OK);
        assert_eq!(sse_res.version(), Version::HTTP_2);
        assert!(
            sse_res.headers()["content-type"]
                .to_str()?
                .starts_with("text/event-stream")
        );
        let mut sse_body = sse_res.into_body();
        let first_frame = sse_body
            .frame()
            .await
            .context("SSE closed before initial frame")??;
        let data = first_frame.data_ref().context("expected SSE data frame")?;
        assert!(
            std::str::from_utf8(data)?.contains(": connected"),
            "unexpected initial SSE frame: {data:?}"
        );

        let same_origin_req =
            Request::post(format!("https://{DASHBOARD}:443/api/services/stop-all"))
                .version(Version::HTTP_2)
                .header("origin", format!("https://{DASHBOARD}"))
                .header("sec-fetch-site", "same-origin")
                .body(Body::empty())?;
        let same_origin_res = client.send_request(same_origin_req).await?;
        assert_eq!(same_origin_res.status(), StatusCode::OK);

        let cross_origin_req = Request::post(format!("https://{DASHBOARD}/api/services/stop-all"))
            .version(Version::HTTP_2)
            .header("origin", "https://evil.example")
            .body(Body::empty())?;
        let cross_origin_res = client.send_request(cross_origin_req).await?;
        assert_eq!(cross_origin_res.status(), StatusCode::FORBIDDEN);

        drop(sse_body);
        Ok::<_, anyhow::Error>(())
    })
    .await?
}
