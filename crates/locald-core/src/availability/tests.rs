use super::batch::*;
use super::model::*;
use super::store::*;
use super::*;
use crate::ProjectInstanceId;
use crate::storage::atomic;
use std::io;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::UNIX_EPOCH;
use tempfile::TempDir;
use uuid::Uuid;

const START_SECONDS: u64 = 1_000_000;

#[test]
fn verifying_lifecycle_state_serializes_and_displays_distinctly() {
    assert_eq!(ProjectLifecycleState::Verifying.to_string(), "Verifying");
    let encoded = serde_json::to_string(&ProjectLifecycleState::Verifying).unwrap();
    assert_eq!(encoded, "\"verifying\"");
    let decoded: ProjectLifecycleState = serde_json::from_str(&encoded).unwrap();
    assert_eq!(decoded, ProjectLifecycleState::Verifying);
}

#[derive(Debug, Clone)]
struct FakeClock {
    seconds: Arc<AtomicU64>,
}

impl FakeClock {
    fn new(seconds: u64) -> Self {
        Self {
            seconds: Arc::new(AtomicU64::new(seconds)),
        }
    }

    fn advance(&self, duration: Duration) {
        self.seconds.fetch_add(duration.as_secs(), Ordering::SeqCst);
    }

    fn time(&self) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(self.seconds.load(Ordering::SeqCst))
    }
}

impl Clock for FakeClock {
    fn now(&self) -> SystemTime {
        self.time()
    }
}

struct Fixture {
    _temp: TempDir,
    data_dir: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().expect("create availability fixture");
        let data_dir = temp.path().join("data");
        Self {
            _temp: temp,
            data_dir,
        }
    }
}

fn instance_id(value: u128) -> ProjectInstanceId {
    ProjectInstanceId::from_str(&Uuid::from_u128(value).to_string())
        .expect("parse fixture project instance id")
}

async fn fake_store(
    fixture: &Fixture,
    project_instance_id: ProjectInstanceId,
    clock: FakeClock,
) -> AvailabilityStore<FakeClock> {
    AvailabilityStore::load_with_clock(&fixture.data_dir, project_instance_id, clock)
        .await
        .expect("load availability store")
}

#[test]
fn first_publication_repairs_every_non_root_hierarchy_owner() {
    assert_eq!(
        atomic::hierarchy_owners(Path::new("/existing/missing/nested/instances/instance-id")),
        vec![
            PathBuf::from("/existing/missing/nested/instances"),
            PathBuf::from("/existing/missing/nested"),
            PathBuf::from("/existing/missing"),
            PathBuf::from("/existing"),
        ]
    );
}

fn temporary_files(path: &Path) -> Vec<PathBuf> {
    let Some(parent) = path.parent() else {
        return Vec::new();
    };
    std::fs::read_dir(parent)
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .map(|entry| entry.path())
                .filter(|entry| {
                    entry
                        .file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(|name| {
                            Path::new(name)
                                .extension()
                                .is_some_and(|extension| extension.eq_ignore_ascii_case("tmp"))
                        })
                })
                .collect()
        })
        .unwrap_or_default()
}

#[test]
fn demand_keys_digest_private_identity_and_expose_safe_labels() {
    let private_identity = "private-conversation-123";
    let key = DemandKey::agent_conversation(private_identity)
        .expect("construct agent conversation demand");
    let serialized = serde_json::to_string(&key).expect("serialize demand key");

    assert_eq!(key.kind(), DemandKind::AgentConversation);
    assert_eq!(key.safe_label(), "Agent conversation");
    assert!(!serialized.contains(private_identity));
    assert_ne!(
        key,
        DemandKey::agent_conversation("private-conversation-456")
            .expect("construct second agent conversation demand")
    );
    assert_eq!(
        DemandKey::vs_code_window(" ").expect_err("reject empty private identity"),
        DemandKeyError::EmptyPrivateIdentity {
            kind: DemandKind::VsCodeWindow
        }
    );
    let manual_session = DemandKey::manual_cli_session("manual-session-123")
        .expect("construct owned Manual CLI demand");
    let serialized_manual =
        serde_json::to_string(&manual_session).expect("serialize owned Manual CLI demand");
    assert_eq!(manual_session.kind(), DemandKind::ManualCli);
    assert_eq!(manual_session.safe_label(), "Manual CLI");
    assert_ne!(manual_session, DemandKey::manual_cli());
    assert!(!serialized_manual.contains("manual-session-123"));
    assert_eq!(
        serde_json::from_str::<DemandKey>(&serialized_manual)
            .expect("deserialize owned Manual CLI demand"),
        manual_session
    );
    let explicit_resume = DemandKey::explicit_resume();
    assert_eq!(explicit_resume.safe_label(), "Explicit resume");
    assert_eq!(
        serde_json::to_value(&explicit_resume).expect("serialize explicit Resume demand"),
        serde_json::json!({
            "kind": "stopped_page_resume",
            "owner": null
        })
    );
    assert_eq!(AGENT_DEMAND_TTL, AGENT_ACTIVE_TTL + AGENT_REVIEW_GRACE);
}

#[test]
fn lease_validation_enforces_canonical_deadline() {
    let now = UNIX_EPOCH + Duration::from_secs(START_SECONDS);
    let mut lease =
        DemandLease::new(DemandKey::manual_cli(), 1, now).expect("construct manual lease");
    lease.expires_at = Some(now + Duration::from_secs(1));

    assert!(lease.validate(1).is_err());
}

#[tokio::test]
async fn prepared_initialization_materializes_one_authoritative_record() {
    let fixture = Fixture::new();
    let clock = FakeClock::new(START_SECONDS);
    let project_instance_id = instance_id(31);
    let mut store = fake_store(&fixture, project_instance_id, clock.clone()).await;
    let batch =
        AvailabilityBatch::new(clock.time()).with_operation(AvailabilityBatchOperation::Initialize);

    let prepared = store
        .prepare_batch(&batch)
        .await
        .expect("prepare initialization");
    assert_eq!(prepared.expected(), &AvailabilityStateImage::Retired);
    assert_eq!(
        prepared.target(),
        &AvailabilityStateImage::Present(ProjectAvailability::default())
    );
    assert!(!store.path().exists());

    let applied = store
        .apply_prepared_batch(&prepared)
        .await
        .expect("publish initialization");
    assert_eq!(
        applied.disposition(),
        AvailabilityBatchDisposition::Published
    );
    assert!(store.path().is_file());

    let replayed = store
        .apply_prepared_batch(&prepared)
        .await
        .expect("replay initialization");
    assert_eq!(
        replayed.disposition(),
        AvailabilityBatchDisposition::AlreadyApplied
    );
}

