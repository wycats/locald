//! Proxy HTML status, error, unavailable-project, and loading pages.

use axum::{
    http::StatusCode,
    response::{IntoResponse, Response},
};
use locald_core::ipc::{PublicationState, PublicationStatus};
use locald_core::{ProjectAvailabilityStatus, ProjectLifecycleState};

pub(super) fn error_response(status: StatusCode, message: impl std::fmt::Display) -> Response {
    let escaped_message = escape_html(&message.to_string());
    let html = format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
    <meta charset="UTF-8">
    <meta name="viewport" content="width=device-width, initial-scale=1.0">
    <title>Proxy Error - locald</title>
    <style>
        body {{
            font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, Helvetica, Arial, sans-serif;
            background-color: #f9fafb;
            color: #1f2937;
            display: flex;
            justify-content: center;
            align-items: center;
            height: 100vh;
            margin: 0;
        }}
        .container {{
            background: white;
            padding: 2rem;
            border-radius: 8px;
            box-shadow: 0 4px 6px -1px rgba(0, 0, 0, 0.1), 0 2px 4px -1px rgba(0, 0, 0, 0.06);
            max-width: 500px;
            width: 100%;
            text-align: center;
        }}
        h1 {{
            color: #dc2626;
            margin-bottom: 1rem;
            font-size: 1.5rem;
        }}
        p {{
            margin-bottom: 1.5rem;
            line-height: 1.5;
        }}
        .error-details {{
            background-color: #f3f4f6;
            padding: 1rem;
            border-radius: 4px;
            font-family: monospace;
            font-size: 0.875rem;
            color: #374151;
            overflow-x: auto;
            margin-bottom: 1.5rem;
            text-align: left;
        }}
        .btn {{
            display: inline-block;
            background-color: #2563eb;
            color: white;
            padding: 0.5rem 1rem;
            border-radius: 4px;
            text-decoration: none;
            font-weight: 500;
            transition: background-color 0.2s;
        }}
        .btn:hover {{
            background-color: #1d4ed8;
        }}
    </style>
</head>
<body>
    <div class="container">
        <h1>Proxy Error</h1>
        <p>locald could not connect to the upstream service.</p>
        <div class="error-details">
            {escaped_message}
        </div>
        <a href="javascript:window.location.reload()" class="btn">Retry</a>
    </div>
</body>
</html>"#
    );

    (
        status,
        [(hyper::header::CONTENT_TYPE, "text/html; charset=utf-8")],
        html,
    )
        .into_response()
}

