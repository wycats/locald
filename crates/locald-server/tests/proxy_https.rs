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
    ipc::{PublicationState, PublicationStatus},
    resolver::{DomainResolution, PublishedRoute, ServiceResolver},
    state::ServiceState,
};
use locald_server::proxy::ProxyManager;
use locald_utils::cert::CertManager;
use rustls::{
    ClientConfig, RootCertStore,
    pki_types::{CertificateDer, ServerName, pem::PemObject},
};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::watch,
    time::timeout,
};
use tokio_rustls::{TlsConnector, client::TlsStream};
use tokio_tungstenite::{client_async, tungstenite::Message};

const MANAGED: &str = "app.localhost";
const PUBLISHED: &str = "published.localhost";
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
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        tokio::spawn(async move { axum::serve(listener, backend).await });

        let _ = rustls::crypto::ring::default_provider().install_default();
        let sandbox = tempfile::tempdir()?;
        let certs = CertManager::new_in_dir(sandbox.path(), |name| {
            matches!(name, MANAGED | PUBLISHED).then(|| name.to_owned())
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
        let proxy = ProxyManager::new(routes, Router::new(), Some(Arc::new(certs)));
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
