#![allow(
    clippy::expect_used,
    clippy::panic,
    reason = "scripted protocol fixtures fail immediately when their assertions break"
)]

use std::collections::VecDeque;
use std::os::fd::{AsRawFd as _, BorrowedFd, RawFd};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Condvar, Mutex};
use std::time::Instant;

use locald_publisher_protocol::{
    AcquireResult, AttemptState, BeginRebindArguments, BeginRebindResult, BindingRevision,
    DaemonEpoch, EncodedRequestFrame, ProtocolError, PublicationState, ReadyState,
    RebindAttemptHandle, RebindResult, RenewResult, ResponseEnvelope, SemanticOrigin,
    WaitReadyResult, decode_request_frame, encode_response_frame,
};

use super::*;
use crate::LeaseState;
use crate::backend::{
    AuthenticatedValue, BackendError, BackendErrorKind, TransportFailure, TransportReply,
};
use crate::installation::SandboxPublisherContext;
#[cfg(target_os = "linux")]
use crate::wake::InactiveWakeMonitor;
use crate::wake::{WakeError, WakeRegistration, WakeSink};
use std::net::TcpListener;

const ATTEMPT_A: &str = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
const ATTEMPT_B: &str = "BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBA";
const LEASE: &str = "CCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCA";

#[derive(Debug)]
struct FakeDiscovery {
    uid: u32,
    project_instance_id: ProjectInstanceId,
    protocol_info: Mutex<PublishedEndpointProtocolInfo>,
    blocked_protocol_info: Mutex<Option<(SyncSender<()>, Arc<BlockGate>)>>,
    command_sockets: Mutex<Vec<AbsolutePath>>,
}

impl FakeDiscovery {
    fn set_protocol_info(&self, protocol_info: PublishedEndpointProtocolInfo) {
        *self.protocol_info.lock().expect("protocol info") = protocol_info;
    }

    fn block_next_protocol_info(&self) -> (Receiver<()>, Arc<BlockGate>) {
        let (entered, receiver) = mpsc::sync_channel(1);
        let gate = Arc::new(BlockGate::default());
        *self
            .blocked_protocol_info
            .lock()
            .expect("blocked protocol info") = Some((entered, Arc::clone(&gate)));
        (receiver, gate)
    }

    fn take_command_sockets(&self) -> Vec<AbsolutePath> {
        std::mem::take(
            &mut *self
                .command_sockets
                .lock()
                .expect("recorded command sockets"),
        )
    }
}

impl AuthenticatedDaemonDiscovery for FakeDiscovery {
    fn protocol_info(
        &self,
        command_socket: &AbsolutePath,
    ) -> Result<AuthenticatedValue<PublishedEndpointProtocolInfo>, BackendError> {
        self.command_sockets
            .lock()
            .expect("recorded command sockets")
            .push(command_socket.clone());
        let value = self.protocol_info.lock().expect("protocol info").clone();
        let blocked = self
            .blocked_protocol_info
            .lock()
            .expect("blocked protocol info")
            .take();
        if let Some((entered, gate)) = blocked {
            entered.send(()).expect("protocol-info observer");
            gate.wait();
        }
        Ok(AuthenticatedValue {
            peer_uid: self.uid,
            value,
        })
    }

    fn resolve_project(
        &self,
        command_socket: &AbsolutePath,
        _project_locator: &AbsolutePath,
    ) -> Result<AuthenticatedValue<ProjectInstanceId>, BackendError> {
        self.command_sockets
            .lock()
            .expect("recorded command sockets")
            .push(command_socket.clone());
        Ok(AuthenticatedValue {
            peer_uid: self.uid,
            value: self.project_instance_id,
        })
    }
}

#[derive(Debug, Default)]
struct FakeClock {
    millis: AtomicU64,
    fail_next: AtomicBool,
}

impl FakeClock {
    fn set_millis(&self, value: u64) {
        self.millis.store(value, Ordering::SeqCst);
    }

    fn fail_next(&self) {
        self.fail_next.store(true, Ordering::SeqCst);
    }
}

impl SuspendAwareClock for FakeClock {
    fn now(&self) -> Result<SuspendInstant, ClockError> {
        if self.fail_next.swap(false, Ordering::SeqCst) {
            return Err(ClockError::Unavailable);
        }
        Ok(SuspendInstant::from_duration(Duration::from_millis(
            self.millis.load(Ordering::SeqCst),
        )))
    }
}

#[derive(Debug, Default)]
struct FakeRegistration;

impl WakeRegistration for FakeRegistration {}

#[cfg(target_os = "linux")]
#[derive(Debug)]
struct PolicyTestWakeSink;

#[cfg(target_os = "linux")]
impl WakeSink for PolicyTestWakeSink {
    fn suspending(&self) {}

    fn resumed(&self) {}

    fn failed(&self, _error: WakeError) {}
}

#[cfg(target_os = "linux")]
#[derive(Debug)]
struct RegistrationErrorWakeMonitor(WakeError);

#[cfg(target_os = "linux")]
impl WakeMonitor for RegistrationErrorWakeMonitor {
    fn register(&self, _sink: Arc<dyn WakeSink>) -> Result<Box<dyn WakeRegistration>, WakeError> {
        Err(self.0.clone())
    }
}

#[derive(Debug, Default)]
struct FakeWakeMonitor {
    sinks: Mutex<Vec<Arc<dyn WakeSink>>>,
    fail_next_registration: AtomicBool,
}

impl FakeWakeMonitor {
    fn resume(&self, index: usize) {
        self.sinks.lock().expect("wake sinks")[index].resumed();
    }

    fn fail(&self, index: usize) {
        self.sinks.lock().expect("wake sinks")[index]
            .failed(WakeError::Failed("scripted wake failure".to_owned()));
    }

    fn fail_next_registration(&self) {
        self.fail_next_registration.store(true, Ordering::SeqCst);
    }
}

impl WakeMonitor for FakeWakeMonitor {
    fn register(&self, sink: Arc<dyn WakeSink>) -> Result<Box<dyn WakeRegistration>, WakeError> {
        if self.fail_next_registration.swap(false, Ordering::SeqCst) {
            sink.failed(WakeError::Failed(
                "scripted registration failure".to_owned(),
            ));
        }
        self.sinks.lock().expect("wake sinks").push(sink);
        Ok(Box::new(FakeRegistration))
    }
}

#[derive(Debug, Default)]
struct BlockGate {
    open: Mutex<bool>,
    changed: Condvar,
}

impl BlockGate {
    fn wait(&self) {
        let open = self.open.lock().expect("block gate");
        drop(
            self.changed
                .wait_while(open, |open| !*open)
                .expect("block gate"),
        );
    }

    fn open(&self) {
        *self.open.lock().expect("block gate") = true;
        self.changed.notify_all();
    }
}

enum ScriptAction {
    Reply(Vec<u8>),
    Failure(TransportFailure),
    Block {
        entered: SyncSender<()>,
        gate: Arc<BlockGate>,
        reply: Vec<u8>,
    },
}

impl fmt::Debug for ScriptAction {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Reply(bytes) => formatter
                .debug_tuple("Reply")
                .field(&format_args!("{} bytes", bytes.len()))
                .finish(),
            Self::Failure(error) => formatter.debug_tuple("Failure").field(error).finish(),
            Self::Block { reply, .. } => formatter
                .debug_tuple("Block")
                .field(&format_args!("{} bytes", reply.len()))
                .finish(),
        }
    }
}

#[derive(Debug)]
struct ScriptStep {
    operation: &'static str,
    action: ScriptAction,
}

#[derive(Debug, Clone)]
struct RecordedRequest {
    operation: String,
    frame: Vec<u8>,
    listener_fd: Option<RawFd>,
}

#[derive(Debug, Default)]
struct FakeTransport {
    steps: Mutex<VecDeque<ScriptStep>>,
    requests: Mutex<Vec<RecordedRequest>>,
    request_changed: Condvar,
}

impl FakeTransport {
    fn push<R: serde::Serialize>(&self, operation: &'static str, response: &ResponseEnvelope<R>) {
        self.steps
            .lock()
            .expect("script steps")
            .push_back(ScriptStep {
                operation,
                action: ScriptAction::Reply(
                    encode_response_frame(response).expect("encode fake response"),
                ),
            });
    }

    fn push_error(&self, operation: &'static str, failure: TransportFailure) {
        self.steps
            .lock()
            .expect("script steps")
            .push_back(ScriptStep {
                operation,
                action: ScriptAction::Failure(failure),
            });
    }

    fn push_blocking<R: serde::Serialize>(
        &self,
        operation: &'static str,
        response: &ResponseEnvelope<R>,
    ) -> (Receiver<()>, Arc<BlockGate>) {
        let (entered, entered_receiver) = mpsc::sync_channel(1);
        let gate = Arc::new(BlockGate::default());
        self.steps
            .lock()
            .expect("script steps")
            .push_back(ScriptStep {
                operation,
                action: ScriptAction::Block {
                    entered,
                    gate: Arc::clone(&gate),
                    reply: encode_response_frame(response).expect("encode blocking response"),
                },
            });
        (entered_receiver, gate)
    }

    #[allow(
        clippy::significant_drop_tightening,
        reason = "the mutex guard is the condition-variable predicate and must enter wait_timeout"
    )]
    fn wait_for_requests(&self, operation: &str, expected: usize) {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let requests = self.requests.lock().expect("recorded requests");
            let count = requests
                .iter()
                .filter(|request| request.operation == operation)
                .count();
            if count >= expected {
                drop(requests);
                return;
            }
            let remaining = deadline
                .checked_duration_since(Instant::now())
                .expect("timed out waiting for fake request");
            let (requests, result) = self
                .request_changed
                .wait_timeout(requests, remaining)
                .expect("recorded requests");
            drop(requests);
            assert!(!result.timed_out(), "timed out waiting for {operation}");
        }
    }

    fn frames(&self, operation: &str) -> Vec<Vec<u8>> {
        self.requests
            .lock()
            .expect("recorded requests")
            .iter()
            .filter(|request| request.operation == operation)
            .map(|request| request.frame.clone())
            .collect()
    }

    fn recorded(&self, operation: &str) -> Vec<RecordedRequest> {
        self.requests
            .lock()
            .expect("recorded requests")
            .iter()
            .filter(|request| request.operation == operation)
            .cloned()
            .collect()
    }
}

