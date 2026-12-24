use axum::{
    Router,
    extract::{Path, Request, State},
    http::{HeaderMap, Method, Uri, header},
    middleware::{self, Next},
    response::{
        IntoResponse, Response,
        sse::{Event as SseEvent, Sse},
    },
    routing::{get, post},
};
use futures_util::stream::Stream;
use hyper::StatusCode;
use serde::Deserialize;
use std::convert::Infallible;
use std::sync::Arc;
use tracing::warn;

use crate::manager::{ProcessManager, ServiceNotFoundError};
use locald_core::ipc::{Event, LogEntry};
use locald_core::{DemandKey, ProjectInstanceId};

pub fn router(pm: ProcessManager) -> Router {
    Router::new()
        .route("/state", get(handle_state))
        .route("/events", get(handle_events))
        .route("/projects", get(handle_projects))
        .route("/projects/resume", post(handle_project_resume))
        .route(
            "/projects/resume-domain",
            post(handle_project_resume_domain),
        )
        .route("/projects/pause", post(handle_project_pause))
        .route("/projects/always-on", post(handle_project_always_on))
        .route("/projects/remove", post(handle_project_remove))
        .route("/projects/save-draft", post(handle_save_draft))
        .route("/projects/discard-draft", post(handle_discard_draft))
        .route("/services/stop-all", post(handle_stop_all))
        .route("/services/restart-all", post(handle_restart_all))
        .route(
            "/instances/:instance_id/services/:name/start",
            post(handle_instance_service_start),
        )
        .route(
            "/instances/:instance_id/services/:name/stop",
            post(handle_instance_service_stop),
        )
        .route(
            "/instances/:instance_id/services/:name/restart",
            post(handle_instance_service_restart),
        )
        .route(
            "/instances/:instance_id/services/:name/reset",
            post(handle_instance_service_reset),
        )
        .route(
            "/instances/:instance_id/services/:name",
            get(handle_instance_service_inspect),
        )
        .layer(middleware::from_fn(require_same_origin_for_mutations))
        .with_state(Arc::new(pm))
}

/// Reject cross-origin mutating HTTP API requests.
///
/// The HTTP API is exclusively for the embedded dashboard (on `locald.localhost`)
/// and the proxy's stopped-project resume page (same-origin on the paused project's
/// host). Requiring an `Origin` matching `Host` and rejecting non-`same-origin`
/// `Sec-Fetch-Site` values blocks cross-site CSRF from arbitrary web pages.
async fn require_same_origin_for_mutations(request: Request, next: Next) -> Response {
    if matches!(
        *request.method(),
        Method::GET | Method::HEAD | Method::OPTIONS
    ) {
        return next.run(request).await;
    }

    if !is_same_origin_request(request.headers()) {
        return (
            StatusCode::FORBIDDEN,
            "Cross-origin API mutation rejected; send requests from the same origin",
        )
            .into_response();
    }

    next.run(request).await
}

fn default_port_for_scheme(scheme: Option<&str>) -> Option<u16> {
    match scheme {
        Some(s) if s.eq_ignore_ascii_case("https") => Some(443),
        Some(s) if s.eq_ignore_ascii_case("http") => Some(80),
        _ => None,
    }
}

fn is_same_origin_request(headers: &HeaderMap) -> bool {
    if let Some(sec_fetch_site) = headers
        .get("sec-fetch-site")
        .and_then(|value| value.to_str().ok())
    {
        if !sec_fetch_site.eq_ignore_ascii_case("same-origin") {
            return false;
        }
    }

    let Some(origin) = headers
        .get(header::ORIGIN)
        .and_then(|value| value.to_str().ok())
    else {
        return false;
    };
    let Some(host) = headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
    else {
        return false;
    };
    let Ok(origin_uri) = origin.parse::<Uri>() else {
        return false;
    };
    let Some(default_port) = default_port_for_scheme(origin_uri.scheme_str()) else {
        return false;
    };
    let Some(origin_authority) = origin_uri.authority() else {
        return false;
    };
    let host = host.trim();
    if host.contains('@') || origin_authority.as_str().contains('@') {
        return false;
    }
    let Ok(host_authority) = host.parse::<axum::http::uri::Authority>() else {
        return false;
    };
    origin_authority
        .host()
        .eq_ignore_ascii_case(host_authority.host())
        && origin_authority.port_u16().unwrap_or(default_port)
            == host_authority.port_u16().unwrap_or(default_port)
}

async fn handle_state(State(pm): State<Arc<ProcessManager>>) -> impl IntoResponse {
    let services = pm.list().await;
    axum::Json(services)
}