#[tokio::test]
async fn serialized_prepared_replay_preserves_fixed_deadlines_and_generation() {
    let fixture = Fixture::new();
    let clock = FakeClock::new(START_SECONDS);
    let project_instance_id = instance_id(32);
    let mut store = fake_store(&fixture, project_instance_id, clock.clone()).await;
    let effective_at = clock.time();
    let batch = AvailabilityBatch::new(effective_at).with_operation(
        AvailabilityBatchOperation::EnsureDemand(DemandKey::manual_cli()),
    );
    let prepared = store
        .prepare_batch(&batch)
        .await
        .expect("prepare fixed-time ensure");
    let journal_bytes = serde_json::to_vec(&prepared).expect("serialize prepared batch");

    clock.advance(Duration::from_hours(1));
    let replay_payload: PreparedAvailabilityBatch =
        serde_json::from_slice(&journal_bytes).expect("deserialize prepared batch");
    store
        .apply_prepared_batch(&replay_payload)
        .await
        .expect("apply prepared batch after clock advance");
    let first_bytes = std::fs::read(store.path()).expect("read first publication");

    clock.advance(Duration::from_hours(1));
    let mut restarted = fake_store(&fixture, project_instance_id, clock).await;
    let replayed = restarted
        .apply_prepared_batch(&replay_payload)
        .await
        .expect("replay prepared batch after restart");
    assert_eq!(
        replayed.disposition(),
        AvailabilityBatchDisposition::AlreadyApplied
    );
    assert_eq!(
        std::fs::read(restarted.path()).expect("read replayed publication"),
        first_bytes
    );

    let snapshot = restarted.snapshot().await.expect("load replayed snapshot");
    assert_eq!(snapshot.activity_generation(), 1);
    let demand = snapshot.demands().first().expect("manual demand exists");
    assert_eq!(demand.acquired_at(), effective_at);
    assert_eq!(demand.renewed_at(), effective_at);
    assert_eq!(demand.expires_at(), Some(effective_at + MANUAL_DEMAND_TTL));
}

#[test]
fn prepared_validation_rejects_invalid_keys_in_noop_demand_operations() {
    let effective_at = UNIX_EPOCH + Duration::from_secs(START_SECONDS);
    let key = DemandKey::vs_code_window("window-42").expect("construct window demand");
    let operations = [
        AvailabilityBatchOperation::RenewDemand(key.clone()),
        AvailabilityBatchOperation::ReleaseDemand(key),
    ];

    for operation in operations {
        let batch = AvailabilityBatch::new(effective_at).with_operation(operation);
        let prepared = prepare_availability_batch(
            instance_id(39),
            AvailabilityStateImage::Retired,
            &batch,
            Path::new("<tampered-journal>"),
        )
        .expect("prepare valid no-op demand operation");
        let mut encoded = serde_json::to_value(prepared).expect("serialize prepared batch");
        let value = &mut encoded["batch"]["operations"][0]["value"];
        let key = if value.get("key").is_some() {
            &mut value["key"]
        } else {
            value
        };
        key["owner"] = serde_json::json!("not-a-canonical-digest");
        let tampered: PreparedAvailabilityBatch =
            serde_json::from_value(encoded).expect("decode structurally valid tampered batch");

        assert!(matches!(
            tampered.validate(),
            Err(AvailabilityError::InvalidData { .. })
        ));
    }
}

#[test]
fn persisted_availability_enums_reject_unknown_fields() {
    let effective_at = UNIX_EPOCH + Duration::from_secs(START_SECONDS);
    let batch =
        AvailabilityBatch::new(effective_at).with_operation(AvailabilityBatchOperation::Initialize);
    let prepared = prepare_availability_batch(
        instance_id(40),
        AvailabilityStateImage::Retired,
        &batch,
        Path::new("<unknown-fields>"),
    )
    .expect("prepare initialization");

    let mut unknown_operation =
        serde_json::to_value(&prepared).expect("serialize prepared operation");
    unknown_operation["batch"]["operations"][0]["unexpected"] = serde_json::json!(true);
    assert!(
        serde_json::from_value::<PreparedAvailabilityBatch>(unknown_operation).is_err(),
        "operation payload must reject unknown fields"
    );

    let mut unknown_image = serde_json::to_value(prepared).expect("serialize prepared image");
    unknown_image["expected"]["unexpected"] = serde_json::json!(true);
    assert!(
        serde_json::from_value::<PreparedAvailabilityBatch>(unknown_image).is_err(),
        "state image must reject unknown fields"
    );
}

#[tokio::test]
async fn batch_operation_order_controls_pause_barrier_semantics() {
    let fixture = Fixture::new();
    let clock = FakeClock::new(START_SECONDS);
    let project_instance_id = instance_id(33);
    let mut store = fake_store(&fixture, project_instance_id, clock.clone()).await;
    let stop_batch = AvailabilityBatch::new(clock.time())
        .with_operation(AvailabilityBatchOperation::EnsureDemand(
            DemandKey::manual_cli(),
        ))
        .with_operation(AvailabilityBatchOperation::PauseProject);
    let stopped = store
        .apply_batch(&stop_batch)
        .await
        .expect("ensure then pause");
    let AvailabilityStateImage::Present(stopped) = stopped.target() else {
        panic!("stopped target should remain present");
    };
    assert_eq!(stopped.activity_generation(), 1);
    assert!(stopped.is_paused());
    assert!(!stopped.desired_up_at(clock.time()));

    clock.advance(Duration::from_secs(1));
    let resume_batch = AvailabilityBatch::new(clock.time())
        .with_operation(AvailabilityBatchOperation::PauseProject)
        .with_operation(AvailabilityBatchOperation::EnsureDemand(
            DemandKey::manual_cli(),
        ));
    let prepared = store
        .prepare_batch(&resume_batch)
        .await
        .expect("prepare pause then ensure");
    store
        .apply_prepared_batch(&prepared)
        .await
        .expect("publish pause then ensure");
    store
        .apply_prepared_batch(&prepared)
        .await
        .expect("replay pause then ensure");

    let resumed = store.snapshot().await.expect("load resumed snapshot");
    assert_eq!(resumed.activity_generation(), 2);
    assert!(!resumed.is_paused());
    assert!(resumed.desired_up_at(clock.time()));
}

#[tokio::test]
async fn prepared_retirement_removes_state_and_replays_idempotently() {
    let fixture = Fixture::new();
    let clock = FakeClock::new(START_SECONDS);
    let project_instance_id = instance_id(34);
    let mut store = fake_store(&fixture, project_instance_id, clock.clone()).await;
    let seed = AvailabilityBatch::new(clock.time())
        .with_operation(AvailabilityBatchOperation::EnsureDemand(
            DemandKey::manual_cli(),
        ))
        .with_operation(AvailabilityBatchOperation::SetAlwaysOn(true))
        .with_operation(AvailabilityBatchOperation::SetTrustedLaunchPath(Some(
            "/usr/bin".to_owned(),
        )));
    store.apply_batch(&seed).await.expect("seed availability");
    assert!(store.path().is_file());

    let retire =
        AvailabilityBatch::new(clock.time()).with_operation(AvailabilityBatchOperation::Retire);
    let prepared = store
        .prepare_batch(&retire)
        .await
        .expect("prepare retirement");
    let applied = store
        .apply_prepared_batch(&prepared)
        .await
        .expect("retire availability");
    assert_eq!(
        applied.disposition(),
        AvailabilityBatchDisposition::Published
    );
    assert!(!store.path().exists());

    let mut restarted = fake_store(&fixture, project_instance_id, clock).await;
    let replayed = restarted
        .apply_prepared_batch(&prepared)
        .await
        .expect("replay retirement");
    assert_eq!(
        replayed.disposition(),
        AvailabilityBatchDisposition::AlreadyApplied
    );
    assert_eq!(
        restarted.snapshot().await.expect("load retired state"),
        ProjectAvailability::default()
    );
}

