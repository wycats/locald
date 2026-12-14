use super::authority::*;
use super::registry::*;
use super::types::*;
use locald_core::ipc::PublicationState;
use locald_core::{
    DomainName, DomainPattern, ProjectInstanceId, PublishedHttpHealthPolicy,
    PublishedServiceDeclaration, SemanticOrigin, ServiceKey,
};
use locald_publisher_client::{WakeError, WakeMonitor, WakeRegistration, WakeSink};
use locald_publisher_protocol as protocol;
use std::collections::{BTreeSet, HashMap};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;
use tokio::sync::{Mutex, mpsc, watch};

#[derive(Debug, Clone)]
struct FakePublicationClock {
    state: Arc<StdMutex<Result<PublicationInstant, PublicationClockError>>>,
}

impl FakePublicationClock {
    fn new(now: Duration) -> Self {
        Self {
            state: Arc::new(StdMutex::new(Ok(PublicationInstant(now)))),
        }
    }

    fn set(&self, now: Duration) {
        *self.state.lock().expect("fake publication clock lock") = Ok(PublicationInstant(now));
    }

    fn advance(&self, duration: Duration) {
        let mut state = self.state.lock().expect("fake publication clock lock");
        let now = state.as_ref().copied().expect("fake clock is available");
        *state = Ok(now.checked_add(duration).expect("fake clock advance"));
    }

    fn fail(&self) {
        *self.state.lock().expect("fake publication clock lock") =
            Err(PublicationClockError::Unavailable);
    }
}

impl PublicationClock for FakePublicationClock {
    fn now(&self) -> Result<PublicationInstant, PublicationClockError> {
        *self.state.lock().expect("fake publication clock lock")
    }
}

#[derive(Debug)]
struct DropCounter(Arc<AtomicUsize>);

impl Drop for DropCounter {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

#[derive(Debug, Default)]
struct FakeWakeMonitor {
    sink: StdMutex<Option<Arc<dyn WakeSink>>>,
    registration_error: StdMutex<Option<WakeError>>,
    registration_attempts: AtomicUsize,
}

impl FakeWakeMonitor {
    fn suspend(&self) {
        self.sink
            .lock()
            .expect("fake wake sink lock")
            .clone()
            .expect("registered wake sink")
            .suspending();
    }

    fn resume(&self) {
        self.sink
            .lock()
            .expect("fake wake sink lock")
            .clone()
            .expect("registered wake sink")
            .resumed();
    }

    fn fail(&self, error: WakeError) {
        self.sink
            .lock()
            .expect("fake wake sink lock")
            .clone()
            .expect("registered wake sink")
            .failed(error);
    }

    #[cfg(target_os = "linux")]
    fn fail_registration_with(&self, error: WakeError) {
        *self
            .registration_error
            .lock()
            .expect("fake wake registration error lock") = Some(error);
    }

    #[cfg(target_os = "linux")]
    fn registration_attempts(&self) -> usize {
        self.registration_attempts.load(Ordering::SeqCst)
    }
}

#[derive(Debug)]
struct FakeWakeRegistration;

impl WakeRegistration for FakeWakeRegistration {}

impl WakeMonitor for FakeWakeMonitor {
    fn register(&self, sink: Arc<dyn WakeSink>) -> Result<Box<dyn WakeRegistration>, WakeError> {
        self.registration_attempts.fetch_add(1, Ordering::SeqCst);
        if let Some(error) = self
            .registration_error
            .lock()
            .expect("fake wake registration error lock")
            .clone()
        {
            return Err(error);
        }
        *self.sink.lock().expect("fake wake sink lock") = Some(sink);
        Ok(Box::new(FakeWakeRegistration))
    }
}

fn instance(suffix: u8) -> ProjectInstanceId {
    format!("00000000-0000-4000-8000-{suffix:012x}")
        .parse()
        .expect("valid project instance id")
}

fn declaration(
    instance: ProjectInstanceId,
    revision: u64,
    host: &str,
) -> PublishedServiceDeclaration {
    let domain: DomainName = host.parse().expect("valid domain");
    PublishedServiceDeclaration {
        project_instance_id: instance,
        service_name: "workbench".into(),
        configuration_revision: revision,
        origin: SemanticOrigin::https(&domain, 443),
        domain_claims: BTreeSet::new(),
        health_policy: PublishedHttpHealthPolicy::new("/", 1, 5).expect("valid health policy"),
    }
}

fn principal(birth: u64) -> PublisherPrincipal {
    PublisherPrincipal::new(501, 42, PublisherProcessBirth::Test(birth))
}

fn macos_listener(pcb_generation: u64) -> ListenerIdentity {
    ListenerIdentity::MacOsIpv4 {
        address: [127, 0, 0, 1],
        port: 41_555,
        pcb_generation,
    }
}

fn registry(
    now: Duration,
    declaration: PublishedServiceDeclaration,
) -> (PublicationRegistry, FakePublicationClock, ServiceKey) {
    let clock = FakePublicationClock::new(now);
    let key = ServiceKey::new(
        declaration.project_instance_id,
        declaration.service_name.clone(),
    );
    let configuration_revision = declaration.configuration_revision;
    let mut registry =
        PublicationRegistry::with_epoch(Arc::new(clock.clone()), DaemonEpoch::from_byte(7));
    registry
        .reconcile_declarations(key.instance(), configuration_revision, [declaration])
        .result
        .expect("admit declaration");
    (registry, clock, key)
}

fn authority(registry: PublicationRegistry) -> PublisherAuthority {
    let (changes, _) = watch::channel(0_u64);
    let (wake_signals, wake_receiver) = mpsc::unbounded_channel();
    PublisherAuthority {
        inner: Arc::new(PublisherAuthorityInner {
            registry: Arc::new(Mutex::new(registry)),
            changes,
            preparation_waiters: std::sync::Mutex::new(HashMap::new()),
            wake_activation: std::sync::Mutex::new(()),
            wake_barrier_gate: std::sync::RwLock::new(()),
            wake_observation: std::sync::Mutex::new(PublisherWakeObservation::Inactive),
            wake_signals,
            wake_receiver: std::sync::Mutex::new(Some(wake_receiver)),
            deadline_driver_started: AtomicBool::new(false),
            shutdown: AtomicBool::new(false),
            io_activity: Arc::new(IoActivityCoordinator::default()),
            wait_ready_capture_hook: std::sync::Mutex::new(None),
        }),
    }
}

fn begin_attempt(
    registry: &mut PublicationRegistry,
    key: &ServiceKey,
    principal: &PublisherPrincipal,
) -> AcquisitionAttemptHandle {
    let BeginAcquisitionAttempt::Started { handle, .. } = registry
        .begin_acquisition_attempt(key, principal.clone())
        .result
        .expect("begin acquisition attempt")
    else {
        panic!("expected fresh acquisition attempt");
    };
    handle
}

fn capability(identity: u64, drops: &Arc<AtomicUsize>) -> RetainedListenerCapability {
    RetainedListenerCapability::new(
        ListenerIdentity::Test(identity),
        Arc::new(DropCounter(drops.clone())),
    )
}

fn publish(
    registry: &mut PublicationRegistry,
    key: &ServiceKey,
    principal: &PublisherPrincipal,
    identity: u64,
    drops: &Arc<AtomicUsize>,
) -> (AcquisitionAttemptHandle, LeaseGrant) {
    let attempt = begin_attempt(registry, key, principal);
    let origin = registry
        .projection(key)
        .expect("published projection")
        .origin;
    let grant = registry
        .acquire(&attempt, principal, &origin, capability(identity, drops))
        .result
        .expect("commit acquisition");
    (attempt, grant)
}

#[test]
fn project_verification_retires_only_its_own_authority_without_pausing() {
    let (mut registry, _clock, key) = registry(
        Duration::ZERO,
        declaration(instance(90), 1, "pending.localhost"),
    );
    let other = declaration(instance(91), 1, "available.localhost");
    let other_key = ServiceKey::new(other.project_instance_id, other.service_name.clone());
    registry
        .reconcile_declarations(other_key.instance(), 1, [other])
        .result
        .unwrap();
    let owner = principal(1);
    let drops = Arc::new(AtomicUsize::new(0));
    let (_, original) = publish(&mut registry, &key, &owner, 1, &drops);
    let (_, unaffected) = publish(&mut registry, &other_key, &owner, 2, &drops);
    let cancellation = match &registry.slots.get(&key).unwrap().state {
        SlotState::Live(lease) => lease.traffic_scope.observer.clone(),
        _ => panic!("published lease"),
    };

    registry
        .set_verification_pending(key.instance())
        .result
        .unwrap();
    assert!(cancellation.is_cancelled());
    assert!(!registry.paused_instances.contains(&key.instance()));
    assert!(!registry.missing_instances.contains(&key.instance()));
    assert_eq!(
        registry.projection(&key).unwrap().state,
        PublicationState::WaitingForPublisher
    );
    assert_eq!(
        registry.renew(&original.lease, &owner).result.unwrap_err(),
        PublicationRegistryError::LeaseLost
    );
    assert!(registry.renew(&unaffected.lease, &owner).result.is_ok());
    assert!(registry.select_route(&key).result.unwrap().is_none());
    assert_eq!(
        registry
            .begin_acquisition_attempt(&key, owner)
            .result
            .unwrap_err(),
        PublicationRegistryError::InstanceVerificationPending
    );
}

#[tokio::test]
async fn verification_policy_hydration_preserves_a_concurrent_pause_and_keeps_gate_closed() {
    let (registry, _clock, key) = registry(
        Duration::ZERO,
        declaration(instance(92), 1, "policy-race.localhost"),
    );
    let authority = authority(registry);
    authority
        .set_project_verification_pending(key.instance())
        .await
        .unwrap();
    let revision = authority.project_policy_revision(key.instance()).await;
    authority
        .set_project_paused(key.instance(), true)
        .await
        .unwrap();
    authority
        .hydrate_project_policy(key.instance(), revision, false)
        .await
        .unwrap();
    {
        let registry = authority.inner.registry.lock().await;
        assert!(registry.paused_instances.contains(&key.instance()));
        assert!(
            registry
                .verification_pending_instances
                .contains(&key.instance())
        );
        assert_eq!(
            registry.projection(&key).unwrap().state,
            PublicationState::WaitingForPublisher
        );
    }
    authority
        .finish_project_verification(key.instance())
        .await
        .unwrap();
    assert_eq!(
        authority.projection(&key).await.unwrap().unwrap().0,
        PublicationState::RoutePaused
    );
}

#[test]
fn verification_invalidation_rejects_a_late_preparation_result() {
    let declaration = declaration(instance(93), 1, "late-preparation.localhost");
    let (mut registry, _clock, key) = registry(Duration::ZERO, declaration.clone());
    let deadline = registry
        .begin_candidate_preparation_deadline()
        .result
        .unwrap();
    let BeginCandidatePreparation::Started(preparation) = registry
        .begin_candidate_preparation(&deadline, declaration, principal(1), None)
        .result
        .unwrap()
    else {
        panic!("fresh candidate preparation");
    };
    registry
        .set_verification_pending(key.instance())
        .result
        .unwrap();
    assert!(preparation.cancellation.is_cancelled());
    assert_eq!(
        registry
            .take_candidate_preparation(&preparation.fence)
            .result
            .unwrap_err(),
        PublicationRegistryError::AttemptStale
    );
    assert!(registry.select_route(&key).result.unwrap().is_none());
}

fn publish_on_listener(
    registry: &mut PublicationRegistry,
    key: &ServiceKey,
    principal: &PublisherPrincipal,
    listener: ListenerIdentity,
    drops: &Arc<AtomicUsize>,
) -> LeaseGrant {
    let attempt = begin_attempt(registry, key, principal);
    let origin = registry
        .projection(key)
        .expect("published projection")
        .origin;
    registry
        .acquire(
            &attempt,
            principal,
            &origin,
            RetainedListenerCapability::new(listener, Arc::new(DropCounter(drops.clone()))),
        )
        .result
        .expect("commit acquisition")
}

#[test]
fn continuous_health_promotes_with_exact_scope_and_withdraws_on_failure() {
    let declaration = declaration(instance(91), 1, "health.localhost");
    let (mut registry, _clock, key) = registry(Duration::ZERO, declaration);
    let owner = principal(1);
    let drops = Arc::new(AtomicUsize::new(0));
    publish_on_listener(&mut registry, &key, &owner, macos_listener(1), &drops);

    let initial = registry
        .begin_health_probe(&key)
        .result
        .expect("begin initial probe")
        .expect("initial probe permit");
    assert_eq!(initial.fence.traffic_scope_revision, 1);
    let promoted = registry.commit_health_result(&initial, true);
    assert!(promoted.result.unwrap());
    assert!(promoted.effects.probe_required.contains(&key));
    assert_eq!(
        registry.projection(&key).unwrap().state,
        PublicationState::Ready
    );

    let route = registry
        .select_route(&key)
        .result
        .expect("select healthy route")
        .expect("ready route");
    assert_eq!(route.traffic_scope_revision, 2);
    let continuous = registry
        .begin_health_probe(&key)
        .result
        .expect("begin continuous probe")
        .expect("continuous probe permit");
    let unchanged_health = registry.commit_health_result(&continuous, true);
    assert!(unchanged_health.result.unwrap());
    assert!(unchanged_health.effects.probe_required.is_empty());
    let unchanged = registry
        .select_route(&key)
        .result
        .expect("select continuously healthy route")
        .expect("route remains ready");
    assert_eq!(
        unchanged.traffic_scope_revision,
        route.traffic_scope_revision
    );
    assert!(!route.cancellation.is_cancelled());

    let failing = registry
        .begin_health_probe(&key)
        .result
        .expect("begin failing probe")
        .expect("failing probe permit");
    let withdrawn = registry.commit_health_result(&failing, false);
    assert!(withdrawn.result.unwrap());
    assert!(withdrawn.effects.probe_required.contains(&key));
    assert!(route.cancellation.is_cancelled());
    assert_eq!(
        registry.projection(&key).unwrap().state,
        PublicationState::EndpointUnhealthy
    );
    assert!(registry.select_route(&key).result.unwrap().is_none());

    let recovery = registry
        .begin_health_probe(&key)
        .result
        .expect("begin recovery probe")
        .expect("recovery probe permit");
    let recovered_health = registry.commit_health_result(&recovery, true);
    assert!(recovered_health.result.unwrap());
    assert!(recovered_health.effects.probe_required.contains(&key));
    let recovered = registry
        .select_route(&key)
        .result
        .expect("select recovered route")
        .expect("recovered route");
    assert!(recovered.traffic_scope_revision > route.traffic_scope_revision);
}

#[test]
fn evaluate_endpoint_returns_consistent_projection_route_and_deadline_on_one_clock_read() {
    let (mut registry, clock, key) = registry(
        Duration::from_secs(10),
        declaration(instance(101), 1, "evaluated.localhost"),
    );
    let owner = principal(1);
    let drops = Arc::new(AtomicUsize::new(0));
    publish_on_listener(&mut registry, &key, &owner, macos_listener(1), &drops);
    let permit = registry
        .begin_health_probe(&key)
        .result
        .expect("begin probe")
        .expect("probe permit");
    assert!(
        registry
            .commit_health_result(&permit, true)
            .result
            .expect("commit healthy")
    );

    let ready = registry
        .evaluate_endpoint(&key, true)
        .result
        .expect("evaluate ready endpoint")
        .expect("declared slot");
    assert_eq!(ready.projection.state, PublicationState::Ready);
    assert!(ready.route.is_some());
    assert!(ready.next_deadline.is_some());

    // Advance past lease expiry; a single evaluation retires the lease and
    // returns both WaitingForPublisher and no route with projection_changed.
    clock.advance(LEASE_TTL + Duration::from_secs(1));
    let expired = registry.evaluate_endpoint(&key, true);
    let decision = expired
        .result
        .expect("evaluate expired endpoint")
        .expect("declared slot");
    assert_eq!(
        decision.projection.state,
        PublicationState::WaitingForPublisher
    );
    assert!(decision.route.is_none());
    assert!(decision.next_deadline.is_none());
    assert!(expired.effects.projection_changed.contains(&key));
}

#[test]
fn alias_transfer_accepts_inflight_initial_health_and_continues_monitoring() {
    let declaration = declaration(instance(98), 1, "initial-alias.localhost");
    let (mut registry, _clock, key) = registry(Duration::ZERO, declaration.clone());
    let owner = principal(1);
    let drops = Arc::new(AtomicUsize::new(0));
    publish_on_listener(&mut registry, &key, &owner, macos_listener(1), &drops);
    let permit = registry
        .begin_health_probe(&key)
        .result
        .expect("begin initial probe")
        .expect("initial probe permit");
    let scope_revision = permit.fence.traffic_scope_revision;
    let cancellation = permit.cancellation.clone();

    let mut alias_only = declaration;
    alias_only.configuration_revision = 2;
    alias_only.domain_claims.insert(DomainPattern::exact(
        "alternate.initial-alias.localhost"
            .parse()
            .expect("valid alias domain"),
    ));
    registry
        .reconcile_declarations(key.instance(), 2, [alias_only])
        .result
        .expect("transfer alias while initial probe is in flight");
    let SlotState::Live(lease) = &registry.slots.get(&key).unwrap().state else {
        panic!("live lease survives compatible alias transfer");
    };
    assert!(lease.probe_in_flight);
    assert_eq!(lease.health, ObservedEndpointHealth::Checking);
    assert_eq!(lease.traffic_scope.revision, scope_revision);
    assert!(!cancellation.is_cancelled());

    assert!(registry.commit_health_result(&permit, true).result.unwrap());
    assert_eq!(
        registry.projection(&key).unwrap().state,
        PublicationState::Ready
    );
    let successor = registry
        .begin_health_probe(&key)
        .result
        .expect("begin successor continuous probe")
        .expect("continuous monitoring remains eligible");
    assert!(
        registry
            .commit_health_result(&successor, true)
            .result
            .unwrap()
    );
}

#[test]
fn alias_transfer_accepts_inflight_continuous_health_without_replacing_scope() {
    let declaration = declaration(instance(99), 1, "continuous-alias.localhost");
    let (mut registry, _clock, key) = registry(Duration::ZERO, declaration.clone());
    let owner = principal(1);
    let drops = Arc::new(AtomicUsize::new(0));
    publish_on_listener(&mut registry, &key, &owner, macos_listener(1), &drops);
    let initial = registry
        .begin_health_probe(&key)
        .result
        .expect("begin initial probe")
        .expect("initial probe permit");
    assert!(
        registry
            .commit_health_result(&initial, true)
            .result
            .unwrap()
    );
    let continuous = registry
        .begin_health_probe(&key)
        .result
        .expect("begin continuous probe")
        .expect("continuous probe permit");
    let scope_revision = continuous.fence.traffic_scope_revision;
    let cancellation = continuous.cancellation.clone();

    let mut alias_only = declaration;
    alias_only.configuration_revision = 2;
    alias_only.domain_claims.insert(DomainPattern::exact(
        "alternate.continuous-alias.localhost"
            .parse()
            .expect("valid alias domain"),
    ));
    registry
        .reconcile_declarations(key.instance(), 2, [alias_only])
        .result
        .expect("transfer alias while continuous probe is in flight");
    assert!(
        registry
            .commit_health_result(&continuous, true)
            .result
            .unwrap()
    );
    let SlotState::Live(lease) = &registry.slots.get(&key).unwrap().state else {
        panic!("live lease survives compatible alias transfer");
    };
    assert_eq!(lease.health, ObservedEndpointHealth::Healthy);
    assert_eq!(lease.traffic_scope.kind, TrafficScopeKind::Routable);
    assert_eq!(lease.traffic_scope.revision, scope_revision);
    assert!(!cancellation.is_cancelled());
    assert!(registry.begin_health_probe(&key).result.unwrap().is_some());
}

#[test]
fn health_promotion_scope_overflow_preserves_probe_and_projection_atomically() {
    let declaration = declaration(instance(96), 1, "promotion-max.localhost");
    let (mut registry, _clock, key) = registry(Duration::ZERO, declaration);
    let owner = principal(1);
    let drops = Arc::new(AtomicUsize::new(0));
    publish_on_listener(&mut registry, &key, &owner, macos_listener(1), &drops);
    let SlotState::Live(lease) = &mut registry.slots.get_mut(&key).unwrap().state else {
        panic!("live lease");
    };
    lease.traffic_scope.revision = u64::MAX;
    let cancellation = lease.traffic_scope.observer.clone();

    let permit = registry
        .begin_health_probe(&key)
        .result
        .expect("begin promotion probe")
        .expect("promotion probe permit");
    let outcome = registry.commit_health_result(&permit, true);
    assert_eq!(
        outcome.result,
        Err(PublicationRegistryError::GenerationOverflow)
    );
    assert!(outcome.effects.projection_changed.is_empty());
    let SlotState::Live(lease) = &registry.slots.get(&key).unwrap().state else {
        panic!("live lease survives rejected promotion");
    };
    assert!(lease.probe_in_flight);
    assert_eq!(lease.health, ObservedEndpointHealth::Checking);
    assert_eq!(lease.traffic_scope.kind, TrafficScopeKind::ProbeOnly);
    assert_eq!(lease.traffic_scope.revision, u64::MAX);
    assert!(!cancellation.is_cancelled());
    assert_eq!(
        registry.projection(&key).unwrap().state,
        PublicationState::CheckingEndpoint
    );
}

#[test]
fn health_withdrawal_scope_overflow_preserves_probe_and_projection_atomically() {
    let declaration = declaration(instance(97), 1, "withdrawal-max.localhost");
    let (mut registry, _clock, key) = registry(Duration::ZERO, declaration);
    let owner = principal(1);
    let drops = Arc::new(AtomicUsize::new(0));
    publish_on_listener(&mut registry, &key, &owner, macos_listener(1), &drops);
    let initial = registry
        .begin_health_probe(&key)
        .result
        .expect("begin initial probe")
        .expect("initial probe permit");
    assert!(
        registry
            .commit_health_result(&initial, true)
            .result
            .unwrap()
    );
    let SlotState::Live(lease) = &mut registry.slots.get_mut(&key).unwrap().state else {
        panic!("live lease");
    };
    lease.traffic_scope.revision = u64::MAX;
    let cancellation = lease.traffic_scope.observer.clone();

    let permit = registry
        .begin_health_probe(&key)
        .result
        .expect("begin withdrawal probe")
        .expect("withdrawal probe permit");
    let outcome = registry.commit_health_result(&permit, false);
    assert_eq!(
        outcome.result,
        Err(PublicationRegistryError::GenerationOverflow)
    );
    assert!(outcome.effects.projection_changed.is_empty());
    let SlotState::Live(lease) = &registry.slots.get(&key).unwrap().state else {
        panic!("live lease survives rejected withdrawal");
    };
    assert!(lease.probe_in_flight);
    assert_eq!(lease.health, ObservedEndpointHealth::Healthy);
    assert_eq!(lease.traffic_scope.kind, TrafficScopeKind::Routable);
    assert_eq!(lease.traffic_scope.revision, u64::MAX);
    assert!(!cancellation.is_cancelled());
    assert_eq!(
        registry.projection(&key).unwrap().state,
        PublicationState::Ready
    );
}

#[tokio::test]
async fn health_probe_uses_exact_semantic_headers_once_and_rejects_redirects() {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind probe backend");
    let port = listener.local_addr().expect("probe address").port();
    let declaration = declaration(instance(95), 1, "probe.localhost");
    let (mut registry, _clock, key) = registry(Duration::ZERO, declaration);
    let owner = principal(1);
    let drops = Arc::new(AtomicUsize::new(0));
    publish_on_listener(
        &mut registry,
        &key,
        &owner,
        ListenerIdentity::MacOsIpv4 {
            address: [127, 0, 0, 1],
            port,
            pcb_generation: 95,
        },
        &drops,
    );
    let permit = registry
        .begin_health_probe(&key)
        .result
        .expect("begin wire probe")
        .expect("wire probe permit");
    let backend = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.expect("accept probe");
        let mut bytes = vec![0_u8; 8192];
        let mut length = 0;
        loop {
            let read = stream
                .read(&mut bytes[length..])
                .await
                .expect("read probe request");
            length += read;
            if read == 0
                || bytes[..length]
                    .windows(4)
                    .any(|window| window == b"\r\n\r\n")
            {
                break;
            }
        }
        let redirect = format!(
            "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{port}/redirected\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
        stream
            .write_all(redirect.as_bytes())
            .await
            .expect("write probe response");
        let followed = tokio::time::timeout(Duration::from_millis(200), listener.accept())
            .await
            .is_ok();
        (
            String::from_utf8(bytes[..length].to_vec()).expect("ASCII probe request"),
            followed,
        )
    });