impl PublisherTransport for FakeTransport {
    fn exchange(
        &self,
        _publisher_socket: &AbsolutePath,
        request: &EncodedRequestFrame,
        listener: Option<BorrowedFd<'_>>,
    ) -> Result<TransportReply, TransportFailure> {
        let decoded = decode_request_frame(request.as_bytes()).expect("decode fake request");
        let operation = decoded.request().operation();
        assert_eq!(
            request.descriptor() == DescriptorPrelude::Listener,
            listener.is_some()
        );
        self.requests
            .lock()
            .expect("recorded requests")
            .push(RecordedRequest {
                operation: operation.to_owned(),
                frame: request.as_bytes().to_vec(),
                listener_fd: listener.map(|listener| listener.as_raw_fd()),
            });
        self.request_changed.notify_all();
        let step = self
            .steps
            .lock()
            .expect("script steps")
            .pop_front()
            .unwrap_or_else(|| panic!("no fake response for {operation}"));
        assert_eq!(step.operation, operation);
        let response_frame = match step.action {
            ScriptAction::Reply(reply) => reply,
            ScriptAction::Failure(error) => return Err(error),
            ScriptAction::Block {
                entered,
                gate,
                reply,
            } => {
                entered.send(()).expect("blocking request observer");
                gate.wait();
                reply
            }
        };
        Ok(TransportReply {
            peer_uid: Uid::effective().as_raw(),
            response_frame,
        })
    }
}

struct Fixture {
    client: PublisherClient,
    installed: InstalledPublisher,
    transport: Arc<FakeTransport>,
    clock: Arc<FakeClock>,
    wakes: Arc<FakeWakeMonitor>,
    discovery: Arc<FakeDiscovery>,
    instance: ProjectInstanceId,
    epoch: DaemonEpoch,
}

fn protocol_info(epoch: DaemonEpoch) -> PublishedEndpointProtocolInfo {
    PublishedEndpointProtocolInfo::v1(
        epoch,
        AbsolutePath::parse("/tmp/locald/publisher-v1.sock").expect("publisher socket"),
    )
}

fn fixture() -> Fixture {
    let uid = Uid::effective().as_raw();
    let instance =
        ProjectInstanceId::parse("550e8400-e29b-41d4-a716-446655440000").expect("instance");
    let epoch = DaemonEpoch::from_bytes([7; 16]);
    let protocol_info = protocol_info(epoch.clone());
    let installed = InstalledPublisher::from_verified(
        locald_publisher_protocol::InstallationRecord::v1().expect("record"),
        uid,
        protocol_info.clone(),
    );
    let discovery = Arc::new(FakeDiscovery {
        uid,
        project_instance_id: instance,
        protocol_info: Mutex::new(protocol_info),
        blocked_protocol_info: Mutex::new(None),
        command_sockets: Mutex::new(Vec::new()),
    });
    let transport = Arc::new(FakeTransport::default());
    let clock = Arc::new(FakeClock::default());
    let wakes = Arc::new(FakeWakeMonitor::default());
    let client = PublisherClient::with_wake_monitor(
        Arc::clone(&discovery) as Arc<dyn AuthenticatedDaemonDiscovery>,
        Arc::clone(&transport) as Arc<dyn PublisherTransport>,
        Arc::clone(&clock) as Arc<dyn SuspendAwareClock>,
        Arc::clone(&wakes) as Arc<dyn WakeMonitor>,
    );
    Fixture {
        client,
        installed,
        transport,
        clock,
        wakes,
        discovery,
        instance,
        epoch,
    }
}

#[test]
fn explicit_sandbox_command_socket_drives_project_discovery() {
    let fixture = fixture();
    let command_socket =
        AbsolutePath::parse("/tmp/locald-explicit-sandbox/locald.sock").expect("command socket");
    let context = SandboxPublisherContext::new(
        AbsolutePath::parse("/tmp/locald-explicit-sandbox/data/locald").expect("data directory"),
        command_socket.clone(),
    )
    .expect("sandbox context");
    let protocol_info = PublishedEndpointProtocolInfo::v1(
        fixture.epoch.clone(),
        AbsolutePath::parse("/tmp/locald-explicit-sandbox/data/locald/run/publisher-v1.sock")
            .expect("publisher socket"),
    );
    fixture.discovery.set_protocol_info(protocol_info.clone());
    let installed = InstalledPublisher::from_verified_sandbox(
        context,
        Uid::effective().as_raw(),
        protocol_info,
    );

    let project = fixture
        .client
        .for_project(
            &installed,
            AbsolutePath::parse("/work/project").expect("locator"),
        )
        .expect("sandbox project");

    assert!(project.fence.is_current());
    assert_eq!(installed.standard_record(), None);
    assert_eq!(
        fixture.discovery.take_command_sockets(),
        vec![command_socket.clone(), command_socket]
    );
}

#[cfg(target_os = "linux")]
#[test]
fn no_host_suspend_policy_requires_a_separate_external_guarantee() {
    let fixture = fixture();
    let context = SandboxPublisherContext::new(
        AbsolutePath::parse("/tmp/locald-explicit-sandbox/data/locald").expect("data directory"),
        AbsolutePath::parse("/tmp/locald-explicit-sandbox/locald.sock").expect("command socket"),
    )
    .expect("sandbox context");
    let guaranteed_context = context.clone().with_no_host_suspend_guarantee();
    let installed_sandbox = InstalledPublisher::from_verified_sandbox(
        context,
        Uid::effective().as_raw(),
        PublishedEndpointProtocolInfo::v1(
            fixture.epoch.clone(),
            AbsolutePath::parse("/tmp/locald-explicit-sandbox/data/locald/run/publisher-v1.sock")
                .expect("publisher socket"),
        ),
    );
    let installed_guaranteed_sandbox = InstalledPublisher::from_verified_sandbox(
        guaranteed_context,
        Uid::effective().as_raw(),
        PublishedEndpointProtocolInfo::v1(
            fixture.epoch.clone(),
            AbsolutePath::parse("/tmp/locald-explicit-sandbox/data/locald/run/publisher-v1.sock")
                .expect("publisher socket"),
        ),
    );
    let unavailable_monitor = Arc::new(InactiveWakeMonitor);
    let production_policy_client = PublisherClient::with_wake_monitor_source(
        Arc::clone(&fixture.discovery) as Arc<dyn AuthenticatedDaemonDiscovery>,
        Arc::clone(&fixture.transport) as Arc<dyn PublisherTransport>,
        Arc::clone(&fixture.clock) as Arc<dyn SuspendAwareClock>,
        Arc::clone(&unavailable_monitor) as Arc<dyn WakeMonitor>,
        WakeMonitorSource::Production,
    );
    let injected_client = PublisherClient::with_wake_monitor(
        Arc::clone(&fixture.discovery) as Arc<dyn AuthenticatedDaemonDiscovery>,
        Arc::clone(&fixture.transport) as Arc<dyn PublisherTransport>,
        Arc::clone(&fixture.clock) as Arc<dyn SuspendAwareClock>,
        unavailable_monitor as Arc<dyn WakeMonitor>,
    );

    assert_eq!(
        production_policy_client.project_wake_policy(&fixture.installed),
        ProjectWakePolicy::ConfiguredMonitor,
        "standard installation authority keeps the system monitor"
    );
    assert_eq!(
        production_policy_client.project_wake_policy(&installed_sandbox),
        ProjectWakePolicy::ConfiguredMonitor,
        "ordinary explicit sandbox authority keeps the system monitor"
    );
    assert_eq!(
        production_policy_client.project_wake_policy(&installed_guaranteed_sandbox),
        ProjectWakePolicy::ExplicitSandboxSystemOrNoHostSuspend,
        "the separate external guarantee selects the Linux fallback policy"
    );
    assert_eq!(
        injected_client.project_wake_policy(&installed_guaranteed_sandbox),
        ProjectWakePolicy::ConfiguredMonitor,
        "injected monitors remain authoritative for deterministic tests"
    );
    assert!(matches!(
        production_policy_client
            .project_wake_monitor(&fixture.installed)
            .register(Arc::new(PolicyTestWakeSink) as Arc<dyn WakeSink>),
        Err(WakeError::Unavailable)
    ));
    assert!(matches!(
        production_policy_client
            .project_wake_monitor(&installed_sandbox)
            .register(Arc::new(PolicyTestWakeSink) as Arc<dyn WakeSink>),
        Err(WakeError::Unavailable)
    ));
    production_policy_client
        .project_wake_monitor(&installed_guaranteed_sandbox)
        .register(Arc::new(PolicyTestWakeSink) as Arc<dyn WakeSink>)
        .expect("the external guarantee permits unavailable-system fallback");
    assert!(matches!(
        injected_client
            .project_wake_monitor(&installed_guaranteed_sandbox)
            .register(Arc::new(PolicyTestWakeSink) as Arc<dyn WakeSink>),
        Err(WakeError::Unavailable)
    ));

    let preferred_monitor_client = PublisherClient::with_wake_monitor_source(
        Arc::clone(&fixture.discovery) as Arc<dyn AuthenticatedDaemonDiscovery>,
        Arc::clone(&fixture.transport) as Arc<dyn PublisherTransport>,
        Arc::clone(&fixture.clock) as Arc<dyn SuspendAwareClock>,
        Arc::clone(&fixture.wakes) as Arc<dyn WakeMonitor>,
        WakeMonitorSource::Production,
    );
    preferred_monitor_client
        .project_wake_monitor(&installed_guaranteed_sandbox)
        .register(Arc::new(PolicyTestWakeSink) as Arc<dyn WakeSink>)
        .expect("available system observation remains preferred");
    assert_eq!(fixture.wakes.sinks.lock().expect("wake sinks").len(), 1);

    let failed_monitor = Arc::new(RegistrationErrorWakeMonitor(WakeError::Failed(
        "scripted system failure".to_owned(),
    )));
    let failed_monitor_client = PublisherClient::with_wake_monitor_source(
        Arc::clone(&fixture.discovery) as Arc<dyn AuthenticatedDaemonDiscovery>,
        Arc::clone(&fixture.transport) as Arc<dyn PublisherTransport>,
        Arc::clone(&fixture.clock) as Arc<dyn SuspendAwareClock>,
        failed_monitor as Arc<dyn WakeMonitor>,
        WakeMonitorSource::Production,
    );
    assert!(matches!(
        failed_monitor_client
            .project_wake_monitor(&installed_guaranteed_sandbox)
            .register(Arc::new(PolicyTestWakeSink) as Arc<dyn WakeSink>),
        Err(WakeError::Failed(message)) if message == "scripted system failure"
    ));
}