async fn handle_events(
    State(pm): State<Arc<ProcessManager>>,
) -> Sse<impl Stream<Item = Result<SseEvent, Infallible>>> {
    let (mut rx, recent_logs) = pm.subscribe_events_with_log_snapshot();

    let stream = async_stream::stream! {
        // Send an initial comment to trigger the browser's onopen callback.
        // Without this, EventSource waits for the first data event before
        // firing onopen, which may never happen in an idle system.
        yield Ok(SseEvent::default().comment("connected"));

        for event in log_replay_events(recent_logs) {
             if let Ok(data) = serde_json::to_string(&event) {
                yield Ok(SseEvent::default().data(data));
            }
        }

        while let Some(events) = next_event_batch(&pm, &mut rx).await {
            for event in events {
                if let Ok(data) = serde_json::to_string(&event) {
                    yield Ok(SseEvent::default().data(data));
                }
            }
        }
    };

    Sse::new(stream).keep_alive(axum::response::sse::KeepAlive::default())
}

fn log_replay_events(recent_logs: Vec<LogEntry>) -> impl Iterator<Item = Event> {
    std::iter::once(Event::LogReplayStarted)
        .chain(recent_logs.into_iter().map(Event::Log))
        .chain(std::iter::once(Event::LogReplayFinished))
}

async fn next_event_batch(
    pm: &ProcessManager,
    receiver: &mut tokio::sync::broadcast::Receiver<Event>,
) -> Option<Vec<Event>> {
    match receiver.recv().await {
        Ok(event) => Some(vec![event]),
        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
            let (replacement, recent_logs) = pm.subscribe_events_with_log_snapshot();
            *receiver = replacement;
            Some(
                log_replay_events(recent_logs)
                    .chain(std::iter::once(Event::ServiceListChanged))
                    .collect(),
            )
        }
        Err(tokio::sync::broadcast::error::RecvError::Closed) => None,
    }
}

