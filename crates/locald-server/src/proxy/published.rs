//! Published-endpoint reverse proxying, WebSocket tunneling, cancellation, and redirects.

use super::http::prepare_upstream_request;
use super::is_websocket_upgrade;
use super::pages::error_response;
use axum::{
    body::Body,
    extract::Request,
    http::{HeaderName, HeaderValue, StatusCode, Uri},
    response::{IntoResponse, Response},
};
use http_body_util::{BodyExt as _, StreamBody};
use hyper_util::rt::TokioIo;
use locald_core::ipc::PublicationStatus;
use tokio::io::copy_bidirectional;
use tracing::error;

pub(super) async fn proxy_to_published(
    mut req: Request,
    service_name: &str,
    route: locald_core::resolver::PublishedRoute,
) -> Response {
    if let Err(response) = canonicalize_published_headers(&mut req, &route.semantic_origin) {
        return *response;
    }
    let uri_string = format!(
        "http://127.0.0.1:{}{}",
        route.port,
        req.uri()
            .path_and_query()
            .map_or("/", axum::http::uri::PathAndQuery::as_str)
    );
    let uri: Uri = match uri_string.parse() {
        Ok(uri) => uri,
        Err(_) => return (StatusCode::INTERNAL_SERVER_ERROR, "Invalid URI").into_response(),
    };
    let websocket_upgrade = is_websocket_upgrade(&req);
    prepare_upstream_request(&mut req, uri);

    let mut connector = hyper_util::client::legacy::connect::HttpConnector::new();
    connector.set_nodelay(true);
    let client = hyper_util::client::legacy::Client::builder(hyper_util::rt::TokioExecutor::new())
        .pool_max_idle_per_host(0)
        .build(connector);

    if websocket_upgrade {
        return proxy_published_websocket(req, client, route).await;
    }

    let mut cancellation = route.cancellation.clone();
    let request = client.request(req);
    let response = tokio::select! {
        biased;
        () = wait_for_route_cancellation(&mut cancellation) => {
            return published_service_cancelled(service_name);
        }
        result = request => match result {
            Ok(response) => response,
            Err(error) => {
                error!("Published proxy error: {error}");
                return error_response(StatusCode::BAD_GATEWAY, format!("Proxy error: {error}"));
            }
        }
    };
    cancellable_published_response(response, client, route)
}

type PublishedClient =
    hyper_util::client::legacy::Client<hyper_util::client::legacy::connect::HttpConnector, Body>;

async fn proxy_published_websocket(
    mut request: Request,
    client: PublishedClient,
    route: locald_core::resolver::PublishedRoute,
) -> Response {
    let client_upgrade = hyper::upgrade::on(&mut request);
    let mut cancellation = route.cancellation.clone();
    let mut backend_response = tokio::select! {
        biased;
        () = wait_for_route_cancellation(&mut cancellation) => {
            return published_service_cancelled("published service");
        }
        result = client.request(request) => match result {
            Ok(response) => response,
            Err(error) => return error_response(StatusCode::BAD_GATEWAY, format!("Proxy error: {error}")),
        }
    };
    if backend_response.status() != StatusCode::SWITCHING_PROTOCOLS {
        return cancellable_published_response(backend_response, client, route);
    }

    let backend_upgrade = hyper::upgrade::on(&mut backend_response);
    let headers = backend_response.headers().clone();
    tokio::spawn(async move {
        let _capability_guard = route.capability_guard;
        let _client = client;
        tokio::select! {
            biased;
            () = wait_for_route_cancellation(&mut cancellation) => {}
            result = async {
                let (client_io, backend_io) = tokio::try_join!(client_upgrade, backend_upgrade)?;
                let mut client_io = TokioIo::new(client_io);
                let mut backend_io = TokioIo::new(backend_io);
                copy_bidirectional(&mut client_io, &mut backend_io).await?;
                Ok::<(), anyhow::Error>(())
            } => {
                if let Err(error) = result {
                    error!("Published WebSocket bridge error: {error}");
                }
            }
        }
    });
    let mut response = Response::new(Body::empty());
    *response.status_mut() = StatusCode::SWITCHING_PROTOCOLS;
    *response.headers_mut() = headers;
    response
}