#[tokio::test]
async fn prepared_publication_fails_closed_after_base_changes() {
    let fixture = Fixture::new();
    let clock = FakeClock::new(START_SECONDS);
    let project_instance_id = instance_id(35);
    let mut first = fake_store(&fixture, project_instance_id, clock.clone()).await;
    let mut second = fake_store(&fixture, project_instance_id, clock.clone()).await;
    let prepared = first
        .prepare_batch(&AvailabilityBatch::new(clock.time()).with_operation(
            AvailabilityBatchOperation::EnsureDemand(DemandKey::manual_cli()),
        ))
        .await
        .expect("prepare manual demand");

    second
        .apply_batch(
            &AvailabilityBatch::new(clock.time())
                .with_operation(AvailabilityBatchOperation::SetAlwaysOn(true)),
        )
        .await
        .expect("publish intervening policy");
    let intervening = std::fs::read(second.path()).expect("read intervening publication");

    let error = first
        .apply_prepared_batch(&prepared)
        .await
        .expect_err("reject stale prepared base");
    assert!(matches!(error, AvailabilityError::BatchBaseMismatch { .. }));
    assert_eq!(
        std::fs::read(first.path()).expect("reread authoritative state"),
        intervening
    );
}

#[cfg(unix)]
#[tokio::test]
async fn prepared_default_base_preserves_a_dangling_availability_symlink() {
    let fixture = Fixture::new();
    let clock = FakeClock::new(START_SECONDS);
    let project_instance_id = instance_id(36);
    let mut store = fake_store(&fixture, project_instance_id, clock.clone()).await;
    let prepared = store
        .prepare_batch(
            &AvailabilityBatch::new(clock.time())
                .with_operation(AvailabilityBatchOperation::Initialize),
        )
        .await
        .expect("prepare availability from the retired default base");
    assert_eq!(prepared.expected(), &AvailabilityStateImage::Retired);

    let availability_path = store.path().to_path_buf();
    let parent = availability_path
        .parent()
        .expect("availability path has a parent");
    std::fs::create_dir_all(parent).expect("create availability parent");
    let missing_target = parent.join("missing-availability-target.json");
    std::os::unix::fs::symlink(&missing_target, &availability_path)
        .expect("create dangling availability symlink");

    let error = store
        .apply_prepared_batch(&prepared)
        .await
        .expect_err("dangling availability entry must not equal the retired base");
    assert!(matches!(
        error,
        AvailabilityError::Io {
            operation: "read availability state",
            source,
            ..
        } if source.kind() == io::ErrorKind::NotFound
    ));
    assert!(
        std::fs::symlink_metadata(&availability_path)
            .expect("inspect preserved availability entry")
            .file_type()
            .is_symlink()
    );
    assert_eq!(
        std::fs::read_link(&availability_path)
            .expect("read preserved dangling availability symlink"),
        missing_target
    );
    assert!(temporary_files(&availability_path).is_empty());
}

#[tokio::test]
async fn batch_rejects_malformed_authoritative_state_without_rewriting_it() {
    let fixture = Fixture::new();
    let clock = FakeClock::new(START_SECONDS);
    let project_instance_id = instance_id(36);
    let mut store = fake_store(&fixture, project_instance_id, clock.clone()).await;
    let content = b"{ malformed availability";
    std::fs::create_dir_all(store.path().parent().expect("availability parent"))
        .expect("create availability parent");
    std::fs::write(store.path(), content).expect("write malformed availability");

    let error = store
        .apply_batch(
            &AvailabilityBatch::new(clock.time())
                .with_operation(AvailabilityBatchOperation::Retire),
        )
        .await
        .expect_err("reject malformed authoritative state");
    assert!(matches!(error, AvailabilityError::InvalidData { .. }));
    assert_eq!(
        std::fs::read(store.path()).expect("read preserved malformed state"),
        content
    );
}

#[tokio::test]
async fn explicit_ensure_acquires_then_renews_a_live_owner() {
    let fixture = Fixture::new();
    let clock = FakeClock::new(START_SECONDS);
    let mut store = fake_store(&fixture, instance_id(1), clock.clone()).await;
    let key = DemandKey::manual_cli();

    let acquired = store
        .ensure_demand(key.clone())
        .await
        .expect("acquire manual demand");
    assert_eq!(acquired.effect, EnsureDemandEffect::Acquired);
    assert_eq!(acquired.lease.generation(), 1);
    assert_eq!(
        acquired.lease.expires_at(),
        Some(clock.time() + MANUAL_DEMAND_TTL)
    );

    clock.advance(Duration::from_secs(10));
    let renewed = store
        .ensure_demand(key)
        .await
        .expect("renew live manual demand");
    assert_eq!(renewed.effect, EnsureDemandEffect::Renewed);
    assert_eq!(renewed.lease.generation(), 1);
    assert_eq!(renewed.lease.acquired_at(), acquired.lease.acquired_at());
    assert_eq!(renewed.lease.renewed_at(), clock.time());
    assert_eq!(store.availability.activity_generation(), 1);
}

#[tokio::test]
async fn canonical_demand_deadlines_expire_at_the_exact_wall_clock_boundary() {
    let cases = [
        (instance_id(101), DemandKey::manual_cli(), MANUAL_DEMAND_TTL),
        (
            instance_id(102),
            DemandKey::vs_code_window("deadline-window").expect("construct editor demand"),
            VSCODE_DEMAND_TTL,
        ),
        (
            instance_id(103),
            DemandKey::agent_conversation("deadline-conversation").expect("construct agent demand"),
            AGENT_DEMAND_TTL,
        ),
    ];

    for (project_instance_id, demand, ttl) in cases {
        let fixture = Fixture::new();
        let clock = FakeClock::new(START_SECONDS);
        let mut store = fake_store(&fixture, project_instance_id, clock.clone()).await;
        let acquired = store
            .ensure_demand(demand)
            .await
            .expect("acquire canonical demand");
        let expires_at = clock.time() + ttl;
        assert_eq!(acquired.lease.expires_at(), Some(expires_at));

        clock.advance(ttl - Duration::from_secs(1));
        assert!(store.desired_up().await.expect("demand remains live"));

        clock.advance(Duration::from_secs(1));
        assert!(!store.desired_up().await.expect("demand reaches expiry"));
        assert_eq!(
            store
                .sweep_and_decide()
                .await
                .expect("sweep exact demand expiry"),
            ConvergenceDecision::PreserveRuntimeUntil {
                deadline: expires_at + SHUTDOWN_COOLDOWN,
            }
        );
    }
}

#[tokio::test]
async fn vscode_heartbeat_cadence_renews_then_expires_after_silence() {
    let fixture = Fixture::new();
    let clock = FakeClock::new(START_SECONDS);
    let mut store = fake_store(&fixture, instance_id(104), clock.clone()).await;
    let editor = DemandKey::vs_code_window("heartbeat-window").expect("construct editor demand");

    store
        .ensure_demand(editor.clone())
        .await
        .expect("acquire editor demand");
    for _ in 0..3 {
        clock.advance(VSCODE_RENEWAL_INTERVAL);
        let renewed = store
            .renew_demand(&editor)
            .await
            .expect("renew editor heartbeat");
        let lease = match renewed {
            RenewDemandResult::Renewed(lease) => lease,
            other => {
                assert!(matches!(other, RenewDemandResult::Renewed(_)));
                continue;
            }
        };
        assert_eq!(lease.renewed_at(), clock.time());
        assert_eq!(lease.expires_at(), Some(clock.time() + VSCODE_DEMAND_TTL));
    }

    clock.advance(VSCODE_DEMAND_TTL - Duration::from_secs(1));
    assert!(store.desired_up().await.expect("editor remains live"));
    clock.advance(Duration::from_secs(1));
    assert!(!store.desired_up().await.expect("silent editor expires"));
}

