#![allow(clippy::expect_used, clippy::unwrap_used)]

use super::super::*;
use async_trait::async_trait;
use futures_util::{StreamExt, future::BoxFuture, stream};
use locald_core::config::{ExecServiceConfig, LocaldConfig, ProjectConfig, ServiceConfig};
use locald_core::registry::Registry;
use locald_core::service::{RuntimeState, ServiceCommand};
use locald_core::state::PersistedProcessBirth;
use nix::sys::signal::Signal;
use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, UNIX_EPOCH};
use tempfile::tempdir;
use tokio::sync::{Mutex, Notify};

// Fixture admission can perform filesystem work on the blocking pool while
// other tests run. This is a deadlock guard, not a lifecycle timing claim;
// the explicit notifications/locks establish each tested interleaving.
pub(super) const TEST_STARTUP_BOUNDARY_TIMEOUT: Duration = Duration::from_secs(5);
pub(super) const TEST_AVAILABILITY_START_SECONDS: u64 = 1_000_000;

#[derive(Clone, Debug)]
pub(super) struct FakeAvailabilityClock {
    seconds: Arc<AtomicU64>,
}

impl FakeAvailabilityClock {
    pub(super) fn new(seconds: u64) -> Self {
        Self {
            seconds: Arc::new(AtomicU64::new(seconds)),
        }
    }

    pub(super) fn advance(&self, duration: Duration) {
        self.seconds.fetch_add(duration.as_secs(), Ordering::SeqCst);
    }

    pub(super) fn time(&self) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(self.seconds.load(Ordering::SeqCst))
    }
}

impl Clock for FakeAvailabilityClock {
    fn now(&self) -> SystemTime {
        self.time()
    }
}

pub(super) fn publisher_begin_test_key() -> ServiceKey {
    ServiceKey::new(
        "00000000-0000-4000-8000-000000000155"
            .parse()
            .expect("valid publisher Begin test instance"),
        "workbench",
    )
}

pub(super) fn publisher_begin_test_request(birth: u64) -> PublisherBeginRequest {
    PublisherBeginRequest {
        principal: PublisherPrincipal::new(
            501,
            42,
            crate::publication::PublisherProcessBirth::Test(birth),
        ),
        replacement: None,
    }
}

pub(super) struct ProcessGroupCleanup {
    group: i32,
    armed: bool,
}

impl ProcessGroupCleanup {
    pub(super) fn new(pid: u32) -> Self {
        Self {
            group: i32::try_from(pid).expect("test process-group ID fits i32"),
            armed: true,
        }
    }

    pub(super) fn group(&self) -> i32 {
        self.group
    }

    pub(super) fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for ProcessGroupCleanup {
    fn drop(&mut self) {
        if self.armed {
            let _ =
                nix::sys::signal::kill(nix::unistd::Pid::from_raw(-self.group), Signal::SIGKILL);
        }
    }
}

pub(super) fn test_process_identity(
    start_ticks: u64,
    process_group_id: i32,
    executable: impl Into<PathBuf>,
) -> PersistedProcessIdentity {
    PersistedProcessIdentity {
        birth: Some(PersistedProcessBirth::Linux {
            boot_id: "test-boot".to_owned(),
            start_ticks,
        }),
        process_group_id,
        executable: Some(executable.into()),
    }
}

pub(super) fn different_process_birth(birth: &PersistedProcessBirth) -> PersistedProcessBirth {
    match birth {
        PersistedProcessBirth::Macos {
            start_seconds,
            start_microseconds,
        } => PersistedProcessBirth::Macos {
            start_seconds: *start_seconds,
            start_microseconds: start_microseconds.saturating_add(1),
        },
        PersistedProcessBirth::Linux {
            boot_id,
            start_ticks,
        } => PersistedProcessBirth::Linux {
            boot_id: boot_id.clone(),
            start_ticks: start_ticks.saturating_add(1),
        },
    }
}

#[derive(Clone, Default)]
pub(super) enum StepBehavior {
    #[default]
    Ok,
    Fail(String),
    Block {
        entered: Arc<Notify>,
        release: Option<Arc<Notify>>,
        once_only: bool,
        then_fail: Option<String>,
        fail_once_only: bool,
    },
}

type ControllerHook = Arc<dyn Fn(&mut MockController) -> Result<()> + Send + Sync>;

pub(super) struct MockController {
    pub(super) id: String,
    pub(super) state: RuntimeState,
    pub(super) owned_process_id: Option<u32>,
    pub(super) explicit_owned_pid: bool,
    pub(super) process_identity: Option<PersistedProcessIdentity>,
    pub(super) spawn_identity: Option<(u32, PersistedProcessIdentity)>,
    pub(super) container_id: Option<String>,
    prepare: StepBehavior,
    start: StepBehavior,
    stop: StepBehavior,
    prepare_attempts: AtomicUsize,
    start_attempts: AtomicUsize,
    stop_attempts: AtomicUsize,
    start_count: Option<Arc<AtomicUsize>>,
    stop_count: Option<Arc<AtomicUsize>>,
    set_running_on_start: bool,
    set_healthy_on_start: bool,
    clear_owned_on_stop: bool,
    clear_state_on_stop: bool,
    clear_identity_on_stop: bool,
    events: Option<Arc<StdMutex<Vec<String>>>>,
    spawn_on_start: Option<(u32, PersistedProcessIdentity)>,
    on_start: Option<ControllerHook>,
    on_stop: Option<ControllerHook>,
    read_state_gate: Option<(Arc<Notify>, Arc<Notify>)>,
    metrics_gate: Option<(
        Arc<Notify>,
        Arc<Notify>,
        Option<locald_core::ipc::ServiceMetrics>,
    )>,
}

impl fmt::Debug for MockController {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MockController")
            .field("id", &self.id)
            .field("state", &self.state)
            .finish()
    }
}

impl MockController {
    pub(super) fn new(id: impl Into<String>, state: RuntimeState) -> Self {
        Self {
            id: id.into(),
            state,
            owned_process_id: None,
            explicit_owned_pid: true,
            process_identity: None,
            spawn_identity: None,
            container_id: None,
            prepare: StepBehavior::Ok,
            start: StepBehavior::Ok,
            stop: StepBehavior::Ok,
            prepare_attempts: AtomicUsize::new(0),
            start_attempts: AtomicUsize::new(0),
            stop_attempts: AtomicUsize::new(0),
            start_count: None,
            stop_count: None,
            set_running_on_start: false,
            set_healthy_on_start: false,
            clear_owned_on_stop: true,
            clear_state_on_stop: false,
            clear_identity_on_stop: false,
            events: None,
            spawn_on_start: None,
            on_start: None,
            on_stop: None,
            read_state_gate: None,
            metrics_gate: None,
        }
    }

    pub(super) fn failing_stop(id: impl Into<String>, state: RuntimeState) -> Self {
        Self::new(id, state).with_stop(StepBehavior::Fail("injected stop failure".to_owned()))
    }

    pub(super) fn retained_start_failure(id: impl Into<String>, pid: u32) -> Self {
        Self::new(
            id,
            RuntimeState {
                pid: None,
                port: None,
                status: ServiceState::Stopped,
                health_status: HealthStatus::Unknown,
            },
        )
        .with_owned_pid(Some(pid))
        .with_start(StepBehavior::Fail(
            "injected retained start failure".to_owned(),
        ))
    }

    pub(super) fn retained_pidless_start_failure(
        id: impl Into<String>,
        container_id: impl Into<String>,
    ) -> Self {
        Self::new(
            id,
            RuntimeState {
                pid: None,
                port: None,
                status: ServiceState::Stopped,
                health_status: HealthStatus::Unknown,
            },
        )
        .with_container_id(container_id)
        .with_start(StepBehavior::Fail(
            "injected retained start failure".to_owned(),
        ))
    }

    pub(super) fn with_owned_pid(mut self, pid: Option<u32>) -> Self {
        self.owned_process_id = pid;
        self.explicit_owned_pid = true;
        self
    }

    pub(super) fn derive_owned_pid_from_identity(mut self) -> Self {
        self.explicit_owned_pid = false;
        self
    }

    pub(super) fn with_process_identity(
        mut self,
        identity: Option<PersistedProcessIdentity>,
    ) -> Self {
        self.process_identity = identity;
        self
    }