pub(super) fn published_service_response(
    host: &str,
    service_name: &str,
    publication: &PublicationStatus,
) -> Response {
    let status_label = match publication.state {
        PublicationState::WaitingForPublisher => "Waiting for publisher",
        PublicationState::CheckingEndpoint => "Checking endpoint",
        PublicationState::EndpointUnhealthy => "Endpoint unhealthy",
        PublicationState::Ready => "Ready",
        PublicationState::RoutePaused => "Route paused",
        PublicationState::InstanceMissing => "Worktree missing",
    };
    let default_next_step = match publication.state {
        PublicationState::WaitingForPublisher => {
            "Start this service with the workflow that owns its external runtime."
        }
        PublicationState::CheckingEndpoint => {
            "Wait for the publisher's endpoint health check to finish."
        }
        PublicationState::EndpointUnhealthy => {
            "Inspect the owning workflow and its endpoint health."
        }
        PublicationState::Ready => "Reload this page.",
        PublicationState::RoutePaused => "Resume the project to allow publication.",
        PublicationState::InstanceMissing => {
            "Restore the worktree, or forget the project if this identity is no longer needed."
        }
    };
    let next_step = publication
        .next_step
        .as_deref()
        .unwrap_or(default_next_step);
    let (resume_action, resume_script) = if publication.state == PublicationState::RoutePaused {
        let domain_js = inline_script_json_string(host);
        (
            r#"<button class="btn" id="resume-btn">Resume project</button>"#.to_owned(),
            format!(
                r"<script>
        const domain = {domain_js};
        const btn = document.getElementById('resume-btn');
        if (btn) {{
            btn.addEventListener('click', async () => {{
                btn.disabled = true;
                btn.textContent = 'Resuming...';
                try {{
                    const res = await fetch('/api/projects/resume-domain', {{
                        method: 'POST',
                        headers: {{ 'Content-Type': 'application/json' }},
                        body: JSON.stringify({{ domain }})
                    }});
                    if (!res.ok) throw new Error(await res.text() || 'Failed to resume project');
                    window.location.reload();
                }} catch (err) {{
                    console.error(err);
                    btn.disabled = false;
                    btn.textContent = 'Resume project';
                }}
            }});
        }}
    </script>"
            ),
        )
    } else {
        (String::new(), String::new())
    };
    let template = r#"<!DOCTYPE html>
<html lang="en">
<head>
    <meta charset="UTF-8">
    <meta name="viewport" content="width=device-width, initial-scale=1.0">
    <title>Published service is __STATUS__</title>
    <style>
        body { font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", sans-serif; background:#0b0b0f; color:#e4e4e7; display:flex; justify-content:center; align-items:center; min-height:100vh; margin:0; }
        .card { background:#111827; padding:2rem; border:1px solid #1f2937; border-radius:12px; width:min(560px, 90vw); }
        h1 { margin:0 0 .75rem; font-size:1.5rem; }
        p { color:#d4d4d8; line-height:1.5; }
        .hint { color:#a1a1aa; font-size:.9rem; }
        code { background:#0f172a; color:#93c5fd; padding:.15rem .35rem; border-radius:6px; }
        .actions { display:flex; gap:.75rem; margin-top:1.25rem; }
        .btn { background:#2563eb; color:white; padding:.6rem 1.1rem; border:0; border-radius:8px; text-decoration:none; font-weight:600; cursor:pointer; }
        .secondary { background:#1f2937; }
        .btn:disabled { opacity:.6; cursor:not-allowed; }
    </style>
</head>
<body>
    <main class="card">
        <h1>Published service is __STATUS__</h1>
        <p>__EXPLANATION__</p>
        <p class="hint">Service: <code>__SERVICE__</code></p>
        <p class="hint">Stable origin: <code>__ORIGIN__</code></p>
        <p>__NEXT_STEP__</p>
        <div class="actions">
            __RESUME_ACTION__
            <a class="btn secondary" href="https://locald.localhost">Open dashboard</a>
        </div>
    </main>
    __RESUME_SCRIPT__
</body>
</html>"#;
    let escaped_status = escape_html(status_label);
    let escaped_explanation = escape_html(&publication.explanation);
    let escaped_service = escape_html(service_name);
    let escaped_origin = escape_html(&publication.origin);
    let escaped_next_step = escape_html(next_step);
    let html = render_template_once(
        template,
        &[
            ("__STATUS__", escaped_status.as_str()),
            ("__EXPLANATION__", escaped_explanation.as_str()),
            ("__SERVICE__", escaped_service.as_str()),
            ("__ORIGIN__", escaped_origin.as_str()),
            ("__NEXT_STEP__", escaped_next_step.as_str()),
            ("__RESUME_ACTION__", resume_action.as_str()),
            ("__RESUME_SCRIPT__", resume_script.as_str()),
        ],
    );

    (
        StatusCode::SERVICE_UNAVAILABLE,
        [(hyper::header::CONTENT_TYPE, "text/html; charset=utf-8")],
        html,
    )
        .into_response()
}

pub(super) fn unavailable_project_response(
    host: &str,
    service_name: Option<&str>,
    fallback_message: &str,
    availability: Option<&ProjectAvailabilityStatus>,
) -> Response {
    let escaped_host = escape_html(host);
    let status_label = availability
        .map(|availability| availability.state.to_string())
        .unwrap_or_else(|| "Not Available".to_owned());
    let message = availability
        .and_then(|availability| availability.last_error.as_deref())
        .or_else(|| {
            availability.and_then(|availability| {
                availability
                    .reasons
                    .first()
                    .map(|reason| reason.message.as_str())
            })
        })
        .unwrap_or(fallback_message);
    let escaped_status = escape_html(&status_label);
    let escaped_message = escape_html(message);
    let always_on_hint = availability
        .filter(|availability| availability.always_on)
        .map_or_else(String::new, |_| {
            r#"<p class="hint policy">Always On remains enabled for this project.</p>"#.to_owned()
        });
    let service_hint = service_name.map_or_else(String::new, |service_name| {
        format!(
            r#"<p class="hint">Service: <code>{}</code></p>"#,
            escape_html(service_name)
        )
    });
    let lifecycle_state = availability.map(|availability| availability.state);
    let can_resume = matches!(
        lifecycle_state,
        None | Some(
            ProjectLifecycleState::Paused
                | ProjectLifecycleState::Stopped
                | ProjectLifecycleState::Failed
                | ProjectLifecycleState::Degraded
                | ProjectLifecycleState::CoolingDown
        )
    );
    let (resume_action, resume_status, resume_script) = if can_resume {
        let domain_js = inline_script_json_string(host);
        (
            r#"<button class="btn" id="resume-btn">Resume project</button>
            <a class="btn secondary" href="https://locald.localhost">Open dashboard</a>"#
                .to_owned(),
            r#"<p class="hint" id="resume-status">You can also run <code>locald up</code> from the project directory.</p>"#
                .to_owned(),
            format!(
                r"<script>
        const domain = {domain_js};
        const btn = document.getElementById('resume-btn');
        const status = document.getElementById('resume-status');

        if (btn) {{
            btn.addEventListener('click', async () => {{
                btn.disabled = true;
                btn.textContent = 'Resuming...';
                if (status) status.textContent = 'Starting the project and waiting for readiness...';
                try {{
                    const res = await fetch('/api/projects/resume-domain', {{
                        method: 'POST',
                        headers: {{ 'Content-Type': 'application/json' }},
                        body: JSON.stringify({{ domain }})
                    }});
                    if (!res.ok) {{
                        const detail = await res.text();
                        throw new Error(detail || 'Failed to resume project');
                    }}
                    window.location.reload();
                }} catch (err) {{
                    console.error(err);
                    btn.disabled = false;
                    btn.textContent = 'Resume project';
                    if (status) {{
                        status.textContent = err instanceof Error
                            ? err.message
                            : 'Could not resume the project. Try `locald up` or use the dashboard.';
                    }}
                }}
            }});
        }}
    </script>"
            ),
        )
    } else {
        let guidance = match lifecycle_state {
            Some(ProjectLifecycleState::Missing) => {
                "Restore the project worktree, then run <code>locald up</code> from that directory."
            }
            Some(ProjectLifecycleState::Starting) => {
                "This project is already starting. Open the dashboard to inspect its service status and logs."
            }
            Some(ProjectLifecycleState::Ready) => {
                "This project is available, but this service does not currently expose a reachable web endpoint. Open the dashboard to inspect its status and logs."
            }
            _ => unreachable!("every non-resumable lifecycle state has guidance"),
        };
        (
            r#"<a class="btn secondary" href="https://locald.localhost">Open dashboard</a>"#
                .to_owned(),
            format!(r#"<p class="hint">{guidance}</p>"#),
            String::new(),
        )
    };
    let template = r#"<!DOCTYPE html>
<html lang="en">
<head>
    <meta charset="UTF-8">
    <meta name="viewport" content="width=device-width, initial-scale=1.0">
    <title>Local project is not available</title>
    <style>
        body {
            font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, Helvetica, Arial, sans-serif;
            background-color: #0b0b0f;
            color: #e4e4e7;
            display: flex;
            justify-content: center;
            align-items: center;
            height: 100vh;
            margin: 0;
        }
        .container {
            background: #111827;
            padding: 2rem;
            border-radius: 12px;
            border: 1px solid #1f2937;
            max-width: 560px;
            width: 90%;
        }
        h1 {
            margin: 0 0 0.75rem;
            font-size: 1.5rem;
        }
        p {
            margin: 0 0 1rem;
            line-height: 1.5;
            color: #d4d4d8;
        }
        .hint {
            font-size: 0.9rem;
            color: #a1a1aa;
        }
        .actions {
            display: flex;
            gap: 0.75rem;
            flex-wrap: wrap;
            margin-top: 1.25rem;
        }
        .btn {
            display: inline-block;
            background-color: #2563eb;
            color: white;
            padding: 0.6rem 1.1rem;
            border-radius: 8px;
            text-decoration: none;
            font-weight: 600;
            border: none;
            cursor: pointer;
        }
        .btn.secondary {
            background-color: #1f2937;
            color: #e4e4e7;
        }
        .btn:disabled {
            opacity: 0.6;
            cursor: not-allowed;
        }
        code {
            background: #0f172a;
            padding: 0.15rem 0.35rem;
            border-radius: 6px;
            color: #93c5fd;
        }
    </style>
</head>
<body>
    <div class="container">
        <h1>Project is __STATUS__</h1>
        <p>__MESSAGE__</p>
        <p class="hint">Domain: <code>__SERVICE_HOST__</code></p>
        __SERVICE_HINT__
        __ALWAYS_ON_HINT__
        <div class="actions">
            __RESUME_ACTION__
        </div>
        __RESUME_STATUS__
    </div>
    __RESUME_SCRIPT__
</body>
</html>"#;

    let html = render_template_once(
        template,
        &[
            ("__STATUS__", escaped_status.as_str()),
            ("__MESSAGE__", escaped_message.as_str()),
            ("__SERVICE_HOST__", escaped_host.as_str()),
            ("__SERVICE_HINT__", service_hint.as_str()),
            ("__ALWAYS_ON_HINT__", always_on_hint.as_str()),
            ("__RESUME_ACTION__", resume_action.as_str()),
            ("__RESUME_STATUS__", resume_status.as_str()),
            ("__RESUME_SCRIPT__", resume_script.as_str()),
        ],
    );

    (
        StatusCode::SERVICE_UNAVAILABLE,
        [("content-type", "text/html; charset=utf-8")],
        html,
    )
        .into_response()
}

fn render_template_once(template: &str, replacements: &[(&str, &str)]) -> String {
    let mut rendered = String::with_capacity(template.len());
    let mut remaining = template;

    while let Some((index, token, value)) = replacements
        .iter()
        .filter_map(|(token, value)| remaining.find(token).map(|index| (index, *token, *value)))
        .min_by_key(|(index, _, _)| *index)
    {
        rendered.push_str(&remaining[..index]);
        rendered.push_str(value);
        remaining = &remaining[index + token.len()..];
    }

    rendered.push_str(remaining);
    rendered
}

fn inline_script_json_string(value: &str) -> String {
    serde_json::to_string(value)
        .expect("serializing a string as JSON cannot fail")
        .replace("</", r"<\/")
}

#[cfg(test)]
mod inline_script_tests {
    use super::{
        StatusCode, error_response, inline_script_json_string, loading_response,
        render_template_once,
    };

    #[test]
    fn inline_script_json_never_contains_an_html_end_tag() {
        let encoded = inline_script_json_string("safe</script><script>alert(1)</script>");

        assert_eq!(encoded, r#""safe<\/script><script>alert(1)<\/script>""#);
        assert!(!encoded.contains("</script>"));
    }

    #[test]
    fn template_rendering_does_not_reprocess_inserted_placeholder_text() {
        let rendered = render_template_once(
            "__MESSAGE__ __RESUME_SCRIPT__",
            &[
                ("__MESSAGE__", "__RESUME_SCRIPT__"),
                ("__RESUME_SCRIPT__", "<script>safe()</script>"),
            ],
        );

        assert_eq!(
            rendered, "__RESUME_SCRIPT__ <script>safe()</script>",
            "inserted values must never be treated as template source"
        );
    }
    #[tokio::test]
    async fn error_response_escapes_html_message() {
        let resp = error_response(StatusCode::BAD_GATEWAY, "<script>alert(1)</script>");
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .expect("read body");
        let html = String::from_utf8(body.to_vec()).expect("utf8");
        assert!(!html.contains("<script>alert(1)</script>"));
        assert!(html.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));
    }

    #[tokio::test]
    async fn loading_response_escapes_service_name_in_html_and_script() {
        let evil = "app</script><img src=x onerror=alert(1)>";
        let resp = loading_response(evil);
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .expect("read body");
        let html = String::from_utf8(body.to_vec()).expect("utf8");
        assert!(!html.contains(evil));
        assert!(html.contains("Starting app&lt;/script&gt;&lt;img"));
        assert!(html.contains(r#"const serviceName = "app<\/script><img"#));
    }
}

fn escape_html(input: &str) -> String {
    let mut escaped = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&#39;"),
            _ => escaped.push(ch),
        }
    }
    escaped
}

pub(super) fn loading_response(service_name: &str) -> Response {
    let escaped_service_name = escape_html(service_name);
    let script_service_name = inline_script_json_string(service_name);
    let html = format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
    <meta charset="UTF-8">
    <meta name="viewport" content="width=device-width, initial-scale=1.0">
    <title>Building {escaped_service_name}...</title>
    <script src="https://cdn.jsdelivr.net/npm/ansi_up@5.0.1/ansi_up.min.js"></script>
    <style>
        body {{
            font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, Helvetica, Arial, sans-serif;
            background-color: #09090b; /* Zinc 950 */
            color: #e4e4e7; /* Zinc 200 */
            display: flex;
            flex-direction: column;
            justify-content: center;
            align-items: center;
            height: 100vh;
            margin: 0;
            overflow: hidden;
        }}
        .container {{
            display: flex;
            flex-direction: column;
            align-items: center;
            width: 100%;
            max-width: 800px;
            padding: 2rem;
        }}
        .spinner {{
            border: 3px solid #27272a; /* Zinc 800 */
            border-top: 3px solid #3b82f6; /* Blue 500 */
            border-radius: 50%;
            width: 32px;
            height: 32px;
            animation: spin 1s linear infinite;
            margin-bottom: 1.5rem;
        }}
        @keyframes spin {{
            0% {{ transform: rotate(0deg); }}
            100% {{ transform: rotate(360deg); }}
        }}
        h1 {{
            font-size: 1.25rem;
            font-weight: 600;
            margin: 0 0 0.5rem 0;
            color: #f4f4f5; /* Zinc 100 */
        }}
        p {{
            color: #a1a1aa; /* Zinc 400 */
            font-size: 0.875rem;
            margin: 0 0 2rem 0;
        }}
        .terminal {{
            background-color: #18181b; /* Zinc 900 */
            border: 1px solid #27272a; /* Zinc 800 */
            border-radius: 8px;
            width: 100%;
            height: 400px;
            padding: 1rem;
            font-family: "Menlo", "Monaco", "Courier New", monospace;
            font-size: 0.8rem;
            line-height: 1.4;
            overflow-y: auto;
            white-space: pre-wrap;
            box-shadow: 0 4px 6px -1px rgba(0, 0, 0, 0.1), 0 2px 4px -1px rgba(0, 0, 0, 0.06);
        }}
        .terminal::-webkit-scrollbar {{
            width: 8px;
        }}
        .terminal::-webkit-scrollbar-track {{
            background: #18181b;
        }}
        .terminal::-webkit-scrollbar-thumb {{
            background: #3f3f46;
            border-radius: 4px;
        }}
        .terminal::-webkit-scrollbar-thumb:hover {{
            background: #52525b;
        }}
    </style>
</head>
<body>
    <div class="container">
        <div class="spinner"></div>
        <h1>Starting {escaped_service_name}...</h1>
        <p>Waiting for first response</p>
        <div id="terminal" class="terminal"></div>
    </div>
    <script>
        const serviceName = {script_service_name};
        const terminal = document.getElementById('terminal');
        const ansi_up = new AnsiUp();

        // 1. Poll for readiness
        function poll() {{
            fetch(window.location.href, {{
                headers: {{ 'X-Locald-Passthrough': 'true' }},
                redirect: 'manual'
            }}).then(() => {{
                window.location.reload();
            }}).catch(() => {{
                setTimeout(poll, 1000);
            }});
        }}
        poll();

        // 2. Stream logs
        const protocol = window.location.protocol === 'https:' ? 'wss:' : 'ws:';
        // We assume the API is available on the same host/port as the proxy for now,
        // or we need to know where locald is listening.
        // Since this page is served BY locald proxy, window.location.host points to the proxy.
        // The proxy forwards /api requests to the API router.
        // So wss://<host>/api/logs should work.
        const wsUrl = `${{protocol}}//${{window.location.host}}/api/logs`;
        
        const ws = new WebSocket(wsUrl);
        
        ws.onmessage = (event) => {{
            try {{
                const entry = JSON.parse(event.data);
                if (entry.service === serviceName) {{
                    const html = ansi_up.ansi_to_html(entry.message);
                    const line = document.createElement('div');
                    line.innerHTML = html;
                    terminal.appendChild(line);
                    terminal.scrollTop = terminal.scrollHeight;
                }}
            }} catch (e) {{
                console.error('Failed to parse log entry', e);
            }}
        }};

        ws.onopen = () => {{
            console.log('Connected to log stream');
        }};
        
        ws.onerror = (e) => {{
            console.error('WebSocket error', e);
        }};
    </script>
</body>
</html>"#
    );

    (
        StatusCode::OK,
        [
            (hyper::header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (hyper::header::CACHE_CONTROL, "no-store"),
        ],
        html,
    )
        .into_response()
}