#[tokio::test]
async fn agent_demand_spans_active_time_and_review_grace() {
    let fixture = Fixture::new();
    let clock = FakeClock::new(START_SECONDS);
    let mut store = fake_store(&fixture, instance_id(105), clock.clone()).await;

    store
        .ensure_demand(
            DemandKey::agent_conversation("review-conversation").expect("construct agent demand"),
        )
        .await
        .expect("acquire agent demand");
    clock.advance(AGENT_ACTIVE_TTL);
    assert!(store.desired_up().await.expect("agent enters review grace"));
    clock.advance(AGENT_REVIEW_GRACE - Duration::from_secs(1));
    assert!(
        store
            .desired_up()
            .await
            .expect("agent remains live through review grace")
    );
    clock.advance(Duration::from_secs(1));
    assert!(
        !store
            .desired_up()
            .await
            .expect("agent expires after review grace")
    );
}

#[tokio::test]
async fn new_owner_advances_generation_and_demands_coexist() {
    let fixture = Fixture::new();
    let clock = FakeClock::new(START_SECONDS);
    let mut store = fake_store(&fixture, instance_id(2), clock).await;

    store
        .ensure_demand(DemandKey::manual_cli())
        .await
        .expect("acquire manual demand");
    let editor = store
        .ensure_demand(DemandKey::vs_code_window("window-1").expect("construct editor demand"))
        .await
        .expect("acquire editor demand");

    assert_eq!(editor.effect, EnsureDemandEffect::Acquired);
    assert_eq!(editor.lease.generation(), 2);
    assert_eq!(store.availability.activity_generation(), 2);
    assert_eq!(store.availability.demands().len(), 2);
    assert!(store.desired_up().await.expect("derive desired state"));
}

#[tokio::test]
async fn passive_renewal_cannot_cross_a_pause_barrier() {
    let fixture = Fixture::new();
    let clock = FakeClock::new(START_SECONDS);
    let mut store = fake_store(&fixture, instance_id(3), clock.clone()).await;
    let manual = DemandKey::manual_cli();

    store
        .ensure_demand(manual.clone())
        .await
        .expect("acquire manual demand");
    assert!(store.pause_project().await.expect("pause project"));
    assert!(store.availability.is_paused());

    clock.advance(Duration::from_secs(20));
    let renewed = store
        .renew_demand(&manual)
        .await
        .expect("passively renew demand");
    let lease = match renewed {
        RenewDemandResult::Renewed(lease) => lease,
        other => return assert!(matches!(other, RenewDemandResult::Renewed(_))),
    };
    assert_eq!(lease.generation(), 1);
    assert_eq!(store.availability.activity_generation(), 1);
    assert!(store.availability.is_paused());
    assert!(!store.desired_up().await.expect("derive paused state"));

    let resumed = store
        .ensure_demand(manual)
        .await
        .expect("explicitly resume demand");
    assert_eq!(resumed.effect, EnsureDemandEffect::Resumed);
    assert_eq!(resumed.lease.generation(), 2);
    assert!(!store.availability.is_paused());
    assert!(store.desired_up().await.expect("derive resumed state"));
}

#[tokio::test]
async fn pause_and_always_on_survive_reopen_until_semantic_activity_resumes() {
    let fixture = Fixture::new();
    let clock = FakeClock::new(START_SECONDS);
    let project_instance_id = instance_id(106);
    let editor = DemandKey::vs_code_window("paused-window").expect("construct editor demand");
    let mut store = fake_store(&fixture, project_instance_id, clock.clone()).await;

    store.set_always_on(true).await.expect("enable Always On");
    store
        .ensure_demand(editor.clone())
        .await
        .expect("acquire editor demand");
    store.pause_project().await.expect("pause project");
    drop(store);

    let mut reopened = fake_store(&fixture, project_instance_id, clock.clone()).await;
    let paused = reopened.snapshot().await.expect("reload paused policy");
    let paused_generation = paused.activity_generation();
    assert!(paused.always_on());
    assert!(paused.is_paused());
    assert!(!paused.desired_up_at(clock.time()));

    clock.advance(VSCODE_RENEWAL_INTERVAL);
    let renewed = reopened
        .renew_demand(&editor)
        .await
        .expect("passively renew paused editor");
    let lease = match renewed {
        RenewDemandResult::Renewed(lease) => lease,
        other => return assert!(matches!(other, RenewDemandResult::Renewed(_))),
    };
    assert_eq!(lease.generation(), paused_generation);
    assert!(
        reopened
            .snapshot()
            .await
            .expect("reload renewed pause")
            .is_paused()
    );

    let resumed = reopened
        .ensure_demand(editor)
        .await
        .expect("resume through semantic editor activity");
    assert_eq!(resumed.effect, EnsureDemandEffect::Resumed);
    assert_eq!(resumed.lease.generation(), paused_generation + 1);
    let resumed = reopened.snapshot().await.expect("reload resumed policy");
    assert!(resumed.always_on());
    assert!(!resumed.is_paused());
    assert!(resumed.desired_up_at(clock.time()));
}

#[tokio::test]
async fn paused_owner_stays_suppressed_until_its_own_semantic_activity() {
    let fixture = Fixture::new();
    let clock = FakeClock::new(START_SECONDS);
    let mut store = fake_store(&fixture, instance_id(15), clock.clone()).await;
    let editor = DemandKey::vs_code_window("window-1").expect("construct editor demand");
    let manual = DemandKey::manual_cli();

    store
        .ensure_demand(editor.clone())
        .await
        .expect("acquire editor demand");
    assert!(store.pause_project().await.expect("pause project"));

    let manual_resume = store
        .ensure_demand(manual.clone())
        .await
        .expect("resume through manual activity");
    assert_eq!(manual_resume.effect, EnsureDemandEffect::Resumed);
    assert_eq!(manual_resume.lease.generation(), 2);
    assert!(store.release_demand(&manual).await.expect("release manual"));

    store
        .renew_demand(&editor)
        .await
        .expect("passively renew suppressed editor");
    assert!(
        store
            .availability
            .live_demands_at(clock.time())
            .next()
            .is_some()
    );
    assert!(
        store
            .availability
            .effective_demands_at(clock.time())
            .next()
            .is_none()
    );
    assert!(!store.desired_up().await.expect("derive suppressed state"));

    let editor_resume = store
        .ensure_demand(editor)
        .await
        .expect("resume through editor activity");
    assert_eq!(editor_resume.effect, EnsureDemandEffect::Resumed);
    assert_eq!(editor_resume.lease.generation(), 3);
    assert!(store.desired_up().await.expect("derive resumed state"));
}