    pub(super) fn with_spawn_identity(
        mut self,
        pid: u32,
        identity: PersistedProcessIdentity,
    ) -> Self {
        self.spawn_identity = Some((pid, identity));
        self
    }

    pub(super) fn with_container_id(mut self, container_id: impl Into<String>) -> Self {
        self.container_id = Some(container_id.into());
        self
    }

    pub(super) fn with_prepare(mut self, prepare: StepBehavior) -> Self {
        self.prepare = prepare;
        self
    }

    pub(super) fn with_start(mut self, start: StepBehavior) -> Self {
        self.start = start;
        self
    }

    pub(super) fn with_stop(mut self, stop: StepBehavior) -> Self {
        self.stop = stop;
        self
    }

    pub(super) fn with_start_count(mut self, count: Arc<AtomicUsize>) -> Self {
        self.start_count = Some(count);
        self
    }

    pub(super) fn with_stop_count(mut self, count: Arc<AtomicUsize>) -> Self {
        self.stop_count = Some(count);
        self
    }

    pub(super) fn with_running_on_start(mut self, healthy: bool) -> Self {
        self.set_running_on_start = true;
        self.set_healthy_on_start = healthy;
        self
    }

    pub(super) fn with_clear_on_stop(mut self, clear_state: bool, clear_identity: bool) -> Self {
        self.clear_state_on_stop = clear_state;
        self.clear_identity_on_stop = clear_identity;
        self
    }

    pub(super) fn with_events(
        mut self,
        events: Arc<StdMutex<Vec<String>>>,
        pid: u32,
        identity: PersistedProcessIdentity,
    ) -> Self {
        self.events = Some(events);
        self.spawn_on_start = Some((pid, identity));
        self
    }

    pub(super) fn with_hooks(
        mut self,
        on_start: Option<ControllerHook>,
        on_stop: Option<ControllerHook>,
    ) -> Self {
        self.on_start = on_start;
        self.on_stop = on_stop;
        self
    }

    pub(super) fn with_read_state_gate(
        mut self,
        entered: Arc<Notify>,
        release: Arc<Notify>,
    ) -> Self {
        self.read_state_gate = Some((entered, release));
        self
    }

    pub(super) fn with_metrics_gate(
        mut self,
        entered: Arc<Notify>,
        release: Arc<Notify>,
        metrics: locald_core::ipc::ServiceMetrics,
    ) -> Self {
        self.metrics_gate = Some((entered, release, Some(metrics)));
        self
    }

    async fn run_step(behavior: &StepBehavior, attempts: &AtomicUsize) -> Result<()> {
        let attempt = attempts.fetch_add(1, Ordering::SeqCst);
        match behavior {
            StepBehavior::Ok => Ok(()),
            StepBehavior::Fail(message) => anyhow::bail!("{message}"),
            StepBehavior::Block {
                entered,
                release,
                once_only,
                then_fail,
                fail_once_only,
            } => {
                if !*once_only || attempt == 0 {
                    entered.notify_one();
                    if let Some(release) = release {
                        release.notified().await;
                    }
                }
                if let Some(message) = then_fail
                    && (!*fail_once_only || attempt == 0)
                {
                    anyhow::bail!("{message}");
                }
                Ok(())
            }
        }
    }
}

#[async_trait]
impl ServiceController for MockController {
    fn id(&self) -> &str {
        &self.id
    }

    async fn prepare(&mut self) -> Result<()> {
        Self::run_step(&self.prepare, &self.prepare_attempts).await
    }

    async fn start(&mut self) -> Result<()> {
        if let Some(count) = &self.start_count {
            count.fetch_add(1, Ordering::SeqCst);
        }
        Self::run_step(&self.start, &self.start_attempts).await?;
        if let Some(hook) = self.on_start.clone() {
            hook(self)?;
        }
        if let Some(events) = &self.events {
            events
                .lock()
                .expect("record lifecycle start")
                .push(format!("start:{}", self.id));
        }
        if let Some((pid, identity)) = self.spawn_on_start.clone() {
            self.state.pid = Some(pid);
            self.process_identity = Some(identity);
        }
        if let Some((pid, identity)) = self.spawn_identity.take() {
            self.state.pid = Some(pid);
            self.process_identity = Some(identity);
        }
        if self.set_running_on_start {
            self.state.status = ServiceState::Running;
            if self.set_healthy_on_start {
                self.state.health_status = HealthStatus::Healthy;
            }
        }
        Ok(())
    }

    async fn stop(&mut self) -> Result<()> {
        if let Some(count) = &self.stop_count {
            count.fetch_add(1, Ordering::SeqCst);
        }
        Self::run_step(&self.stop, &self.stop_attempts).await?;
        if let Some(hook) = self.on_stop.clone() {
            hook(self)?;
        }
        if let Some(events) = &self.events {
            events
                .lock()
                .expect("record lifecycle stop")
                .push(format!("stop:{}", self.id));
        }
        if self.clear_owned_on_stop {
            self.owned_process_id = None;
        }
        if self.clear_state_on_stop {
            self.state.pid = None;
            self.state.status = ServiceState::Stopped;
            self.state.health_status = HealthStatus::Unknown;
        }
        if self.clear_identity_on_stop {
            self.process_identity = None;
        }
        Ok(())
    }

    async fn read_state(&self) -> RuntimeState {
        if let Some((entered, release)) = &self.read_state_gate {
            entered.notify_one();
            release.notified().await;
        }
        self.state.clone()
    }

    fn owned_process_id(&self) -> Option<u32> {
        if self.explicit_owned_pid {
            self.owned_process_id
        } else {
            self.process_identity.as_ref().and(self.state.pid)
        }
    }

    fn process_identity(&self) -> Option<PersistedProcessIdentity> {
        self.process_identity.clone()
    }

    async fn logs(&self) -> futures::stream::BoxStream<'static, LogEntry> {
        stream::empty().boxed()
    }

    fn get_metadata(&self, key: &str) -> Option<String> {
        (key == "container_id")
            .then(|| self.container_id.clone())
            .flatten()
    }

    async fn execute_command(&mut self, _cmd: ServiceCommand) -> Result<()> {
        Ok(())
    }

    fn snapshot(&self) -> serde_json::Value {
        serde_json::Value::Null
    }

    async fn restore(&mut self, _state: serde_json::Value) -> Result<()> {
        Ok(())
    }

    async fn metrics(&self) -> Result<Option<locald_core::ipc::ServiceMetrics>> {
        if let Some((entered, release, metrics)) = &self.metrics_gate {
            entered.notify_one();
            release.notified().await;
            return Ok(metrics.clone());
        }
        Ok(None)
    }
}

pub(super) struct MockServiceFactory {
    predicate: Arc<dyn Fn(&ServiceConfig) -> bool + Send + Sync>,
    create_fn:
        Arc<dyn Fn(usize, String, &ServiceConfig, &ServiceContext) -> MockController + Send + Sync>,
    creates: Arc<AtomicUsize>,
}

impl fmt::Debug for MockServiceFactory {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MockServiceFactory")
            .field("creates", &self.creates.load(Ordering::SeqCst))
            .finish()
    }
}

impl MockServiceFactory {
    pub(super) fn worker<F>(create_fn: F) -> Arc<Self>
    where
        F: Fn(usize, String, &ServiceConfig, &ServiceContext) -> MockController
            + Send
            + Sync
            + 'static,
    {
        Self::matching(
            |config| matches!(config, ServiceConfig::Typed(TypedServiceConfig::Worker(_))),
            Arc::new(AtomicUsize::new(0)),
            create_fn,
        )
    }

    pub(super) fn matching<P, F>(predicate: P, creates: Arc<AtomicUsize>, create_fn: F) -> Arc<Self>
    where
        P: Fn(&ServiceConfig) -> bool + Send + Sync + 'static,
        F: Fn(usize, String, &ServiceConfig, &ServiceContext) -> MockController
            + Send
            + Sync
            + 'static,
    {
        Arc::new(Self {
            predicate: Arc::new(predicate),
            create_fn: Arc::new(create_fn),
            creates,
        })
    }