fn cancellable_published_response(
    response: hyper::Response<hyper::body::Incoming>,
    client: PublishedClient,
    route: locald_core::resolver::PublishedRoute,
) -> Response {
    let (parts, mut upstream) = response.into_parts();
    let mut cancellation = route.cancellation.clone();
    let (sender, receiver) = tokio::sync::mpsc::channel(1);
    tokio::spawn(async move {
        let _capability_guard = route.capability_guard;
        let _client = client;
        loop {
            let frame = tokio::select! {
                biased;
                () = wait_for_route_cancellation(&mut cancellation) => return,
                frame = upstream.frame() => match frame {
                    Some(frame) => frame,
                    None => return,
                }
            };
            tokio::select! {
                biased;
                () = wait_for_route_cancellation(&mut cancellation) => return,
                sent = sender.send(frame) => if sent.is_err() { return; },
            }
        }
    });
    let body = StreamBody::new(tokio_stream::wrappers::ReceiverStream::new(receiver));
    Response::from_parts(parts, Body::new(body))
}

async fn wait_for_route_cancellation(cancellation: &mut tokio::sync::watch::Receiver<bool>) {
    while !*cancellation.borrow() {
        if cancellation.changed().await.is_err() {
            return;
        }
    }
}

fn published_service_cancelled(service_name: &str) -> Response {
    error_response(
        StatusCode::SERVICE_UNAVAILABLE,
        format!("Published route for {service_name} is no longer authorized"),
    )
}

fn canonicalize_published_headers(
    request: &mut Request,
    semantic_origin: &str,
) -> Result<(), Box<Response>> {
    let origin: Uri = semantic_origin.parse().map_err(|_| {
        Box::new((StatusCode::INTERNAL_SERVER_ERROR, "Invalid semantic origin").into_response())
    })?;
    let authority = origin
        .authority()
        .map(axum::http::uri::Authority::as_str)
        .ok_or_else(|| {
            Box::new((StatusCode::INTERNAL_SERVER_ERROR, "Invalid semantic origin").into_response())
        })?;
    let port = origin.port_u16().unwrap_or(443);
    let remove = request
        .headers()
        .keys()
        .filter(|name| {
            name.as_str().eq_ignore_ascii_case("forwarded")
                || name
                    .as_str()
                    .to_ascii_lowercase()
                    .starts_with("x-forwarded-")
                || name.as_str().eq_ignore_ascii_case("x-real-ip")
        })
        .cloned()
        .collect::<Vec<HeaderName>>();
    for name in remove {
        request.headers_mut().remove(name);
    }
    let headers = request.headers_mut();
    headers.insert(
        hyper::header::HOST,
        HeaderValue::from_str(authority).map_err(|_| {
            Box::new(
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Invalid semantic authority",
                )
                    .into_response(),
            )
        })?,
    );
    for (name, value) in [
        (
            "forwarded",
            format!("for=127.0.0.1;host=\"{authority}\";proto=https"),
        ),
        ("x-forwarded-for", "127.0.0.1".to_owned()),
        ("x-forwarded-host", authority.to_owned()),
        ("x-forwarded-proto", "https".to_owned()),
        ("x-forwarded-port", port.to_string()),
    ] {
        headers.insert(
            HeaderName::from_static(name),
            HeaderValue::from_str(&value).map_err(|_| {
                Box::new(
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "Invalid forwarding context",
                    )
                        .into_response(),
                )
            })?,
        );
    }
    Ok(())
}

pub(super) fn published_alias_redirect(
    request_uri: &Uri,
    requested_host: &str,
    publication: &PublicationStatus,
) -> Option<Response> {
    let canonical_origin = publication.origin.parse::<Uri>().ok()?;
    let canonical_host = canonical_origin.host()?;
    if canonical_host.eq_ignore_ascii_case(requested_host) {
        return None;
    }
    Some(published_https_redirect(request_uri, publication))
}

pub(super) fn published_https_redirect(
    request_uri: &Uri,
    publication: &PublicationStatus,
) -> Response {
    let path_and_query = request_uri
        .path_and_query()
        .map_or("/", axum::http::uri::PathAndQuery::as_str);
    permanent_redirect(&format!("{}{path_and_query}", publication.origin))
}

fn permanent_redirect(location: &str) -> Response {
    HeaderValue::from_str(location).map_or_else(
        |_| (StatusCode::INTERNAL_SERVER_ERROR, "Invalid redirect target").into_response(),
        |location| {
            (
                StatusCode::PERMANENT_REDIRECT,
                [(hyper::header::LOCATION, location)],
            )
                .into_response()
        },
    )
}