fn origin() -> SemanticOrigin {
    SemanticOrigin::parse("https://workbench.example.localhost").expect("origin")
}

fn other_origin() -> SemanticOrigin {
    SemanticOrigin::parse("https://other.example.localhost").expect("other origin")
}

fn begin_result(fixture: &Fixture, attempt: &str, state: AttemptState) -> BeginAcquisitionResult {
    BeginAcquisitionResult::new(
        AcquisitionAttemptHandle::parse(attempt).expect("acquisition attempt"),
        fixture.instance,
        origin(),
        15_000,
        state,
    )
    .expect("valid begin result")
}

fn acquire_result(renew_after_ms: u64) -> AcquireResult {
    AcquireResult::new(
        LeaseHandle::parse(LEASE).expect("lease"),
        BindingRevision::new(1).expect("revision"),
        origin(),
        renew_after_ms,
        30_000,
        PublicationState::CheckingEndpoint,
    )
    .expect("valid acquire result")
}

fn renew_result(state: PublicationState) -> RenewResult {
    renew_result_after(10_000, state)
}

fn renew_result_after(renew_after_ms: u64, state: PublicationState) -> RenewResult {
    RenewResult::new(
        BindingRevision::new(1).expect("revision"),
        renew_after_ms,
        30_000,
        state,
    )
    .expect("valid renew result")
}

fn wake_barrier_pending<R>(fixture: &Fixture) -> ResponseEnvelope<R> {
    ResponseEnvelope::error(
        fixture.epoch.clone(),
        ProtocolError::new(
            StableErrorCode::WakeBarrierPending,
            "the publisher wake barrier is still being applied",
            None,
        ),
    )
}

fn begin_rebind_result(state: AttemptState, handle: &str) -> BeginRebindResult {
    BeginRebindResult::new(
        RebindAttemptHandle::parse(handle).expect("rebind attempt"),
        origin(),
        15_000,
        state,
    )
    .expect("valid begin rebind")
}

fn replacement_begin_acquisition(fixture: &Fixture) -> PublisherRequest {
    PublisherRequest::BeginAcquisition(BeginAcquisitionArguments {
        expected_project_instance_id: fixture.instance,
        project_locator: AbsolutePath::parse("/work/project").expect("locator"),
        service_name: ServiceName::parse("workbench").expect("service"),
        replace_terminal_attempt_handle: Some(
            AcquisitionAttemptHandle::parse(ATTEMPT_A).expect("acquisition attempt"),
        ),
    })
}

fn replacement_begin_rebind() -> PublisherRequest {
    PublisherRequest::BeginRebind(BeginRebindArguments {
        lease_handle: LeaseHandle::parse(LEASE).expect("lease"),
        expected_binding_revision: BindingRevision::new(1).expect("revision"),
        replace_terminal_attempt_handle: Some(
            RebindAttemptHandle::parse(ATTEMPT_A).expect("rebind attempt"),
        ),
    })
}

fn rebind_result() -> RebindResult {
    RebindResult::new(
        LeaseHandle::parse(LEASE).expect("lease"),
        BindingRevision::new(2).expect("revision"),
        origin(),
        10_000,
        30_000,
        PublicationState::CheckingEndpoint,
    )
    .expect("valid rebind result")
}

fn project(fixture: &Fixture) -> ProjectPublisher {
    fixture
        .client
        .for_project(
            &fixture.installed,
            AbsolutePath::parse("/work/project").expect("locator"),
        )
        .expect("project")
}

#[test]
fn supervisor_timeout_covers_barrier_retries_for_two_complete_rebind_exchanges() {
    let fixture = fixture();
    assert_eq!(
        project(&fixture).command_timeout(),
        Duration::from_secs(101)
    );
}

#[test]
fn stale_installation_snapshot_cannot_roll_back_the_active_daemon_epoch() {
    let fixture = fixture();
    let stale_installation = fixture.installed.clone();
    let current_epoch = DaemonEpoch::from_bytes([9; 16]);
    let current_protocol_info = protocol_info(current_epoch.clone());
    fixture
        .discovery
        .set_protocol_info(current_protocol_info.clone());
    let current_installation = InstalledPublisher::from_verified(
        stale_installation
            .standard_record()
            .expect("standard installation record")
            .clone(),
        stale_installation.daemon_uid(),
        current_protocol_info,
    );

    let current_project = fixture
        .client
        .for_project(
            &current_installation,
            AbsolutePath::parse("/work/project").expect("locator"),
        )
        .expect("current project");
    assert!(current_project.fence.is_current());

    let refreshed_from_stale = fixture
        .client
        .for_project(
            &stale_installation,
            AbsolutePath::parse("/work/project").expect("locator"),
        )
        .expect("stale snapshot refreshed");
    assert_eq!(
        refreshed_from_stale.protocol_info.daemon_epoch(),
        &current_epoch
    );
    assert!(current_project.fence.is_current());
    assert!(refreshed_from_stale.fence.is_current());
}

#[test]
fn concurrent_discovery_cannot_reactivate_an_older_epoch_after_a_newer_observation() {
    let fixture = fixture();
    let stale_installation = fixture.installed.clone();
    let (stale_entered, stale_gate) = fixture.discovery.block_next_protocol_info();
    let stale_client = fixture.client.clone();
    let stale_worker = std::thread::spawn(move || {
        stale_client.for_project(
            &stale_installation,
            AbsolutePath::parse("/work/project").expect("locator"),
        )
    });
    stale_entered
        .recv_timeout(Duration::from_secs(2))
        .expect("stale discovery entered");

    let current_epoch = DaemonEpoch::from_bytes([9; 16]);
    let current_protocol_info = protocol_info(current_epoch.clone());
    fixture
        .discovery
        .set_protocol_info(current_protocol_info.clone());
    let current_installation = InstalledPublisher::from_verified(
        fixture
            .installed
            .standard_record()
            .expect("standard installation record")
            .clone(),
        fixture.installed.daemon_uid(),
        current_protocol_info,
    );
    let current_client = fixture.client;
    let (current_result, current_receiver) = mpsc::sync_channel(1);
    let current_worker = std::thread::spawn(move || {
        current_result
            .send(current_client.for_project(
                &current_installation,
                AbsolutePath::parse("/work/project").expect("locator"),
            ))
            .expect("current result observer");
    });
    assert!(
        current_receiver
            .recv_timeout(Duration::from_millis(100))
            .is_err(),
        "newer discovery must wait until the older observation is activated"
    );

    stale_gate.open();
    let stale_project = stale_worker
        .join()
        .expect("stale discovery worker")
        .expect("stale project");
    let current_project = current_receiver
        .recv_timeout(Duration::from_secs(2))
        .expect("current discovery result")
        .expect("current project");
    current_worker.join().expect("current discovery worker");

    assert!(!stale_project.fence.is_current());
    assert!(current_project.fence.is_current());
    assert_eq!(current_project.protocol_info.daemon_epoch(), &current_epoch);
}

#[test]
fn delayed_old_epoch_acquisition_cannot_commit_after_new_epoch_discovery() {
    let fixture = fixture();
    fixture.transport.push(
        "begin_acquisition",
        &ResponseEnvelope::success(
            fixture.epoch.clone(),
            begin_result(&fixture, ATTEMPT_A, AttemptState::Pending),
        ),
    );
    let prepared = project(&fixture)
        .prepare(ServiceName::parse("workbench").expect("service"))
        .expect("prepare");
    let installed = prepared
        .confirm_origin_installed(&origin())
        .expect("origin installed");
    let listener = TcpListener::bind("127.0.0.1:0").expect("listener");
    let (acquire_entered, acquire_gate) = fixture.transport.push_blocking(
        "acquire",
        &ResponseEnvelope::success(fixture.epoch.clone(), acquire_result(10_000)),
    );
    let acquire_worker = std::thread::spawn(move || installed.acquire(&listener));
    acquire_entered
        .recv_timeout(Duration::from_secs(2))
        .expect("old acquisition entered");

    let current_epoch = DaemonEpoch::from_bytes([9; 16]);
    let current_protocol_info = protocol_info(current_epoch);
    fixture
        .discovery
        .set_protocol_info(current_protocol_info.clone());
    let current_installation = InstalledPublisher::from_verified(
        fixture
            .installed
            .standard_record()
            .expect("standard installation record")
            .clone(),
        fixture.installed.daemon_uid(),
        current_protocol_info,
    );
    let current_project = fixture
        .client
        .for_project(
            &current_installation,
            AbsolutePath::parse("/work/project").expect("locator"),
        )
        .expect("current project");
    assert!(current_project.fence.is_current());

    acquire_gate.open();
    assert!(matches!(
        acquire_worker.join().expect("acquire worker"),
        Err(ClientError::DaemonEpochChanged)
    ));
    assert!(current_project.fence.is_current());
}

fn enqueue_acquisition(fixture: &Fixture, renew_after_ms: u64) {
    fixture.transport.push(
        "begin_acquisition",
        &ResponseEnvelope::success(
            fixture.epoch.clone(),
            begin_result(fixture, ATTEMPT_A, AttemptState::Pending),
        ),
    );
    fixture.transport.push(
        "acquire",
        &ResponseEnvelope::success(fixture.epoch.clone(), acquire_result(renew_after_ms)),
    );
}

fn acquire_lease(fixture: &Fixture, service: &str) -> Lease {
    let prepared = project(fixture)
        .prepare(ServiceName::parse(service).expect("service"))
        .expect("prepare");
    assert_eq!(prepared.attempt_state(), AttemptState::Pending);
    let installed = prepared
        .confirm_origin_installed(&origin())
        .expect("origin installed");
    let listener = TcpListener::bind("127.0.0.1:0").expect("listener");
    installed.acquire(&listener).expect("acquire")
}

fn transport_failure(certainty: DeliveryCertainty) -> TransportFailure {
    TransportFailure::new(
        certainty,
        BackendError::new(BackendErrorKind::Io, "scripted transport failure"),
    )
}

fn release_success(fixture: &Fixture) {
    fixture.transport.push(
        "release",
        &ResponseEnvelope::success(fixture.epoch.clone(), ReleaseResult::released()),
    );
}