    pub(super) fn unready_start(
        entered: Arc<Notify>,
        release: Option<Arc<Notify>>,
        stop_count: Arc<AtomicUsize>,
    ) -> Arc<Self> {
        Self::worker(move |_, name, _, _| {
            MockController::new(
                name,
                RuntimeState {
                    pid: Some(41),
                    port: None,
                    status: ServiceState::Building,
                    health_status: HealthStatus::Unknown,
                },
            )
            .derive_owned_pid_from_identity()
            .with_process_identity(Some(test_process_identity(
                1_234,
                41,
                "/test/unready-worker",
            )))
            .with_start(StepBehavior::Block {
                entered: entered.clone(),
                release: release.clone(),
                once_only: false,
                then_fail: None,
                fail_once_only: false,
            })
            .with_running_on_start(release.is_none())
            .with_stop_count(stop_count.clone())
            .with_clear_on_stop(true, false)
        })
    }

    pub(super) fn blocking_prepare(
        entered: Arc<Notify>,
        release: Arc<Notify>,
        start_count: Arc<AtomicUsize>,
        stop_count: Arc<AtomicUsize>,
    ) -> Arc<Self> {
        Self::worker(move |_, name, _, _| {
            MockController::new(
                name,
                RuntimeState {
                    pid: None,
                    port: None,
                    status: ServiceState::Building,
                    health_status: HealthStatus::Unknown,
                },
            )
            .derive_owned_pid_from_identity()
            .with_spawn_identity(
                43,
                test_process_identity(1_235, 43, "/test/blocking-prepare-worker"),
            )
            .with_prepare(StepBehavior::Block {
                entered: entered.clone(),
                release: Some(release.clone()),
                once_only: false,
                then_fail: None,
                fail_once_only: false,
            })
            .with_start_count(start_count.clone())
            .with_running_on_start(true)
            .with_stop_count(stop_count.clone())
            .with_clear_on_stop(true, false)
        })
    }

    pub(super) fn first_prepare_delay(
        creates: Arc<AtomicUsize>,
        entered: Arc<Notify>,
        release: Arc<Notify>,
    ) -> Arc<Self> {
        Self::matching(
            |config| matches!(config, ServiceConfig::Typed(TypedServiceConfig::Worker(_))),
            creates,
            move |creation, name, _, _| {
                let delayed = creation == 0;
                let pid = 80 + u32::try_from(creation).expect("creation count fits in a PID");
                let prepare = if delayed {
                    StepBehavior::Block {
                        entered: entered.clone(),
                        release: Some(release.clone()),
                        once_only: false,
                        then_fail: None,
                        fail_once_only: false,
                    }
                } else {
                    StepBehavior::Ok
                };
                MockController::new(
                    name,
                    RuntimeState {
                        pid: None,
                        port: None,
                        status: ServiceState::Building,
                        health_status: HealthStatus::Unknown,
                    },
                )
                .derive_owned_pid_from_identity()
                .with_spawn_identity(
                    pid,
                    test_process_identity(
                        3_000 + u64::try_from(creation).expect("creation count fits in u64"),
                        i32::try_from(pid).expect("fixture PID fits i32"),
                        "/test/first-prepare-delay-worker",
                    ),
                )
                .with_prepare(prepare)
                .with_running_on_start(true)
                .with_clear_on_stop(true, false)
            },
        )
    }

    pub(super) fn blocking_fail_prepare(
        entered: Arc<Notify>,
        release: Arc<Notify>,
        create_count: Arc<AtomicUsize>,
        stop_count: Arc<AtomicUsize>,
    ) -> Arc<Self> {
        Self::matching(
            |config| matches!(config, ServiceConfig::Typed(TypedServiceConfig::Worker(_))),
            create_count,
            move |_, name, _, _| {
                MockController::new(
                    name,
                    RuntimeState {
                        pid: None,
                        port: None,
                        status: ServiceState::Building,
                        health_status: HealthStatus::Unknown,
                    },
                )
                .derive_owned_pid_from_identity()
                .with_prepare(StepBehavior::Block {
                    entered: entered.clone(),
                    release: Some(release.clone()),
                    once_only: false,
                    then_fail: Some("injected prepare failure".to_owned()),
                    fail_once_only: false,
                })
                .with_stop_count(stop_count.clone())
                .with_clear_on_stop(true, false)
            },
        )
    }

    pub(super) fn retry_prepare(
        failure_consumed: Arc<AtomicBool>,
        stop_count: Arc<AtomicUsize>,
    ) -> Arc<Self> {
        Self::worker(move |_, name, _, _| {
            let fail_prepare =
                name.ends_with(":second") && !failure_consumed.swap(true, Ordering::SeqCst);
            let prepare = if fail_prepare {
                StepBehavior::Fail("injected prepare failure".to_owned())
            } else {
                StepBehavior::Ok
            };
            MockController::new(
                name,
                RuntimeState {
                    pid: Some(42),
                    port: None,
                    status: ServiceState::Building,
                    health_status: HealthStatus::Unknown,
                },
            )
            .derive_owned_pid_from_identity()
            .with_process_identity(Some(test_process_identity(
                1_234,
                42,
                "/test/retry-prepare-worker",
            )))
            .with_prepare(prepare)
            .with_running_on_start(true)
            .with_stop_count(stop_count.clone())
            .with_clear_on_stop(true, false)
        })
    }

    pub(super) fn retained_start_failure(pid: u32) -> Arc<Self> {
        Self::worker(move |_, name, _, _| MockController::retained_start_failure(name, pid))
    }

    pub(super) fn retained_pidless_start_failure(container_id: String) -> Arc<Self> {
        Self::worker(move |_, name, _, _| {
            MockController::retained_pidless_start_failure(name, container_id.clone())
        })
    }

    pub(super) fn retained_start_retry(
        create_count: Arc<AtomicUsize>,
        start_count: Arc<AtomicUsize>,
        stop_count: Arc<AtomicUsize>,
        state_path_failure_fixture: Option<PathBuf>,
    ) -> Arc<Self> {
        let pending_blocker = Arc::new(StdMutex::new(state_path_failure_fixture));
        Self::matching(
            |config| matches!(config, ServiceConfig::Typed(TypedServiceConfig::Worker(_))),
            create_count,
            move |creation, name, _, _| {
                let pid = u32::try_from(42 + creation).expect("test creation count fits in a PID");
                let fail_start = creation == 0;
                let blocker_for_start = pending_blocker.clone();
                let blocker_for_stop = pending_blocker.clone();
                let on_start: Option<ControllerHook> = if fail_start {
                    let count = start_count.clone();
                    Some(Arc::new(move |_| {
                        count.fetch_add(1, Ordering::SeqCst);
                        if let Some(state_path) = blocker_for_start
                            .lock()
                            .expect("blocker mutex poisoned")
                            .as_ref()
                        {
                            std::fs::remove_file(state_path).with_context(|| {
                                format!(
                                    "remove runtime state before injecting persistence failure at {}",
                                    state_path.display()
                                )
                            })?;
                            std::fs::create_dir(state_path).with_context(|| {
                                format!(
                                    "inject runtime state persistence blocker at {}",
                                    state_path.display()
                                )
                            })?;
                        }
                        anyhow::bail!("injected retained start failure")
                    }))
                } else {
                    None
                };
                let on_stop: Option<ControllerHook> = Some(Arc::new(move |_| {
                    if let Some(state_path) = blocker_for_stop
                        .lock()
                        .expect("blocker mutex poisoned")
                        .take()
                    {
                        std::fs::remove_dir_all(&state_path).with_context(|| {
                            format!(
                                "remove injected state persistence blocker at {}",
                                state_path.display()
                            )
                        })?;
                    }
                    Ok(())
                }));
                let mut controller = MockController::new(
                    name,
                    RuntimeState {
                        pid: Some(pid),
                        port: None,
                        status: if fail_start {
                            ServiceState::Running
                        } else {
                            ServiceState::Stopped
                        },
                        health_status: HealthStatus::Unknown,
                    },
                )
                .with_owned_pid(Some(pid))
                .with_process_identity((!fail_start).then(|| {
                    test_process_identity(
                        1_234 + u64::try_from(creation).expect("test creation count fits in u64"),
                        i32::try_from(pid).expect("test PID fits in i32"),
                        "/test/retry-controller",
                    )
                }))
                .with_stop_count(stop_count.clone())
                .with_clear_on_stop(true, true)
                .with_running_on_start(true)
                .with_hooks(on_start, on_stop);
                if !fail_start {
                    controller = controller.with_start_count(start_count.clone());
                }
                controller
            },
        )
    }

