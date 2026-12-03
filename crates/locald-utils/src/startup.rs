//! Paired startup diagnostics. A start without a return locates an unfinished operation.
//!
//! Timings are observations, not deadlines. Operation names are static: certificate
//! material, command arguments, paths and error payloads never enter these records.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

static INVOCATION: OnceLock<Invocation> = OnceLock::new();
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Debug)]
struct Invocation {
    // An in-place exec keeps the PID and launch log, but must not reuse pairs.
    id: uuid::Uuid,
    started: Instant,
    unix_ms: Option<u128>,
}

/// One operation within a launch log, paired by invocation and operation ID.
#[must_use]
#[derive(Debug)]
pub struct Timing {
    operation: &'static str,
    invocation: &'static Invocation,
    id: u64,
    started: Instant,
    returned: bool,
}

impl Timing {
    /// Record entry before beginning potentially blocking work.
    pub fn begin(operation: &'static str) -> Self {
        let invocation = INVOCATION.get_or_init(|| Invocation {
            id: uuid::Uuid::new_v4(),
            started: Instant::now(),
            unix_ms: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .ok()
                .map(|d| d.as_millis()),
        });
        let timing = Self {
            operation,
            invocation,
            id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
            started: Instant::now(),
            returned: false,
        };
        tracing::info!(target: "locald_startup", pid = std::process::id(),
            invocation_id = %invocation.id, invocation_unix_ms = invocation.unix_ms,
            operation, operation_id = timing.id, event = "start",
            since_first_operation_us = invocation.started.elapsed().as_micros(), "startup operation");
        timing
    }

    /// Record a successful return. This does not imply application readiness.
    pub fn complete(mut self) {
        self.record_return("ok");
    }

    /// Record whether an operation returned an error, preserving its exact result.
    ///
    /// # Errors
    /// Returns the supplied error unchanged.
    pub fn finish<T, E>(mut self, result: Result<T, E>) -> Result<T, E> {
        self.record_return(if result.is_ok() { "ok" } else { "error" });
        result
    }

    fn record_return(&mut self, outcome: &'static str) {
        self.returned = true;
        tracing::info!(target: "locald_startup", pid = std::process::id(),
            invocation_id = %self.invocation.id,
            operation = self.operation, operation_id = self.id, event = "return", outcome,
            since_first_operation_us = self.invocation.started.elapsed().as_micros(),
            elapsed_us = self.started.elapsed().as_micros(), "startup operation");
    }
}

impl Drop for Timing {
    fn drop(&mut self) {
        if !self.returned {
            // An early return/unwind is distinct from a blocked operation: the
            // latter leaves only its entry until the process can proceed.
            self.record_return("scope_exited");
        }
    }
}

/// Measure synchronous work without changing its result or error.
///
/// # Errors
/// Returns the operation's error unchanged.
pub fn measure<T, E>(operation: &'static str, work: impl FnOnce() -> Result<T, E>) -> Result<T, E> {
    let timing = Timing::begin(operation);
    timing.finish(work())
}

/// Measure async work, distinguishing a returned error from a dropped future.
///
/// # Errors
/// Returns the operation's error unchanged.
pub async fn measure_async<T, E>(
    operation: &'static str,
    work: impl std::future::Future<Output = Result<T, E>>,
) -> Result<T, E> {
    let timing = Timing::begin(operation);
    timing.finish(work.await)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};
    use tracing::{Event, Metadata, Subscriber, field::Visit, span};

    type Fields = BTreeMap<String, String>;

    #[derive(Clone, Default)]
    pub(crate) struct Recorder(Arc<Mutex<Vec<Fields>>>);

    impl Recorder {
        pub(crate) fn events(&self) -> Vec<Fields> {
            self.0.lock().unwrap().clone()
        }
    }

    impl Subscriber for Recorder {
        fn enabled(&self, _: &Metadata<'_>) -> bool {
            true
        }
        fn new_span(&self, _: &span::Attributes<'_>) -> span::Id {
            span::Id::from_u64(1)
        }
        fn record(&self, _: &span::Id, _: &span::Record<'_>) {}
        fn record_follows_from(&self, _: &span::Id, _: &span::Id) {}
        fn enter(&self, _: &span::Id) {}
        fn exit(&self, _: &span::Id) {}
        fn event(&self, event: &Event<'_>) {
            struct Fields(BTreeMap<String, String>);
            impl Visit for Fields {
                fn record_debug(
                    &mut self,
                    field: &tracing::field::Field,
                    value: &dyn std::fmt::Debug,
                ) {
                    self.0.insert(field.name().into(), format!("{value:?}"));
                }
            }
            let mut fields = Fields(BTreeMap::new());
            event.record(&mut fields);
            self.0.lock().unwrap().push(fields.0);
        }
    }

    #[test]
    fn unfinished_work_has_entry_only_and_error_payload_is_not_logged() {
        let recorder = Recorder::default();
        tracing::subscriber::with_default(recorder.clone(), || {
            let timing = Timing::begin("fixture.blocked");
            assert_eq!(recorder.events().len(), 1);
            let result: Result<(), &str> = timing.finish(Err("private payload"));
            assert_eq!(result, Err("private payload"));
        });
        let events = recorder.events();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0]["operation_id"], events[1]["operation_id"]);
        assert_eq!(events[1]["outcome"], "\"error\"");
        assert!(!format!("{events:?}").contains("private payload"));
    }

    #[test]
    fn nested_and_abandoned_operations_keep_distinct_pairs() {
        let recorder = Recorder::default();
        tracing::subscriber::with_default(recorder.clone(), || {
            let outer = Timing::begin("fixture.outer");
            let _inner = Timing::begin("fixture.inner");
            outer.complete();
        });
        let events = recorder.events();
        assert_eq!(events.len(), 4);
        assert_ne!(events[0]["operation_id"], events[1]["operation_id"]);
        assert_eq!(events[0]["operation_id"], events[2]["operation_id"]);
        assert_eq!(events[1]["operation_id"], events[3]["operation_id"]);
        assert_eq!(events[2]["outcome"], "\"ok\"");
        assert_eq!(events[3]["outcome"], "\"scope_exited\"");
    }

    #[test]
    fn async_error_and_cancelled_work_have_distinct_returns() {
        use std::future::{Future, pending, ready};
        use std::task::{Context, Poll, Waker};

        let recorder = Recorder::default();
        tracing::subscriber::with_default(recorder.clone(), || {
            let mut context = Context::from_waker(Waker::noop());
            let mut failed = Box::pin(measure_async(
                "fixture.error",
                ready(Err::<(), _>("private")),
            ));
            assert_eq!(
                failed.as_mut().poll(&mut context),
                Poll::Ready(Err("private"))
            );
            let mut cancelled = Box::pin(measure_async(
                "fixture.cancelled",
                pending::<Result<(), ()>>(),
            ));
            assert_eq!(cancelled.as_mut().poll(&mut context), Poll::Pending);
            assert_eq!(recorder.events().len(), 3);
            drop(cancelled);
        });
        let events = recorder.events();
        assert_eq!(events.len(), 4);
        assert_eq!(events[1]["outcome"], "\"error\"");
        assert_eq!(events[3]["outcome"], "\"scope_exited\"");
        assert_eq!(events[2]["operation_id"], events[3]["operation_id"]);
        assert!(!format!("{events:?}").contains("private"));
    }
}