#[tokio::test]
async fn renewal_reports_missing_and_removes_expired_demand() {
    let fixture = Fixture::new();
    let clock = FakeClock::new(START_SECONDS);
    let mut store = fake_store(&fixture, instance_id(4), clock.clone()).await;
    let editor = DemandKey::vs_code_window("window-1").expect("construct editor demand");

    assert_eq!(
        store
            .renew_demand(&editor)
            .await
            .expect("inspect missing renewal"),
        RenewDemandResult::Missing
    );
    assert!(!store.path().exists());

    store
        .ensure_demand(editor.clone())
        .await
        .expect("acquire editor demand");
    clock.advance(VSCODE_DEMAND_TTL);
    assert_eq!(
        store
            .renew_demand(&editor)
            .await
            .expect("remove expired renewal"),
        RenewDemandResult::Expired
    );
    assert!(store.availability.demands().is_empty());
    assert_eq!(store.availability.activity_generation(), 1);
    assert_eq!(
        store.availability.shutdown_cooldown_until(),
        Some(clock.time() + SHUTDOWN_COOLDOWN)
    );
}

#[tokio::test]
async fn release_and_expiry_preserve_independent_owners() {
    let fixture = Fixture::new();
    let clock = FakeClock::new(START_SECONDS);
    let mut store = fake_store(&fixture, instance_id(5), clock.clone()).await;
    let manual = DemandKey::manual_cli();
    let editor = DemandKey::vs_code_window("window-1").expect("construct editor demand");

    store
        .ensure_demand(manual.clone())
        .await
        .expect("acquire manual demand");
    store
        .ensure_demand(editor)
        .await
        .expect("acquire editor demand");
    clock.advance(VSCODE_DEMAND_TTL);

    assert_eq!(store.expire_demands().await.expect("expire demands"), 1);
    assert_eq!(store.availability.demands().len(), 1);
    assert_eq!(store.availability.shutdown_cooldown_until(), None);
    assert!(store.release_demand(&manual).await.expect("release manual"));
    assert!(
        !store
            .release_demand(&manual)
            .await
            .expect("release missing manual")
    );
    assert!(store.availability.demands().is_empty());
    assert!(!store.desired_up().await.expect("derive idle state"));
    assert_eq!(
        store.availability.shutdown_cooldown_until(),
        Some(clock.time() + SHUTDOWN_COOLDOWN)
    );
    assert!(
        store
            .shutdown_deferred()
            .await
            .expect("derive shutdown deferral")
    );
}

#[test]
fn desired_state_combines_always_on_pause_and_live_demands() {
    let now = UNIX_EPOCH + Duration::from_secs(START_SECONDS);
    let mut availability = ProjectAvailability::default();

    assert!(!availability.desired_up_at(now));
    availability.always_on = true;
    assert!(availability.desired_up_at(now));
    availability.pause_through_generation = Some(0);
    assert!(!availability.desired_up_at(now));
    availability.activity_generation = 1;
    assert!(availability.desired_up_at(now));
}

#[test]
fn cooldown_defers_shutdown_without_authorizing_start_or_restore() {
    let now = UNIX_EPOCH + Duration::from_secs(START_SECONDS);
    let mut availability = ProjectAvailability {
        shutdown_cooldown_until: Some(now + SHUTDOWN_COOLDOWN),
        ..ProjectAvailability::default()
    };

    assert!(!availability.desired_up_at(now));
    assert!(availability.shutdown_deferred_at(now));
    assert!(!availability.shutdown_deferred_at(now + SHUTDOWN_COOLDOWN));

    availability.pause_through_generation = Some(0);
    assert!(!availability.shutdown_deferred_at(now));
}

#[tokio::test]
async fn delayed_expiry_uses_the_lease_deadline_for_cooldown() {
    let fixture = Fixture::new();
    let clock = FakeClock::new(START_SECONDS);
    let mut store = fake_store(&fixture, instance_id(20), clock.clone()).await;
    let editor = DemandKey::vs_code_window("window-1").expect("construct editor demand");
    let demand_expires_at = clock.time() + VSCODE_DEMAND_TTL;

    store
        .ensure_demand(editor)
        .await
        .expect("acquire editor demand");
    clock.advance(VSCODE_DEMAND_TTL + SHUTDOWN_COOLDOWN + Duration::from_secs(1));
    assert_eq!(
        store.expire_demands().await.expect("expire editor demand"),
        1
    );

    assert_eq!(
        store.availability.shutdown_cooldown_until(),
        Some(demand_expires_at + SHUTDOWN_COOLDOWN)
    );
    assert!(
        !store
            .shutdown_deferred()
            .await
            .expect("derive elapsed shutdown deferral")
    );
}

#[tokio::test]
async fn convergence_sweep_arms_cooldown_at_the_exact_lease_boundary() {
    let fixture = Fixture::new();
    let clock = FakeClock::new(START_SECONDS);
    let project_instance_id = instance_id(30);
    let mut store = fake_store(&fixture, project_instance_id, clock.clone()).await;
    let editor = DemandKey::vs_code_window("window-1").expect("construct editor demand");
    let demand_expires_at = clock.time() + VSCODE_DEMAND_TTL;

    store
        .ensure_demand(editor)
        .await
        .expect("acquire editor demand");
    clock.advance(VSCODE_DEMAND_TTL);

    assert_eq!(
        store.sweep_and_decide().await.expect("sweep exact expiry"),
        ConvergenceDecision::PreserveRuntimeUntil {
            deadline: demand_expires_at + SHUTDOWN_COOLDOWN,
        }
    );
    let snapshot = store.snapshot().await.expect("reload swept availability");
    assert!(snapshot.demands().is_empty());
    assert_eq!(
        snapshot.shutdown_cooldown_until(),
        Some(demand_expires_at + SHUTDOWN_COOLDOWN)
    );

    let mut reopened = fake_store(&fixture, project_instance_id, clock).await;
    assert_eq!(
        reopened
            .sweep_and_decide()
            .await
            .expect("repeat authoritative decision"),
        ConvergenceDecision::PreserveRuntimeUntil {
            deadline: demand_expires_at + SHUTDOWN_COOLDOWN,
        }
    );
}

#[tokio::test]
async fn late_convergence_sweep_does_not_create_a_fresh_cooldown() {
    let fixture = Fixture::new();
    let clock = FakeClock::new(START_SECONDS);
    let mut store = fake_store(&fixture, instance_id(31), clock.clone()).await;
    let editor = DemandKey::vs_code_window("window-1").expect("construct editor demand");
    let demand_expires_at = clock.time() + VSCODE_DEMAND_TTL;

    store
        .ensure_demand(editor)
        .await
        .expect("acquire editor demand");
    clock.advance(VSCODE_DEMAND_TTL + SHUTDOWN_COOLDOWN + Duration::from_secs(1));

    assert_eq!(
        store
            .sweep_and_decide()
            .await
            .expect("sweep after cooldown"),
        ConvergenceDecision::EnsureDown
    );
    assert_eq!(
        store
            .snapshot()
            .await
            .expect("reload late sweep")
            .shutdown_cooldown_until(),
        Some(demand_expires_at + SHUTDOWN_COOLDOWN)
    );
}

#[tokio::test]
async fn always_on_and_pause_produce_authoritative_convergence_decisions() {
    let fixture = Fixture::new();
    let clock = FakeClock::new(START_SECONDS);
    let mut store = fake_store(&fixture, instance_id(32), clock).await;

    store.set_always_on(true).await.expect("enable Always On");
    assert_eq!(
        store
            .sweep_and_decide()
            .await
            .expect("derive Always On decision"),
        ConvergenceDecision::EnsureUp
    );

    store.pause_project().await.expect("pause project");
    assert_eq!(
        store
            .sweep_and_decide()
            .await
            .expect("derive paused decision"),
        ConvergenceDecision::EnsureDown
    );

    store
        .set_always_on(true)
        .await
        .expect("renew Always On to resume");
    assert_eq!(
        store
            .sweep_and_decide()
            .await
            .expect("derive resumed decision"),
        ConvergenceDecision::EnsureUp
    );
}