    pub(super) fn counting_start(creates: Arc<AtomicUsize>) -> Arc<Self> {
        Self::matching(
            |config| matches!(config, ServiceConfig::Typed(TypedServiceConfig::Worker(_))),
            creates,
            move |_, name, _, _| {
                MockController::new(
                    name,
                    RuntimeState {
                        pid: None,
                        port: None,
                        status: ServiceState::Building,
                        health_status: HealthStatus::Unknown,
                    },
                )
                .derive_owned_pid_from_identity()
                .with_spawn_identity(
                    44,
                    test_process_identity(1_236, 44, "/test/counting-start-worker"),
                )
                .with_running_on_start(true)
                .with_clear_on_stop(true, false)
            },
        )
    }

    pub(super) fn lifecycle_recording(
        events: Arc<StdMutex<Vec<String>>>,
        creations: Arc<AtomicUsize>,
    ) -> Arc<Self> {
        Self::matching(
            |config| matches!(config, ServiceConfig::Typed(TypedServiceConfig::Worker(_))),
            creations,
            move |creation, name, _, _| {
                let pid = 70 + u32::try_from(creation).expect("recording creation fits in a PID");
                MockController::new(
                    name,
                    RuntimeState {
                        pid: None,
                        port: None,
                        status: ServiceState::Stopped,
                        health_status: HealthStatus::Unknown,
                    },
                )
                .derive_owned_pid_from_identity()
                .with_events(
                    events.clone(),
                    pid,
                    test_process_identity(
                        2_000 + u64::try_from(creation).expect("recording creation fits in u64"),
                        i32::try_from(pid).expect("recording PID fits in i32"),
                        "/test/lifecycle-recording-worker",
                    ),
                )
                .with_running_on_start(true)
                .with_clear_on_stop(true, true)
            },
        )
    }

    pub(super) fn capturing_context(
        env: Arc<StdMutex<Option<HashMap<String, String>>>>,
        bindings: Arc<StdMutex<Option<ServiceRuntimeBindings>>>,
        stop_count: Arc<AtomicUsize>,
        fail_prepare: bool,
    ) -> Arc<Self> {
        Self::worker(move |_, name, _, ctx| {
            *env.lock().expect("capture service environment") = Some(ctx.env.clone());
            *bindings.lock().expect("capture service bindings") = Some(ctx.bindings.clone());
            let prepare = if fail_prepare {
                StepBehavior::Fail("injected prepare failure".to_owned())
            } else {
                StepBehavior::Ok
            };
            MockController::new(
                name,
                RuntimeState {
                    pid: None,
                    port: None,
                    status: ServiceState::Building,
                    health_status: HealthStatus::Unknown,
                },
            )
            .derive_owned_pid_from_identity()
            .with_spawn_identity(
                45,
                test_process_identity(1_237, 45, "/test/generated-file-worker"),
            )
            .with_prepare(prepare)
            .with_running_on_start(true)
            .with_stop_count(stop_count.clone())
            .with_clear_on_stop(true, false)
        })
    }

    pub(super) fn retrying_readiness(
        creates: Arc<AtomicUsize>,
        stops: Arc<AtomicUsize>,
    ) -> Arc<Self> {
        Self::matching(
            |config| {
                matches!(
                    config,
                    ServiceConfig::Typed(TypedServiceConfig::Exec(_)) | ServiceConfig::Legacy(_)
                )
            },
            creates,
            move |creation, name, _, ctx| {
                let port = ctx
                    .bindings
                    .primary_port()
                    .expect("portful readiness fixture receives a port");
                let pid = 50 + u32::try_from(creation).expect("creation count fits in PID");
                let on_start: ControllerHook = Arc::new(move |controller| {
                    controller.state.pid = Some(pid);
                    controller.owned_process_id = Some(pid);
                    controller.process_identity = Some(test_process_identity(
                        2_000 + u64::from(pid),
                        i32::try_from(pid).expect("fixture PID fits i32"),
                        "/test/readiness-controller",
                    ));
                    Ok(())
                });
                MockController::new(
                    name,
                    RuntimeState {
                        pid: None,
                        port: Some(port),
                        status: ServiceState::Stopped,
                        health_status: HealthStatus::Unknown,
                    },
                )
                .with_owned_pid(None)
                .with_stop_count(stops.clone())
                .with_running_on_start(true)
                .with_clear_on_stop(true, true)
                .with_hooks(Some(on_start), None)
            },
        )
    }
}

impl ServiceFactory for MockServiceFactory {
    fn can_handle(&self, config: &ServiceConfig) -> bool {
        (self.predicate)(config)
    }

    fn create(
        &self,
        name: String,
        config: &ServiceConfig,
        ctx: &ServiceContext,
    ) -> Arc<Mutex<dyn ServiceController>> {
        let creation = self.creates.fetch_add(1, Ordering::SeqCst);
        Arc::new(Mutex::new((self.create_fn)(creation, name, config, ctx)))
    }
}

type HostSyncHook = Arc<dyn Fn(usize, HostSet) -> BoxFuture<'static, Result<()>> + Send + Sync>;

pub(super) struct MockHostSetWriter {
    calls: Option<Arc<StdMutex<Vec<Vec<String>>>>>,
    call_count: AtomicUsize,
    failures: Option<Arc<StdMutex<VecDeque<bool>>>>,
    gate: Option<(Arc<Notify>, Arc<Notify>)>,
    hook: Option<HostSyncHook>,
}

impl MockHostSetWriter {
    pub(super) fn noop() -> Arc<Self> {
        Arc::new(Self {
            calls: None,
            call_count: AtomicUsize::new(0),
            failures: None,
            gate: None,
            hook: None,
        })
    }

    pub(super) fn recording(calls: Arc<StdMutex<Vec<Vec<String>>>>) -> Arc<Self> {
        Arc::new(Self {
            calls: Some(calls),
            call_count: AtomicUsize::new(0),
            failures: None,
            gate: None,
            hook: None,
        })
    }

    pub(super) fn scripted(
        calls: Arc<StdMutex<Vec<Vec<String>>>>,
        failures: Arc<StdMutex<VecDeque<bool>>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            calls: Some(calls),
            call_count: AtomicUsize::new(0),
            failures: Some(failures),
            gate: None,
            hook: None,
        })
    }

    pub(super) fn blocking(entered: Arc<Notify>, release: Arc<Notify>) -> Arc<Self> {
        Arc::new(Self {
            calls: None,
            call_count: AtomicUsize::new(0),
            failures: None,
            gate: Some((entered, release)),
            hook: None,
        })
    }

    pub(super) fn with_hook<F>(calls: Arc<StdMutex<Vec<Vec<String>>>>, hook: F) -> Arc<Self>
    where
        F: Fn(usize, HostSet) -> BoxFuture<'static, Result<()>> + Send + Sync + 'static,
    {
        Arc::new(Self {
            calls: Some(calls),
            call_count: AtomicUsize::new(0),
            failures: None,
            gate: None,
            hook: Some(Arc::new(hook)),
        })
    }
}

#[async_trait]
impl HostSetWriter for MockHostSetWriter {
    async fn replace_complete(&self, hosts: HostSet) -> Result<()> {
        let call_number = self.call_count.fetch_add(1, Ordering::SeqCst) + 1;
        if let Some((entered, release)) = &self.gate {
            entered.notify_one();
            release.notified().await;
            return Ok(());
        }
        if let Some(hook) = &self.hook {
            hook(call_number, hosts.clone()).await?;
        }
        if let Some(calls) = &self.calls {
            calls
                .lock()
                .expect("mock host sync call mutex poisoned")
                .push(hosts.as_strings());
        }
        if let Some(failures) = &self.failures
            && failures
                .lock()
                .expect("mock host sync failure mutex poisoned")
                .pop_front()
                .unwrap_or(false)
        {
            anyhow::bail!("injected scripted host synchronization failure");
        }
        Ok(())
    }
}

pub(super) struct TestManagerBuilder {
    root: PathBuf,
    notify_socket: Option<PathBuf>,
    catalog: Option<Registry>,
    attachments: Option<AttachmentStore>,
    availability_data_dir: Option<PathBuf>,
    clock: SharedAvailabilityClock,
    host_writer: Option<Arc<dyn HostSetWriter>>,
}

impl TestManagerBuilder {
    pub(super) fn new(root: impl AsRef<Path>) -> Self {
        Self {
            root: root.as_ref().to_path_buf(),
            notify_socket: None,
            catalog: None,
            attachments: None,
            availability_data_dir: None,
            clock: SharedAvailabilityClock::system(),
            host_writer: None,
        }
    }