#[test]
fn due_renewal_is_owned_by_the_supervisor() {
    let fixture = fixture();
    enqueue_acquisition(&fixture, 0);
    fixture.transport.push(
        "renew",
        &ResponseEnvelope::success(fixture.epoch.clone(), renew_result(PublicationState::Ready)),
    );
    let lease = acquire_lease(&fixture, "workbench");
    fixture.transport.wait_for_requests("renew", 1);
    let snapshot = lease.wait_for_change(0, Duration::from_secs(2));
    assert_eq!(snapshot.publication_state(), PublicationState::Ready);
    release_success(&fixture);
    lease.release().expect("release");
}

#[test]
fn delayed_acquire_response_consumes_margin_and_renews_immediately() {
    let fixture = fixture();
    fixture.transport.push(
        "begin_acquisition",
        &ResponseEnvelope::success(
            fixture.epoch.clone(),
            begin_result(&fixture, ATTEMPT_A, AttemptState::Pending),
        ),
    );
    let prepared = project(&fixture)
        .prepare(ServiceName::parse("workbench").expect("service"))
        .expect("prepare");
    let installed = prepared
        .confirm_origin_installed(&origin())
        .expect("origin installed");
    let listener = TcpListener::bind("127.0.0.1:0").expect("listener");
    let (acquire_entered, acquire_gate) = fixture.transport.push_blocking(
        "acquire",
        &ResponseEnvelope::success(fixture.epoch.clone(), acquire_result(10_000)),
    );
    fixture.transport.push(
        "renew",
        &ResponseEnvelope::success(fixture.epoch.clone(), renew_result(PublicationState::Ready)),
    );
    let acquirer = std::thread::spawn(move || installed.acquire(&listener));
    acquire_entered
        .recv_timeout(Duration::from_secs(2))
        .expect("acquire exchange entered");
    fixture.clock.set_millis(10_001);
    acquire_gate.open();
    let lease = acquirer.join().expect("acquirer thread").expect("acquire");
    fixture.transport.wait_for_requests("renew", 1);
    assert_eq!(
        lease
            .wait_for_change(0, Duration::from_secs(2))
            .publication_state(),
        PublicationState::Ready
    );
    release_success(&fixture);
    lease.release().expect("release");
}

#[test]
fn acquire_response_after_local_expiry_is_released_without_a_supervisor() {
    let fixture = fixture();
    fixture.transport.push(
        "begin_acquisition",
        &ResponseEnvelope::success(
            fixture.epoch.clone(),
            begin_result(&fixture, ATTEMPT_A, AttemptState::Pending),
        ),
    );
    let prepared = project(&fixture)
        .prepare(ServiceName::parse("workbench").expect("service"))
        .expect("prepare");
    let installed = prepared
        .confirm_origin_installed(&origin())
        .expect("origin installed");
    let listener = TcpListener::bind("127.0.0.1:0").expect("listener");
    let (acquire_entered, acquire_gate) = fixture.transport.push_blocking(
        "acquire",
        &ResponseEnvelope::success(fixture.epoch.clone(), acquire_result(10_000)),
    );
    release_success(&fixture);
    let acquirer = std::thread::spawn(move || installed.acquire(&listener));
    acquire_entered
        .recv_timeout(Duration::from_secs(2))
        .expect("acquire exchange entered");
    fixture.clock.set_millis(30_001);
    acquire_gate.open();
    assert!(matches!(
        acquirer.join().expect("acquirer thread"),
        Err(ClientError::LeaseExpired)
    ));
    assert_eq!(fixture.transport.frames("renew").len(), 0);
    assert_eq!(fixture.transport.frames("release").len(), 1);
}

#[test]
fn invalid_acquire_success_is_released_without_a_supervisor() {
    let fixture = fixture();
    fixture.transport.push(
        "begin_acquisition",
        &ResponseEnvelope::success(
            fixture.epoch.clone(),
            begin_result(&fixture, ATTEMPT_A, AttemptState::Pending),
        ),
    );
    let prepared = project(&fixture)
        .prepare(ServiceName::parse("workbench").expect("service"))
        .expect("prepare");
    let installed = prepared
        .confirm_origin_installed(&origin())
        .expect("origin installed");
    let mismatched = AcquireResult::new(
        LeaseHandle::parse(LEASE).expect("lease"),
        BindingRevision::new(1).expect("revision"),
        SemanticOrigin::parse("https://other.example.localhost").expect("other origin"),
        10_000,
        30_000,
        PublicationState::CheckingEndpoint,
    )
    .expect("valid mismatched acquire result");
    fixture.transport.push(
        "acquire",
        &ResponseEnvelope::success(fixture.epoch.clone(), mismatched),
    );
    release_success(&fixture);
    let listener = TcpListener::bind("127.0.0.1:0").expect("listener");
    assert!(matches!(
        installed.acquire(&listener),
        Err(ClientError::OriginChanged)
    ));
    assert_eq!(fixture.transport.frames("release").len(), 1);
}

#[test]
fn wake_failure_during_acquire_startup_releases_the_committed_lease() {
    let fixture = fixture();
    enqueue_acquisition(&fixture, 10_000);
    release_success(&fixture);
    let prepared = project(&fixture)
        .prepare(ServiceName::parse("workbench").expect("service"))
        .expect("prepare");
    let installed = prepared
        .confirm_origin_installed(&origin())
        .expect("origin installed");
    let listener = TcpListener::bind("127.0.0.1:0").expect("listener");
    fixture.wakes.fail_next_registration();
    assert!(matches!(
        installed.acquire(&listener),
        Err(ClientError::Wake(WakeError::Failed(_)))
    ));
    assert_eq!(fixture.transport.frames("release").len(), 1);
}

#[test]
fn post_acquire_clock_failure_still_releases_the_committed_lease() {
    let fixture = fixture();
    fixture.transport.push(
        "begin_acquisition",
        &ResponseEnvelope::success(
            fixture.epoch.clone(),
            begin_result(&fixture, ATTEMPT_A, AttemptState::Pending),
        ),
    );
    let prepared = project(&fixture)
        .prepare(ServiceName::parse("workbench").expect("service"))
        .expect("prepare");
    let installed = prepared
        .confirm_origin_installed(&origin())
        .expect("origin installed");
    let listener = TcpListener::bind("127.0.0.1:0").expect("listener");
    let (acquire_entered, acquire_gate) = fixture.transport.push_blocking(
        "acquire",
        &ResponseEnvelope::success(fixture.epoch.clone(), acquire_result(10_000)),
    );
    release_success(&fixture);
    let acquirer = std::thread::spawn(move || installed.acquire(&listener));
    acquire_entered
        .recv_timeout(Duration::from_secs(2))
        .expect("acquire exchange entered");
    fixture.clock.fail_next();
    acquire_gate.open();
    assert!(matches!(
        acquirer.join().expect("acquirer thread"),
        Err(ClientError::Clock(ClockError::Unavailable))
    ));
    assert_eq!(fixture.transport.frames("release").len(), 1);
}

#[test]
fn wake_triggers_immediate_supervisor_renewal() {
    let fixture = fixture();
    enqueue_acquisition(&fixture, 10_000);
    let lease = acquire_lease(&fixture, "workbench");
    fixture.transport.push(
        "renew",
        &ResponseEnvelope::success(
            fixture.epoch.clone(),
            renew_result(PublicationState::EndpointUnhealthy),
        ),
    );
    fixture.wakes.resume(0);
    fixture.transport.wait_for_requests("renew", 1);
    let snapshot = lease.wait_for_change(0, Duration::from_secs(2));
    assert_eq!(
        snapshot.publication_state(),
        PublicationState::EndpointUnhealthy
    );
    release_success(&fixture);
    lease.release().expect("release");
}

#[test]
fn definitively_unsent_renewal_stays_active_and_retries_before_expiry() {
    let fixture = fixture();
    enqueue_acquisition(&fixture, 10_000);
    let lease = acquire_lease(&fixture, "workbench");
    fixture
        .transport
        .push_error("renew", transport_failure(DeliveryCertainty::NotSent));
    fixture
        .transport
        .push_error("renew", transport_failure(DeliveryCertainty::NotSent));

    fixture.wakes.resume(0);
    fixture.transport.wait_for_requests("renew", 2);
    lease.supervisor.synchronize().expect("renewal settled");
    assert_eq!(lease.snapshot().state(), LeaseState::Active);

    fixture.transport.push(
        "renew",
        &ResponseEnvelope::success(fixture.epoch.clone(), renew_result(PublicationState::Ready)),
    );
    fixture.clock.set_millis(1_000);
    lease.supervisor.synchronize().expect("scheduled retry");

    let renew_frames = fixture.transport.frames("renew");
    assert_eq!(renew_frames.len(), 3);
    assert_eq!(renew_frames[0], renew_frames[1]);
    assert_eq!(renew_frames[1], renew_frames[2]);
    assert_eq!(lease.snapshot().state(), LeaseState::Active);
    assert_eq!(
        lease.snapshot().publication_state(),
        PublicationState::Ready
    );
    release_success(&fixture);
    lease.release().expect("release");
}

#[test]
fn definitively_unsent_renewal_keeps_only_the_original_expiry() {
    let fixture = fixture();
    enqueue_acquisition(&fixture, 10_000);
    let lease = acquire_lease(&fixture, "workbench");
    fixture
        .transport
        .push_error("renew", transport_failure(DeliveryCertainty::NotSent));
    fixture
        .transport
        .push_error("renew", transport_failure(DeliveryCertainty::NotSent));

    fixture.wakes.resume(0);
    fixture.transport.wait_for_requests("renew", 2);
    lease.supervisor.synchronize().expect("renewal settled");
    assert_eq!(lease.snapshot().state(), LeaseState::Active);

    fixture.clock.set_millis(30_001);
    fixture.wakes.resume(0);
    assert_eq!(
        lease.wait_for_change(0, Duration::from_secs(2)).state(),
        LeaseState::ReacquisitionRequired(ReacquisitionReason::LeaseLost)
    );
    assert_eq!(fixture.transport.frames("renew").len(), 2);
}