#[tokio::test]
async fn convergence_sweep_reloads_newer_authoritative_demand() {
    let fixture = Fixture::new();
    let clock = FakeClock::new(START_SECONDS);
    let project_instance_id = instance_id(33);
    let mut observer = fake_store(&fixture, project_instance_id, clock.clone()).await;
    let mut writer = fake_store(&fixture, project_instance_id, clock).await;

    writer
        .ensure_demand(DemandKey::manual_cli())
        .await
        .expect("acquire demand through newer writer");

    assert_eq!(
        observer
            .sweep_and_decide()
            .await
            .expect("derive from reloaded authority"),
        ConvergenceDecision::EnsureUp
    );
}

#[tokio::test]
async fn releasing_an_expired_lease_uses_its_expiry_for_cooldown() {
    let fixture = Fixture::new();
    let clock = FakeClock::new(START_SECONDS);
    let mut store = fake_store(&fixture, instance_id(29), clock.clone()).await;
    let editor = DemandKey::vs_code_window("window-1").expect("construct editor demand");
    let demand_expires_at = clock.time() + VSCODE_DEMAND_TTL;

    store
        .ensure_demand(editor.clone())
        .await
        .expect("acquire editor demand");
    clock.advance(VSCODE_DEMAND_TTL + Duration::from_secs(1));
    assert!(
        store
            .release_demand(&editor)
            .await
            .expect("release expired editor demand")
    );

    assert_eq!(
        store.availability.shutdown_cooldown_until(),
        Some(demand_expires_at + SHUTDOWN_COOLDOWN)
    );
    assert!(
        store
            .shutdown_deferred()
            .await
            .expect("derive remaining shutdown deferral")
    );
}

#[tokio::test]
async fn later_cleanup_preserves_an_already_armed_cooldown() {
    let fixture = Fixture::new();
    let clock = FakeClock::new(START_SECONDS);
    let mut store = fake_store(&fixture, instance_id(21), clock.clone()).await;
    let editor = DemandKey::vs_code_window("window-1").expect("construct editor demand");
    let manual = DemandKey::manual_cli();

    store
        .ensure_demand(editor)
        .await
        .expect("acquire editor demand");
    clock.advance(VSCODE_DEMAND_TTL);
    store
        .ensure_demand(manual.clone())
        .await
        .expect("acquire manual demand");
    assert!(store.release_demand(&manual).await.expect("release manual"));
    let armed_deadline = store
        .availability
        .shutdown_cooldown_until()
        .expect("cooldown is armed");

    assert_eq!(
        store.expire_demands().await.expect("remove stale editor"),
        1
    );
    assert_eq!(
        store.availability.shutdown_cooldown_until(),
        Some(armed_deadline)
    );
}

#[tokio::test]
async fn policy_transitions_are_generation_scoped_and_durable() {
    let fixture = Fixture::new();
    let clock = FakeClock::new(START_SECONDS);
    let project_instance_id = instance_id(22);
    let mut store = fake_store(&fixture, project_instance_id, clock.clone()).await;

    assert!(store.set_always_on(true).await.expect("enable Always On"));
    assert_eq!(store.availability.activity_generation(), 1);
    assert!(store.availability.always_on());
    assert!(store.desired_up().await.expect("derive pinned state"));

    assert!(store.pause_project().await.expect("pause pinned project"));
    assert!(store.availability.is_paused());
    assert!(store.availability.always_on());
    assert!(!store.desired_up().await.expect("derive paused state"));

    assert!(
        store
            .set_always_on(true)
            .await
            .expect("renew pin to resume")
    );
    assert_eq!(store.availability.activity_generation(), 2);
    assert!(!store.availability.is_paused());
    assert!(store.desired_up().await.expect("derive resumed pin state"));

    assert!(store.set_always_on(false).await.expect("disable Always On"));
    assert!(!store.availability.always_on());
    assert_eq!(
        store.availability.shutdown_cooldown_until(),
        Some(clock.time() + SHUTDOWN_COOLDOWN)
    );

    let mut reopened = fake_store(&fixture, project_instance_id, clock).await;
    assert_eq!(
        reopened.snapshot().await.expect("load policy snapshot"),
        store.availability
    );
}

#[tokio::test]
async fn launch_context_and_convergence_error_transitions_are_durable() {
    let fixture = Fixture::new();
    let clock = FakeClock::new(START_SECONDS);
    let project_instance_id = instance_id(23);
    let mut store = fake_store(&fixture, project_instance_id, clock.clone()).await;

    assert!(
        store
            .replace_trusted_launch_path("/opt/homebrew/bin:/usr/bin".to_owned())
            .await
            .expect("record trusted PATH")
    );
    assert!(
        store
            .record_convergence_error("web readiness timed out".to_owned())
            .await
            .expect("record convergence error")
    );

    let mut reopened = fake_store(&fixture, project_instance_id, clock).await;
    let snapshot = reopened.snapshot().await.expect("load durable diagnostics");
    assert_eq!(
        snapshot.trusted_launch_path(),
        Some("/opt/homebrew/bin:/usr/bin")
    );
    assert_eq!(
        snapshot.last_convergence_error(),
        Some("web readiness timed out")
    );

    assert!(
        reopened
            .clear_trusted_launch_path()
            .await
            .expect("clear trusted PATH")
    );
    assert!(
        reopened
            .clear_convergence_error()
            .await
            .expect("clear convergence error")
    );
    let cleared = reopened.snapshot().await.expect("load cleared diagnostics");
    assert_eq!(cleared.trusted_launch_path(), None);
    assert_eq!(cleared.last_convergence_error(), None);
}

#[tokio::test]
async fn orthogonal_mutations_from_stale_handles_are_preserved() {
    let fixture = Fixture::new();
    let clock = FakeClock::new(START_SECONDS);
    let project_instance_id = instance_id(24);
    let mut policy = fake_store(&fixture, project_instance_id, clock.clone()).await;
    let mut launch = fake_store(&fixture, project_instance_id, clock.clone()).await;

    let (policy_result, launch_result) = tokio::join!(
        policy.set_always_on(true),
        launch.replace_trusted_launch_path("/usr/local/bin:/usr/bin".to_owned())
    );
    assert!(policy_result.expect("persist Always On"));
    assert!(launch_result.expect("persist trusted PATH"));

    let mut reopened = fake_store(&fixture, project_instance_id, clock).await;
    let snapshot = reopened
        .snapshot()
        .await
        .expect("load combined policy state");
    assert!(snapshot.always_on());
    assert_eq!(
        snapshot.trusted_launch_path(),
        Some("/usr/local/bin:/usr/bin")
    );
}