async fn handle_stop_all(State(pm): State<Arc<ProcessManager>>) -> impl IntoResponse {
    match pm.stop_all().await {
        Ok(()) => StatusCode::OK.into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

async fn handle_restart_all(State(pm): State<Arc<ProcessManager>>) -> impl IntoResponse {
    match pm.restart_all().await {
        Ok(()) => StatusCode::OK.into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

async fn handle_instance_service_start(
    Path((instance_id, name)): Path<(ProjectInstanceId, String)>,
    State(pm): State<Arc<ProcessManager>>,
) -> impl IntoResponse {
    match pm.start_instance_service(instance_id, &name).await {
        Ok(()) => StatusCode::OK.into_response(),
        Err(error) if error.is::<ServiceNotFoundError>() => {
            (StatusCode::NOT_FOUND, "Service not found").into_response()
        }
        Err(error) => (StatusCode::INTERNAL_SERVER_ERROR, error.to_string()).into_response(),
    }
}

async fn handle_instance_service_stop(
    Path((instance_id, name)): Path<(ProjectInstanceId, String)>,
    State(pm): State<Arc<ProcessManager>>,
) -> impl IntoResponse {
    match pm.stop_instance_service(instance_id, &name).await {
        Ok(()) => StatusCode::OK.into_response(),
        Err(error) => (StatusCode::INTERNAL_SERVER_ERROR, error.to_string()).into_response(),
    }
}

async fn handle_instance_service_restart(
    Path((instance_id, name)): Path<(ProjectInstanceId, String)>,
    State(pm): State<Arc<ProcessManager>>,
) -> impl IntoResponse {
    match pm.restart_instance_service(instance_id, &name).await {
        Ok(()) => StatusCode::OK.into_response(),
        Err(error) if error.is::<ServiceNotFoundError>() => {
            (StatusCode::NOT_FOUND, "Service not found").into_response()
        }
        Err(error) => (StatusCode::INTERNAL_SERVER_ERROR, error.to_string()).into_response(),
    }
}

async fn handle_instance_service_reset(
    Path((instance_id, name)): Path<(ProjectInstanceId, String)>,
    State(pm): State<Arc<ProcessManager>>,
) -> impl IntoResponse {
    match pm.reset_instance_service(instance_id, &name).await {
        Ok(()) => StatusCode::OK.into_response(),
        Err(error) => (StatusCode::INTERNAL_SERVER_ERROR, error.to_string()).into_response(),
    }
}

async fn handle_instance_service_inspect(
    Path((instance_id, name)): Path<(ProjectInstanceId, String)>,
    State(pm): State<Arc<ProcessManager>>,
) -> impl IntoResponse {
    match pm.inspect_instance_service(instance_id, &name).await {
        Ok(info) => axum::Json(info).into_response(),
        Err(error) => (StatusCode::NOT_FOUND, error.to_string()).into_response(),
    }
}

async fn handle_projects(State(pm): State<Arc<ProcessManager>>) -> impl IntoResponse {
    match pm.project_list(None).await {
        Ok(projects) => axum::Json(projects).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

#[derive(Deserialize)]
struct RemoveProjectRequest {
    path: String,
}

#[derive(Deserialize)]
struct ProjectPathRequest {
    path: String,
}

#[derive(Deserialize)]
struct ResumeProjectDomainRequest {
    domain: String,
}

#[derive(Deserialize)]
struct ProjectAlwaysOnRequest {
    path: String,
    enabled: bool,
}

async fn handle_project_resume(
    State(pm): State<Arc<ProcessManager>>,
    axum::Json(body): axum::Json<ProjectPathRequest>,
) -> impl IntoResponse {
    match pm
        .ensure_project(
            std::path::PathBuf::from(body.path),
            DemandKey::explicit_resume(),
        )
        .await
    {
        Ok(result) => axum::Json(result).into_response(),
        Err(error) => (StatusCode::INTERNAL_SERVER_ERROR, format!("{error:#}")).into_response(),
    }
}

async fn handle_project_resume_domain(
    State(pm): State<Arc<ProcessManager>>,
    axum::Json(body): axum::Json<ResumeProjectDomainRequest>,
) -> impl IntoResponse {
    match pm.ensure_project_for_domain(&body.domain).await {
        Ok(_) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => {
            warn!(
                domain = %body.domain,
                error = %format!("{error:#}"),
                "Failed to resume project from its owned domain"
            );
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not resume the project for this domain. Run `locald up` from the project directory or use the dashboard.",
            )
                .into_response()
        }
    }
}

async fn handle_project_pause(
    State(pm): State<Arc<ProcessManager>>,
    axum::Json(body): axum::Json<ProjectPathRequest>,
) -> impl IntoResponse {
    match pm
        .project_pause_availability(std::path::Path::new(&body.path))
        .await
    {
        Ok(_) => StatusCode::OK.into_response(),
        Err(error) => (StatusCode::INTERNAL_SERVER_ERROR, format!("{error:#}")).into_response(),
    }
}

async fn handle_project_always_on(
    State(pm): State<Arc<ProcessManager>>,
    axum::Json(body): axum::Json<ProjectAlwaysOnRequest>,
) -> impl IntoResponse {
    match pm
        .project_set_always_on(std::path::Path::new(&body.path), body.enabled)
        .await
    {
        Ok(()) => StatusCode::OK.into_response(),
        Err(error) => (StatusCode::INTERNAL_SERVER_ERROR, format!("{error:#}")).into_response(),
    }
}

#[derive(Deserialize)]
struct SaveDraftRequest {
    path: String,
    configuration: String,
}

async fn handle_save_draft(
    State(pm): State<Arc<ProcessManager>>,
    axum::Json(body): axum::Json<SaveDraftRequest>,
) -> impl IntoResponse {
    match pm.save_draft(body.path.into(), &body.configuration).await {
        Ok(()) => StatusCode::OK.into_response(),
        Err(error) => (StatusCode::CONFLICT, format!("{error:#}")).into_response(),
    }
}

async fn handle_discard_draft(
    State(pm): State<Arc<ProcessManager>>,
    axum::Json(body): axum::Json<ProjectPathRequest>,
) -> impl IntoResponse {
    match pm.discard_draft(body.path.into()).await {
        Ok(()) => StatusCode::OK.into_response(),
        Err(error) => (StatusCode::CONFLICT, format!("{error:#}")).into_response(),
    }
}

async fn handle_project_remove(
    State(pm): State<Arc<ProcessManager>>,
    axum::Json(body): axum::Json<RemoveProjectRequest>,
) -> impl IntoResponse {
    let project_path = std::path::PathBuf::from(&body.path);
    match pm.remove_project(&project_path).await {
        Ok(()) => StatusCode::OK.into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::StateManager;
    use locald_core::ProjectCatalog;
    use locald_core::ipc::LogStream;
    use locald_core::service::ServiceKey;
    use tokio::sync::Mutex;

    #[test]
    fn replay_events_frame_the_exact_snapshot_in_order() {
        let entry = LogEntry {
            timestamp: 1,
            service: "alpha:api:worker".to_owned(),
            instance_id: Some(
                "00000000-0000-4000-8000-000000000001"
                    .parse()
                    .expect("valid project instance ID"),
            ),
            service_name: Some("api:worker".to_owned()),
            service_domain: None,
            stream: LogStream::Stderr,
            message: "line one\\nline two".to_owned(),
        };

        let events = log_replay_events(vec![entry.clone()]).collect::<Vec<_>>();

        assert_eq!(
            events,
            vec![
                Event::LogReplayStarted,
                Event::Log(entry),
                Event::LogReplayFinished,
            ]
        );
    }

    #[tokio::test]
    async fn lagged_event_stream_recovers_with_an_atomic_replay() {
        let directory = tempfile::tempdir().expect("create lag recovery directory");
        let manager = ProcessManager::new(
            directory.path().join("notify.sock"),
            Arc::new(StateManager::with_path(directory.path().join("state.json"))),
            Arc::new(Mutex::new(ProjectCatalog::default())),
            None,
        )
        .expect("create lag recovery manager");
        let instance_id = "00000000-0000-4000-8000-000000000001"
            .parse()
            .expect("valid project instance ID");
        let key = ServiceKey::new(instance_id, "workbench");
        let make_entry = |timestamp: i64| LogEntry {
            timestamp,
            service: "app:workbench".to_owned(),
            instance_id: Some(instance_id),
            service_name: Some("workbench".to_owned()),
            service_domain: Some("workbench.app.localhost".to_owned()),
            stream: LogStream::Stdout,
            message: format!("line {timestamp}"),
        };

        let (mut receiver, initial) = manager.subscribe_events_with_log_snapshot();
        assert!(initial.is_empty());
        // Tokio rounds the requested 100-slot broadcast capacity to 128.
        for timestamp in 0..=128 {
            manager.record_log_for_sse_test(key.clone(), make_entry(timestamp));
        }

        let recovery = next_event_batch(&manager, &mut receiver)
            .await
            .expect("lag recovery remains connected");
        assert_eq!(recovery.first(), Some(&Event::LogReplayStarted));
        assert_eq!(
            recovery.get(recovery.len() - 2),
            Some(&Event::LogReplayFinished)
        );
        assert_eq!(recovery.last(), Some(&Event::ServiceListChanged));
        let recovered_timestamps = recovery
            .iter()
            .filter_map(|event| match event {
                Event::Log(entry) => Some(entry.timestamp),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(recovered_timestamps, (0..=128).collect::<Vec<_>>());

        manager.record_log_for_sse_test(key, make_entry(129));
        assert_eq!(
            next_event_batch(&manager, &mut receiver).await,
            Some(vec![Event::Log(make_entry(129))])
        );
    }

    #[test]
    fn same_origin_guard_accepts_matching_origin_and_rejects_cross_origin() {
        let mut same = HeaderMap::new();
        same.insert(header::HOST, "locald.localhost".parse().unwrap());
        same.insert(header::ORIGIN, "https://locald.localhost".parse().unwrap());
        same.insert("sec-fetch-site", "same-origin".parse().unwrap());
        assert!(is_same_origin_request(&same));

        let mut cross = HeaderMap::new();
        cross.insert(header::HOST, "locald.localhost".parse().unwrap());
        cross.insert(header::ORIGIN, "https://evil.example".parse().unwrap());
        assert!(!is_same_origin_request(&cross));

        let mut cross_site_fetch = HeaderMap::new();
        cross_site_fetch.insert(header::HOST, "locald.localhost".parse().unwrap());
        cross_site_fetch.insert(header::ORIGIN, "https://locald.localhost".parse().unwrap());
        cross_site_fetch.insert("sec-fetch-site", "cross-site".parse().unwrap());
        assert!(!is_same_origin_request(&cross_site_fetch));

        let mut missing_origin = HeaderMap::new();
        missing_origin.insert(header::HOST, "locald.localhost".parse().unwrap());
        assert!(!is_same_origin_request(&missing_origin));

        let mut explicit_default_port = HeaderMap::new();
        explicit_default_port.insert(header::HOST, "locald.localhost:443".parse().unwrap());
        explicit_default_port.insert(header::ORIGIN, "https://locald.localhost".parse().unwrap());
        assert!(is_same_origin_request(&explicit_default_port));

        let mut mismatched_port = HeaderMap::new();
        mismatched_port.insert(header::HOST, "locald.localhost:8443".parse().unwrap());
        mismatched_port.insert(header::ORIGIN, "https://locald.localhost".parse().unwrap());
        assert!(!is_same_origin_request(&mismatched_port));
    }
}