#[test]
fn wake_barrier_pending_renewal_retries_exactly_until_success() {
    let fixture = fixture();
    enqueue_acquisition(&fixture, 10_000);
    let lease = acquire_lease(&fixture, "workbench");
    fixture
        .transport
        .push("renew", &wake_barrier_pending::<RenewResult>(&fixture));
    fixture
        .transport
        .push("renew", &wake_barrier_pending::<RenewResult>(&fixture));

    fixture.wakes.resume(0);
    fixture.transport.wait_for_requests("renew", 2);
    lease.supervisor.synchronize().expect("renewal settled");
    assert_eq!(lease.snapshot().state(), LeaseState::Active);

    fixture.transport.push(
        "renew",
        &ResponseEnvelope::success(fixture.epoch.clone(), renew_result(PublicationState::Ready)),
    );
    fixture.clock.set_millis(1_000);
    lease.supervisor.synchronize().expect("scheduled retry");

    let renew_frames = fixture.transport.frames("renew");
    assert_eq!(renew_frames.len(), 3);
    assert_eq!(renew_frames[0], renew_frames[1]);
    assert_eq!(renew_frames[1], renew_frames[2]);
    assert_eq!(lease.snapshot().state(), LeaseState::Active);
    assert_eq!(
        lease.snapshot().publication_state(),
        PublicationState::Ready
    );
    release_success(&fixture);
    lease.release().expect("release");
}

#[test]
fn wake_barrier_pending_renewal_preserves_only_original_expiry() {
    let fixture = fixture();
    enqueue_acquisition(&fixture, 10_000);
    let lease = acquire_lease(&fixture, "workbench");
    fixture
        .transport
        .push("renew", &wake_barrier_pending::<RenewResult>(&fixture));
    fixture
        .transport
        .push("renew", &wake_barrier_pending::<RenewResult>(&fixture));

    fixture.wakes.resume(0);
    fixture.transport.wait_for_requests("renew", 2);
    lease.supervisor.synchronize().expect("renewal settled");
    assert_eq!(lease.snapshot().state(), LeaseState::Active);

    fixture.clock.set_millis(30_001);
    fixture.wakes.resume(0);
    assert_eq!(
        lease.wait_for_change(0, Duration::from_secs(2)).state(),
        LeaseState::ReacquisitionRequired(ReacquisitionReason::LeaseLost)
    );
    assert_eq!(fixture.transport.frames("renew").len(), 2);
}

#[test]
fn ambiguous_renewal_still_makes_authority_uncertain() {
    let fixture = fixture();
    enqueue_acquisition(&fixture, 10_000);
    let lease = acquire_lease(&fixture, "workbench");
    fixture.transport.push_error(
        "renew",
        transport_failure(DeliveryCertainty::OutcomeUnknown),
    );
    fixture.transport.push_error(
        "renew",
        transport_failure(DeliveryCertainty::OutcomeUnknown),
    );

    fixture.wakes.resume(0);
    assert_eq!(
        lease.wait_for_change(0, Duration::from_secs(2)).state(),
        LeaseState::AuthorityUncertain
    );
    assert_eq!(fixture.transport.frames("renew").len(), 2);
}

#[test]
fn wake_monitor_failure_makes_authority_uncertain_and_stops_operations() {
    let fixture = fixture();
    enqueue_acquisition(&fixture, 10_000);
    let lease = acquire_lease(&fixture, "workbench");
    fixture.wakes.fail(0);
    assert_eq!(
        lease.wait_for_change(0, Duration::from_secs(2)).state(),
        LeaseState::AuthorityUncertain
    );
    assert!(matches!(
        lease.prepare_rebind(),
        Err(ClientError::AuthorityUncertain)
    ));
    assert!(fixture.transport.frames("begin_rebind").is_empty());
}

#[test]
fn wake_after_local_expiry_requires_reacquisition_without_renewing() {
    let fixture = fixture();
    enqueue_acquisition(&fixture, 10_000);
    let lease = acquire_lease(&fixture, "workbench");
    fixture.clock.set_millis(30_001);
    fixture.wakes.resume(0);
    assert_eq!(
        lease.wait_for_change(0, Duration::from_secs(2)).state(),
        LeaseState::ReacquisitionRequired(ReacquisitionReason::LeaseLost)
    );
    assert!(fixture.transport.frames("renew").is_empty());
}

#[test]
fn wake_renewal_precedes_a_new_readiness_wait() {
    let fixture = fixture();
    enqueue_acquisition(&fixture, 10_000);
    let lease = acquire_lease(&fixture, "workbench");
    fixture.transport.push(
        "renew",
        &ResponseEnvelope::success(
            fixture.epoch.clone(),
            renew_result(PublicationState::CheckingEndpoint),
        ),
    );
    fixture.transport.push(
        "wait_ready",
        &ResponseEnvelope::success(
            fixture.epoch.clone(),
            WaitReadyResult {
                binding_revision: BindingRevision::new(1).expect("revision"),
                origin: origin(),
                publication_state: ReadyState::Ready,
            },
        ),
    );
    fixture.wakes.resume(0);
    assert!(matches!(
        lease.wait_ready().expect("wait after wake"),
        WaitOutcome::Ready(_)
    ));
    let operations = fixture
        .transport
        .requests
        .lock()
        .expect("recorded requests")
        .iter()
        .filter(|request| request.operation == "renew" || request.operation == "wait_ready")
        .map(|request| request.operation.clone())
        .collect::<Vec<_>>();
    assert_eq!(operations, ["renew".to_owned(), "wait_ready".to_owned()]);
    release_success(&fixture);
    lease.release().expect("release");
}

#[test]
fn begin_operations_replay_byte_identical_ambiguous_requests() {
    let fixture = fixture();
    fixture.transport.push_error(
        "begin_acquisition",
        transport_failure(DeliveryCertainty::OutcomeUnknown),
    );
    fixture.transport.push(
        "begin_acquisition",
        &ResponseEnvelope::success(
            fixture.epoch.clone(),
            begin_result(&fixture, ATTEMPT_A, AttemptState::Pending),
        ),
    );
    let prepared = project(&fixture)
        .prepare(ServiceName::parse("workbench").expect("service"))
        .expect("prepare after ambiguous delivery");
    let begin_acquisition = fixture.transport.recorded("begin_acquisition");
    assert_eq!(begin_acquisition.len(), 2);
    assert_eq!(begin_acquisition[0].frame, begin_acquisition[1].frame);
    assert!(
        begin_acquisition
            .iter()
            .all(|request| request.listener_fd.is_none())
    );

    fixture.transport.push(
        "acquire",
        &ResponseEnvelope::success(fixture.epoch.clone(), acquire_result(10_000)),
    );
    let installed = prepared
        .confirm_origin_installed(&origin())
        .expect("origin installed");
    let listener = TcpListener::bind("127.0.0.1:0").expect("listener");
    let lease = installed.acquire(&listener).expect("acquire");

    fixture.transport.push_error(
        "begin_rebind",
        transport_failure(DeliveryCertainty::OutcomeUnknown),
    );
    fixture.transport.push(
        "begin_rebind",
        &ResponseEnvelope::success(
            fixture.epoch.clone(),
            begin_rebind_result(AttemptState::Pending, ATTEMPT_B),
        ),
    );
    lease
        .prepare_rebind()
        .expect("prepare rebind after ambiguous delivery");
    let begin_rebind = fixture.transport.recorded("begin_rebind");
    assert_eq!(begin_rebind.len(), 2);
    assert_eq!(begin_rebind[0].frame, begin_rebind[1].frame);
    assert!(
        begin_rebind
            .iter()
            .all(|request| request.listener_fd.is_none())
    );

    release_success(&fixture);
    lease.release().expect("release");
}

#[test]
fn begin_replay_preserves_delivery_certainty_and_stops_on_fatal_failure() {
    let ambiguous_fixture = fixture();
    ambiguous_fixture.transport.push_error(
        "begin_acquisition",
        transport_failure(DeliveryCertainty::OutcomeUnknown),
    );
    ambiguous_fixture.transport.push_error(
        "begin_acquisition",
        transport_failure(DeliveryCertainty::NotSent),
    );
    assert!(matches!(
        project(&ambiguous_fixture).prepare(ServiceName::parse("workbench").expect("service")),
        Err(ClientError::Transport(TransportFailure {
            certainty: DeliveryCertainty::OutcomeUnknown,
            ..
        }))
    ));
    let ambiguous_frames = ambiguous_fixture.transport.frames("begin_acquisition");
    assert_eq!(ambiguous_frames.len(), 2);
    assert_eq!(ambiguous_frames[0], ambiguous_frames[1]);

    let fatal_fixture = fixture();
    fatal_fixture.transport.push_error(
        "begin_acquisition",
        transport_failure(DeliveryCertainty::Fatal),
    );
    assert!(matches!(
        project(&fatal_fixture).prepare(ServiceName::parse("workbench").expect("service")),
        Err(ClientError::Transport(TransportFailure {
            certainty: DeliveryCertainty::Fatal,
            ..
        }))
    ));
    assert_eq!(fatal_fixture.transport.frames("begin_acquisition").len(), 1);
}

#[test]
fn ambiguous_begin_replacements_are_not_replayed() {
    let fixture = fixture();
    let project = project(&fixture);
    fixture.transport.push_error(
        "begin_acquisition",
        transport_failure(DeliveryCertainty::OutcomeUnknown),
    );
    assert!(matches!(
        project.exchange::<BeginAcquisitionResult>(
            replacement_begin_acquisition(&fixture),
            None,
            None,
        ),
        Err(ClientError::Transport(TransportFailure {
            certainty: DeliveryCertainty::OutcomeUnknown,
            ..
        }))
    ));
    let acquisition = fixture.transport.recorded("begin_acquisition");
    assert_eq!(acquisition.len(), 1);
    assert!(acquisition[0].listener_fd.is_none());

    fixture.transport.push_error(
        "begin_rebind",
        transport_failure(DeliveryCertainty::OutcomeUnknown),
    );
    assert!(matches!(
        project.exchange::<BeginRebindResult>(replacement_begin_rebind(), None, None),
        Err(ClientError::Transport(TransportFailure {
            certainty: DeliveryCertainty::OutcomeUnknown,
            ..
        }))
    ));
    let rebind = fixture.transport.recorded("begin_rebind");
    assert_eq!(rebind.len(), 1);
    assert!(rebind[0].listener_fd.is_none());
}