#[tokio::test]
async fn concurrent_launch_path_seeding_selects_one_trusted_value() {
    let fixture = Fixture::new();
    let clock = FakeClock::new(START_SECONDS);
    let project_instance_id = instance_id(25);
    let mut editor = fake_store(&fixture, project_instance_id, clock.clone()).await;
    let mut agent = fake_store(&fixture, project_instance_id, clock.clone()).await;

    let (editor_result, agent_result) = tokio::join!(
        editor.seed_trusted_launch_path_if_missing("/editor/bin".to_owned()),
        agent.seed_trusted_launch_path_if_missing("/agent/bin".to_owned())
    );
    assert_ne!(
        editor_result.expect("seed editor PATH"),
        agent_result.expect("seed agent PATH")
    );

    let mut reopened = fake_store(&fixture, project_instance_id, clock).await;
    assert!(matches!(
        reopened
            .snapshot()
            .await
            .expect("load seeded PATH")
            .trusted_launch_path(),
        Some("/editor/bin" | "/agent/bin")
    ));
}

#[tokio::test]
async fn stale_readers_refresh_before_availability_decisions() {
    let fixture = Fixture::new();
    let clock = FakeClock::new(START_SECONDS);
    let project_instance_id = instance_id(26);
    let mut observer = fake_store(&fixture, project_instance_id, clock.clone()).await;
    let mut writer = fake_store(&fixture, project_instance_id, clock).await;
    let manual = DemandKey::manual_cli();

    writer
        .ensure_demand(manual.clone())
        .await
        .expect("acquire demand through writer");
    assert!(
        observer
            .desired_up()
            .await
            .expect("observe acquired demand")
    );
    assert_eq!(
        observer
            .snapshot()
            .await
            .expect("observe authoritative snapshot")
            .demands()
            .len(),
        1
    );

    assert!(
        writer
            .release_demand(&manual)
            .await
            .expect("release demand")
    );
    assert!(
        !observer
            .desired_up()
            .await
            .expect("observe released demand")
    );
    assert!(
        observer
            .shutdown_deferred()
            .await
            .expect("observe armed cooldown")
    );
}

#[tokio::test]
async fn invalid_policy_inputs_preserve_the_authoritative_snapshot() {
    let fixture = Fixture::new();
    let clock = FakeClock::new(START_SECONDS);
    let project_instance_id = instance_id(27);
    let mut store = fake_store(&fixture, project_instance_id, clock).await;

    store
        .replace_trusted_launch_path("/usr/bin".to_owned())
        .await
        .expect("record initial trusted PATH");
    let before = std::fs::read(store.path()).expect("read authoritative snapshot");

    let path_error = store
        .replace_trusted_launch_path("/bad\0path".to_owned())
        .await
        .expect_err("reject PATH containing NUL");
    assert!(matches!(path_error, AvailabilityError::InvalidData { .. }));
    assert_eq!(
        std::fs::read(store.path()).expect("reread snapshot after invalid PATH"),
        before
    );

    let convergence_error = store
        .record_convergence_error("   ".to_owned())
        .await
        .expect_err("reject empty convergence error");
    assert!(matches!(
        convergence_error,
        AvailabilityError::InvalidData { .. }
    ));
    assert_eq!(
        std::fs::read(store.path()).expect("reread snapshot after invalid error"),
        before
    );
}

#[tokio::test]
async fn authoritative_read_failure_never_reuses_cached_state() {
    let fixture = Fixture::new();
    let clock = FakeClock::new(START_SECONDS);
    let project_instance_id = instance_id(28);
    let mut store = fake_store(&fixture, project_instance_id, clock).await;

    store
        .ensure_demand(DemandKey::manual_cli())
        .await
        .expect("persist live demand");
    std::fs::write(store.path(), b"{").expect("corrupt authoritative snapshot");

    let error = store
        .desired_up()
        .await
        .expect_err("reject corrupt authoritative read");
    assert!(matches!(error, AvailabilityError::InvalidData { .. }));
}

#[tokio::test]
async fn persistence_round_trip_is_stable_and_instance_scoped() {
    let fixture = Fixture::new();
    let clock = FakeClock::new(START_SECONDS);
    let first_id = instance_id(6);
    let second_id = instance_id(7);
    let mut first = fake_store(&fixture, first_id, clock.clone()).await;
    let mut second = fake_store(&fixture, second_id, clock.clone()).await;

    first
        .ensure_demand(
            DemandKey::agent_conversation("conversation-1").expect("construct conversation demand"),
        )
        .await
        .expect("acquire conversation demand");
    let first_bytes = std::fs::read(first.path()).expect("read first availability state");
    assert_eq!(first_bytes.last(), Some(&b'\n'));

    second
        .ensure_demand(DemandKey::manual_cli())
        .await
        .expect("acquire second instance demand");
    assert_eq!(
        std::fs::read(first.path()).expect("reread first availability state"),
        first_bytes
    );

    let reopened = fake_store(&fixture, first_id, clock).await;
    assert_eq!(reopened.availability, first.availability);
    let unchanged = reopened.availability.clone();
    let mut reopened = reopened;
    reopened
        .commit(unchanged)
        .await
        .expect("republish unchanged availability");
    assert_eq!(
        std::fs::read(reopened.path()).expect("read republished availability state"),
        first_bytes
    );
}

#[tokio::test]
async fn relative_data_directory_publishes_through_an_absolute_store_path() {
    let relative_fixture = tempfile::Builder::new()
        .prefix(".locald-availability-relative-")
        .tempdir_in(".")
        .expect("create relative availability fixture");
    let relative_data_dir = PathBuf::from(
        relative_fixture
            .path()
            .file_name()
            .expect("relative fixture name"),
    );
    let clock = FakeClock::new(START_SECONDS);
    let project_instance_id = instance_id(17);
    let mut store =
        AvailabilityStore::load_with_clock(&relative_data_dir, project_instance_id, clock.clone())
            .await
            .expect("load relative availability store");

    assert!(store.path().is_absolute());
    store
        .ensure_demand(DemandKey::manual_cli())
        .await
        .expect("publish relative availability state");

    let reopened =
        AvailabilityStore::load_with_clock(&relative_data_dir, project_instance_id, clock)
            .await
            .expect("reopen relative availability store");
    assert_eq!(reopened.availability, store.availability);
}

#[tokio::test]
async fn concurrent_stale_handles_preserve_independent_demands() {
    let fixture = Fixture::new();
    let clock = FakeClock::new(START_SECONDS);
    let project_instance_id = instance_id(18);
    let mut first = fake_store(&fixture, project_instance_id, clock.clone()).await;
    let mut second = fake_store(&fixture, project_instance_id, clock.clone()).await;
    let manual = DemandKey::manual_cli();
    let editor = DemandKey::vs_code_window("window-1").expect("construct editor demand");

    let (manual_result, editor_result) = tokio::join!(
        first.ensure_demand(manual.clone()),
        second.ensure_demand(editor.clone())
    );
    let manual_result = manual_result.expect("acquire manual demand");
    let editor_result = editor_result.expect("acquire editor demand");
    let mut generations = [
        manual_result.lease.generation(),
        editor_result.lease.generation(),
    ];
    generations.sort_unstable();
    assert_eq!(generations, [1, 2]);

    let reopened = fake_store(&fixture, project_instance_id, clock.clone()).await;
    assert_eq!(reopened.availability.activity_generation(), 2);
    assert_eq!(reopened.availability.demands().len(), 2);

    assert!(
        first
            .release_demand(&manual)
            .await
            .expect("release from older handle")
    );
    let reopened = fake_store(&fixture, project_instance_id, clock).await;
    assert_eq!(reopened.availability.demands().len(), 1);
    assert_eq!(reopened.availability.demands()[0].key(), &editor);
}