    assert!(!PublisherAuthority::perform_http_probe(&permit).await);
    let (request, followed) = backend.await.expect("probe backend task");
    assert!(!followed, "the probe client must not follow redirects");
    let headers = request
        .lines()
        .skip(1)
        .take_while(|line| !line.is_empty())
        .collect::<Vec<_>>();
    let values = |name: &str| {
        headers
            .iter()
            .filter_map(|line| line.split_once(':'))
            .filter(|(header, _)| header.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.trim())
            .collect::<Vec<_>>()
    };
    assert_eq!(values("host"), ["probe.localhost"]);
    assert_eq!(
        values("forwarded"),
        ["for=127.0.0.1;host=\"probe.localhost\";proto=https"]
    );
    assert_eq!(values("x-forwarded-for"), ["127.0.0.1"]);
    assert_eq!(values("x-forwarded-host"), ["probe.localhost"]);
    assert_eq!(values("x-forwarded-proto"), ["https"]);
    assert_eq!(values("x-forwarded-port"), ["443"]);
    assert!(values("origin").is_empty());
}

#[tokio::test]
async fn completed_probe_drops_its_capability_guard_and_cancels_interval_wait() {
    let declaration = declaration(instance(100), 1, "probe-guard.localhost");
    let (mut registry, _clock, key) = registry(Duration::ZERO, declaration);
    let owner = principal(1);
    let drops = Arc::new(AtomicUsize::new(0));
    let grant = publish_on_listener(&mut registry, &key, &owner, macos_listener(100), &drops);
    let initial = registry
        .begin_health_probe(&key)
        .result
        .expect("begin guarded probe")
        .expect("guarded probe permit");
    assert!(
        registry
            .commit_health_result(&initial, true)
            .result
            .expect("commit guarded probe")
    );
    drop(initial);
    let permit = registry
        .begin_health_probe(&key)
        .result
        .expect("begin continuous guarded probe")
        .expect("continuous guarded probe permit");
    let committed = registry.commit_health_result(&permit, true);
    assert!(committed.result.expect("commit continuous guarded probe"));
    assert!(committed.effects.probe_required.is_empty());
    let guard = Arc::clone(&permit.capability_guard);
    assert_eq!(
        Arc::strong_count(&guard),
        3,
        "lease, permit, and test guard"
    );

    let waiting = tokio::spawn(PublisherAuthority::wait_for_next_health_probe(
        permit,
        Duration::from_secs(60),
    ));
    tokio::time::timeout(Duration::from_secs(1), async {
        while Arc::strong_count(&guard) != 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("completed permit releases its listener guard before sleeping");

    let released = registry.release(&grant.lease, &owner);
    released.result.expect("release guarded publication");
    drop(released.effects);
    assert!(
        !tokio::time::timeout(Duration::from_secs(1), waiting)
            .await
            .expect("scope cancellation ends interval wait")
            .expect("join interval waiter")
    );
    assert_eq!(Arc::strong_count(&guard), 1, "only the test guard remains");
}

#[tokio::test]
async fn failed_rebind_notifies_an_exact_joined_request() {
    use tokio::io::AsyncReadExt as _;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind failing rebind endpoint");
    let port = listener
        .local_addr()
        .expect("rebind endpoint address")
        .port();
    let declaration = declaration(instance(101), 1, "joined-rebind.localhost");
    let (mut registry, _clock, key) = registry(Duration::ZERO, declaration);
    let owner = principal(1);
    let drops = Arc::new(AtomicUsize::new(0));
    let grant = publish_on_listener(&mut registry, &key, &owner, macos_listener(1), &drops);
    let authority = authority(registry);
    let begin = authority
        .begin_rebind(
            &grant.lease.wire(),
            &owner,
            protocol::BindingRevision::new(grant.binding_revision).expect("wire binding revision"),
            None,
        )
        .await
        .expect("begin joined rebind");
    let listener_identity = ListenerIdentity::MacOsIpv4 {
        address: [127, 0, 0, 1],
        port,
        pcb_generation: 101,
    };
    let accepted = Arc::new(tokio::sync::Notify::new());
    let close = Arc::new(tokio::sync::Notify::new());
    let backend = tokio::spawn({
        let accepted = accepted.clone();
        let close = close.clone();
        async move {
            let (mut stream, _) = listener.accept().await.expect("accept rebind probe");
            let mut request = vec![0_u8; 4096];
            let _ = stream.read(&mut request).await.expect("read rebind probe");
            accepted.notify_one();
            close.notified().await;
        }
    });
    let invoke = |authority: PublisherAuthority| {
        let owner = owner.clone();
        let handle = begin.rebind_attempt_handle().clone();
        let origin = begin.origin().clone();
        let listener_identity = listener_identity.clone();
        async move {
            authority
                .rebind(
                    &handle,
                    &owner,
                    &origin,
                    RetainedListenerCapability::new(listener_identity, Arc::new(())),
                )
                .await
        }
    };
    let first = tokio::spawn(invoke(authority.clone()));
    tokio::time::timeout(Duration::from_secs(1), accepted.notified())
        .await
        .expect("first rebind reaches its health probe");
    let joined = tokio::spawn(invoke(authority));
    tokio::task::yield_now().await;
    assert!(
        !joined.is_finished(),
        "second exact request joins the probe"
    );
    close.notify_one();

    for task in [first, joined] {
        let error = tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .expect("failed rebind returns within the notification boundary")
            .expect("join rebind request")
            .expect_err("failed probe cannot install the candidate");
        assert_eq!(error.code(), protocol::StableErrorCode::EndpointUnhealthy);
    }
    backend.await.expect("join failing rebind backend");
}

#[test]
fn rebind_scope_revision_overflow_preserves_old_binding_atomically() {
    let declaration = declaration(instance(92), 1, "overflow.localhost");
    let (mut registry, _clock, key) = registry(Duration::ZERO, declaration);
    let owner = principal(1);
    let drops = Arc::new(AtomicUsize::new(0));
    let grant = publish_on_listener(&mut registry, &key, &owner, macos_listener(1), &drops);
    let SlotState::Live(lease) = &mut registry.slots.get_mut(&key).unwrap().state else {
        panic!("live lease");
    };
    lease.traffic_scope.revision = u64::MAX;
    let BeginRebind::Started { handle, .. } = registry
        .begin_rebind(&grant.lease, &owner, grant.binding_revision)
        .result
        .expect("begin rebind")
    else {
        panic!("fresh rebind");
    };
    let origin = registry.projection(&key).unwrap().origin;
    let candidate_listener = macos_listener(2);
    let BeginRebindCandidate::Started(permit) = registry
        .begin_rebind_candidate(&handle, &owner, &origin, &candidate_listener)
        .result
        .expect("begin candidate")
    else {
        panic!("candidate permit");
    };
    let candidate =
        RetainedListenerCapability::new(candidate_listener, Arc::new(DropCounter(drops.clone())));
    assert_eq!(
        registry.commit_rebind(&permit.fence, candidate).result,
        Err(PublicationRegistryError::GenerationOverflow)
    );
    let SlotState::Live(lease) = &registry.slots.get(&key).unwrap().state else {
        panic!("old lease remains live");
    };
    assert_eq!(lease.binding_revision, grant.binding_revision);
    assert_eq!(lease.capability.identity(), &macos_listener(1));
}

#[test]
fn pause_and_wake_scope_revision_overflow_fail_before_cancelling_live_scope() {
    let declaration = declaration(instance(93), 1, "scope-max.localhost");
    let (mut registry, _clock, key) = registry(Duration::ZERO, declaration);
    let owner = principal(1);
    let drops = Arc::new(AtomicUsize::new(0));
    publish_on_listener(&mut registry, &key, &owner, macos_listener(1), &drops);
    let SlotState::Live(lease) = &mut registry.slots.get_mut(&key).unwrap().state else {
        panic!("live lease");
    };
    lease.traffic_scope.revision = u64::MAX;
    let cancellation = lease.traffic_scope.observer.clone();

    assert_eq!(
        registry.set_paused(key.instance(), true).result,
        Err(PublicationRegistryError::GenerationOverflow)
    );
    assert!(!registry.slots.get(&key).unwrap().paused);
    assert!(!cancellation.is_cancelled());

    assert_eq!(
        registry.wake_barrier(true).result,
        Err(PublicationRegistryError::GenerationOverflow)
    );
    let SlotState::Live(lease) = &registry.slots.get(&key).unwrap().state else {
        panic!("live lease survives rejected wake");
    };
    assert_eq!(lease.traffic_scope.revision, u64::MAX);
    assert!(!cancellation.is_cancelled());
}

#[test]
fn multi_service_health_policy_transfer_overflow_is_fully_atomic() {
    let project = instance(94);
    let mut first = declaration(project, 1, "first.localhost");
    first.service_name = "a-first".into();
    let mut removed = declaration(project, 1, "removed.localhost");
    removed.service_name = "m-removed".into();
    let mut last = declaration(project, 1, "last.localhost");
    last.service_name = "z-last".into();
    let clock = FakePublicationClock::new(Duration::ZERO);
    let mut registry = PublicationRegistry::with_epoch(Arc::new(clock), DaemonEpoch::from_byte(7));
    registry
        .reconcile_declarations(project, 1, [first.clone(), removed.clone(), last.clone()])
        .result
        .expect("admit initial generation");
    let owner = principal(1);
    let drops = Arc::new(AtomicUsize::new(0));
    for (index, declaration) in [&first, &removed, &last].into_iter().enumerate() {
        let key = ServiceKey::new(project, declaration.service_name.clone());
        publish_on_listener(
            &mut registry,
            &key,
            &owner,
            macos_listener(index as u64 + 1),
            &drops,
        );
    }
    let first_key = ServiceKey::new(project, first.service_name.clone());
    let removed_key = ServiceKey::new(project, removed.service_name.clone());
    let last_key = ServiceKey::new(project, last.service_name.clone());
    let SlotState::Live(first_lease) = &registry.slots[&first_key].state else {
        panic!("first live lease");
    };
    let first_scope = first_lease.traffic_scope.revision;
    let first_cancellation = first_lease.traffic_scope.observer.clone();
    let SlotState::Live(last_lease) = &mut registry.slots.get_mut(&last_key).unwrap().state else {
        panic!("last live lease");
    };
    last_lease.health_policy_revision = u64::MAX;

    let mut next_first = first.clone();
    next_first.configuration_revision = 2;
    next_first.health_policy =
        PublishedHttpHealthPolicy::new("/ready", 1, 5).expect("next first policy");
    let mut next_last = last.clone();
    next_last.configuration_revision = 2;
    next_last.health_policy =
        PublishedHttpHealthPolicy::new("/ready", 1, 5).expect("next last policy");
    assert_eq!(
        registry
            .reconcile_declarations(project, 2, [next_first, next_last])
            .result,
        Err(PublicationRegistryError::GenerationOverflow)
    );

    assert_eq!(
        registry.configuration_states[&project],
        InstanceConfigurationState::Active(1)
    );
    assert!(registry.slots.contains_key(&removed_key));
    assert_eq!(
        registry.slots[&first_key].declaration,
        DeclarationAuthority(first)
    );
    let SlotState::Live(first_lease) = &registry.slots[&first_key].state else {
        panic!("first lease remains live");
    };
    assert_eq!(first_lease.traffic_scope.revision, first_scope);
    assert!(!first_cancellation.is_cancelled());
}

#[test]
fn positive_wire_durations_never_collapse_to_zero() {
    assert_eq!(
        PublisherAuthority::duration_ms(Duration::from_nanos(1)).expect("positive duration"),
        1
    );
    assert_eq!(
        PublisherAuthority::duration_ms(Duration::from_micros(1_001))
            .expect("fractional millisecond duration"),
        2
    );
    assert_eq!(
        PublisherAuthority::duration_ms(Duration::ZERO).expect("zero duration"),
        0
    );
}

#[tokio::test]
async fn authority_preparation_join_waits_for_the_owner_completion() {
    let declaration = declaration(instance(22), 1, "twenty-two.localhost");
    let (registry, _clock, _key) = registry(Duration::ZERO, declaration.clone());
    let authority = authority(registry);
    let owner = principal(1);
    let deadline = authority
        .begin_candidate_preparation_deadline()
        .await
        .expect("begin candidate preparation deadline");

    let PublisherCandidateAcquisitionPreparation::Required(owner_permit) = authority
        .reserve_candidate_acquisition(&deadline, declaration.clone(), owner.clone(), None)
        .await
        .expect("reserve owner preparation")
    else {
        panic!("expected preparation owner");
    };

    let PublisherCandidateAcquisitionPreparation::Joined(waiter) = authority
        .reserve_candidate_acquisition(&deadline, declaration, owner, None)
        .await
        .expect("join owner preparation")
    else {
        panic!("expected joined candidate preparation");
    };
    let joined_authority = authority.clone();
    let joined = tokio::spawn(async move {
        joined_authority
            .wait_for_candidate_preparation(waiter)
            .await
    });
    tokio::task::yield_now().await;
    assert!(!joined.is_finished());

    let completed = authority
        .complete_candidate_acquisition_preparation(*owner_permit)
        .await
        .expect("complete owner preparation");
    let joined_result = joined
        .await
        .expect("joined task")
        .expect("joined preparation");
    assert_eq!(
        joined_result.acquisition_attempt_handle(),
        completed.acquisition_attempt_handle()
    );
}

#[test]
fn candidate_preparation_survives_only_its_exact_catalog_candidate() {
    let initial = declaration(instance(24), 1, "twenty-four.localhost");
    let (mut registry, _clock, key) = registry(Duration::ZERO, initial);
    let candidate = declaration(instance(24), 2, "next-twenty-four.localhost");
    let owner = principal(1);
    let deadline = registry
        .begin_candidate_preparation_deadline()
        .result
        .expect("start manager admission deadline");
    let BeginCandidatePreparation::Started(permit) = registry
        .begin_candidate_preparation(&deadline, candidate.clone(), owner.clone(), None)
        .result
        .expect("reserve exact candidate")
    else {
        panic!("expected candidate preparation owner");
    };

    let BeginCandidatePreparation::Joined(joined) = registry
        .begin_candidate_preparation(&deadline, candidate.clone(), owner, None)
        .result
        .expect("join exact candidate")
    else {
        panic!("expected exact candidate join");
    };
    assert_eq!(joined, permit.fence);
    assert_eq!(
        registry
            .begin_candidate_preparation(&deadline, candidate.clone(), principal(2), None)
            .result
            .expect_err("competing principal must fail promptly"),
        PublicationRegistryError::AcquisitionInProgress
    );

    registry
        .reconcile_declarations(key.instance(), 2, [candidate])
        .result
        .expect("publish exact candidate");
    assert!(!permit.cancellation.is_cancelled());
    registry
        .take_candidate_preparation(&permit.fence)
        .result
        .expect("exact candidate permit remains current");
}

#[test]
fn current_catalog_reaffirmation_preserves_a_reserved_next_generation() {
    let initial = declaration(instance(94), 1, "current.localhost");
    let (mut registry, _clock, key) = registry(Duration::ZERO, initial.clone());
    let candidate = declaration(instance(94), 2, "candidate.localhost");
    let deadline = registry
        .begin_candidate_preparation_deadline()
        .result
        .unwrap();
    let BeginCandidatePreparation::Started(permit) = registry
        .begin_candidate_preparation(&deadline, candidate.clone(), principal(1), None)
        .result
        .unwrap()
    else {
        panic!("new candidate owner")
    };
    registry
        .reconcile_declarations(key.instance(), 1, [initial])
        .result
        .unwrap();
    assert!(
        !permit.cancellation.is_cancelled(),
        "unchanged catalog does not supersede pending work"
    );
    registry
        .reconcile_declarations(key.instance(), 2, [candidate])
        .result
        .unwrap();
    registry
        .take_candidate_preparation(&permit.fence)
        .result
        .unwrap();
}

#[test]
fn changed_catalog_candidate_cancels_and_fences_stale_preparation() {
    let initial = declaration(instance(25), 1, "twenty-five.localhost");
    let (mut registry, _clock, key) = registry(Duration::ZERO, initial);
    let stale_candidate = declaration(instance(25), 2, "stale-twenty-five.localhost");
    let actual_candidate = declaration(instance(25), 2, "actual-twenty-five.localhost");
    let deadline = registry
        .begin_candidate_preparation_deadline()
        .result
        .expect("start manager admission deadline");
    let BeginCandidatePreparation::Started(stale) = registry
        .begin_candidate_preparation(&deadline, stale_candidate, principal(1), None)
        .result
        .expect("reserve stale candidate")
    else {
        panic!("expected candidate preparation owner");
    };

    registry
        .reconcile_declarations(key.instance(), 2, [actual_candidate])
        .result
        .expect("publish changed candidate");
    assert!(stale.cancellation.is_cancelled());
    assert_eq!(
        registry
            .take_candidate_preparation(&stale.fence)
            .result
            .expect_err("changed candidate fences stale permit"),
        PublicationRegistryError::AttemptStale
    );
}

#[test]
fn candidate_preparation_carries_manager_deadline_and_fences_late_work() {
    let initial = declaration(instance(26), 1, "twenty-six.localhost");
    let (mut registry, clock, _key) = registry(Duration::ZERO, initial);
    let candidate = declaration(instance(26), 2, "next-twenty-six.localhost");
    let deadline = registry
        .begin_candidate_preparation_deadline()
        .result
        .expect("start manager admission deadline");
    clock.advance(Duration::from_secs(45));
    let BeginCandidatePreparation::Started(permit) = registry
        .begin_candidate_preparation(&deadline, candidate.clone(), principal(1), None)
        .result
        .expect("reserve candidate")
    else {
        panic!("expected candidate preparation owner");
    };
    assert_eq!(permit.fence.deadline, deadline.deadline);

    clock.advance(Duration::from_secs(15));
    let effects = registry.sweep_deadlines().effects;
    assert!(permit.cancellation.is_cancelled());
    assert!(effects.timed_out_preparations.contains(&permit.fence.token));
    assert_eq!(
        registry
            .take_candidate_preparation(&permit.fence)
            .result
            .expect_err("elapsed permit cannot issue an attempt"),
        PublicationRegistryError::AttemptStale
    );
    assert_eq!(
        registry
            .begin_candidate_preparation(&deadline, candidate, principal(1), None)
            .result
            .expect_err("late worker cannot restart the admission clock"),
        PublicationRegistryError::AttemptExpired
    );
}

#[tokio::test]
async fn candidate_waiter_reports_suspend_inclusive_timeout_promptly() {
    let initial = declaration(instance(27), 1, "twenty-seven.localhost");
    let (registry, clock, _key) = registry(Duration::ZERO, initial);
    let authority = authority(registry);
    let candidate = declaration(instance(27), 2, "next-twenty-seven.localhost");
    let deadline = authority
        .begin_candidate_preparation_deadline()
        .await
        .expect("start manager admission deadline");
    let PublisherCandidateAcquisitionPreparation::Required(permit) = authority
        .reserve_candidate_acquisition(&deadline, candidate, principal(1), None)
        .await
        .expect("reserve candidate")
    else {
        panic!("expected candidate preparation owner");
    };
    let waiter = permit.completion_waiter();

    clock.advance(PREPARATION_TTL);
    authority
        .sweep_deadlines()
        .await
        .expect("sweep candidate deadline");
    assert_eq!(
        authority
            .wait_for_candidate_preparation(waiter)
            .await
            .expect_err("candidate waiter observes timeout")
            .code(),
        protocol::StableErrorCode::PreparationTimedOut
    );
    assert_eq!(
        authority
            .complete_candidate_acquisition_preparation(*permit)
            .await
            .expect_err("timed-out permit cannot issue an attempt")
            .code(),
        protocol::StableErrorCode::AttemptStale
    );
}

#[tokio::test]
async fn manager_admission_deadline_waiter_uses_fake_clock_and_shutdown_fails_closed() {
    let initial = declaration(instance(28), 1, "twenty-eight.localhost");
    let (registry, clock, _key) = registry(Duration::ZERO, initial);
    let authority = authority(registry);
    let deadline = authority
        .begin_candidate_preparation_deadline()
        .await
        .expect("start manager admission deadline");
    let waiting_authority = authority.clone();
    let timeout = tokio::spawn(async move {
        waiting_authority
            .wait_for_candidate_preparation_deadline(deadline)
            .await
    });
    tokio::task::yield_now().await;
    clock.advance(PREPARATION_TTL);
    authority
        .sweep_deadlines()
        .await
        .expect("publish fake-clock advancement");
    assert_eq!(
        timeout.await.expect("join deadline waiter").code(),
        protocol::StableErrorCode::PreparationTimedOut
    );

    let shutdown_deadline = authority
        .begin_candidate_preparation_deadline()
        .await
        .expect("start shutdown deadline");
    let waiting_authority = authority.clone();
    let shutdown_waiter = tokio::spawn(async move {
        waiting_authority
            .wait_for_candidate_preparation_deadline(shutdown_deadline)
            .await
    });
    tokio::task::yield_now().await;
    authority.shutdown().await;
    assert_eq!(
        shutdown_waiter
            .await
            .expect("join shutdown deadline waiter")
            .code(),
        protocol::StableErrorCode::OperationCanceled
    );
}

#[tokio::test]
async fn authority_shutdown_cancels_preparation_and_rejects_successors() {
    let declaration = declaration(instance(23), 1, "twenty-three.localhost");
    let (registry, _clock, _key) = registry(Duration::ZERO, declaration.clone());
    let authority = authority(registry);
    let owner = principal(1);
    let deadline = authority
        .begin_candidate_preparation_deadline()
        .await
        .expect("begin candidate preparation deadline");
    let PublisherCandidateAcquisitionPreparation::Required(permit) = authority
        .reserve_candidate_acquisition(&deadline, declaration.clone(), owner.clone(), None)
        .await
        .expect("reserve preparation")
    else {
        panic!("expected preparation owner");
    };

    authority.shutdown().await;
    assert!(permit.is_cancelled());
    assert_eq!(
        authority
            .reserve_candidate_acquisition(&deadline, declaration, owner, None)
            .await
            .expect_err("shutdown authority rejects successors")
            .code(),
        protocol::StableErrorCode::OperationCanceled
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn linux_sandbox_no_host_suspend_guarantee_activates_without_logind() {
    use locald_publisher_client::ExplicitSandboxWakeMonitor;

    let declaration = declaration(instance(30), 1, "thirty.localhost");
    let (registry, _clock, _key) = registry(Duration::ZERO, declaration);
    let authority = authority(registry);

    let system = Arc::new(FakeWakeMonitor::default());
    system.fail_registration_with(WakeError::Unavailable);
    let fallback = Arc::new(FakeWakeMonitor::default());
    let monitor = ExplicitSandboxWakeMonitor::with_fallback(
        Arc::clone(&system) as _,
        Arc::clone(&fallback) as _,
    );

    authority
        .activate_wake_monitor(&monitor)
        .expect("explicit no-host-suspend policy activates without ambient wake services");
    assert_eq!(system.registration_attempts(), 1);
    assert_eq!(fallback.registration_attempts(), 1);
    authority
        .ensure_wake_trustworthy()
        .expect("the explicit no-host-suspend precondition admits publication operations");

    authority.shutdown().await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn linux_sandbox_no_host_suspend_guarantee_prefers_system_wake_observation() {
    use locald_publisher_client::ExplicitSandboxWakeMonitor;

    let declaration = declaration(instance(31), 1, "thirty-one.localhost");
    let (registry, _clock, _key) = registry(Duration::ZERO, declaration);
    let authority = authority(registry);
    let system = Arc::new(FakeWakeMonitor::default());
    let fallback = Arc::new(FakeWakeMonitor::default());
    let monitor = ExplicitSandboxWakeMonitor::with_fallback(
        Arc::clone(&system) as _,
        Arc::clone(&fallback) as _,
    );

    authority
        .activate_wake_monitor(&monitor)
        .expect("available system wake observation activates");
    assert_eq!(system.registration_attempts(), 1);
    assert_eq!(fallback.registration_attempts(), 0);

    authority.shutdown().await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn linux_sandbox_no_host_suspend_guarantee_propagates_system_failure() {
    use locald_publisher_client::ExplicitSandboxWakeMonitor;

    let declaration = declaration(instance(32), 1, "thirty-two.localhost");
    let (registry, _clock, _key) = registry(Duration::ZERO, declaration);
    let authority = authority(registry);
    let system = Arc::new(FakeWakeMonitor::default());
    system.fail_registration_with(WakeError::Failed("lost logind".to_owned()));
    let fallback = Arc::new(FakeWakeMonitor::default());
    let monitor = ExplicitSandboxWakeMonitor::with_fallback(
        Arc::clone(&system) as _,
        Arc::clone(&fallback) as _,
    );

    let error = authority
        .activate_wake_monitor(&monitor)
        .expect_err("an active system monitor failure must fail closed");
    assert!(error.to_string().contains("lost logind"));
    assert_eq!(system.registration_attempts(), 1);
    assert_eq!(fallback.registration_attempts(), 0);

    authority.shutdown().await;
}

#[tokio::test]
async fn sleep_entry_waits_out_active_transition_and_blocks_successors_before_ack() {
    let declaration = declaration(instance(30), 1, "thirty.localhost");
    let (registry, _clock, _key) = registry(Duration::ZERO, declaration);
    let authority = authority(registry);
    let monitor = Arc::new(FakeWakeMonitor::default());
    authority
        .activate_wake_monitor(monitor.as_ref())
        .expect("activate fake wake monitor");

    let active_transition = authority
        .inner
        .wake_barrier_gate
        .read()
        .expect("active publisher transition");
    let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel(1);
    let (returned_tx, returned_rx) = std::sync::mpsc::sync_channel(1);
    let suspending_monitor = Arc::clone(&monitor);
    let suspending = std::thread::spawn(move || {
        entered_tx.send(()).expect("announce sleep callback");
        suspending_monitor.suspend();
        returned_tx.send(()).expect("announce fenced sleep entry");
    });
    entered_rx
        .recv_timeout(Duration::from_secs(1))
        .expect("sleep callback starts");
    assert!(
        returned_rx.try_recv().is_err(),
        "sleep acknowledgement must wait for the active publisher transition"
    );

    drop(active_transition);
    returned_rx
        .recv_timeout(Duration::from_secs(1))
        .expect("sleep entry returns after authority is fenced");
    suspending.join().expect("join sleep callback");
    assert_eq!(
        authority
            .ensure_wake_trustworthy()
            .expect_err("sleep entry blocks successor publication operations")
            .code(),
        protocol::StableErrorCode::WakeBarrierPending
    );

    monitor.resume();
    tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            if authority.ensure_wake_trustworthy().is_ok() {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("resume applies the serialized wake barrier");
}

#[tokio::test]
async fn sleeping_and_pending_barrier_reject_renewal_before_mutation() {
    let declaration = declaration(instance(37), 1, "thirty-seven.localhost");
    let (mut registry, _clock, key) = registry(Duration::ZERO, declaration);
    let owner = principal(1);
    let drops = Arc::new(AtomicUsize::new(0));
    let (_attempt, grant) = publish(&mut registry, &key, &owner, 37, &drops);
    let lease_handle = grant.lease.wire();
    let (original_renewal_revision, original_deadline) = {
        let SlotState::Live(lease) = &registry.slots.get(&key).expect("live slot").state else {
            panic!("expected live lease");
        };
        (lease.renewal_revision, lease.deadline)
    };
    let authority = authority(registry);
    let monitor = FakeWakeMonitor::default();
    authority
        .activate_wake_monitor(&monitor)
        .expect("activate fake wake monitor");

    monitor.suspend();
    assert_eq!(
        authority
            .renew(&lease_handle, &owner)
            .await
            .expect_err("sleeping authority rejects renewal")
            .code(),
        protocol::StableErrorCode::WakeBarrierPending
    );
    {
        let registry = authority.inner.registry.lock().await;
        let SlotState::Live(lease) = &registry.slots.get(&key).expect("live slot").state else {
            panic!("expected live lease");
        };
        assert_eq!(lease.renewal_revision, original_renewal_revision);
        assert_eq!(lease.deadline, original_deadline);
    }

    // Hold the intermediate state deterministically so the async barrier
    // driver cannot win the race before the public renewal entry point.
    {
        let mut observation = authority
            .inner
            .wake_observation
            .lock()
            .expect("wake observation");
        let previous = std::mem::replace(&mut *observation, PublisherWakeObservation::Inactive);
        let PublisherWakeObservation::Sleeping(registration) = previous else {
            panic!("expected sleeping wake observation");
        };
        *observation = PublisherWakeObservation::BarrierPending(registration);
    }
    assert_eq!(
        authority
            .renew(&lease_handle, &owner)
            .await
            .expect_err("pending wake barrier rejects renewal")
            .code(),
        protocol::StableErrorCode::WakeBarrierPending
    );
    {
        let registry = authority.inner.registry.lock().await;
        let SlotState::Live(lease) = &registry.slots.get(&key).expect("live slot").state else {
            panic!("expected live lease");
        };
        assert_eq!(lease.renewal_revision, original_renewal_revision);
        assert_eq!(lease.deadline, original_deadline);
    }

    authority
        .apply_wake_barrier(true)
        .await
        .expect("apply pending wake barrier");
    authority
        .renew(&lease_handle, &owner)
        .await
        .expect("renewal succeeds after the barrier completes");
    let registry = authority.inner.registry.lock().await;
    let SlotState::Live(lease) = &registry.slots.get(&key).expect("live slot").state else {
        panic!("expected live lease");
    };
    assert_eq!(lease.renewal_revision, original_renewal_revision + 1);
}

#[tokio::test]
async fn resumed_wake_sweeps_expired_authority_and_releases_exact_wait() {
    let declaration = declaration(instance(31), 1, "thirty-one.localhost");
    let (mut registry, clock, key) = registry(Duration::ZERO, declaration);
    let owner = principal(1);
    let drops = Arc::new(AtomicUsize::new(0));
    let (_attempt, grant) = publish(&mut registry, &key, &owner, 31, &drops);
    let authority = authority(registry);
    let monitor = FakeWakeMonitor::default();
    authority
        .activate_wake_monitor(&monitor)
        .expect("activate fake wake monitor");

    let waiting_authority = authority.clone();
    let waiting_owner = owner.clone();
    let lease = grant.lease.wire();
    let binding_revision =
        protocol::BindingRevision::new(grant.binding_revision).expect("valid binding revision");
    let waiter = tokio::spawn(async move {
        waiting_authority
            .wait_ready(&lease, &waiting_owner, binding_revision)
            .await
    });
    tokio::task::yield_now().await;

    clock.advance(LEASE_TTL);
    monitor.resume();
    assert_eq!(
        authority
            .ensure_wake_trustworthy()
            .expect_err("wake callback closes the operation gate synchronously")
            .code(),
        protocol::StableErrorCode::WakeBarrierPending
    );
    for _ in 0..32 {
        if waiter.is_finished() {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert!(
        waiter.is_finished(),
        "resume must wake the exact readiness wait"
    );
    assert_eq!(
        waiter
            .await
            .expect("join readiness waiter")
            .expect_err("expired authority cannot become ready")
            .code(),
        protocol::StableErrorCode::LeaseLost
    );
    assert_eq!(drops.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn wait_ready_observes_pause_generation_across_coalesced_resume() {
    let declaration = declaration(instance(36), 1, "thirty-six.localhost");
    let (mut registry, _clock, key) = registry(Duration::ZERO, declaration);
    let owner = principal(1);
    let drops = Arc::new(AtomicUsize::new(0));
    let (_attempt, grant) = publish(&mut registry, &key, &owner, 36, &drops);
    let authority = authority(registry);
    let reached = Arc::new(tokio::sync::Notify::new());
    let resume = Arc::new(tokio::sync::Notify::new());
    authority.set_wait_ready_capture_hook(WaitReadyCaptureHook {
        reached: reached.clone(),
        resume: resume.clone(),
    });

    let waiting_authority = authority.clone();
    let waiting_owner = owner.clone();
    let lease = grant.lease.wire();
    let binding_revision =
        protocol::BindingRevision::new(grant.binding_revision).expect("valid binding revision");
    let waiter = tokio::spawn(async move {
        waiting_authority
            .wait_ready(&lease, &waiting_owner, binding_revision)
            .await
    });
    tokio::time::timeout(Duration::from_secs(1), reached.notified())
        .await
        .expect("readiness wait captures its exact pause generation");

    authority
        .renew(&grant.lease.wire(), &owner)
        .await
        .expect("ordinary renewal preserves the readiness fence");
    authority
        .set_project_paused(key.instance(), true)
        .await
        .expect("pause route after wait capture");
    authority
        .set_project_paused(key.instance(), false)
        .await
        .expect("resume before the waiter rereads authority");
    resume.notify_one();

    let error = tokio::time::timeout(Duration::from_secs(1), waiter)
        .await
        .expect("coalesced pause and resume terminate the exact wait")
        .expect("join readiness waiter")
        .expect_err("a later pause must not be erased by resume");
    assert_eq!(error.code(), protocol::StableErrorCode::ProjectPaused);

    authority
        .set_project_paused(key.instance(), true)
        .await
        .expect("pause before the second readiness capture");
    let reached = Arc::new(tokio::sync::Notify::new());
    let resume = Arc::new(tokio::sync::Notify::new());
    authority.set_wait_ready_capture_hook(WaitReadyCaptureHook {
        reached: reached.clone(),
        resume: resume.clone(),
    });
    let waiting_authority = authority.clone();
    let waiting_owner = owner.clone();
    let lease = grant.lease.wire();
    let binding_revision =
        protocol::BindingRevision::new(grant.binding_revision).expect("valid binding revision");
    let waiter = tokio::spawn(async move {
        waiting_authority
            .wait_ready(&lease, &waiting_owner, binding_revision)
            .await
    });
    tokio::time::timeout(Duration::from_secs(1), reached.notified())
        .await
        .expect("readiness wait captures the already-paused policy");
    authority
        .set_project_paused(key.instance(), false)
        .await
        .expect("resume before the already-paused waiter rereads authority");
    resume.notify_one();
    let error = tokio::time::timeout(Duration::from_secs(1), waiter)
        .await
        .expect("paused-at-capture wait terminates after coalesced resume")
        .expect("join paused-at-capture waiter")
        .expect_err("resume must not erase pause observed at wait capture");
    assert_eq!(error.code(), protocol::StableErrorCode::ProjectPaused);
    assert_eq!(drops.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn registry_policy_transition_waits_for_pending_wake_barrier() {
    let declaration = declaration(instance(35), 1, "thirty-five.localhost");
    let (registry, _clock, key) = registry(Duration::ZERO, declaration);
    let authority = authority(registry);
    let monitor = FakeWakeMonitor::default();
    authority
        .activate_wake_monitor(&monitor)
        .expect("activate fake wake monitor");

    let registry_guard = authority.inner.registry.lock().await;
    monitor.resume();
    let policy_authority = authority.clone();
    let policy = tokio::spawn(async move {
        policy_authority
            .set_project_paused(instance(35), true)
            .await
    });
    tokio::task::yield_now().await;
    assert!(
        !policy.is_finished(),
        "pause publication must not overtake the pending wake barrier"
    );

    drop(registry_guard);
    policy
        .await
        .expect("join pause publication")
        .expect("publish pause after wake barrier");
    assert_eq!(
        authority
            .projection(&key)
            .await
            .expect("read post-barrier projection")
            .map(|(state, _)| state),
        Some(PublicationState::RoutePaused)
    );
}

#[tokio::test]
async fn failed_wake_observation_retires_authority_and_rejects_successors() {
    let declaration = declaration(instance(32), 1, "thirty-two.localhost");
    let (mut registry, _clock, key) = registry(Duration::ZERO, declaration);
    let owner = principal(1);
    let drops = Arc::new(AtomicUsize::new(0));
    let (_attempt, grant) = publish(&mut registry, &key, &owner, 32, &drops);
    let authority = authority(registry);
    let monitor = FakeWakeMonitor::default();
    authority
        .activate_wake_monitor(&monitor)
        .expect("activate fake wake monitor");

    monitor.fail(WakeError::Failed("scripted wake failure".to_owned()));
    for _ in 0..32 {
        if drops.load(Ordering::SeqCst) == 1 {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(drops.load(Ordering::SeqCst), 1);
    assert_eq!(
        authority
            .renew(&grant.lease.wire(), &owner)
            .await
            .expect_err("failed wake observation blocks new authority")
            .code(),
        protocol::StableErrorCode::Internal
    );
    assert_eq!(
        authority
            .projection(&key)
            .await
            .expect("status projection remains available")
            .expect("declared projection")
            .0,
        PublicationState::WaitingForPublisher
    );
}

#[test]
fn readiness_deadline_uses_suspend_clock_even_when_renewal_extends_the_lease() {
    let declaration = declaration(instance(33), 1, "thirty-three.localhost");
    let (mut registry, clock, key) = registry(Duration::ZERO, declaration);
    let owner = principal(1);
    let drops = Arc::new(AtomicUsize::new(0));
    let (_attempt, grant) = publish(&mut registry, &key, &owner, 33, &drops);
    let wait_fence = registry
        .begin_wait_ready(&grant.lease, &owner, grant.binding_revision)
        .result
        .expect("begin readiness wait");

    clock.advance(Duration::from_secs(10));
    registry
        .renew(&grant.lease, &owner)
        .result
        .expect("renew lease independently");
    clock.advance(Duration::from_secs(20));
    assert_eq!(
        registry
            .wait_projection(&grant.lease, &owner, grant.binding_revision, &wait_fence)
            .result
            .expect_err("suspend-inclusive wait deadline elapsed"),
        PublicationRegistryError::WaitDeadlineElapsed
    );
    assert_eq!(drops.load(Ordering::SeqCst), 0);
    assert!(registry.renew(&grant.lease, &owner).result.is_ok());
}

#[test]
fn observed_pause_precedes_elapsed_wait_after_renewal_and_config_transfer() {
    let initial_declaration = declaration(instance(37), 1, "thirty-seven.localhost");
    let (mut registry, clock, key) = registry(Duration::ZERO, initial_declaration);
    let owner = principal(1);
    let drops = Arc::new(AtomicUsize::new(0));
    let (_attempt, grant) = publish(&mut registry, &key, &owner, 37, &drops);
    let wait_fence = registry
        .begin_wait_ready(&grant.lease, &owner, grant.binding_revision)
        .result
        .expect("capture readiness fence");

    registry
        .reconcile_declarations(
            key.instance(),
            2,
            [declaration(instance(37), 2, "thirty-seven.localhost")],
        )
        .result
        .expect("compatible config transfer preserves live authority");
    clock.advance(Duration::from_secs(10));
    registry
        .renew(&grant.lease, &owner)
        .result
        .expect("renew lease beyond the readiness deadline");
    registry
        .set_paused(key.instance(), true)
        .result
        .expect("pause after readiness capture");
    registry
        .set_paused(key.instance(), false)
        .result
        .expect("resume before readiness reread");
    clock.advance(Duration::from_secs(20));

    let (projection, wait_remaining) = registry
        .wait_projection(&grant.lease, &owner, grant.binding_revision, &wait_fence)
        .result
        .expect("observed pause wins over the coincident wait deadline");
    assert_eq!(projection.state, PublicationState::RoutePaused);
    assert_eq!(wait_remaining, Duration::ZERO);
    assert_eq!(drops.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn elapsed_preparation_reports_timeout_during_an_unrelated_transition() {
    let declaration = declaration(instance(34), 1, "thirty-four.localhost");
    let (registry, clock, key) = registry(Duration::ZERO, declaration.clone());
    let authority = authority(registry);
    let owner = principal(1);
    let deadline = authority
        .begin_candidate_preparation_deadline()
        .await
        .expect("begin candidate preparation deadline");
    let PublisherCandidateAcquisitionPreparation::Required(_permit) = authority
        .reserve_candidate_acquisition(&deadline, declaration.clone(), owner.clone(), None)
        .await
        .expect("reserve preparation")
    else {
        panic!("expected preparation owner");
    };
    let PublisherCandidateAcquisitionPreparation::Joined(waiter) = authority
        .reserve_candidate_acquisition(&deadline, declaration, owner, None)
        .await
        .expect("join preparation")
    else {
        panic!("expected joined preparation");
    };
    let joined_authority = authority.clone();
    let joined = tokio::spawn(async move {
        joined_authority
            .wait_for_candidate_preparation(waiter)
            .await
    });
    tokio::task::yield_now().await;

    clock.advance(PREPARATION_TTL);
    authority
        .projection(&key)
        .await
        .expect("unrelated projection sweeps elapsed preparation");
    assert_eq!(
        joined
            .await
            .expect("join preparation waiter")
            .expect_err("joined preparation times out")
            .code(),
        protocol::StableErrorCode::PreparationTimedOut
    );
}

#[test]
fn system_clock_is_suspend_inclusive_and_available_on_supported_macos() {
    let first = SystemPublicationClock.now().expect("system clock");
    let second = SystemPublicationClock.now().expect("system clock");
    assert!(second >= first);
}

#[test]
fn renewal_uses_commit_time_and_sweep_enforces_the_current_deadline() {
    let declaration = declaration(instance(3), 1, "three.localhost");
    let (mut registry, clock, key) = registry(Duration::ZERO, declaration);
    let owner = principal(1);
    let drops = Arc::new(AtomicUsize::new(0));
    let (_attempt, first) = publish(&mut registry, &key, &owner, 1, &drops);
    assert_eq!(first.schedule.expires_in, LEASE_TTL);

    clock.advance(Duration::from_secs(20));
    let renewed = registry
        .renew(&first.lease, &owner)
        .result
        .expect("renew lease");
    assert_eq!(renewed.schedule.expires_in, LEASE_TTL);

    clock.advance(Duration::from_secs(10));
    registry
        .sweep_deadlines()
        .result
        .expect("sweep before renewed deadline keeps lease live");
    assert_eq!(
        registry.projection(&key).expect("projection").state,
        PublicationState::CheckingEndpoint
    );

    clock.advance(Duration::from_secs(20));
    let swept = registry.sweep_deadlines();
    swept
        .result
        .expect("sweep at renewed deadline retires elapsed current lease");
    drop(swept.effects);
    assert_eq!(drops.load(Ordering::SeqCst), 1);
    assert_eq!(
        registry.projection(&key).expect("projection").state,
        PublicationState::WaitingForPublisher
    );
    assert_eq!(
        registry
            .renew(&renewed.lease, &owner)
            .result
            .expect_err("deadline is strict"),
        PublicationRegistryError::LeaseLost
    );
    assert_eq!(drops.load(Ordering::SeqCst), 1);
}

#[test]
fn acquisition_replay_does_not_extend_the_deadline() {
    let declaration = declaration(instance(4), 1, "four.localhost");
    let (mut registry, clock, key) = registry(Duration::ZERO, declaration);
    let owner = principal(1);
    let drops = Arc::new(AtomicUsize::new(0));
    let (attempt, grant) = publish(&mut registry, &key, &owner, 4, &drops);
    clock.advance(Duration::from_secs(25));
    let origin = registry.projection(&key).expect("projection").origin;
    let replay = registry
        .acquire(&attempt, &owner, &origin, capability(4, &drops))
        .result
        .expect("replay acquisition");
    assert_eq!(replay.lease, grant.lease);
    assert_eq!(replay.schedule.expires_in, Duration::from_secs(5));
    assert_eq!(replay.schedule.renew_after, Duration::ZERO);

    clock.advance(Duration::from_secs(5));
    let expired = registry.acquire(&attempt, &owner, &origin, capability(4, &drops));
    assert_eq!(
        expired
            .result
            .expect_err("replay cannot preserve an expired lease"),
        PublicationRegistryError::AttemptExpired
    );
    drop(expired.effects);
    assert_eq!(drops.load(Ordering::SeqCst), 3);
}

#[test]
fn pid_reuse_and_wrong_birth_cannot_mutate_authority() {
    let declaration = declaration(instance(5), 1, "five.localhost");
    let (mut registry, _clock, key) = registry(Duration::ZERO, declaration);
    let owner = principal(1);
    let reused_pid = principal(2);
    let drops = Arc::new(AtomicUsize::new(0));
    let (_attempt, grant) = publish(&mut registry, &key, &owner, 5, &drops);

    assert_eq!(
        registry
            .release(&grant.lease, &reused_pid)
            .result
            .expect_err("reused pid lacks authority"),
        PublicationRegistryError::LeaseLost
    );
    assert!(registry.renew(&grant.lease, &owner).result.is_ok());
    assert_eq!(drops.load(Ordering::SeqCst), 0);
}

#[test]
fn pause_and_wake_preserve_policy_but_never_fabricate_readiness() {
    let declaration = declaration(instance(6), 1, "six.localhost");
    let (mut registry, _clock, key) = registry(Duration::ZERO, declaration);
    let owner = principal(1);
    let drops = Arc::new(AtomicUsize::new(0));
    let (_attempt, grant) = publish(&mut registry, &key, &owner, 6, &drops);

    registry
        .set_paused(key.instance(), true)
        .result
        .expect("pause route");
    assert_eq!(
        registry.projection(&key).expect("projection").state,
        PublicationState::RoutePaused
    );
    registry
        .renew(&grant.lease, &owner)
        .result
        .expect("passive renewal remains allowed");
    assert_eq!(
        registry.projection(&key).expect("projection").state,
        PublicationState::RoutePaused
    );

    let resumed = registry.set_paused(key.instance(), false);
    resumed.result.expect("resume route policy");
    assert!(resumed.effects.probe_required.contains(&key));
    assert_eq!(
        registry.projection(&key).expect("projection").state,
        PublicationState::CheckingEndpoint
    );
    let wake = registry.wake_barrier(true);
    wake.result.expect("trustworthy wake");
    assert!(wake.effects.probe_required.contains(&key));
}

#[test]
fn pause_policy_applies_to_declarations_added_after_the_pause() {
    let first = declaration(instance(19), 1, "nineteen.localhost");
    let (mut registry, _clock, first_key) = registry(Duration::ZERO, first.clone());
    registry
        .set_paused(first_key.instance(), true)
        .result
        .expect("pause project routes");

    let mut retained = first;
    retained.configuration_revision = 2;
    let mut added = declaration(instance(19), 2, "preview.nineteen.localhost");
    added.service_name = "preview".into();
    let added_key = ServiceKey::new(added.project_instance_id, added.service_name.clone());
    registry
        .reconcile_declarations(first_key.instance(), 2, [retained, added])
        .result
        .expect("add declaration while project is paused");
    assert_eq!(
        registry
            .projection(&added_key)
            .expect("added projection")
            .state,
        PublicationState::RoutePaused
    );

    let owner = principal(1);
    let drops = Arc::new(AtomicUsize::new(0));
    let (_attempt, _grant) = publish(&mut registry, &added_key, &owner, 19, &drops);
    assert_eq!(
        registry
            .projection(&added_key)
            .expect("published projection")
            .state,
        PublicationState::RoutePaused
    );

    let resumed = registry.set_paused(first_key.instance(), false);
    resumed.result.expect("resume project routes");
    assert!(resumed.effects.probe_required.contains(&added_key));
    assert_eq!(
        registry
            .projection(&added_key)
            .expect("resumed projection")
            .state,
        PublicationState::CheckingEndpoint
    );
}

#[test]
fn missing_policy_applies_to_future_declarations_until_instance_retirement() {
    let project_instance = instance(22);
    let clock = FakePublicationClock::new(Duration::ZERO);
    let mut registry = PublicationRegistry::with_epoch(Arc::new(clock), DaemonEpoch::from_byte(22));
    registry
        .set_missing(project_instance, true)
        .result
        .expect("mark instance missing before discovery");

    let first = declaration(project_instance, 1, "twenty-two.localhost");
    let first_key = ServiceKey::new(project_instance, first.service_name.clone());
    registry
        .reconcile_declarations(project_instance, 1, [first.clone()])
        .result
        .expect("admit declaration for missing instance");
    assert_eq!(
        registry
            .projection(&first_key)
            .expect("first projection")
            .state,
        PublicationState::InstanceMissing
    );
    assert_eq!(
        registry
            .begin_acquisition_attempt(&first_key, principal(1))
            .result
            .expect_err("missing instance cannot begin publication"),
        PublicationRegistryError::InstanceMissing
    );

    let mut retained = first;
    retained.configuration_revision = 2;
    let mut added = declaration(project_instance, 2, "preview.twenty-two.localhost");
    added.service_name = "preview".into();
    let added_key = ServiceKey::new(project_instance, added.service_name.clone());
    registry
        .reconcile_declarations(project_instance, 2, [retained, added])
        .result
        .expect("add declaration while instance remains missing");
    assert_eq!(
        registry
            .projection(&added_key)
            .expect("added projection")
            .state,
        PublicationState::InstanceMissing
    );
    assert_eq!(
        registry
            .begin_acquisition_attempt(&added_key, principal(1))
            .result
            .expect_err("later declaration inherits missing policy"),
        PublicationRegistryError::InstanceMissing
    );

    registry
        .retire_instance(project_instance)
        .result
        .expect("retire missing instance");
    let replacement = declaration(project_instance, 3, "twenty-two.localhost");
    registry
        .reconcile_admitted_reregistration(project_instance, 3, [replacement])
        .result
        .expect("re-admit retired instance at a newer revision");
    assert_eq!(
        registry
            .projection(&first_key)
            .expect("replacement projection")
            .state,
        PublicationState::WaitingForPublisher
    );
}

#[test]
fn wake_retires_in_flight_candidate_preparation_and_fences_it_against_a_successor() {
    let declaration = declaration(instance(14), 1, "fourteen.localhost");
    let (mut registry, _clock, _key) = registry(Duration::ZERO, declaration.clone());
    let owner = principal(1);
    let deadline = registry
        .begin_candidate_preparation_deadline()
        .result
        .expect("begin candidate deadline");
    let BeginCandidatePreparation::Started(stale) = registry
        .begin_candidate_preparation(&deadline, declaration.clone(), owner.clone(), None)
        .result
        .expect("begin candidate before wake")
    else {
        panic!("expected in-flight candidate preparation");
    };

    registry
        .wake_barrier(true)
        .result
        .expect("trustworthy wake barrier");
    assert!(stale.cancellation.is_cancelled());
    assert_eq!(
        registry
            .take_candidate_preparation(&stale.fence)
            .result
            .expect_err("pre-wake candidate preparation must be retired"),
        PublicationRegistryError::AttemptStale
    );

    let BeginCandidatePreparation::Started(successor) = registry
        .begin_candidate_preparation(&deadline, declaration, owner, None)
        .result
        .expect("fresh candidate preparation succeeds after wake")
    else {
        panic!("expected successor candidate preparation");
    };
    assert!(!successor.cancellation.is_cancelled());
    assert_eq!(
        registry
            .take_candidate_preparation(&stale.fence)
            .result
            .expect_err("pre-wake fence cannot become current again"),
        PublicationRegistryError::AttemptStale
    );
    assert!(!successor.cancellation.is_cancelled());
    assert!(
        registry
            .take_candidate_preparation(&successor.fence)
            .result
            .is_ok()
    );
}

#[test]
fn expired_acquisition_attempt_cannot_interfere_with_a_successor() {
    let declaration = declaration(instance(23), 1, "twenty-three.localhost");
    let (mut registry, clock, key) = registry(Duration::ZERO, declaration);
    let owner = principal(1);
    let drops = Arc::new(AtomicUsize::new(0));
    let stale_attempt = begin_attempt(&mut registry, &key, &owner);
    let origin = registry.projection(&key).expect("projection").origin;

    clock.advance(ACQUISITION_ATTEMPT_TTL);
    registry
        .snapshot(&key)
        .result
        .expect("sweep exact deadline");

    let successor_attempt = begin_attempt(&mut registry, &key, &owner);
    assert_eq!(
        registry
            .acquire(&stale_attempt, &owner, &origin, capability(23, &drops))
            .result
            .expect_err("expired attempt cannot commit against successor"),
        PublicationRegistryError::AttemptMismatch
    );
    assert_eq!(drops.load(Ordering::SeqCst), 1);
    assert!(
        registry
            .acquire(&successor_attempt, &owner, &origin, capability(24, &drops))
            .result
            .is_ok()
    );
}

#[test]
fn clock_regression_and_failure_retire_all_authority() {
    let declaration = declaration(instance(7), 1, "seven.localhost");
    let (mut registry, clock, key) = registry(Duration::from_secs(100), declaration);
    let owner = principal(1);
    let drops = Arc::new(AtomicUsize::new(0));
    let (_attempt, grant) = publish(&mut registry, &key, &owner, 7, &drops);

    clock.set(Duration::from_secs(99));
    let outcome = registry.renew(&grant.lease, &owner);
    assert_eq!(
        outcome.result.expect_err("clock regression fails closed"),
        PublicationRegistryError::ClockRegressed
    );
    drop(outcome.effects);
    assert_eq!(drops.load(Ordering::SeqCst), 1);
    assert_eq!(
        registry.projection(&key).expect("projection").state,
        PublicationState::WaitingForPublisher
    );

    clock.fail();
    assert_eq!(
        registry
            .begin_acquisition_attempt(&key, owner)
            .result
            .expect_err("clock failure fails closed"),
        PublicationRegistryError::ClockUnavailable
    );
}

#[test]
fn declaration_transfer_preserves_only_compatible_live_authority() {
    let first = declaration(instance(8), 1, "eight.localhost");
    let (mut registry, _clock, key) = registry(Duration::ZERO, first.clone());
    let owner = principal(1);
    let drops = Arc::new(AtomicUsize::new(0));
    let (_attempt, grant) = publish(&mut registry, &key, &owner, 8, &drops);

    let mut alias_only = first.clone();
    alias_only.configuration_revision = 2;
    registry
        .reconcile_declarations(key.instance(), 2, [alias_only.clone()])
        .result
        .expect("alias-only transfer");
    assert!(registry.renew(&grant.lease, &owner).result.is_ok());

    let mut policy = alias_only;
    policy.configuration_revision = 3;
    policy.health_policy = PublishedHttpHealthPolicy::new("/health", 2, 5).expect("valid policy");
    let policy_effects = registry.reconcile_declarations(key.instance(), 3, [policy.clone()]);
    policy_effects.result.expect("health-policy transfer");
    assert!(policy_effects.effects.probe_required.contains(&key));
    assert!(registry.renew(&grant.lease, &owner).result.is_ok());

    let changed_origin = declaration(instance(8), 4, "replacement.localhost");
    let outcome = registry.reconcile_declarations(key.instance(), 4, [changed_origin]);
    outcome.result.expect("origin replacement is authoritative");
    drop(outcome.effects);
    assert_eq!(drops.load(Ordering::SeqCst), 1);
    assert_eq!(
        registry
            .renew(&grant.lease, &owner)
            .result
            .expect_err("old lease retired"),
        PublicationRegistryError::LeaseLost
    );
}

#[test]
fn stale_or_conflicting_declaration_batches_leave_current_authority_unchanged() {
    let current = declaration(instance(15), 2, "fifteen.localhost");
    let (mut registry, _clock, key) = registry(Duration::ZERO, current.clone());
    let owner = principal(1);
    let drops = Arc::new(AtomicUsize::new(0));
    let (_attempt, grant) = publish(&mut registry, &key, &owner, 15, &drops);

    let mut stale = current.clone();
    stale.configuration_revision = 1;
    assert_eq!(
        registry
            .reconcile_declarations(key.instance(), 1, [stale])
            .result
            .expect_err("stale batch must be rejected"),
        PublicationRegistryError::DeclarationConflict
    );
    assert!(registry.renew(&grant.lease, &owner).result.is_ok());
    assert_eq!(drops.load(Ordering::SeqCst), 0);

    let mut conflicting_duplicate = current.clone();
    conflicting_duplicate.configuration_revision = 3;
    conflicting_duplicate.origin = SemanticOrigin::https(
        &"replacement-fifteen.localhost"
            .parse()
            .expect("replacement domain"),
        443,
    );
    let mut same_key = current;
    same_key.configuration_revision = 3;
    assert_eq!(
        registry
            .reconcile_declarations(key.instance(), 3, [same_key, conflicting_duplicate],)
            .result
            .expect_err("conflicting duplicate key must fail atomically"),
        PublicationRegistryError::DeclarationConflict
    );
    assert!(registry.renew(&grant.lease, &owner).result.is_ok());
    assert_eq!(drops.load(Ordering::SeqCst), 0);
}

#[test]
fn instance_revision_fences_disjoint_empty_and_forgotten_snapshot_aba() {
    let instance = instance(16);
    let first = declaration(instance, 2, "sixteen.localhost");
    let (mut registry, _clock, first_key) = registry(Duration::ZERO, first.clone());
    let owner = principal(1);
    let drops = Arc::new(AtomicUsize::new(0));
    let (_first_attempt, first_grant) = publish(&mut registry, &first_key, &owner, 16, &drops);

    let mut replacement = declaration(instance, 3, "preview-sixteen.localhost");
    replacement.service_name = "preview".into();
    let replacement_key = ServiceKey::new(instance, replacement.service_name.clone());
    let replaced = registry.reconcile_declarations(instance, 3, [replacement.clone()]);
    replaced.result.expect("admit disjoint replacement");
    drop(replaced.effects);
    assert_eq!(drops.load(Ordering::SeqCst), 1);
    assert_eq!(
        registry
            .renew(&first_grant.lease, &owner)
            .result
            .expect_err("disjoint replacement retires old lease"),
        PublicationRegistryError::LeaseLost
    );
    let (_replacement_attempt, replacement_grant) =
        publish(&mut registry, &replacement_key, &owner, 17, &drops);

    assert_eq!(
        registry
            .reconcile_declarations(instance, 2, [first.clone()])
            .result
            .expect_err("delayed disjoint snapshot cannot revive old service"),
        PublicationRegistryError::DeclarationConflict
    );
    assert!(
        registry
            .renew(&replacement_grant.lease, &owner)
            .result
            .is_ok()
    );

    let removed = registry.reconcile_declarations(
        instance,
        4,
        std::iter::empty::<PublishedServiceDeclaration>(),
    );
    removed.result.expect("admit empty generation");
    drop(removed.effects);
    assert_eq!(drops.load(Ordering::SeqCst), 2);

    let mut readded = first.clone();
    readded.configuration_revision = 5;
    registry
        .reconcile_declarations(instance, 5, [readded.clone()])
        .result
        .expect("re-add service under a fresh generation");
    let (_readded_attempt, readded_grant) = publish(&mut registry, &first_key, &owner, 18, &drops);
    assert_eq!(
        registry
            .reconcile_declarations(
                instance,
                4,
                std::iter::empty::<PublishedServiceDeclaration>(),
            )
            .result
            .expect_err("delayed empty generation cannot remove re-added service"),
        PublicationRegistryError::DeclarationConflict
    );
    assert!(registry.renew(&readded_grant.lease, &owner).result.is_ok());

    let forgotten = registry.retire_instance(instance);
    forgotten.result.expect("forget exact instance");
    drop(forgotten.effects);
    assert_eq!(drops.load(Ordering::SeqCst), 3);
    assert_eq!(
        registry
            .reconcile_declarations(instance, 5, [readded])
            .result
            .expect_err("forgotten generation remains a tombstone"),
        PublicationRegistryError::DeclarationConflict
    );
}

#[test]
fn retirement_fences_delayed_newer_reconciliation_until_atomic_reregistration() {
    let instance = instance(32);
    let first = declaration(instance, 1, "thirty-two.localhost");
    let (mut registry, _clock, key) = registry(Duration::ZERO, first.clone());
    let owner = principal(1);
    let drops = Arc::new(AtomicUsize::new(0));
    let (_attempt, grant) = publish(&mut registry, &key, &owner, 32, &drops);
    let mut delayed = first.clone();
    delayed.configuration_revision = 2;

    let retired = registry.retire_instance(instance);
    retired.result.expect("retire exact instance");
    drop(retired.effects);
    assert_eq!(drops.load(Ordering::SeqCst), 1);
    assert!(registry.projection(&key).is_none());
    assert_eq!(
        registry
            .renew(&grant.lease, &owner)
            .result
            .expect_err("retirement revokes the prior lease"),
        PublicationRegistryError::LeaseLost
    );

    assert_eq!(
        registry
            .reconcile_declarations(instance, 2, [delayed.clone()])
            .result
            .expect_err("delayed newer reconciliation remains fenced"),
        PublicationRegistryError::DeclarationConflict
    );
    assert!(registry.projection(&key).is_none());

    assert_eq!(
        registry
            .reconcile_admitted_reregistration(instance, 1, [first])
            .result
            .expect_err("re-registration must advance the retired high-water revision"),
        PublicationRegistryError::DeclarationConflict
    );
    assert!(registry.projection(&key).is_none());
    assert_eq!(
        registry
            .reconcile_declarations(instance, 2, [delayed.clone()])
            .result
            .expect_err("failed admission leaves the retirement fence intact"),
        PublicationRegistryError::DeclarationConflict
    );

    registry
        .reconcile_admitted_reregistration(instance, 2, [delayed])
        .result
        .expect("atomic re-registration admits the newer declaration");
    assert_eq!(
        registry
            .projection(&key)
            .expect("re-registered projection")
            .state,
        PublicationState::WaitingForPublisher
    );
}

#[test]
fn skipped_instance_revision_applies_latest_declaration_but_retires_authority() {
    let current = declaration(instance(17), 2, "seventeen.localhost");
    let (mut registry, _clock, key) = registry(Duration::ZERO, current.clone());
    let owner = principal(1);
    let drops = Arc::new(AtomicUsize::new(0));
    let (_attempt, grant) = publish(&mut registry, &key, &owner, 17, &drops);

    let mut jumped = current;
    jumped.configuration_revision = 4;
    let outcome = registry.reconcile_declarations(key.instance(), 4, [jumped]);
    outcome.result.expect("apply latest admitted generation");
    drop(outcome.effects);
    assert_eq!(drops.load(Ordering::SeqCst), 1);
    assert_eq!(
        registry
            .renew(&grant.lease, &owner)
            .result
            .expect_err("unobserved generation prevents authority transfer"),
        PublicationRegistryError::LeaseLost
    );
    assert_eq!(
        registry.projection(&key).expect("latest projection").state,
        PublicationState::WaitingForPublisher
    );
}

#[test]
fn missing_and_exact_instance_retirement_do_not_cross_worktrees() {
    let first = declaration(instance(9), 1, "nine.localhost");
    let second = declaration(instance(10), 1, "ten.localhost");
    let clock = FakePublicationClock::new(Duration::ZERO);
    let mut registry = PublicationRegistry::with_epoch(Arc::new(clock), DaemonEpoch::from_byte(3));
    registry
        .reconcile_declarations(first.project_instance_id, 1, [first.clone()])
        .result
        .expect("admit first worktree");
    registry
        .reconcile_declarations(second.project_instance_id, 1, [second.clone()])
        .result
        .expect("admit second worktree");
    let first_key = ServiceKey::new(first.project_instance_id, first.service_name.clone());
    let second_key = ServiceKey::new(second.project_instance_id, second.service_name.clone());
    let owner = principal(1);
    let drops = Arc::new(AtomicUsize::new(0));
    publish(&mut registry, &first_key, &owner, 9, &drops);
    publish(&mut registry, &second_key, &owner, 10, &drops);

    registry
        .set_missing(first_key.instance(), true)
        .result
        .expect("mark exact instance missing");
    assert_eq!(
        registry
            .projection(&first_key)
            .expect("first projection")
            .state,
        PublicationState::InstanceMissing
    );
    assert_eq!(
        registry
            .projection(&second_key)
            .expect("second projection")
            .state,
        PublicationState::CheckingEndpoint
    );
    registry
        .set_missing(first_key.instance(), false)
        .result
        .expect("reactivate exact instance");
    assert_eq!(
        registry
            .projection(&first_key)
            .expect("first projection")
            .state,
        PublicationState::WaitingForPublisher
    );
    registry
        .retire_instance(first_key.instance())
        .result
        .expect("forget exact instance");
    assert!(registry.projection(&first_key).is_none());
    assert!(registry.projection(&second_key).is_some());
}

#[test]
fn rebind_is_exact_replayable_and_retires_the_old_capability() {
    let declaration = declaration(instance(11), 1, "eleven.localhost");
    let (mut registry, _clock, key) = registry(Duration::ZERO, declaration);
    let owner = principal(1);
    let drops = Arc::new(AtomicUsize::new(0));
    let (acquisition, first) = publish(&mut registry, &key, &owner, 1, &drops);
    let BeginRebind::Started { handle, origin, .. } = registry
        .begin_rebind(&first.lease, &owner, 1)
        .result
        .expect("begin rebind")
    else {
        panic!("expected fresh rebind");
    };
    let BeginRebindCandidate::Started(fence) = registry
        .begin_rebind_candidate(&handle, &owner, &origin, &ListenerIdentity::Test(2))
        .result
        .expect("begin rebind candidate")
    else {
        panic!("expected fresh candidate");
    };
    let committed = registry.commit_rebind(&fence, capability(2, &drops));
    let grant = committed.result.expect("commit rebind");
    assert_eq!(grant.binding_revision, 2);
    assert_eq!(
        registry.projection(&key).expect("rebound projection").state,
        PublicationState::Ready
    );
    let SlotState::Live(lease) = &registry.slots.get(&key).expect("rebound slot").state else {
        panic!("rebound lease remains live");
    };
    assert_eq!(lease.health, ObservedEndpointHealth::Healthy);
    assert_eq!(lease.traffic_scope.kind, TrafficScopeKind::Routable);
    drop(committed.effects);
    assert_eq!(drops.load(Ordering::SeqCst), 1);

    assert_eq!(
        registry
            .acquire(&acquisition, &owner, &origin, capability(1, &drops))
            .result
            .expect_err("acquisition replay is superseded"),
        PublicationRegistryError::BindingReplaced
    );
    assert!(matches!(
        registry
            .begin_rebind_candidate(&handle, &owner, &origin, &ListenerIdentity::Test(2))
            .result
            .expect("replay committed rebind"),
        BeginRebindCandidate::Replay(LeaseGrant {
            binding_revision: 2,
            ..
        })
    ));

    let successor = registry
        .replace_terminal_rebind(&grant.lease, &owner, &handle, 2)
        .result
        .expect("replace terminal rebind");
    assert_ne!(successor, handle);
}

#[test]
fn terminal_rebind_replay_rejects_a_replacement_macos_listener() {
    let declaration = declaration(instance(33), 1, "thirty-three.localhost");
    let (mut registry, _clock, key) = registry(Duration::ZERO, declaration);
    let owner = principal(1);
    let drops = Arc::new(AtomicUsize::new(0));
    let (_acquisition, grant) = publish(&mut registry, &key, &owner, 33, &drops);
    let BeginRebind::Started { handle, origin, .. } = registry
        .begin_rebind(&grant.lease, &owner, 1)
        .result
        .expect("begin rebind")
    else {
        panic!("expected fresh rebind");
    };
    let original_listener = macos_listener(3);
    let BeginRebindCandidate::Started(fence) = registry
        .begin_rebind_candidate(&handle, &owner, &origin, &original_listener)
        .result
        .expect("begin candidate")
    else {
        panic!("expected fresh candidate");
    };
    registry
        .fail_rebind(&fence, TerminalAttemptFailure::EndpointUnhealthy)
        .result
        .expect("record terminal rebind failure");

    assert_eq!(
        registry
            .begin_rebind_candidate(&handle, &owner, &origin, &original_listener)
            .result
            .expect("exact listener replays terminal result"),
        BeginRebindCandidate::Terminal(TerminalAttemptFailure::EndpointUnhealthy)
    );
    assert_eq!(
        registry
            .begin_rebind_candidate(&handle, &owner, &origin, &macos_listener(4))
            .result
            .expect_err("replacement listener must not inherit terminal replay"),
        PublicationRegistryError::AttemptMismatch
    );
}

#[test]
fn committed_rebind_replay_survives_compatible_declaration_transfers() {
    let first_declaration = declaration(instance(24), 1, "twenty-four.localhost");
    let (mut registry, clock, key) = registry(Duration::ZERO, first_declaration.clone());
    let owner = principal(1);
    let drops = Arc::new(AtomicUsize::new(0));
    let (_acquisition, first) = publish(&mut registry, &key, &owner, 24, &drops);
    let BeginRebind::Started { handle, origin, .. } = registry
        .begin_rebind(&first.lease, &owner, 1)
        .result
        .expect("begin rebind")
    else {
        panic!("expected fresh rebind");
    };
    let BeginRebindCandidate::Started(candidate) = registry
        .begin_rebind_candidate(&handle, &owner, &origin, &ListenerIdentity::Test(25))
        .result
        .expect("begin candidate")
    else {
        panic!("expected fresh candidate");
    };
    registry
        .commit_rebind(&candidate, capability(25, &drops))
        .result
        .expect("commit candidate");

    let mut alias_only = first_declaration.clone();
    alias_only.configuration_revision = 2;
    registry
        .reconcile_declarations(key.instance(), 2, [alias_only.clone()])
        .result
        .expect("transfer alias-only declaration");
    assert!(matches!(
        registry
            .begin_rebind_candidate(&handle, &owner, &origin, &ListenerIdentity::Test(25))
            .result
            .expect("replay after alias-only transfer"),
        BeginRebindCandidate::Replay(LeaseGrant {
            binding_revision: 2,
            ..
        })
    ));

    let mut health_reload = alias_only;
    health_reload.configuration_revision = 3;
    health_reload.health_policy =
        PublishedHttpHealthPolicy::new("/ready", 2, 5).expect("valid health policy");
    let transferred = registry.reconcile_declarations(key.instance(), 3, [health_reload]);
    transferred.result.expect("transfer health policy");
    assert!(transferred.effects.probe_required.contains(&key));
    assert!(matches!(
        registry
            .begin_rebind_candidate(&handle, &owner, &origin, &ListenerIdentity::Test(25))
            .result
            .expect("replay after health-policy transfer"),
        BeginRebindCandidate::Replay(LeaseGrant {
            binding_revision: 2,
            ..
        })
    ));

    clock.advance(REBIND_ATTEMPT_TTL);
    assert_eq!(
        registry
            .begin_rebind_candidate(&handle, &owner, &origin, &ListenerIdentity::Test(25))
            .result
            .expect_err("bounded replay expires at its original deadline"),
        PublicationRegistryError::AttemptStale
    );
}

#[test]
fn failed_rebind_replay_survives_alias_transfer_until_original_deadline() {
    let first_declaration = declaration(instance(30), 1, "thirty.localhost");
    let (mut registry, clock, key) = registry(Duration::ZERO, first_declaration.clone());
    let owner = principal(1);
    let drops = Arc::new(AtomicUsize::new(0));
    let (_acquisition, grant) = publish(&mut registry, &key, &owner, 30, &drops);
    let BeginRebind::Started { handle, origin, .. } = registry
        .begin_rebind(&grant.lease, &owner, 1)
        .result
        .expect("begin rebind")
    else {
        panic!("expected fresh rebind");
    };
    let listener = ListenerIdentity::Test(31);
    let BeginRebindCandidate::Started(candidate) = registry
        .begin_rebind_candidate(&handle, &owner, &origin, &listener)
        .result
        .expect("begin candidate")
    else {
        panic!("expected fresh candidate");
    };
    registry
        .fail_rebind(&candidate, TerminalAttemptFailure::EndpointUnhealthy)
        .result
        .expect("record failed rebind");

    let mut alias_only = first_declaration;
    alias_only.configuration_revision = 2;
    alias_only.domain_claims.insert(DomainPattern::exact(
        "alias.thirty.localhost"
            .parse()
            .expect("valid alias domain"),
    ));
    let transferred = registry.reconcile_declarations(key.instance(), 2, [alias_only]);
    transferred.result.expect("transfer alias-only declaration");
    assert!(!transferred.effects.probe_required.contains(&key));
    assert_eq!(
        registry
            .begin_rebind_candidate(&handle, &owner, &origin, &listener)
            .result
            .expect("replay failure after alias-only transfer"),
        BeginRebindCandidate::Terminal(TerminalAttemptFailure::EndpointUnhealthy)
    );

    clock.advance(REBIND_ATTEMPT_TTL - Duration::from_nanos(1));
    assert_eq!(
        registry
            .begin_rebind_candidate(&handle, &owner, &origin, &listener)
            .result
            .expect("replay failure before original deadline"),
        BeginRebindCandidate::Terminal(TerminalAttemptFailure::EndpointUnhealthy)
    );
    clock.advance(Duration::from_nanos(1));
    assert_eq!(
        registry
            .begin_rebind_candidate(&handle, &owner, &origin, &listener)
            .result
            .expect_err("bounded replay expires at its original deadline"),
        PublicationRegistryError::AttemptStale
    );
}

#[test]
fn health_policy_change_invalidates_failed_rebind_replay() {
    let first_declaration = declaration(instance(31), 1, "thirty-one.localhost");
    let (mut registry, _clock, key) = registry(Duration::ZERO, first_declaration.clone());
    let owner = principal(1);
    let drops = Arc::new(AtomicUsize::new(0));
    let (_acquisition, grant) = publish(&mut registry, &key, &owner, 31, &drops);
    let BeginRebind::Started { handle, origin, .. } = registry
        .begin_rebind(&grant.lease, &owner, 1)
        .result
        .expect("begin rebind")
    else {
        panic!("expected fresh rebind");
    };
    let listener = ListenerIdentity::Test(32);
    let BeginRebindCandidate::Started(candidate) = registry
        .begin_rebind_candidate(&handle, &owner, &origin, &listener)
        .result
        .expect("begin candidate")
    else {
        panic!("expected fresh candidate");
    };
    registry
        .fail_rebind(&candidate, TerminalAttemptFailure::EndpointUnhealthy)
        .result
        .expect("record failed rebind");

    let mut changed_policy = first_declaration;
    changed_policy.configuration_revision = 2;
    changed_policy.health_policy =
        PublishedHttpHealthPolicy::new("/ready", 2, 5).expect("valid health policy");
    let transferred = registry.reconcile_declarations(key.instance(), 2, [changed_policy]);
    transferred.result.expect("transfer changed health policy");
    assert!(transferred.effects.probe_required.contains(&key));
    assert_eq!(
        registry
            .begin_rebind_candidate(&handle, &owner, &origin, &listener)
            .result
            .expect_err("old failure does not replay under a new health policy"),
        PublicationRegistryError::AttemptStale
    );

    let BeginRebind::Started {
        handle: successor, ..
    } = registry
        .begin_rebind(&grant.lease, &owner, 1)
        .result
        .expect("begin replacement rebind")
    else {
        panic!("expected replacement rebind");
    };
    assert_ne!(successor, handle);
}

#[test]
fn committed_rebind_replay_survives_pause_resume_and_wake_until_deadline() {
    let declaration = declaration(instance(26), 1, "twenty-six.localhost");
    let (mut registry, clock, key) = registry(Duration::ZERO, declaration);
    let owner = principal(1);
    let drops = Arc::new(AtomicUsize::new(0));
    let (_acquisition, first) = publish(&mut registry, &key, &owner, 26, &drops);
    let BeginRebind::Started { handle, origin, .. } = registry
        .begin_rebind(&first.lease, &owner, 1)
        .result
        .expect("begin rebind")
    else {
        panic!("expected fresh rebind");
    };
    let BeginRebindCandidate::Started(candidate) = registry
        .begin_rebind_candidate(&handle, &owner, &origin, &ListenerIdentity::Test(27))
        .result
        .expect("begin candidate")
    else {
        panic!("expected fresh candidate");
    };
    registry
        .commit_rebind(&candidate, capability(27, &drops))
        .result
        .expect("commit candidate");

    registry
        .set_paused(key.instance(), true)
        .result
        .expect("pause route");
    assert!(matches!(
        registry
            .begin_rebind_candidate(&handle, &owner, &origin, &ListenerIdentity::Test(27))
            .result
            .expect("replay while paused"),
        BeginRebindCandidate::Replay(LeaseGrant {
            binding_revision: 2,
            ..
        })
    ));

    registry
        .set_paused(key.instance(), false)
        .result
        .expect("resume route");
    registry
        .wake_barrier(true)
        .result
        .expect("trustworthy wake");
    assert!(matches!(
        registry
            .begin_rebind_candidate(&handle, &owner, &origin, &ListenerIdentity::Test(27))
            .result
            .expect("replay after resume and wake"),
        BeginRebindCandidate::Replay(LeaseGrant {
            binding_revision: 2,
            ..
        })
    ));

    clock.advance(REBIND_ATTEMPT_TTL);
    assert_eq!(
        registry
            .begin_rebind_candidate(&handle, &owner, &origin, &ListenerIdentity::Test(27))
            .result
            .expect_err("bounded replay expires at its original deadline"),
        PublicationRegistryError::AttemptStale
    );
}

#[test]
fn failed_rebind_replay_survives_pause_resume_and_wake_until_deadline() {
    let declaration = declaration(instance(28), 1, "twenty-eight.localhost");
    let (mut registry, clock, key) = registry(Duration::ZERO, declaration);
    let owner = principal(1);
    let drops = Arc::new(AtomicUsize::new(0));
    let (_acquisition, grant) = publish(&mut registry, &key, &owner, 28, &drops);
    let BeginRebind::Started { handle, origin, .. } = registry
        .begin_rebind(&grant.lease, &owner, 1)
        .result
        .expect("begin rebind")
    else {
        panic!("expected fresh rebind");
    };
    let BeginRebindCandidate::Started(candidate) = registry
        .begin_rebind_candidate(&handle, &owner, &origin, &ListenerIdentity::Test(29))
        .result
        .expect("begin candidate")
    else {
        panic!("expected fresh candidate");
    };
    registry
        .fail_rebind(&candidate, TerminalAttemptFailure::EndpointUnhealthy)
        .result
        .expect("record failed rebind");

    registry
        .set_paused(key.instance(), true)
        .result
        .expect("pause route");
    assert_eq!(
        registry
            .begin_rebind_candidate(&handle, &owner, &origin, &ListenerIdentity::Test(29))
            .result
            .expect("replay failure while paused"),
        BeginRebindCandidate::Terminal(TerminalAttemptFailure::EndpointUnhealthy)
    );

    registry
        .set_paused(key.instance(), false)
        .result
        .expect("resume route");
    registry
        .wake_barrier(true)
        .result
        .expect("trustworthy wake");
    assert_eq!(
        registry
            .begin_rebind_candidate(&handle, &owner, &origin, &ListenerIdentity::Test(29))
            .result
            .expect("replay failure after resume and wake"),
        BeginRebindCandidate::Terminal(TerminalAttemptFailure::EndpointUnhealthy)
    );

    clock.advance(REBIND_ATTEMPT_TTL);
    assert_eq!(
        registry
            .begin_rebind_candidate(&handle, &owner, &origin, &ListenerIdentity::Test(29))
            .result
            .expect_err("bounded replay expires at its original deadline"),
        PublicationRegistryError::AttemptStale
    );
}

#[test]
fn pause_and_wake_retire_pending_and_in_flight_rebind_work() {
    let declaration = declaration(instance(27), 1, "twenty-seven.localhost");
    let (mut registry, _clock, key) = registry(Duration::ZERO, declaration);
    let owner = principal(1);
    let drops = Arc::new(AtomicUsize::new(0));
    let (_acquisition, grant) = publish(&mut registry, &key, &owner, 27, &drops);
    let BeginRebind::Started {
        handle: pending,
        origin,
        ..
    } = registry
        .begin_rebind(&grant.lease, &owner, 1)
        .result
        .expect("begin pending rebind")
    else {
        panic!("expected pending rebind");
    };

    registry
        .set_paused(key.instance(), true)
        .result
        .expect("pause route");
    assert_eq!(
        registry
            .begin_rebind_candidate(&pending, &owner, &origin, &ListenerIdentity::Test(28),)
            .result
            .expect_err("pause retires pending candidate"),
        PublicationRegistryError::AttemptStale
    );
    registry
        .set_paused(key.instance(), false)
        .result
        .expect("resume route");

    let BeginRebind::Started {
        handle: in_flight, ..
    } = registry
        .begin_rebind(&grant.lease, &owner, 1)
        .result
        .expect("begin in-flight rebind")
    else {
        panic!("expected successor rebind");
    };
    let BeginRebindCandidate::Started(candidate) = registry
        .begin_rebind_candidate(&in_flight, &owner, &origin, &ListenerIdentity::Test(29))
        .result
        .expect("begin in-flight candidate")
    else {
        panic!("expected in-flight candidate");
    };
    assert!(!candidate.cancellation.is_cancelled());

    registry
        .wake_barrier(true)
        .result
        .expect("trustworthy wake");
    assert!(candidate.cancellation.is_cancelled());
    assert_eq!(
        registry
            .commit_rebind(&candidate, capability(29, &drops))
            .result
            .expect_err("wake-canceled candidate cannot replace the binding"),
        PublicationRegistryError::AttemptStale
    );
}

#[test]
fn rebind_retirement_cancels_only_the_candidate_and_preserves_the_live_binding() {
    let declaration = declaration(instance(25), 1, "twenty-five.localhost");
    let (mut registry, clock, key) = registry(Duration::ZERO, declaration.clone());
    let owner = principal(1);
    let drops = Arc::new(AtomicUsize::new(0));
    let (_acquisition, grant) = publish(&mut registry, &key, &owner, 25, &drops);
    let BeginRebind::Started { handle, origin, .. } = registry
        .begin_rebind(&grant.lease, &owner, 1)
        .result
        .expect("begin rebind")
    else {
        panic!("expected fresh rebind");
    };
    let BeginRebindCandidate::Started(stale) = registry
        .begin_rebind_candidate(&handle, &owner, &origin, &ListenerIdentity::Test(26))
        .result
        .expect("begin candidate")
    else {
        panic!("expected in-flight candidate");
    };
    assert!(!stale.cancellation.is_cancelled());

    clock.advance(REBIND_ATTEMPT_TTL);
    registry
        .snapshot(&key)
        .result
        .expect("sweep rebind deadline");
    assert!(stale.cancellation.is_cancelled());
    assert_eq!(drops.load(Ordering::SeqCst), 0);
    assert!(registry.renew(&grant.lease, &owner).result.is_ok());

    let BeginRebind::Started {
        handle: successor_handle,
        ..
    } = registry
        .begin_rebind(&grant.lease, &owner, 1)
        .result
        .expect("begin successor rebind")
    else {
        panic!("expected successor rebind");
    };
    let BeginRebindCandidate::Started(successor) = registry
        .begin_rebind_candidate(
            &successor_handle,
            &owner,
            &origin,
            &ListenerIdentity::Test(27),
        )
        .result
        .expect("begin successor candidate")
    else {
        panic!("expected successor candidate");
    };
    assert!(!successor.cancellation.is_cancelled());
    let mut compatible_reload = declaration;
    compatible_reload.configuration_revision = 2;
    registry
        .reconcile_declarations(key.instance(), 2, [compatible_reload])
        .result
        .expect("compatible reload preserves the binding");
    assert!(successor.cancellation.is_cancelled());
    assert_eq!(
        registry
            .commit_rebind(&stale, capability(26, &drops))
            .result
            .expect_err("expired candidate cannot replace the binding"),
        PublicationRegistryError::AttemptStale
    );
    assert_eq!(drops.load(Ordering::SeqCst), 1);
    assert_eq!(
        registry
            .commit_rebind(&successor, capability(27, &drops))
            .result
            .expect_err("reload-canceled candidate cannot replace the binding"),
        PublicationRegistryError::AttemptStale
    );
    assert_eq!(drops.load(Ordering::SeqCst), 2);
    assert!(registry.renew(&grant.lease, &owner).result.is_ok());
}

#[test]
fn repeated_cycles_keep_one_constant_space_slot_and_restart_loses_authority() {
    let declaration = declaration(instance(12), 1, "twelve.localhost");
    let (mut registry, clock, key) = registry(Duration::ZERO, declaration.clone());
    let owner = principal(1);
    let drops = Arc::new(AtomicUsize::new(0));
    let mut last_handle = None;
    for cycle in 0..100 {
        let (_attempt, grant) = publish(
            &mut registry,
            &key,
            &owner,
            u64::try_from(cycle).expect("cycle fits") + 1,
            &drops,
        );
        last_handle = Some(grant.lease.clone());
        let outcome = registry.release(&grant.lease, &owner);
        outcome.result.expect("release cycle");
        drop(outcome.effects);
        assert_eq!(registry.declared_len(), 1);
        clock.advance(Duration::from_millis(1));
    }
    assert_eq!(drops.load(Ordering::SeqCst), 100);

    let mut restarted =
        PublicationRegistry::with_epoch(Arc::new(clock), DaemonEpoch::from_byte(99));
    restarted
        .reconcile_declarations(key.instance(), 1, [declaration])
        .result
        .expect("restore durable declaration only");
    assert_eq!(
        restarted.projection(&key).expect("projection").state,
        PublicationState::WaitingForPublisher
    );
    assert_eq!(
        restarted
            .renew(&last_handle.expect("last lease handle"), &owner)
            .result
            .expect_err("old daemon authority is gone"),
        PublicationRegistryError::LeaseLost
    );
}

#[test]
fn daemon_epoch_is_128_bits_and_redacted() {
    let epoch = DaemonEpoch::from_byte(1);
    assert_eq!(epoch.0.len(), 16);
    assert_eq!(format!("{epoch:?}"), "DaemonEpoch(<redacted>)");
}

#[test]
fn debug_output_redacts_every_private_authority_type() {
    let principal = principal(42);
    let epoch = DaemonEpoch::from_byte(1);
    let key = ServiceKey::new(instance(13), "workbench");
    let attempt = AcquisitionAttemptHandle {
        epoch: epoch.clone(),
        service: key.clone(),
        generation: 9,
        token: AuthorityToken::from_byte(2),
    };
    let lease = LeaseHandle {
        epoch,
        service: key,
        generation: 9,
        token: AuthorityToken::from_byte(3),
    };
    assert_eq!(format!("{principal:?}"), "PublisherPrincipal(<redacted>)");
    assert_eq!(
        format!("{attempt:?}"),
        "AcquisitionAttemptHandle(<redacted>)"
    );
    assert_eq!(format!("{lease:?}"), "LeaseHandle(<redacted>)");
    assert_eq!(
        format!("{:?}", ListenerIdentity::Test(12)),
        "ListenerIdentity(<redacted>)"
    );
}