#[test]
fn wake_barrier_retry_preserves_begin_replacement_ambiguity_rules() {
    let fixture = fixture();
    let project = project(&fixture);
    fixture.transport.push(
        "begin_acquisition",
        &wake_barrier_pending::<BeginAcquisitionResult>(&fixture),
    );
    fixture.transport.push_error(
        "begin_acquisition",
        transport_failure(DeliveryCertainty::OutcomeUnknown),
    );

    assert!(matches!(
        project.exchange::<BeginAcquisitionResult>(
            replacement_begin_acquisition(&fixture),
            None,
            None,
        ),
        Err(ClientError::Transport(TransportFailure {
            certainty: DeliveryCertainty::OutcomeUnknown,
            ..
        }))
    ));
    let requests = fixture.transport.recorded("begin_acquisition");
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].frame, requests[1].frame);
    assert!(requests.iter().all(|request| request.listener_fd.is_none()));
}

#[test]
fn definitively_unsent_begin_replacements_retry_byte_identically() {
    let fixture = fixture();
    let project = project(&fixture);
    fixture.transport.push_error(
        "begin_acquisition",
        transport_failure(DeliveryCertainty::NotSent),
    );
    fixture.transport.push(
        "begin_acquisition",
        &ResponseEnvelope::success(
            fixture.epoch.clone(),
            begin_result(&fixture, ATTEMPT_B, AttemptState::Pending),
        ),
    );
    project
        .exchange::<BeginAcquisitionResult>(replacement_begin_acquisition(&fixture), None, None)
        .expect("retry definitively unsent acquisition replacement");
    let acquisition = fixture.transport.recorded("begin_acquisition");
    assert_eq!(acquisition.len(), 2);
    assert_eq!(acquisition[0].frame, acquisition[1].frame);
    assert!(
        acquisition
            .iter()
            .all(|request| request.listener_fd.is_none())
    );

    fixture.transport.push_error(
        "begin_rebind",
        transport_failure(DeliveryCertainty::NotSent),
    );
    fixture.transport.push(
        "begin_rebind",
        &ResponseEnvelope::success(
            fixture.epoch.clone(),
            begin_rebind_result(AttemptState::Pending, ATTEMPT_B),
        ),
    );
    project
        .exchange::<BeginRebindResult>(replacement_begin_rebind(), None, None)
        .expect("retry definitively unsent rebind replacement");
    let rebind = fixture.transport.recorded("begin_rebind");
    assert_eq!(rebind.len(), 2);
    assert_eq!(rebind[0].frame, rebind[1].frame);
    assert!(rebind.iter().all(|request| request.listener_fd.is_none()));
}

#[test]
fn wake_barrier_pending_acquire_reuses_exact_frame_and_listener() {
    let fixture = fixture();
    fixture.transport.push(
        "begin_acquisition",
        &ResponseEnvelope::success(
            fixture.epoch.clone(),
            begin_result(&fixture, ATTEMPT_A, AttemptState::Pending),
        ),
    );
    fixture
        .transport
        .push("acquire", &wake_barrier_pending::<AcquireResult>(&fixture));
    fixture.transport.push(
        "acquire",
        &ResponseEnvelope::success(fixture.epoch.clone(), acquire_result(10_000)),
    );
    let installed = project(&fixture)
        .prepare(ServiceName::parse("workbench").expect("service"))
        .expect("prepare")
        .confirm_origin_installed(&origin())
        .expect("origin installed");
    let listener = TcpListener::bind("127.0.0.1:0").expect("listener");
    let lease = installed.acquire(&listener).expect("acquire after barrier");

    let requests = fixture.transport.recorded("acquire");
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].frame, requests[1].frame);
    assert!(requests[0].listener_fd.is_some());
    assert_eq!(requests[0].listener_fd, requests[1].listener_fd);
    release_success(&fixture);
    lease.release().expect("release");
}

#[test]
fn acquire_renew_and_rebind_replay_byte_identical_ambiguous_requests() {
    let fixture = fixture();
    fixture.transport.push(
        "begin_acquisition",
        &ResponseEnvelope::success(
            fixture.epoch.clone(),
            begin_result(&fixture, ATTEMPT_A, AttemptState::Pending),
        ),
    );
    fixture.transport.push_error(
        "acquire",
        transport_failure(DeliveryCertainty::OutcomeUnknown),
    );
    fixture.transport.push(
        "acquire",
        &ResponseEnvelope::success(fixture.epoch.clone(), acquire_result(10_000)),
    );
    let lease = acquire_lease(&fixture, "workbench");
    let acquire_frames = fixture.transport.frames("acquire");
    assert_eq!(acquire_frames.len(), 2);
    assert_eq!(acquire_frames[0], acquire_frames[1]);
    let acquire_requests = fixture.transport.recorded("acquire");
    assert_eq!(
        acquire_requests[0].listener_fd,
        acquire_requests[1].listener_fd
    );
    assert!(acquire_requests[0].listener_fd.is_some());

    fixture.transport.push_error(
        "renew",
        transport_failure(DeliveryCertainty::OutcomeUnknown),
    );
    fixture.transport.push(
        "renew",
        &ResponseEnvelope::success(fixture.epoch.clone(), renew_result(PublicationState::Ready)),
    );
    fixture.wakes.resume(0);
    fixture.transport.wait_for_requests("renew", 2);
    let renew_frames = fixture.transport.frames("renew");
    assert_eq!(renew_frames[0], renew_frames[1]);

    fixture.transport.push(
        "begin_rebind",
        &ResponseEnvelope::success(
            fixture.epoch.clone(),
            begin_rebind_result(AttemptState::Pending, ATTEMPT_B),
        ),
    );
    let candidate = lease
        .prepare_rebind()
        .expect("prepare rebind")
        .confirm_origin_installed(&origin())
        .expect("candidate origin");
    fixture.transport.push_error(
        "rebind",
        transport_failure(DeliveryCertainty::OutcomeUnknown),
    );
    fixture.transport.push(
        "rebind",
        &ResponseEnvelope::success(fixture.epoch.clone(), rebind_result()),
    );
    let listener = TcpListener::bind("127.0.0.1:0").expect("candidate listener");
    lease.rebind(candidate, &listener).expect("rebind");
    let rebind_frames = fixture.transport.frames("rebind");
    assert_eq!(rebind_frames.len(), 2);
    assert_eq!(rebind_frames[0], rebind_frames[1]);
    let rebind_requests = fixture.transport.recorded("rebind");
    assert_eq!(
        rebind_requests[0].listener_fd,
        rebind_requests[1].listener_fd
    );
    assert!(rebind_requests[0].listener_fd.is_some());

    release_success(&fixture);
    lease.release().expect("release");
}

#[test]
fn exact_replay_preserves_an_ambiguous_first_delivery() {
    let fixture = fixture();
    enqueue_acquisition(&fixture, 10_000);
    let lease = acquire_lease(&fixture, "workbench");
    fixture.transport.push(
        "begin_rebind",
        &ResponseEnvelope::success(
            fixture.epoch.clone(),
            begin_rebind_result(AttemptState::Pending, ATTEMPT_B),
        ),
    );
    let candidate = lease
        .prepare_rebind()
        .expect("prepare rebind")
        .confirm_origin_installed(&origin())
        .expect("candidate origin");
    fixture.transport.push_error(
        "rebind",
        transport_failure(DeliveryCertainty::OutcomeUnknown),
    );
    fixture
        .transport
        .push_error("rebind", transport_failure(DeliveryCertainty::NotSent));
    let listener = TcpListener::bind("127.0.0.1:0").expect("candidate listener");
    assert!(matches!(
        lease.rebind(candidate, &listener),
        Err(ClientError::Transport(TransportFailure {
            certainty: DeliveryCertainty::OutcomeUnknown,
            ..
        }))
    ));
    assert_eq!(
        lease.wait_for_change(0, Duration::from_secs(2)).state(),
        LeaseState::AuthorityUncertain
    );
    let rebind_frames = fixture.transport.frames("rebind");
    assert_eq!(rebind_frames.len(), 2);
    assert_eq!(rebind_frames[0], rebind_frames[1]);
}

#[test]
fn invalid_rebind_success_makes_authority_uncertain() {
    let fixture = fixture();
    enqueue_acquisition(&fixture, 10_000);
    let lease = acquire_lease(&fixture, "workbench");
    fixture.transport.push(
        "begin_rebind",
        &ResponseEnvelope::success(
            fixture.epoch.clone(),
            begin_rebind_result(AttemptState::Pending, ATTEMPT_B),
        ),
    );
    let candidate = lease
        .prepare_rebind()
        .expect("prepare rebind")
        .confirm_origin_installed(&origin())
        .expect("candidate origin");
    let invalid = RebindResult::new(
        LeaseHandle::parse(LEASE).expect("lease"),
        BindingRevision::new(2).expect("revision"),
        other_origin(),
        10_000,
        30_000,
        PublicationState::CheckingEndpoint,
    )
    .expect("valid invalid successor");
    fixture.transport.push(
        "rebind",
        &ResponseEnvelope::success(fixture.epoch.clone(), invalid),
    );
    let listener = TcpListener::bind("127.0.0.1:0").expect("candidate listener");
    assert!(matches!(
        lease.rebind(candidate, &listener),
        Err(ClientError::RebindResultMismatch)
    ));
    assert_eq!(
        lease.wait_for_change(0, Duration::from_secs(2)).state(),
        LeaseState::AuthorityUncertain
    );
}

#[test]
fn begin_rebind_origin_mismatch_makes_authority_uncertain() {
    let fixture = fixture();
    enqueue_acquisition(&fixture, 10_000);
    let lease = acquire_lease(&fixture, "workbench");
    let mismatched = BeginRebindResult::new(
        RebindAttemptHandle::parse(ATTEMPT_B).expect("rebind attempt"),
        other_origin(),
        15_000,
        AttemptState::Pending,
    )
    .expect("valid mismatched begin rebind");
    fixture.transport.push(
        "begin_rebind",
        &ResponseEnvelope::success(fixture.epoch.clone(), mismatched),
    );

    assert!(matches!(
        lease.prepare_rebind(),
        Err(ClientError::RebindResultMismatch)
    ));
    assert_eq!(lease.snapshot().state(), LeaseState::AuthorityUncertain);
}