#[cfg(unix)]
#[tokio::test]
async fn symlinked_data_directory_shares_the_authoritative_mutation_lock() {
    let fixture = Fixture::new();
    std::fs::create_dir_all(&fixture.data_dir).expect("create canonical data directory");
    let alias = fixture
        .data_dir
        .parent()
        .expect("data directory parent")
        .join("data-alias");
    std::os::unix::fs::symlink(&fixture.data_dir, &alias).expect("create data directory alias");
    let clock = FakeClock::new(START_SECONDS);
    let project_instance_id = instance_id(19);
    let mut canonical = fake_store(&fixture, project_instance_id, clock.clone()).await;
    let mut aliased =
        AvailabilityStore::load_with_clock(&alias, project_instance_id, clock.clone())
            .await
            .expect("load aliased availability store");
    assert_eq!(canonical.path(), aliased.path());

    let editor = DemandKey::vs_code_window("window-1").expect("construct editor demand");
    let (manual_result, editor_result) = tokio::join!(
        canonical.ensure_demand(DemandKey::manual_cli()),
        aliased.ensure_demand(editor)
    );
    manual_result.expect("acquire canonical demand");
    editor_result.expect("acquire aliased demand");

    let reopened = fake_store(&fixture, project_instance_id, clock).await;
    assert_eq!(reopened.availability.activity_generation(), 2);
    assert_eq!(reopened.availability.demands().len(), 2);
}

#[tokio::test]
async fn malformed_and_unsupported_state_remain_untouched() {
    let fixture = Fixture::new();
    let project_instance_id = instance_id(8);
    let path = availability_path(&fixture.data_dir, project_instance_id);
    std::fs::create_dir_all(path.parent().expect("availability parent"))
        .expect("create availability parent");

    for content in [b"{".as_slice(), br#"{"version":2}"#.as_slice()] {
        std::fs::write(&path, content).expect("write invalid availability state");
        let error = AvailabilityStore::load(&fixture.data_dir, project_instance_id)
            .await
            .expect_err("reject invalid availability state");
        assert!(matches!(
            error,
            AvailabilityError::InvalidData { .. } | AvailabilityError::UnsupportedVersion { .. }
        ));
        assert_eq!(
            std::fs::read(&path).expect("read preserved invalid state"),
            content
        );
    }
}

#[tokio::test]
async fn unknown_current_version_field_remains_untouched() {
    let fixture = Fixture::new();
    let clock = FakeClock::new(START_SECONDS);
    let project_instance_id = instance_id(14);
    let mut store = fake_store(&fixture, project_instance_id, clock).await;
    store
        .ensure_demand(DemandKey::manual_cli())
        .await
        .expect("persist valid availability state");
    let mut value: serde_json::Value = serde_json::from_slice(
        &std::fs::read(store.path()).expect("read valid availability state"),
    )
    .expect("parse valid availability state");
    value
        .as_object_mut()
        .expect("availability envelope is an object")
        .insert("unexpected".to_owned(), serde_json::Value::Bool(true));
    let mut content = serde_json::to_vec_pretty(&value).expect("serialize unknown field state");
    content.push(b'\n');
    std::fs::write(store.path(), &content).expect("write unknown field state");

    let error = AvailabilityStore::load(&fixture.data_dir, project_instance_id)
        .await
        .expect_err("reject unknown current-version field");
    assert!(matches!(error, AvailabilityError::InvalidData { .. }));
    assert_eq!(
        std::fs::read(store.path()).expect("read preserved unknown field state"),
        content
    );
}

#[tokio::test]
async fn embedded_instance_mismatch_remains_untouched() {
    let fixture = Fixture::new();
    let clock = FakeClock::new(START_SECONDS);
    let first_id = instance_id(9);
    let second_id = instance_id(10);
    let mut first = fake_store(&fixture, first_id, clock).await;
    first
        .ensure_demand(DemandKey::manual_cli())
        .await
        .expect("persist first instance");
    let content = std::fs::read(first.path()).expect("read first instance state");
    let second_path = availability_path(&fixture.data_dir, second_id);
    std::fs::create_dir_all(second_path.parent().expect("second availability parent"))
        .expect("create second availability parent");
    std::fs::write(&second_path, &content).expect("copy mismatched instance state");

    let error = AvailabilityStore::load(&fixture.data_dir, second_id)
        .await
        .expect_err("reject mismatched project instance");
    assert!(matches!(error, AvailabilityError::InvalidData { .. }));
    assert_eq!(
        std::fs::read(second_path).expect("read preserved mismatched state"),
        content
    );
}

#[tokio::test]
async fn prepublication_failure_preserves_memory_and_cleans_temporary_file() {
    let fixture = Fixture::new();
    let clock = FakeClock::new(START_SECONDS);
    let mut store = fake_store(&fixture, instance_id(11), clock).await;
    let before = store.availability.clone();
    let occupied_path = store.path().to_path_buf();

    let error = store
        .mutate(move |candidate, now| {
            let result = candidate.ensure_demand(DemandKey::manual_cli(), now)?;
            std::fs::create_dir_all(&occupied_path)
                .expect("occupy authoritative path after reload");
            Ok((result, true))
        })
        .await
        .expect_err("fail before publishing availability");
    assert!(matches!(error, AvailabilityError::Io { .. }));
    assert_eq!(store.availability, before);
    assert!(temporary_files(store.path()).is_empty());
}

#[tokio::test]
async fn parent_sync_failure_aligns_memory_with_published_state() {
    let fixture = Fixture::new();
    let clock = FakeClock::new(START_SECONDS);
    let project_instance_id = instance_id(12);
    let mut store = fake_store(&fixture, project_instance_id, clock.clone()).await;
    let mut candidate = store.availability.clone();
    candidate
        .ensure_demand(DemandKey::manual_cli(), clock.time())
        .expect("prepare availability candidate");

    let error = store
        .commit_with_parent_sync(candidate.clone(), |path| async move {
            Err(AvailabilityError::Io {
                operation: "test parent sync",
                path,
                source: io::Error::other("injected parent sync failure"),
            })
        })
        .await
        .expect_err("report published but unsynced availability");
    assert!(matches!(
        error,
        AvailabilityError::PublishedNotDurable { .. }
    ));
    assert_eq!(store.availability, candidate);
    assert!(temporary_files(store.path()).is_empty());

    let reopened = fake_store(&fixture, project_instance_id, clock).await;
    assert_eq!(reopened.availability, candidate);
}

#[tokio::test]
async fn generation_overflow_preserves_state_and_disk() {
    let fixture = Fixture::new();
    let clock = FakeClock::new(START_SECONDS);
    let mut store = fake_store(&fixture, instance_id(13), clock).await;
    store.availability.activity_generation = u64::MAX;
    let exhausted = store.availability.clone();
    store
        .commit(exhausted)
        .await
        .expect("persist exhausted generation");
    let before = store.availability.clone();

    let error = store
        .ensure_demand(DemandKey::manual_cli())
        .await
        .expect_err("reject exhausted generation");
    assert!(matches!(
        error,
        AvailabilityError::GenerationExhausted { current: u64::MAX }
    ));
    assert_eq!(store.availability, before);
    let persisted = AvailabilityStore::load(&fixture.data_dir, store.project_instance_id())
        .await
        .expect("reopen exhausted generation");
    assert_eq!(persisted.availability, before);
}