    pub(super) fn notify_socket(mut self, path: PathBuf) -> Self {
        self.notify_socket = Some(path);
        self
    }

    pub(super) fn catalog(mut self, catalog: Registry) -> Self {
        self.catalog = Some(catalog);
        self
    }

    pub(super) fn attachments(mut self, attachments: AttachmentStore) -> Self {
        self.attachments = Some(attachments);
        self
    }

    pub(super) fn availability_data_dir(mut self, dir: PathBuf) -> Self {
        self.availability_data_dir = Some(dir);
        self
    }

    pub(super) fn clock(mut self, clock: SharedAvailabilityClock) -> Self {
        self.clock = clock;
        self
    }

    pub(super) fn host_writer(mut self, writer: Arc<dyn HostSetWriter>) -> Self {
        self.host_writer = Some(writer);
        self
    }

    pub(super) fn build(self) -> ProcessManager {
        let catalog = self
            .catalog
            .unwrap_or_else(|| Registry::with_path(self.root.join("catalog.json")));
        let attachments = self
            .attachments
            .unwrap_or_else(|| AttachmentStore::new(self.root.join("attachments.json")));
        let availability_data_dir = self
            .availability_data_dir
            .unwrap_or_else(|| self.root.join("availability-data"));
        let mut manager = ProcessManager::new_with_availability_data_dir_and_clock(
            self.notify_socket
                .unwrap_or_else(|| self.root.join("notify.sock")),
            Arc::new(StateManager::with_path(self.root.join("state.json"))),
            Arc::new(Mutex::new(catalog)),
            Arc::new(Mutex::new(attachments)),
            None,
            availability_data_dir,
            self.clock,
        )
        .expect("create test ProcessManager");
        if let Some(writer) = self.host_writer {
            manager.set_host_set_writer(writer);
        }
        manager
    }
}

pub(super) async fn catalog_publication_fixture() -> (
    tempfile::TempDir,
    ProcessManager,
    Registry,
    Registry,
    HostSet,
    HostSet,
) {
    let directory = tempdir().expect("create catalog publication fixture directory");
    let project_path = directory.path().join("project");
    std::fs::create_dir(&project_path).expect("create publication fixture project");
    let mut catalog_base = Registry::with_path(directory.path().join("catalog.json"));
    let instance_id = catalog_base
        .register_project(
            Registry::discover(project_path)
                .await
                .expect("discover publication fixture project"),
            Some("publication-fixture".to_owned()),
        )
        .expect("register publication fixture project");
    catalog_base
        .save()
        .await
        .expect("persist publication fixture base catalog");
    let mut catalog_target = catalog_base.clone();
    catalog_target
        .replace_domain_claims(
            instance_id,
            [DomainClaim::service(
                "publication-fixture.example"
                    .parse()
                    .expect("parse publication fixture domain"),
                instance_id,
                "publication-fixture:web".to_owned(),
            )],
        )
        .expect("build publication fixture target claims");
    let previous_hosts =
        host_set_for_catalog(&catalog_base).expect("derive publication fixture previous hosts");
    let candidate_hosts =
        host_set_for_catalog(&catalog_target).expect("derive publication fixture candidate hosts");
    let manager = TestManagerBuilder::new(directory.path())
        .catalog(catalog_base.clone())
        .build();
    (
        directory,
        manager,
        catalog_base,
        catalog_target,
        previous_hosts,
        candidate_hosts,
    )
}

pub(super) fn encode_v3_catalog(catalog: &Registry) -> Vec<u8> {
    let mut value = serde_json::to_value(catalog).expect("encode catalog as JSON");
    let object = value
        .as_object_mut()
        .expect("catalog JSON must be an object");
    object.insert("version".to_owned(), serde_json::Value::from(3));
    object.remove("agent_bindings");
    object.remove("published_services");
    object.remove("retired_configuration_revisions");
    for instance in object["instances"]
        .as_object_mut()
        .expect("catalog instances must be an object")
        .values_mut()
    {
        instance
            .as_object_mut()
            .expect("catalog instance must be an object")
            .remove("configuration_revision");
    }
    let mut content = serde_json::to_vec_pretty(&value).expect("encode v3 catalog fixture");
    content.push(b'\n');
    content
}

pub(super) fn encode_v2_catalog(catalog: &Registry) -> Vec<u8> {
    let mut value: serde_json::Value =
        serde_json::from_slice(&encode_v3_catalog(catalog)).expect("decode v3 catalog fixture");
    value["version"] = serde_json::Value::from(2);
    let mut content = serde_json::to_vec_pretty(&value).expect("encode v2 catalog fixture");
    content.push(b'\n');
    content
}

pub(super) fn encode_v5_catalog(catalog: &Registry) -> Vec<u8> {
    let mut value = serde_json::to_value(catalog).expect("encode catalog as JSON");
    let object = value
        .as_object_mut()
        .expect("catalog JSON must be an object");
    object.insert("version".to_owned(), serde_json::Value::from(5));
    object.remove("published_services");
    object.remove("retired_configuration_revisions");
    for instance in object["instances"]
        .as_object_mut()
        .expect("catalog instances must be an object")
        .values_mut()
    {
        instance
            .as_object_mut()
            .expect("catalog instance must be an object")
            .remove("configuration_revision");
    }
    let mut content = serde_json::to_vec_pretty(&value).expect("encode v5 catalog fixture");
    content.push(b'\n');
    content
}

pub(super) async fn downgrade_catalog_publication_journal_to_v3(manager: &ProcessManager) {
    let journal_path = manager
        .publication
        .catalog_publication_journal()
        .journal_path();
    let content = tokio::fs::read(journal_path)
        .await
        .expect("read catalog publication journal fixture");
    let mut value: serde_json::Value =
        serde_json::from_slice(&content).expect("decode catalog publication journal fixture");
    value
        .as_object_mut()
        .expect("catalog publication journal must be an object")
        .remove("catalog_source_version");
    value
        .as_object_mut()
        .expect("catalog publication journal must be an object")
        .remove("schema_migration");
    for field in ["catalog_base", "catalog_target"] {
        let object = value[field]
            .as_object_mut()
            .unwrap_or_else(|| panic!("{field} must be an object"));
        object.insert("version".to_owned(), serde_json::Value::from(3));
        object.remove("agent_bindings");
        object.remove("published_services");
        object.remove("retired_configuration_revisions");
        for instance in object["instances"]
            .as_object_mut()
            .unwrap_or_else(|| panic!("{field}.instances must be an object"))
            .values_mut()
        {
            instance
                .as_object_mut()
                .expect("catalog instance must be an object")
                .remove("configuration_revision");
        }
    }
    let mut updated = serde_json::to_vec_pretty(&value).expect("encode downgraded journal fixture");
    updated.push(b'\n');
    tokio::fs::write(journal_path, updated)
        .await
        .expect("write downgraded catalog publication journal fixture");
}

pub(super) fn expected_hosts(service_domains: &[&str]) -> Vec<String> {
    #[cfg(target_os = "macos")]
    let mut domains = service_domains
        .iter()
        .filter(|domain| **domain != "localhost" && !domain.ends_with(".localhost"))
        .map(|domain| (*domain).to_owned())
        .collect::<Vec<_>>();
    #[cfg(not(target_os = "macos"))]
    let mut domains = vec![
        "dev.docs.local".to_owned(),
        "dev.locald.local".to_owned(),
        "docs.local".to_owned(),
        "locald.local".to_owned(),
    ];
    #[cfg(not(target_os = "macos"))]
    domains.extend(service_domains.iter().map(|domain| (*domain).to_owned()));
    domains.sort();
    domains.dedup();
    domains
}

pub(super) fn test_instance_id() -> ProjectInstanceId {
    "00000000-0000-4000-8000-000000000001"
        .parse()
        .expect("valid project instance ID")
}

pub(super) fn alternate_test_instance_id() -> ProjectInstanceId {
    "00000000-0000-4000-8000-000000000002"
        .parse()
        .expect("valid alternate project instance ID")
}

pub(super) fn test_service_key(instance_id: ProjectInstanceId, display_name: &str) -> ServiceKey {
    ServiceKey::new(
        instance_id,
        display_name
            .split_once(':')
            .map_or(display_name, |(_, configured_name)| configured_name),
    )
}

