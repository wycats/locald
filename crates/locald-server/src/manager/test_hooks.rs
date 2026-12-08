use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;
use tokio::sync::Notify;

#[derive(Clone, Debug)]
pub(super) struct ConfigPublicationHook {
    pub(super) reached: Arc<Notify>,
    pub(super) resume: Arc<Notify>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum HookPoint {
    ConfigPublication,
    PublisherCandidateConvergence,
    PublisherPostAdmissionRevalidation,
    PublisherFinalTransition,
    CatalogVerification,
    BroadcastLogValidation,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TestCounter {
    PublisherPrevalidationWork = 0,
    PublisherPostAdmissionRevalidation = 1,
    PublisherFinalTransitionWait = 2,
}

#[derive(Debug, Default)]
pub(super) struct TestHooks {
    pauses: StdMutex<HashMap<HookPoint, ConfigPublicationHook>>,
    counters: [AtomicU64; 3],
    readiness_wait_hook: StdMutex<Option<Arc<Notify>>>,
    readiness_wait_timeout: StdMutex<Option<Duration>>,
}

impl TestHooks {
    pub(super) fn new() -> Self {
        Self::default()
    }

    pub(super) fn set_pause(&self, point: HookPoint, hook: ConfigPublicationHook) {
        self.pauses
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(point, hook);
    }

    pub(super) async fn wait_at(&self, point: HookPoint) {
        let hook = self
            .pauses
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&point);
        if let Some(hook) = hook {
            hook.reached.notify_one();
            hook.resume.notified().await;
        }
    }

    pub(super) fn inc(&self, counter: TestCounter) {
        self.counters[counter as usize].fetch_add(1, Ordering::SeqCst);
    }

    pub(super) fn count(&self, counter: TestCounter) -> u64 {
        self.counters[counter as usize].load(Ordering::SeqCst)
    }

    pub(super) fn set_readiness_wait(&self, hook: Arc<Notify>) {
        *self
            .readiness_wait_hook
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(hook);
    }

    pub(super) fn notify_readiness_wait(&self, readiness_timeout: Duration) {
        *self
            .readiness_wait_timeout
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(readiness_timeout);
        if let Some(hook) = self
            .readiness_wait_hook
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            hook.notify_one();
        }
    }

    pub(super) fn readiness_wait_timeout(&self) -> Option<Duration> {
        *self
            .readiness_wait_timeout
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}