#[test]
fn started_rebind_timeout_fails_closed_and_late_success_cannot_restore_active() {
    let fixture = fixture();
    enqueue_acquisition(&fixture, 10_000);
    let lease = acquire_lease(&fixture, "workbench");
    fixture.transport.push(
        "begin_rebind",
        &ResponseEnvelope::success(
            fixture.epoch.clone(),
            begin_rebind_result(AttemptState::Pending, ATTEMPT_B),
        ),
    );
    let candidate = lease
        .prepare_rebind()
        .expect("prepare rebind")
        .confirm_origin_installed(&origin())
        .expect("candidate origin");
    let (entered, gate) = fixture.transport.push_blocking(
        "rebind",
        &ResponseEnvelope::success(fixture.epoch.clone(), rebind_result()),
    );
    let listener = TcpListener::bind("127.0.0.1:0").expect("candidate listener");
    let mut timed_lease = lease.clone();
    timed_lease
        .supervisor
        .set_command_timeout(Duration::from_millis(500));
    let worker = std::thread::spawn(move || timed_lease.rebind(candidate, &listener));
    entered
        .recv_timeout(Duration::from_secs(2))
        .expect("rebind exchange entered");

    assert!(matches!(
        worker.join().expect("rebind caller"),
        Err(ClientError::SupervisorTimeout)
    ));
    assert_eq!(lease.snapshot().state(), LeaseState::AuthorityUncertain);
    gate.open();
    lease
        .supervisor
        .join_for_test()
        .expect("supervisor completion");
    assert_eq!(lease.snapshot().state(), LeaseState::AuthorityUncertain);
}

#[test]
fn timed_out_rebind_queued_behind_renewal_is_abandoned() {
    let fixture = fixture();
    enqueue_acquisition(&fixture, 10_000);
    let lease = acquire_lease(&fixture, "workbench");
    fixture.transport.push(
        "begin_rebind",
        &ResponseEnvelope::success(
            fixture.epoch.clone(),
            begin_rebind_result(AttemptState::Pending, ATTEMPT_B),
        ),
    );
    let candidate = lease
        .prepare_rebind()
        .expect("prepare rebind")
        .confirm_origin_installed(&origin())
        .expect("candidate origin");
    let (renew_entered, renew_gate) = fixture.transport.push_blocking(
        "renew",
        &ResponseEnvelope::success(
            fixture.epoch.clone(),
            renew_result(PublicationState::CheckingEndpoint),
        ),
    );
    fixture.wakes.resume(0);
    renew_entered
        .recv_timeout(Duration::from_secs(2))
        .expect("renew exchange entered");

    let mut timed_lease = lease.clone();
    timed_lease.supervisor.set_command_timeout(Duration::ZERO);
    let listener = TcpListener::bind("127.0.0.1:0").expect("candidate listener");
    assert!(matches!(
        timed_lease.rebind(candidate, &listener),
        Err(ClientError::SupervisorTimeout)
    ));
    assert_eq!(lease.snapshot().state(), LeaseState::AuthorityUncertain);

    renew_gate.open();
    lease
        .supervisor
        .join_for_test()
        .expect("supervisor completion");
    assert!(fixture.transport.frames("rebind").is_empty());
    assert_eq!(lease.snapshot().state(), LeaseState::AuthorityUncertain);
}

#[test]
fn begin_rebind_timeout_does_not_change_lease_authority() {
    let fixture = fixture();
    enqueue_acquisition(&fixture, 10_000);
    let lease = acquire_lease(&fixture, "workbench");
    let (entered, gate) = fixture.transport.push_blocking(
        "begin_rebind",
        &ResponseEnvelope::success(
            fixture.epoch.clone(),
            begin_rebind_result(AttemptState::Pending, ATTEMPT_B),
        ),
    );
    let mut timed_lease = lease.clone();
    timed_lease
        .supervisor
        .set_command_timeout(Duration::from_millis(500));
    let worker = std::thread::spawn(move || timed_lease.prepare_rebind());
    entered
        .recv_timeout(Duration::from_secs(2))
        .expect("begin rebind exchange entered");

    assert!(matches!(
        worker.join().expect("begin rebind caller"),
        Err(ClientError::SupervisorTimeout)
    ));
    assert_eq!(lease.snapshot().state(), LeaseState::Active);

    gate.open();
    fixture.transport.push(
        "begin_rebind",
        &ResponseEnvelope::success(
            fixture.epoch.clone(),
            begin_rebind_result(AttemptState::Pending, ATTEMPT_B),
        ),
    );
    let prepared = lease.prepare_rebind().expect("retry begin rebind");
    assert_eq!(prepared.origin(), &origin());
    assert_eq!(lease.snapshot().state(), LeaseState::Active);
    release_success(&fixture);
    lease.release().expect("release");
}

#[test]
fn epoch_change_invalidates_every_lease_in_the_client_session() {
    let fixture = fixture();
    enqueue_acquisition(&fixture, 10_000);
    let first = acquire_lease(&fixture, "workbench-a");
    enqueue_acquisition(&fixture, 10_000);
    let second = acquire_lease(&fixture, "workbench-b");
    let changed_epoch = DaemonEpoch::from_bytes([9; 16]);
    fixture.transport.push(
        "wait_ready",
        &ResponseEnvelope::success(
            changed_epoch,
            WaitReadyResult {
                binding_revision: BindingRevision::new(1).expect("revision"),
                origin: origin(),
                publication_state: ReadyState::Ready,
            },
        ),
    );
    let WaitOutcome::ReacquisitionRequired(reacquisition) =
        first.wait_ready().expect("typed epoch loss")
    else {
        panic!("expected epoch reacquisition");
    };
    assert_eq!(
        reacquisition.reason,
        ReacquisitionReason::DaemonEpochChanged
    );
    assert_eq!(
        second.wait_for_change(0, Duration::from_secs(2)).state(),
        LeaseState::ReacquisitionRequired(ReacquisitionReason::DaemonEpochChanged)
    );
}

#[test]
fn clock_regression_fails_every_lease_in_the_client_session_closed() {
    let fixture = fixture();
    enqueue_acquisition(&fixture, 10_000);
    let first = acquire_lease(&fixture, "workbench-a");
    enqueue_acquisition(&fixture, 10_000);
    let second = acquire_lease(&fixture, "workbench-b");

    fixture.clock.set_millis(100);
    fixture
        .client
        .inner
        .now()
        .expect("establish later clock observation");

    fixture.clock.set_millis(50);
    assert!(matches!(
        first.wait_ready(),
        Err(ClientError::AuthorityUncertain)
    ));
    assert_eq!(
        second.wait_for_change(0, Duration::from_secs(2)).state(),
        LeaseState::AuthorityUncertain
    );
    assert!(fixture.transport.frames("wait_ready").is_empty());
}

#[test]
fn lease_lost_is_local_to_the_affected_supervisor() {
    let fixture = fixture();
    enqueue_acquisition(&fixture, 10_000);
    let first = acquire_lease(&fixture, "workbench-a");
    enqueue_acquisition(&fixture, 10_000);
    let second = acquire_lease(&fixture, "workbench-b");
    fixture.transport.push(
        "renew",
        &ResponseEnvelope::<RenewResult>::error(
            fixture.epoch.clone(),
            ProtocolError::new(StableErrorCode::LeaseLost, "expired", None),
        ),
    );
    fixture.wakes.resume(0);
    assert_eq!(
        first.wait_for_change(0, Duration::from_secs(2)).state(),
        LeaseState::ReacquisitionRequired(ReacquisitionReason::LeaseLost)
    );
    assert_eq!(second.snapshot().state(), LeaseState::Active);
    release_success(&fixture);
    second.release().expect("release unaffected lease");
}

#[test]
fn blocked_wait_ready_does_not_starve_wake_renewal() {
    let fixture = fixture();
    enqueue_acquisition(&fixture, 10_000);
    let lease = acquire_lease(&fixture, "workbench");
    let (wait_entered, wait_gate) = fixture.transport.push_blocking(
        "wait_ready",
        &ResponseEnvelope::success(
            fixture.epoch.clone(),
            WaitReadyResult {
                binding_revision: BindingRevision::new(1).expect("revision"),
                origin: origin(),
                publication_state: ReadyState::Ready,
            },
        ),
    );
    let waiting_lease = lease.clone();
    let waiter = std::thread::spawn(move || waiting_lease.wait_ready());
    wait_entered
        .recv_timeout(Duration::from_secs(2))
        .expect("wait exchange entered");
    fixture.transport.push(
        "renew",
        &ResponseEnvelope::success(
            fixture.epoch.clone(),
            renew_result(PublicationState::EndpointUnhealthy),
        ),
    );
    fixture.wakes.resume(0);
    fixture.transport.wait_for_requests("renew", 1);
    assert_eq!(
        lease
            .wait_for_change(0, Duration::from_secs(2))
            .publication_state(),
        PublicationState::EndpointUnhealthy
    );
    wait_gate.open();
    assert!(matches!(
        waiter.join().expect("waiter thread").expect("wait result"),
        WaitOutcome::Ready(_)
    ));
    release_success(&fixture);
    lease.release().expect("release");
}

#[test]
fn completed_release_is_not_overwritten_by_an_in_flight_wait() {
    let fixture = fixture();
    enqueue_acquisition(&fixture, 10_000);
    let lease = acquire_lease(&fixture, "workbench");
    let observer = lease.clone();
    let (wait_entered, wait_gate) = fixture.transport.push_blocking(
        "wait_ready",
        &ResponseEnvelope::<WaitReadyResult>::error(
            fixture.epoch.clone(),
            ProtocolError::new(StableErrorCode::LeaseLost, "released lease", None),
        ),
    );
    let waiting_lease = lease.clone();
    let waiter = std::thread::spawn(move || waiting_lease.wait_ready());
    wait_entered
        .recv_timeout(Duration::from_secs(2))
        .expect("wait exchange entered");

    release_success(&fixture);
    lease.release().expect("release");
    assert_eq!(observer.snapshot().state(), LeaseState::Released);
    wait_gate.open();
    assert!(matches!(
        waiter.join().expect("waiter thread"),
        Err(ClientError::LeaseInactive)
    ));
    assert_eq!(observer.snapshot().state(), LeaseState::Released);
    drop(observer);
    assert_eq!(fixture.transport.frames("release").len(), 1);
}

#[test]
fn final_drop_is_nonblocking_and_starts_one_release_sequence() {
    let fixture = fixture();
    enqueue_acquisition(&fixture, 10_000);
    let lease = acquire_lease(&fixture, "workbench");
    let (release_entered, release_gate) = fixture.transport.push_blocking(
        "release",
        &ResponseEnvelope::success(fixture.epoch.clone(), ReleaseResult::released()),
    );
    let before = Instant::now();
    drop(lease);
    assert!(before.elapsed() < Duration::from_millis(100));
    release_entered
        .recv_timeout(Duration::from_secs(2))
        .expect("best-effort release entered");
    assert_eq!(fixture.transport.frames("release").len(), 1);
    release_gate.open();
}