pub(super) fn insert_buffered_test_log(
    manager: &ProcessManager,
    instance_id: ProjectInstanceId,
    service_name: &str,
    message: &str,
) {
    manager.logs.push_buffered_log_for_test(
        ServiceKey::new(instance_id, service_name),
        LogEntry {
            timestamp: 1,
            service: format!("test:{service_name}"),
            instance_id: Some(instance_id),
            service_name: Some(service_name.to_owned()),
            service_domain: None,
            stream: locald_core::ipc::LogStream::Stdout,
            message: message.to_owned(),
        },
    );
}

pub(super) fn insert_test_service(
    services: &mut HashMap<ServiceKey, Service>,
    display_name: impl AsRef<str>,
    service: Service,
) {
    services.insert(
        test_service_key(service.instance_id, display_name.as_ref()),
        service,
    );
}

pub(super) fn get_test_service<'a>(
    services: &'a HashMap<ServiceKey, Service>,
    display_name: &str,
) -> Option<&'a Service> {
    let configured_name = display_name.rsplit(':').next().unwrap_or(display_name);
    ProcessManager::unique_service_key(services, display_name)
        .ok()
        .flatten()
        .and_then(|key| services.get(&key))
        .or_else(|| {
            let mut matches = services
                .iter()
                .filter(|(key, _)| key.name().as_str() == configured_name)
                .map(|(_, service)| service);
            let first = matches.next()?;
            matches.next().is_none().then_some(first)
        })
}

pub(super) fn get_test_service_mut<'a>(
    services: &'a mut HashMap<ServiceKey, Service>,
    display_name: &str,
) -> Option<&'a mut Service> {
    let configured_name = display_name.rsplit(':').next().unwrap_or(display_name);
    let key = ProcessManager::unique_service_key(services, display_name)
        .ok()
        .flatten()
        .or_else(|| {
            let mut matches = services
                .keys()
                .filter(|key| key.name().as_str() == configured_name);
            let first = matches.next()?.clone();
            matches.next().is_none().then_some(first)
        })?;
    services.get_mut(&key)
}

pub(super) trait TestServiceMapExt {
    fn insert_display(&mut self, display_name: impl AsRef<str>, service: Service);
    fn get_display(&self, display_name: &str) -> Option<&Service>;
    fn get_display_mut(&mut self, display_name: &str) -> Option<&mut Service>;
}

impl TestServiceMapExt for HashMap<ServiceKey, Service> {
    fn insert_display(&mut self, display_name: impl AsRef<str>, service: Service) {
        insert_test_service(self, display_name, service);
    }

    fn get_display(&self, display_name: &str) -> Option<&Service> {
        get_test_service(self, display_name)
    }

    fn get_display_mut(&mut self, display_name: &str) -> Option<&mut Service> {
        get_test_service_mut(self, display_name)
    }
}

pub(super) async fn availability_manager(
    root: &Path,
    project_path: &Path,
    project_name: &str,
) -> (ProcessManager, ProjectInstanceId, PathBuf) {
    availability_manager_with_clock(
        root,
        project_path,
        project_name,
        SharedAvailabilityClock::system(),
    )
    .await
}

pub(super) fn unregistered_availability_manager(root: &Path) -> ProcessManager {
    TestManagerBuilder::new(root)
        .host_writer(MockHostSetWriter::noop())
        .build()
}

pub(super) fn test_agent_context(project_path: &Path, identity: &str) -> AgentWorkspaceContext {
    AgentWorkspaceContext {
        protocol_version: locald_core::AGENT_ADAPTER_PROTOCOL_VERSION,
        conversation: AgentConversationKey::digest(identity).expect("digest conversation"),
        workspace_roots: vec![project_path.to_path_buf()],
        sandbox_cwd: Some(project_path.to_path_buf()),
        process_cwd: None,
    }
}

pub(super) async fn availability_manager_with_clock(
    root: &Path,
    project_path: &Path,
    project_name: &str,
    clock: SharedAvailabilityClock,
) -> (ProcessManager, ProjectInstanceId, PathBuf) {
    std::fs::create_dir_all(project_path).expect("create availability project");
    let canonical = std::fs::canonicalize(project_path).expect("canonical availability path");
    let mut catalog = Registry::with_path(root.join("catalog.json"));
    let discovery = Registry::discover(canonical)
        .await
        .expect("discover availability project");
    let instance_id = catalog
        .register_project(discovery, Some(project_name.to_owned()))
        .expect("register availability project");
    catalog.save().await.expect("save availability catalog");

    let availability_data_dir = root.join("availability-data");
    let manager = TestManagerBuilder::new(root)
        .catalog(catalog)
        .availability_data_dir(availability_data_dir.clone())
        .clock(clock)
        .host_writer(MockHostSetWriter::noop())
        .build();
    (manager, instance_id, availability_data_dir)
}

pub(super) async fn reopen_availability_manager_with_clock(
    root: &Path,
    availability_data_dir: PathBuf,
    clock: SharedAvailabilityClock,
) -> ProcessManager {
    let catalog = Registry::load_from_paths(locald_core::CatalogPaths::for_data_dir(root))
        .await
        .expect("reload availability catalog");
    TestManagerBuilder::new(root)
        .notify_socket(root.join("reopened-notify.sock"))
        .catalog(catalog)
        .availability_data_dir(availability_data_dir)
        .clock(clock)
        .host_writer(MockHostSetWriter::noop())
        .build()
}

pub(super) async fn journal_transaction_at_phase(
    manager: &ProcessManager,
    transaction: &LifecycleTransaction,
    target_phase: LifecycleTransactionPhase,
) -> LifecycleTransaction {
    manager
        .publication
        .lifecycle_journal()
        .create(transaction)
        .await
        .expect("create lifecycle transaction fixture");
    let mut phase = LifecycleTransactionPhase::Prepared;
    while phase != target_phase {
        let next = phase.next().expect("target phase follows prepared");
        manager
            .publication
            .lifecycle_journal()
            .advance(transaction.id(), phase, next)
            .await
            .expect("advance lifecycle transaction fixture");
        phase = next;
    }
    let mut loaded = manager
        .publication
        .lifecycle_journal()
        .load()
        .await
        .expect("load lifecycle transaction fixture")
        .expect("lifecycle transaction fixture exists");
    let catalog_path = manager
        .publication
        .registry()
        .lock()
        .await
        .storage_path()
        .to_path_buf();
    loaded.normalize_catalog_storage_path(&catalog_path);
    loaded
}

pub(super) fn availability_test_service(
    instance_id: ProjectInstanceId,
    project_name: &str,
    project_path: &Path,
    fail_stop: bool,
) -> Service {
    let service_name = format!("{project_name}:web");
    let state = RuntimeState {
        pid: Some(42),
        port: Some(3000),
        status: ServiceState::Running,
        health_status: HealthStatus::Healthy,
    };
    let controller: Arc<Mutex<dyn ServiceController>> = if fail_stop {
        Arc::new(Mutex::new(MockController::failing_stop(
            service_name,
            state,
        )))
    } else {
        Arc::new(Mutex::new(MockController::new(service_name, state)))
    };
    let mut service = test_service(
        test_config_with_domain(project_name, &format!("{project_name}.localhost")),
        ServiceConfig::Legacy(ExecServiceConfig::default()),
        ServiceRuntime::Controller(controller),
        std::fs::canonicalize(project_path).expect("canonical availability service path"),
    );
    service.instance_id = instance_id;
    service
}

pub(super) fn write_availability_worker_config(
    project_path: &Path,
    project_name: &str,
    domain: &str,
    service_names: &[&str],
) {
    let mut config = format!("[project]\nname = \"{project_name}\"\ndomain = \"{domain}\"\n");
    for service_name in service_names {
        config.push_str(&format!(
            "\n[services.{service_name}]\ntype = \"worker\"\ncommand = \"unused-by-test-factory\"\n\n[services.{service_name}.env]\nPATH = \"/usr/bin:/bin\"\n"
        ));
    }
    std::fs::write(project_path.join("locald.toml"), config)
        .expect("write availability worker config");
}

pub(super) fn write_availability_worker_config_without_path(
    project_path: &Path,
    project_name: &str,
    domain: &str,
    service_names: &[&str],
) {
    let mut config = format!("[project]\nname = \"{project_name}\"\ndomain = \"{domain}\"\n");
    for service_name in service_names {
        config.push_str(&format!(
            "\n[services.{service_name}]\ntype = \"worker\"\ncommand = \"unused-by-test-factory\"\n"
        ));
    }
    std::fs::write(project_path.join("locald.toml"), config)
        .expect("write availability worker config without PATH");
}

