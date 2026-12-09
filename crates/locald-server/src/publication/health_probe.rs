use super::authority::PublisherAuthority;
use super::types::{HealthProbePermit, OperationCancellationObserver};
use locald_core::{PublishedHttpHealthPolicy, SemanticOrigin, ServiceKey};
use std::sync::Arc;
use std::time::Duration;

impl PublisherAuthority {
    pub(super) fn schedule_probe(&self, key: ServiceKey) {
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let authority = self.clone();
        handle.spawn(async move {
            authority.drive_health(key).await;
        });
    }

    async fn drive_health(self, key: ServiceKey) {
        loop {
            let (permit, activity) = {
                let mut registry = self.inner.registry.lock().await;
                if self.ensure_active().is_err() {
                    return;
                }
                let Some(_wake_barrier) = self.try_enter_registry_transition() else {
                    drop(registry);
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    continue;
                };
                match self.outcome(registry.begin_health_probe(&key)) {
                    Ok(Some(permit)) => {
                        let activity = self.inner.io_activity.begin(permit.cancellation.sender());
                        (permit, activity)
                    }
                    Ok(None) | Err(_) => return,
                }
            };
            let interval = Duration::from_secs(permit.policy.interval_secs);
            let healthy = {
                let _activity = activity;
                Self::perform_http_probe(&permit).await
            };
            let committed = {
                let mut registry = self.inner.registry.lock().await;
                if self.ensure_active().is_err() {
                    return;
                }
                let Some(_wake_barrier) = self.try_enter_registry_transition() else {
                    return;
                };
                self.outcome(registry.commit_health_result(&permit, healthy))
                    .unwrap_or(false)
            };
            if !committed {
                return;
            }
            if !Self::wait_for_next_health_probe(permit, interval).await {
                return;
            }
        }
    }

    pub(super) async fn wait_for_next_health_probe(
        permit: HealthProbePermit,
        interval: Duration,
    ) -> bool {
        let mut cancellation = permit.cancellation.clone();
        // A completed probe no longer needs to retain its listener while
        // waiting for the next interval.
        drop(permit);
        tokio::select! {
            () = cancellation.cancelled() => false,
            () = tokio::time::sleep(interval) => true,
        }
    }

    pub(super) async fn perform_http_probe(permit: &HealthProbePermit) -> bool {
        let _capability_guard = Arc::clone(&permit.capability_guard);
        Self::probe_http(
            permit.port,
            &permit.origin,
            &permit.policy,
            permit.cancellation.clone(),
        )
        .await
    }

    pub(super) async fn probe_http(
        port: u16,
        semantic_origin: &SemanticOrigin,
        policy: &PublishedHttpHealthPolicy,
        mut cancellation: OperationCancellationObserver,
    ) -> bool {
        let Ok(origin) = semantic_origin.as_str().parse::<hyper::Uri>() else {
            return false;
        };
        let Some(authority) = origin.authority().map(hyper::http::uri::Authority::as_str) else {
            return false;
        };
        let url = format!("http://127.0.0.1:{port}{}", policy.path);
        let client = match reqwest::Client::builder()
            // Exact-binding health evidence must come from the retained
            // loopback listener, never an ambient HTTP(S)/ALL_PROXY setting.
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
        {
            Ok(client) => client,
            Err(_) => return false,
        };
        let request = client
            .get(url)
            .header(hyper::header::HOST, authority)
            .header(
                "forwarded",
                format!("for=127.0.0.1;host=\"{authority}\";proto=https"),
            )
            .header("x-forwarded-for", "127.0.0.1")
            .header("x-forwarded-host", authority)
            .header("x-forwarded-proto", "https")
            .header(
                "x-forwarded-port",
                semantic_origin.port().unwrap_or(443).to_string(),
            );
        let timeout = Duration::from_secs(policy.timeout_secs);
        tokio::select! {
            () = cancellation.cancelled() => false,
            result = tokio::time::timeout(timeout, request.send()) => {
                matches!(result, Ok(Ok(response)) if response.status().is_success())
            }
        }
    }
}