#[test]
fn queued_release_is_not_starved_by_an_always_due_renewal() {
    let fixture = fixture();
    enqueue_acquisition(&fixture, 0);
    let (renew_entered, renew_gate) = fixture.transport.push_blocking(
        "renew",
        &ResponseEnvelope::success(
            fixture.epoch.clone(),
            renew_result_after(0, PublicationState::CheckingEndpoint),
        ),
    );
    let lease = acquire_lease(&fixture, "workbench");
    renew_entered
        .recv_timeout(Duration::from_secs(2))
        .expect("due renewal entered");
    release_success(&fixture);
    drop(lease);
    renew_gate.open();
    fixture.transport.wait_for_requests("release", 1);
    assert_eq!(fixture.transport.frames("renew").len(), 1);
    assert_eq!(fixture.transport.frames("release").len(), 1);
}

#[test]
fn ambiguous_release_exact_replay_converges_on_lease_lost() {
    let fixture = fixture();
    enqueue_acquisition(&fixture, 10_000);
    let lease = acquire_lease(&fixture, "workbench");
    let observer = lease.clone();
    fixture.transport.push_error(
        "release",
        transport_failure(DeliveryCertainty::OutcomeUnknown),
    );
    fixture.transport.push(
        "release",
        &ResponseEnvelope::<ReleaseResult>::error(
            fixture.epoch.clone(),
            ProtocolError::new(StableErrorCode::LeaseLost, "already gone", None),
        ),
    );
    lease.release().expect("ambiguous release converged");
    assert_eq!(
        observer.wait_for_change(0, Duration::from_secs(2)).state(),
        LeaseState::Released
    );
    let frames = fixture.transport.frames("release");
    assert_eq!(frames.len(), 2);
    assert_eq!(frames[0], frames[1]);
    drop(observer);
    assert_eq!(fixture.transport.frames("release").len(), 2);
}

#[test]
fn explicit_release_timeout_fails_clones_closed_then_late_success_releases() {
    let fixture = fixture();
    enqueue_acquisition(&fixture, 10_000);
    let lease = acquire_lease(&fixture, "workbench");
    let observer = lease.clone();
    let mut releasing_lease = lease.clone();
    releasing_lease
        .supervisor
        .set_command_timeout(Duration::from_millis(500));
    let (entered, gate) = fixture.transport.push_blocking(
        "release",
        &ResponseEnvelope::success(fixture.epoch.clone(), ReleaseResult::released()),
    );
    let worker = std::thread::spawn(move || releasing_lease.release());
    entered
        .recv_timeout(Duration::from_secs(2))
        .expect("release exchange entered");

    assert!(matches!(
        worker.join().expect("release caller"),
        Err(ClientError::SupervisorTimeout)
    ));
    assert_eq!(observer.snapshot().state(), LeaseState::AuthorityUncertain);

    gate.open();
    observer
        .supervisor
        .join_for_test()
        .expect("supervisor completion");
    assert_eq!(observer.snapshot().state(), LeaseState::Released);
    drop(lease);
    drop(observer);
    assert_eq!(fixture.transport.frames("release").len(), 1);
}

#[test]
fn terminal_attempts_remain_replayable_and_replacement_is_explicit() {
    let fixture = fixture();
    let project = project(&fixture);
    fixture.transport.push(
        "begin_acquisition",
        &ResponseEnvelope::success(
            fixture.epoch.clone(),
            begin_result(&fixture, ATTEMPT_A, AttemptState::Pending),
        ),
    );
    let prepared = project
        .prepare(ServiceName::parse("workbench").expect("service"))
        .expect("prepare");
    let listener = TcpListener::bind("127.0.0.1:0").expect("listener");
    let installed = prepared
        .confirm_origin_installed(&origin())
        .expect("origin installed");
    fixture.transport.push_error(
        "acquire",
        transport_failure(DeliveryCertainty::OutcomeUnknown),
    );
    fixture.transport.push_error(
        "acquire",
        transport_failure(DeliveryCertainty::OutcomeUnknown),
    );
    assert!(matches!(
        installed.acquire(&listener),
        Err(ClientError::Transport(TransportFailure {
            certainty: DeliveryCertainty::OutcomeUnknown,
            ..
        }))
    ));
    let ambiguous_acquire = fixture.transport.recorded("acquire");
    assert_eq!(ambiguous_acquire.len(), 2);
    assert_eq!(ambiguous_acquire[0].frame, ambiguous_acquire[1].frame);
    assert_eq!(
        ambiguous_acquire[0].listener_fd,
        ambiguous_acquire[1].listener_fd
    );
    assert!(ambiguous_acquire[0].listener_fd.is_some());

    fixture.transport.push(
        "begin_acquisition",
        &ResponseEnvelope::success(
            fixture.epoch.clone(),
            begin_result(&fixture, ATTEMPT_A, AttemptState::Terminal),
        ),
    );
    let terminal = project
        .prepare(ServiceName::parse("workbench").expect("service"))
        .expect("terminal preparation");
    assert_eq!(terminal.attempt_state(), AttemptState::Terminal);
    let terminal = terminal.into_terminal().expect("terminal typestate");
    let installed = terminal
        .confirm_origin_installed(&origin())
        .expect("terminal origin");
    fixture.transport.push(
        "acquire",
        &ResponseEnvelope::success(fixture.epoch.clone(), acquire_result(10_000)),
    );
    let lease = installed.acquire(&listener).expect("terminal exact replay");
    let acquire_frames = fixture.transport.frames("acquire");
    assert_eq!(acquire_frames.len(), 3);
    assert_eq!(acquire_frames[0], acquire_frames[1]);
    assert_eq!(acquire_frames[1], acquire_frames[2]);

    fixture.transport.push(
        "begin_rebind",
        &ResponseEnvelope::success(
            fixture.epoch.clone(),
            begin_rebind_result(AttemptState::Terminal, ATTEMPT_A),
        ),
    );
    let terminal_rebind = lease
        .prepare_rebind()
        .expect("terminal rebind")
        .into_terminal()
        .expect("terminal rebind typestate");
    let candidate_listener = TcpListener::bind("127.0.0.1:0").expect("candidate listener");
    let candidate = terminal_rebind
        .confirm_origin_installed(&origin())
        .expect("terminal rebind origin");
    fixture.transport.push(
        "rebind",
        &ResponseEnvelope::<RebindResult>::error(
            fixture.epoch.clone(),
            ProtocolError::new(
                StableErrorCode::EndpointUnhealthy,
                "candidate unhealthy",
                None,
            ),
        ),
    );
    assert!(matches!(
        lease.rebind(candidate, &candidate_listener),
        Err(ClientError::Protocol(error))
            if error.code() == StableErrorCode::EndpointUnhealthy
    ));

    fixture.transport.push(
        "begin_rebind",
        &ResponseEnvelope::success(
            fixture.epoch.clone(),
            begin_rebind_result(AttemptState::Terminal, ATTEMPT_A),
        ),
    );
    let candidate = lease
        .prepare_rebind()
        .expect("replayed terminal rebind")
        .into_terminal()
        .expect("replayed terminal typestate")
        .confirm_origin_installed(&origin())
        .expect("replayed terminal origin");
    fixture.transport.push(
        "rebind",
        &ResponseEnvelope::<RebindResult>::error(
            fixture.epoch.clone(),
            ProtocolError::new(
                StableErrorCode::EndpointUnhealthy,
                "candidate unhealthy",
                None,
            ),
        ),
    );
    assert!(matches!(
        lease.rebind(candidate, &candidate_listener),
        Err(ClientError::Protocol(error))
            if error.code() == StableErrorCode::EndpointUnhealthy
    ));
    let rebind_frames = fixture.transport.frames("rebind");
    assert_eq!(rebind_frames.len(), 2);
    assert_eq!(rebind_frames[0], rebind_frames[1]);

    fixture.transport.push(
        "begin_rebind",
        &ResponseEnvelope::success(
            fixture.epoch.clone(),
            begin_rebind_result(AttemptState::Terminal, ATTEMPT_A),
        ),
    );
    let terminal_rebind = lease
        .prepare_rebind()
        .expect("terminal rebind for replacement")
        .into_terminal()
        .expect("terminal replacement typestate");
    fixture.transport.push(
        "begin_rebind",
        &ResponseEnvelope::success(
            fixture.epoch.clone(),
            begin_rebind_result(AttemptState::Terminal, ATTEMPT_B),
        ),
    );
    let replacement = terminal_rebind
        .replace(&lease)
        .expect("explicit replacement");
    assert_eq!(replacement.attempt_state(), AttemptState::Terminal);
    let begin_rebind = fixture.transport.recorded("begin_rebind");
    assert_eq!(begin_rebind.len(), 4);
    let replacement_requests = begin_rebind
        .iter()
        .map(|request| {
            let request = decode_request_frame(&request.frame).expect("decode begin rebind");
            let PublisherRequest::BeginRebind(request) = request.into_request() else {
                panic!("expected begin rebind");
            };
            request.replace_terminal_attempt_handle
        })
        .collect::<Vec<_>>();
    assert!(replacement_requests[..3].iter().all(Option::is_none));
    assert!(replacement_requests[3].is_some());
    assert!(
        begin_rebind
            .iter()
            .all(|request| request.listener_fd.is_none())
    );

    release_success(&fixture);
    lease.release().expect("release");
}

#[test]
fn protocol_origins_match_core_canonical_origin_acceptance() {
    for value in [
        "https://workbench.example.localhost",
        "https://workbench.example.localhost:8443",
        "https://WORKBENCH.example.localhost",
        "https://workbench.example.localhost.",
        "https://workbench.example.localhost:443",
        "http://workbench.example.localhost",
        "https://-workbench.example.localhost",
        "https://workbench..example.localhost",
        "https://workbench.example.localhost/path",
    ] {
        let protocol_accepts = SemanticOrigin::parse(value).is_ok();
        let core_accepts =
            serde_json::from_value::<locald_core::SemanticOrigin>(serde_json::json!(value)).is_ok();
        assert_eq!(
            protocol_accepts, core_accepts,
            "origin grammar diverged for {value}"
        );
    }
}