pub(super) fn write_unready_availability_worker_config(
    project_path: &Path,
    project_name: &str,
    domain: &str,
    service_names: &[&str],
) {
    let mut config = format!("[project]\nname = \"{project_name}\"\ndomain = \"{domain}\"\n");
    for service_name in service_names {
        config.push_str(&format!(
            "\n[services.{service_name}]\ntype = \"worker\"\ncommand = \"unused-by-test-factory\"\nhealth_check = \"false\"\n\n[services.{service_name}.env]\nPATH = \"/usr/bin:/bin\"\n"
        ));
    }
    std::fs::write(project_path.join("locald.toml"), config)
        .expect("write unready availability worker config");
}

pub(super) struct UnregisteredReplacementFixture {
    pub(super) manager: ProcessManager,
    pub(super) repository: PathBuf,
    pub(super) worktree: PathBuf,
    pub(super) historical_instance: ProjectInstanceId,
    pub(super) replacement_instance: ProjectInstanceId,
    pub(super) availability_data_dir: PathBuf,
    pub(super) host_calls: Arc<StdMutex<Vec<Vec<String>>>>,
}

pub(super) async fn unregistered_replacement_fixture(
    root: &Path,
) -> UnregisteredReplacementFixture {
    let repository = root.join("replacement-repository");
    std::fs::create_dir(&repository).expect("create replacement repository");
    git(&repository, &["init", "-b", "main"]);
    git(&repository, &["config", "user.name", "locald tests"]);
    git(
        &repository,
        &["config", "user.email", "locald@example.test"],
    );
    std::fs::write(repository.join("README.md"), "fixture\n").expect("write replacement fixture");
    write_availability_worker_config(&repository, "historical", "historical.localhost", &["web"]);
    git(&repository, &["add", "README.md", "locald.toml"]);
    git(&repository, &["commit", "-m", "initial"]);

    let worktree = root.join("replacement-worktree");
    let worktree_arg = worktree.to_str().expect("UTF-8 replacement worktree path");
    git(
        &repository,
        &["worktree", "add", "-b", "historical", worktree_arg],
    );
    let canonical = std::fs::canonicalize(&worktree).expect("canonical historical worktree path");
    let catalog_path = root.join("catalog.json");
    let mut catalog = Registry::with_path(catalog_path);
    let historical_instance = catalog
        .register_project(
            Registry::discover(canonical.clone())
                .await
                .expect("discover historical worktree"),
            Some("historical".to_owned()),
        )
        .expect("register historical worktree");
    assert!(catalog.pin_project(&canonical));
    catalog
        .replace_domain_claims(
            historical_instance,
            [DomainClaim::service(
                "historical.localhost"
                    .parse()
                    .expect("valid historical domain"),
                historical_instance,
                "historical:web".to_owned(),
            )],
        )
        .expect("install historical domain claim");
    catalog.save().await.expect("persist historical catalog");

    let attachments_path = root.join("attachments.json");
    let mut attachments = AttachmentStore::new(attachments_path);
    let created_at = SystemTime::now();
    attachments.replace_project(
        &canonical,
        vec![
            Attachment {
                project_path: canonical.clone(),
                source: AttachmentSource::Pin,
                created_at,
            },
            Attachment {
                project_path: canonical.clone(),
                source: AttachmentSource::Editor {
                    name: "vscode".to_owned(),
                    id: "historical-window".to_owned(),
                    pid: None,
                },
                created_at,
            },
            Attachment {
                project_path: canonical.clone(),
                source: AttachmentSource::CLI { pid: u32::MAX },
                created_at,
            },
        ],
        false,
    );
    attachments.set_instance_owner(&canonical, historical_instance);
    attachments
        .save()
        .await
        .expect("persist historical attachments");

    let availability_data_dir = root.join("availability-data");
    let mut availability = AvailabilityStore::load(&availability_data_dir, historical_instance)
        .await
        .expect("load historical availability");
    availability
        .set_always_on(true)
        .await
        .expect("enable historical Always On");
    availability
        .ensure_demand(DemandKey::manual_cli())
        .await
        .expect("seed historical demand");

    let host_calls = Arc::new(StdMutex::new(Vec::new()));
    let manager = TestManagerBuilder::new(root)
        .catalog(catalog)
        .attachments(attachments)
        .availability_data_dir(availability_data_dir.clone())
        .host_writer(MockHostSetWriter::recording(Arc::clone(&host_calls)))
        .build();
    insert_test_service(
        &mut *manager.services.lock().await,
        "historical:web",
        availability_test_service(historical_instance, "historical", &canonical, false),
    );
    manager
        .persist_state_checked()
        .await
        .expect("persist historical runtime state");

    git(&repository, &["worktree", "remove", worktree_arg]);
    git(&repository, &["worktree", "prune"]);
    git(
        &repository,
        &["worktree", "add", "-b", "replacement", worktree_arg],
    );
    let replacement_discovery = Registry::discover(
        std::fs::canonicalize(&worktree).expect("canonical replacement worktree path"),
    )
    .await
    .expect("discover replacement worktree");
    let mut probe_catalog = manager.publication.registry().lock().await.clone();
    let replacement_instance = probe_catalog
        .register_project(replacement_discovery, Some("replacement".to_owned()))
        .expect("derive replacement instance identity");
    assert_ne!(historical_instance, replacement_instance);

    UnregisteredReplacementFixture {
        manager,
        repository,
        worktree,
        historical_instance,
        replacement_instance,
        availability_data_dir,
        host_calls,
    }
}

#[derive(Clone, Copy)]
pub(super) enum QueuedAvailabilityTransition {
    Pause,
    Ensure,
    AlwaysOn,
}

pub(super) async fn assert_shutdown_rejects_queued_availability_transition(
    transition: QueuedAvailabilityTransition,
) {
    let dir = tempdir().expect("create temporary directory");
    let label = match transition {
        QueuedAvailabilityTransition::Pause => "pause",
        QueuedAvailabilityTransition::Ensure => "ensure",
        QueuedAvailabilityTransition::AlwaysOn => "always-on",
    };
    let project_path = dir.path().join(format!("shutdown-{label}-project"));
    let project_name = format!("shutdown-{label}");
    let (manager, instance_id, availability_data_dir) =
        availability_manager(dir.path(), &project_path, &project_name).await;
    let mut availability = AvailabilityStore::load(&availability_data_dir, instance_id)
        .await
        .expect("load queued-transition availability");
    match transition {
        QueuedAvailabilityTransition::Pause => {
            availability
                .set_always_on(true)
                .await
                .expect("establish running availability baseline");
        }
        QueuedAvailabilityTransition::Ensure | QueuedAvailabilityTransition::AlwaysOn => {
            availability
                .pause_project()
                .await
                .expect("establish paused availability baseline");
        }
    }
    let baseline = availability
        .snapshot()
        .await
        .expect("load queued-transition baseline");

    let transition_guard = manager.availability.transition_gate().write().await;
    let mut transition_task = tokio::spawn({
        let manager = manager.clone();
        let project_path = project_path.clone();
        async move {
            match transition {
                QueuedAvailabilityTransition::Pause => manager
                    .project_pause_availability(&project_path)
                    .await
                    .map(|_| ()),
                QueuedAvailabilityTransition::Ensure => manager
                    .project_ensure_availability(&project_path, DemandKey::manual_cli())
                    .await
                    .map(|_| ()),
                QueuedAvailabilityTransition::AlwaysOn => manager
                    .project_set_always_on(&project_path, true)
                    .await
                    .map(|_| ()),
            }
        }
    });
    assert!(
        tokio::time::timeout(Duration::from_millis(100), &mut transition_task)
            .await
            .is_err(),
        "availability transition waits for its admission gate"
    );

    let shutdown_task = tokio::spawn({
        let manager = manager.clone();
        async move { manager.shutdown().await }
    });
    tokio::time::timeout(Duration::from_secs(1), async {
        while !manager.is_shutting_down() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("shutdown publishes its availability-publication gate");
    drop(transition_guard);

    let (transition_result, shutdown_result) =
        tokio::time::timeout(Duration::from_secs(1), async {
            tokio::join!(transition_task, shutdown_task)
        })
        .await
        .expect("queued transition and shutdown finish without a lock inversion");
    let error = transition_result
        .expect("join queued availability transition")
        .expect_err("queued transition is rejected after shutdown begins");
    assert!(error.downcast_ref::<DaemonShuttingDown>().is_some());
    shutdown_result
        .expect("join shutdown")
        .expect("finish shutdown");

    let snapshot = availability
        .snapshot()
        .await
        .expect("reload availability after shutdown");
    assert_eq!(snapshot, baseline);
}

pub(super) fn config_with_services(project: ProjectConfig, service_names: &[&str]) -> LocaldConfig {
    LocaldConfig {
        project,
        services: service_names
            .iter()
            .map(|name| {
                let mut config = ExecServiceConfig::default();
                config
                    .common
                    .env
                    .insert("PATH".to_owned(), "/usr/bin:/bin".to_owned());
                ((*name).to_owned(), ServiceConfig::Legacy(config))
            })
            .collect(),
        ..Default::default()
    }
}

pub(super) fn claim_domains(config: &LocaldConfig) -> HashMap<String, String> {
    ProcessManager::build_domain_claims(test_instance_id(), config, None)
        .expect("valid claims")
        .into_iter()
        .filter_map(|claim| match claim.target {
            DomainTarget::Service {
                service_name: Some(service_name),
                ..
            } => Some((service_name, claim.domain.to_string())),
            DomainTarget::Platform { .. }
            | DomainTarget::Service {
                service_name: None, ..
            } => None,
        })
        .collect()
}

pub(in crate::manager) fn git(current_dir: &Path, arguments: &[&str]) {
    let mut command = Command::new("git");
    command.args(arguments).current_dir(current_dir);
    for variable in [
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_CONFIG",
        "GIT_CONFIG_PARAMETERS",
        "GIT_CONFIG_COUNT",
        "GIT_OBJECT_DIRECTORY",
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_IMPLICIT_WORK_TREE",
        "GIT_GRAFT_FILE",
        "GIT_INDEX_FILE",
        "GIT_NO_REPLACE_OBJECTS",
        "GIT_REPLACE_REF_BASE",
        "GIT_PREFIX",
        "GIT_SHALLOW_FILE",
        "GIT_COMMON_DIR",
    ] {
        command.env_remove(variable);
    }
    let output = command.output().expect("run git");
    assert!(
        output.status.success(),
        "git {} failed:\nstdout: {}\nstderr: {}",
        arguments.join(" "),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

pub(super) fn install_test_claim(manager: &ProcessManager, domain: &str, service_name: &str) {
    install_test_claim_for_instance(manager, test_instance_id(), domain, service_name);
}

pub(super) fn install_test_claim_for_instance(
    manager: &ProcessManager,
    instance_id: ProjectInstanceId,
    domain: &str,
    service_name: &str,
) {
    let current = manager.publication.domain_index().snapshot();
    let replacement = current
        .replacing_instance(
            instance_id,
            [DomainClaim::service(
                domain.parse().expect("valid test domain"),
                instance_id,
                service_name.to_owned(),
            )],
        )
        .expect("install test claim");
    manager.publication.domain_index().store(replacement);
}

pub(super) fn install_legacy_test_claim(manager: &ProcessManager, domain: &str) {
    let current = manager.publication.domain_index().snapshot();
    let replacement = current
        .replacing_instance(
            test_instance_id(),
            [DomainClaim::legacy(
                domain.parse().expect("valid test domain"),
                test_instance_id(),
            )],
        )
        .expect("install legacy test claim");
    manager.publication.domain_index().store(replacement);
}

pub(super) fn test_config_with_domain(name: &str, domain: &str) -> LocaldConfig {
    LocaldConfig {
        project: ProjectConfig {
            name: name.to_string(),
            domain: Some(domain.to_string()),
            ..Default::default()
        },
        ..Default::default()
    }
}

pub(super) fn test_service(
    config: LocaldConfig,
    service_config: ServiceConfig,
    runtime_state: ServiceRuntime,
    path: PathBuf,
) -> Service {
    Service {
        instance_id: test_instance_id(),
        controller_generation: 1,
        projection_generation: 1,
        config,
        service_config,
        resolved_env: HashMap::new(),
        runtime_state,
        sticky_port: None,
        pending_port_guard: None,
        generated_files: None,
        path,
        health_status: HealthStatus::Healthy,
        health_source: HealthSource::None,
        warnings: Vec::new(),
    }
}

pub(super) fn readiness_test_manager(root: &Path) -> ProcessManager {
    TestManagerBuilder::new(root)
        .catalog(Registry::default())
        .build()
}

pub(super) async fn projected_reuse_fixture(
    root: &Path,
    name: &str,
) -> (ProcessManager, LocaldConfig, ServiceKey, PathBuf, PathBuf) {
    let project_path = root.join(name);
    std::fs::create_dir_all(project_path.join("chat")).expect("create projection parent");
    std::fs::write(project_path.join("source.json"), r#"{"value":1}"#)
        .expect("write projection source");
    let config: LocaldConfig = toml::from_str(&format!(
        r#"
[project]
name = "{name}"

[services.worker]
type = "worker"
command = "unused"

[services.worker.generated.runtime]
source = "source.json"
project_path = "chat/runtime.locald.json"
"#
    ))
    .expect("parse projection reuse config");
    let key = test_service_key(test_instance_id(), "worker");
    let generated_files = crate::generated_files::materialize(
        &root.join(format!("{name}-data")),
        &project_path,
        &key,
        &config.services["worker"],
        &ServiceRuntimeBindings::new(None, BTreeMap::new()),
    )
    .await
    .expect("materialize active projection")
    .expect("generated set");
    let manager = readiness_test_manager(root);
    let mut controller = MockController::new(
        format!("{name}:worker"),
        RuntimeState {
            pid: Some(42),
            port: None,
            status: ServiceState::Running,
            health_status: HealthStatus::Healthy,
        },
    )
    .with_owned_pid(Some(42))
    .with_process_identity(Some(test_process_identity(
        1_237,
        42,
        format!("/test/{name}-worker"),
    )));
    controller.id = format!("{name}:worker");
    let mut service = test_service(
        config.clone(),
        config.services["worker"].clone(),
        ServiceRuntime::Controller(Arc::new(Mutex::new(controller))),
        project_path.clone(),
    );
    service.generated_files = Some(generated_files);
    manager.services.lock().await.insert(key.clone(), service);
    let target = project_path.join("chat/runtime.locald.json");
    (manager, config, key, project_path, target)
}

pub(super) async fn projected_reuse_plan(
    manager: &ProcessManager,
    config: &LocaldConfig,
    key: &ServiceKey,
    project_path: &Path,
) -> Result<ConfigTransitionPlan> {
    manager
        .prepublication_stop_plan(
            test_instance_id(),
            config,
            manager.publication.domain_index().snapshot(),
            &HashMap::new(),
            None,
            PrepublicationStopOptions {
                sorted_services: &["worker".to_owned()],
                desired_service_names: &HashSet::from([key.clone()]),
                readiness_probe_budget: SERVICE_READINESS_TIMEOUT,
                project_path,
            },
        )
        .await
}

pub(super) async fn watch_config_with_manual_events(manager: &ProcessManager, project_path: &Path) {
    manager.watch_config(project_path.to_path_buf()).await;
    // These tests drive the post-debounce handler explicitly. Keep native
    // watch registration available, but give events one deterministic source:
    // filesystem callbacks must not race the test's observable reload channel.
    let canonical_project = ProcessManager::canonicalize_path(project_path);
    let mut watcher = notify::recommended_watcher(|_: notify::Result<notify::Event>| {})
        .expect("create manually driven watcher");
    watcher
        .watch(&canonical_project, RecursiveMode::NonRecursive)
        .expect("watch fixture project");
    manager
        .watch_cleanup
        .with_watcher_mut_for_test(&canonical_project, |config_watcher| {
            // Replacing only the callback backend must preserve every registration
            // represented by the existing watch bookkeeping. Otherwise a later
            // unwatch sees WatchNotFound for an entry this fixture silently dropped.
            for directory in &config_watcher.generated_directories {
                watcher
                    .watch(directory, RecursiveMode::NonRecursive)
                    .expect("preserve fixture generated-directory registration");
            }
            config_watcher.watcher = watcher;
        })
        .await
        .expect("fixture watcher");
}
