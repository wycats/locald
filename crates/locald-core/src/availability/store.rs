use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex as StdMutex, Weak};
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::sync::Mutex as AsyncMutex;

use crate::ProjectInstanceId;
use crate::storage::atomic::{self, AtomicWriteError};

use super::batch::{
    AvailabilityBatch, AvailabilityBatchApplyResult, AvailabilityBatchDisposition,
    AvailabilityStateImage, PreparedAvailabilityBatch, prepare_availability_batch,
};
use super::model::{DemandKey, EnsureDemandResult, ProjectAvailability, RenewDemandResult};
use super::{AVAILABILITY_FILE_NAME, AVAILABILITY_VERSION, Clock, SystemClock};

type MutationLock = AsyncMutex<()>;

static AVAILABILITY_MUTATION_LOCKS: LazyLock<StdMutex<HashMap<PathBuf, Weak<MutationLock>>>> =
    LazyLock::new(|| StdMutex::new(HashMap::new()));

fn availability_mutation_lock(path: &Path) -> Arc<MutationLock> {
    let mut locks = AVAILABILITY_MUTATION_LOCKS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    locks.retain(|_, lock| lock.strong_count() > 0);
    if let Some(lock) = locks.get(path).and_then(Weak::upgrade) {
        return lock;
    }

    let lock = Arc::new(MutationLock::new(()));
    locks.insert(path.to_path_buf(), Arc::downgrade(&lock));
    lock
}

async fn normalized_data_directory(data_dir: &Path) -> io::Result<PathBuf> {
    let absolute = std::path::absolute(data_dir)?;
    let mut existing_ancestor = absolute.as_path();

    loop {
        match tokio::fs::canonicalize(existing_ancestor).await {
            Ok(canonical_ancestor) => {
                let suffix = absolute.strip_prefix(existing_ancestor).map_err(|error| {
                    io::Error::other(format!(
                        "failed to derive availability path suffix: {error}"
                    ))
                })?;
                return Ok(lexically_normalize(&canonical_ancestor.join(suffix)));
            }
            Err(source) if source.kind() == io::ErrorKind::NotFound => {
                let Some(parent) = existing_ancestor.parent() else {
                    return Err(source);
                };
                existing_ancestor = parent;
            }
            Err(source) => return Err(source),
        }
    }
}

fn lexically_normalize(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => normalized.push(prefix.as_os_str()),
            Component::RootDir => normalized.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            Component::Normal(segment) => normalized.push(segment),
        }
    }
    normalized
}

/// The authoritative runtime action derived from one availability snapshot.
///
/// A cooldown preserves the runtime disposition that already exists: it keeps
/// a running project alive until the deadline, but never authorizes starting
/// or restoring a stopped project.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConvergenceDecision {
    /// Demand or Always On policy requires the project to be running.
    EnsureUp,
    /// Keep the current runtime disposition until the cooldown deadline.
    PreserveRuntimeUntil {
        /// The absolute wall-clock deadline for the next convergence pass.
        deadline: SystemTime,
    },
    /// The project should be stopped, including while explicitly paused.
    EnsureDown,
}

/// A load, transition, or persistence failure in authoritative availability state.
#[derive(Debug, Error)]
pub enum AvailabilityError {
    #[error("failed to {operation} `{path}`: {source}")]
    Io {
        operation: &'static str,
        path: PathBuf,
        #[source]
        source: io::Error,
    },

    #[error("availability `{path}` uses unsupported schema version {found}; expected {expected}")]
    UnsupportedVersion {
        path: PathBuf,
        found: u64,
        expected: u32,
    },

    #[error("invalid availability state `{path}`: {reason}")]
    InvalidData { path: PathBuf, reason: String },

    #[error("activity generation {current} cannot be advanced")]
    GenerationExhausted { current: u64 },

    #[error("availability invariant failed: {reason}")]
    Invariant { reason: String },

    #[error(
        "prepared availability batch belongs to project instance {batch_instance}; store owns {store_instance}"
    )]
    BatchInstanceMismatch {
        batch_instance: ProjectInstanceId,
        store_instance: ProjectInstanceId,
    },

    #[error("authoritative availability `{path}` changed after its batch was prepared")]
    BatchBaseMismatch { path: PathBuf },

    #[error("availability `{path}` was published and its parent-directory sync failed: {reason}")]
    PublishedNotDurable { path: PathBuf, reason: String },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct AvailabilityFile {
    version: u32,
    project_instance_id: ProjectInstanceId,
    availability: ProjectAvailability,
}

/// The authoritative availability record for one stable project instance.
#[derive(Debug)]
pub struct AvailabilityStore<C = SystemClock> {
    project_instance_id: ProjectInstanceId,
    path: PathBuf,
    pub(super) availability: ProjectAvailability,
    mutation_lock: Arc<MutationLock>,
    clock: C,
}

impl AvailabilityStore<SystemClock> {
    /// Load one project instance from the standard layout beneath `data_dir`.
    pub async fn load(
        data_dir: &Path,
        project_instance_id: ProjectInstanceId,
    ) -> Result<Self, AvailabilityError> {
        Self::load_with_clock(data_dir, project_instance_id, SystemClock).await
    }
}

impl<C: Clock> AvailabilityStore<C> {
    /// Load one project instance with an injected clock.
    pub async fn load_with_clock(
        data_dir: &Path,
        project_instance_id: ProjectInstanceId,
        clock: C,
    ) -> Result<Self, AvailabilityError> {
        let data_dir = normalized_data_directory(data_dir)
            .await
            .map_err(|source| AvailabilityError::Io {
                operation: "resolve availability data directory",
                path: data_dir.to_path_buf(),
                source,
            })?;
        let path = availability_path(&data_dir, project_instance_id);
        let availability = load_availability(&path, project_instance_id).await?;
        let mutation_lock = availability_mutation_lock(&path);
        Ok(Self {
            project_instance_id,
            path,
            availability,
            mutation_lock,
            clock,
        })
    }

    #[must_use]
    pub const fn project_instance_id(&self) -> ProjectInstanceId {
        self.project_instance_id
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Prepare a journal-ready batch from one authoritative reload.
    ///
    /// Preparation does not publish. The returned payload captures both the
    /// exact expected image and the deterministic target image and may be
    /// serialized before [`Self::apply_prepared_batch`] is attempted.
    pub async fn prepare_batch(
        &mut self,
        batch: &AvailabilityBatch,
    ) -> Result<PreparedAvailabilityBatch, AvailabilityError> {
        let mutation_lock = Arc::clone(&self.mutation_lock);
        let _guard = mutation_lock.lock_owned().await;
        let expected = load_availability_image(&self.path, self.project_instance_id).await?;
        self.availability = expected.cached_availability();
        prepare_availability_batch(self.project_instance_id, expected, batch, &self.path)
    }

    /// Apply an ordered batch using one authoritative reload and at most one
    /// atomic directory-entry publication.
    ///
    /// This is the direct, non-journaled form. Durable transaction journals
    /// should persist [`PreparedAvailabilityBatch`] and call
    /// [`Self::apply_prepared_batch`] so restart replay compares the captured
    /// base and target instead of preparing a new transaction.
    pub async fn apply_batch(
        &mut self,
        batch: &AvailabilityBatch,
    ) -> Result<AvailabilityBatchApplyResult, AvailabilityError> {
        let mutation_lock = Arc::clone(&self.mutation_lock);
        let _guard = mutation_lock.lock_owned().await;
        let current = load_availability_image(&self.path, self.project_instance_id).await?;
        self.availability = current.cached_availability();
        let prepared = prepare_availability_batch(
            self.project_instance_id,
            current.clone(),
            batch,
            &self.path,
        )?;
        self.apply_prepared_from_current(&prepared, current).await
    }

    /// Compare and atomically publish a journaled availability transaction.
    ///
    /// If the authoritative image equals the prepared target, the earlier
    /// publication already succeeded and replay returns `AlreadyApplied`. If
    /// it equals the captured base, the target is published. Any third state
    /// fails closed without modifying the authoritative file.
    pub async fn apply_prepared_batch(
        &mut self,
        prepared: &PreparedAvailabilityBatch,
    ) -> Result<AvailabilityBatchApplyResult, AvailabilityError> {
        if prepared.project_instance_id != self.project_instance_id {
            return Err(AvailabilityError::BatchInstanceMismatch {
                batch_instance: prepared.project_instance_id,
                store_instance: self.project_instance_id,
            });
        }
        prepared.validate()?;

        let mutation_lock = Arc::clone(&self.mutation_lock);
        let _guard = mutation_lock.lock_owned().await;
        let current = load_availability_image(&self.path, self.project_instance_id).await?;
        self.availability = current.cached_availability();
        self.apply_prepared_from_current(prepared, current).await
    }

    /// Explicitly acquire, renew, or resume one demand.
    pub async fn ensure_demand(
        &mut self,
        key: DemandKey,
    ) -> Result<EnsureDemandResult, AvailabilityError> {
        self.mutate(|candidate, now| Ok((candidate.ensure_demand(key, now)?, true)))
            .await
    }

    /// Passively renew a live demand without advancing or resuming a generation.
    pub async fn renew_demand(
        &mut self,
        key: &DemandKey,
    ) -> Result<RenewDemandResult, AvailabilityError> {
        self.mutate(|candidate, now| {
            let result = candidate.renew_demand(key, now)?;
            let changed = !matches!(result, RenewDemandResult::Missing);
            Ok((result, changed))
        })
        .await
    }

    /// Release one owner while preserving every other demand.
    pub async fn release_demand(&mut self, key: &DemandKey) -> Result<bool, AvailabilityError> {
        self.mutate(|candidate, now| {
            let released = candidate.release_demand(key, now)?;
            Ok((released, released))
        })
        .await
    }

    /// Remove every demand whose absolute deadline has been reached.
    pub async fn expire_demands(&mut self) -> Result<usize, AvailabilityError> {
        self.mutate(|candidate, now| {
            let expired = candidate.expire_demands(now)?;
            Ok((expired, expired > 0))
        })
        .await
    }

    /// Expire due demands and derive one authoritative convergence decision.
    ///
    /// Expiry, cooldown arming, and decision derivation share one clock reading
    /// and one serialized mutation. Daemon convergence should use this method
    /// instead of composing the observational [`Self::desired_up`] and
    /// [`Self::shutdown_deferred`] queries.
    pub async fn sweep_and_decide(&mut self) -> Result<ConvergenceDecision, AvailabilityError> {
        self.mutate(|candidate, now| {
            let expired = candidate.expire_demands(now)?;
            let decision = candidate.convergence_decision_at(now);
            Ok((decision, expired > 0))
        })
        .await
    }

    /// Enable or disable durable Always On policy.
    ///
    /// Enabling a paused policy is explicit activity and advances beyond the
    /// pause barrier. Disabling the policy arms the normal shutdown cooldown
    /// when no live demand remains. Returns whether durable state changed.
    pub async fn set_always_on(&mut self, enabled: bool) -> Result<bool, AvailabilityError> {
        self.mutate(|candidate, now| {
            let changed = candidate.set_always_on(enabled, now)?;
            Ok((changed, changed))
        })
        .await
    }

    /// Pause the project through its current activity generation.
    ///
    /// Returns whether durable state changed.
    pub async fn pause_project(&mut self) -> Result<bool, AvailabilityError> {
        self.mutate(|candidate, _now| {
            let changed = candidate.pause_project();
            Ok((changed, changed))
        })
        .await
    }

    /// Replace the trusted launch `PATH` after an explicit trusted CLI ensure.
    ///
    /// Returns whether durable state changed.
    pub async fn replace_trusted_launch_path(
        &mut self,
        path: String,
    ) -> Result<bool, AvailabilityError> {
        self.mutate(|candidate, _now| {
            let changed = candidate.set_trusted_launch_path(Some(path));
            Ok((changed, changed))
        })
        .await
    }

    /// Seed a trusted launch `PATH` only when no earlier trusted caller did so.
    ///
    /// Returns whether this call stored the seed.
    pub async fn seed_trusted_launch_path_if_missing(
        &mut self,
        path: String,
    ) -> Result<bool, AvailabilityError> {
        self.mutate(|candidate, _now| {
            let changed = if candidate.trusted_launch_path().is_none() {
                candidate.set_trusted_launch_path(Some(path))
            } else {
                false
            };
            Ok((changed, changed))
        })
        .await
    }

    /// Clear launch context that is no longer trusted or usable.
    ///
    /// Returns whether durable state changed.
    pub async fn clear_trusted_launch_path(&mut self) -> Result<bool, AvailabilityError> {
        self.mutate(|candidate, _now| {
            let changed = candidate.set_trusted_launch_path(None);
            Ok((changed, changed))
        })
        .await
    }

    /// Record the last convergence failure shown by status surfaces.
    ///
    /// Returns whether durable state changed.
    pub async fn record_convergence_error(
        &mut self,
        error: String,
    ) -> Result<bool, AvailabilityError> {
        self.mutate(|candidate, _now| {
            let changed = candidate.set_last_convergence_error(Some(error));
            Ok((changed, changed))
        })
        .await
    }

    /// Clear the last convergence failure after a successful convergence.
    ///
    /// Returns whether durable state changed.
    pub async fn clear_convergence_error(&mut self) -> Result<bool, AvailabilityError> {
        self.mutate(|candidate, _now| {
            let changed = candidate.set_last_convergence_error(None);
            Ok((changed, changed))
        })
        .await
    }

    /// Load and return the latest authoritative availability snapshot.
    pub async fn snapshot(&mut self) -> Result<ProjectAvailability, AvailabilityError> {
        self.refresh().await?;
        Ok(self.availability.clone())
    }

    /// Derive desired availability from the latest authoritative snapshot.
    pub async fn desired_up(&mut self) -> Result<bool, AvailabilityError> {
        self.refresh().await?;
        Ok(self.availability.desired_up_at(self.clock.now()))
    }

    /// Whether convergence may keep this already-running instance alive.
    pub async fn shutdown_deferred(&mut self) -> Result<bool, AvailabilityError> {
        self.refresh().await?;
        Ok(self.availability.shutdown_deferred_at(self.clock.now()))
    }

    async fn refresh(&mut self) -> Result<(), AvailabilityError> {
        let mutation_lock = Arc::clone(&self.mutation_lock);
        let _guard = mutation_lock.lock_owned().await;
        self.availability = load_availability(&self.path, self.project_instance_id).await?;
        Ok(())
    }

    pub(super) async fn mutate<Output, Transition>(
        &mut self,
        transition: Transition,
    ) -> Result<Output, AvailabilityError>
    where
        Transition: FnOnce(
            &mut ProjectAvailability,
            SystemTime,
        ) -> Result<(Output, bool), AvailabilityError>,
    {
        let mutation_lock = Arc::clone(&self.mutation_lock);
        let _guard = mutation_lock.lock_owned().await;

        let current = load_availability(&self.path, self.project_instance_id).await?;
        self.availability = current.clone();
        let mut candidate = current;
        let (result, changed) = transition(&mut candidate, self.clock.now())?;
        if changed {
            self.commit(candidate).await?;
        }
        Ok(result)
    }

    async fn apply_prepared_from_current(
        &mut self,
        prepared: &PreparedAvailabilityBatch,
        current: AvailabilityStateImage,
    ) -> Result<AvailabilityBatchApplyResult, AvailabilityError> {
        if current == prepared.target {
            repair_availability_image_durability(&prepared.target, &self.path).await?;
            return Ok(AvailabilityBatchApplyResult {
                disposition: AvailabilityBatchDisposition::AlreadyApplied,
                target: prepared.target.clone(),
            });
        }
        if current != prepared.expected {
            return Err(AvailabilityError::BatchBaseMismatch {
                path: self.path.clone(),
            });
        }

        let result =
            publish_availability_image(&prepared.target, self.project_instance_id, &self.path)
                .await;
        if result.is_ok() || matches!(&result, Err(AvailabilityError::PublishedNotDurable { .. })) {
            self.availability = prepared.target.cached_availability();
        }
        result?;
        Ok(AvailabilityBatchApplyResult {
            disposition: AvailabilityBatchDisposition::Published,
            target: prepared.target.clone(),
        })
    }

    pub(super) async fn commit(
        &mut self,
        candidate: ProjectAvailability,
    ) -> Result<(), AvailabilityError> {
        self.commit_with_parent_sync(candidate, |path| async move { sync_parent(&path).await })
            .await
    }

    pub(super) async fn commit_with_parent_sync<Sync, SyncFuture>(
        &mut self,
        candidate: ProjectAvailability,
        parent_sync: Sync,
    ) -> Result<(), AvailabilityError>
    where
        Sync: FnOnce(PathBuf) -> SyncFuture,
        SyncFuture: Future<Output = Result<(), AvailabilityError>>,
    {
        candidate
            .validate()
            .map_err(|reason| AvailabilityError::InvalidData {
                path: self.path.clone(),
                reason,
            })?;
        let result = replace_availability_with_parent_sync(
            &candidate,
            self.project_instance_id,
            &self.path,
            parent_sync,
        )
        .await;
        if result.is_ok() || matches!(&result, Err(AvailabilityError::PublishedNotDurable { .. })) {
            self.availability = candidate;
        }
        result
    }
}

/// Return the standard per-instance availability path beneath `data_dir`.
#[must_use]
pub fn availability_path(data_dir: &Path, project_instance_id: ProjectInstanceId) -> PathBuf {
    data_dir
        .join("instances")
        .join(project_instance_id.to_string())
        .join(AVAILABILITY_FILE_NAME)
}

async fn load_availability(
    path: &Path,
    project_instance_id: ProjectInstanceId,
) -> Result<ProjectAvailability, AvailabilityError> {
    Ok(load_availability_image(path, project_instance_id)
        .await?
        .cached_availability())
}

async fn load_availability_image(
    path: &Path,
    project_instance_id: ProjectInstanceId,
) -> Result<AvailabilityStateImage, AvailabilityError> {
    let content = match tokio::fs::read(path).await {
        Ok(content) => content,
        Err(source) if source.kind() == io::ErrorKind::NotFound => {
            match availability_entry_exists(path).await {
                Ok(false) => return Ok(AvailabilityStateImage::Retired),
                Ok(true) => {
                    return Err(AvailabilityError::Io {
                        operation: "read availability state",
                        path: path.to_path_buf(),
                        source,
                    });
                }
                Err(metadata_source) => {
                    return Err(AvailabilityError::Io {
                        operation: "inspect availability state after missing read",
                        path: path.to_path_buf(),
                        source: metadata_source,
                    });
                }
            }
        }
        Err(source) => {
            return Err(AvailabilityError::Io {
                operation: "read availability state",
                path: path.to_path_buf(),
                source,
            });
        }
    };

    let value: serde_json::Value =
        serde_json::from_slice(&content).map_err(|source| AvailabilityError::InvalidData {
            path: path.to_path_buf(),
            reason: source.to_string(),
        })?;
    let found = value
        .get("version")
        .and_then(serde_json::Value::as_u64)
        .ok_or_else(|| AvailabilityError::InvalidData {
            path: path.to_path_buf(),
            reason: "missing unsigned integer schema version".to_owned(),
        })?;
    if found != u64::from(AVAILABILITY_VERSION) {
        return Err(AvailabilityError::UnsupportedVersion {
            path: path.to_path_buf(),
            found,
            expected: AVAILABILITY_VERSION,
        });
    }

    let file: AvailabilityFile =
        serde_json::from_value(value).map_err(|source| AvailabilityError::InvalidData {
            path: path.to_path_buf(),
            reason: source.to_string(),
        })?;
    if file.project_instance_id != project_instance_id {
        return Err(AvailabilityError::InvalidData {
            path: path.to_path_buf(),
            reason: format!(
                "embedded project instance {} does not match path owner {project_instance_id}",
                file.project_instance_id
            ),
        });
    }
    file.availability
        .validate()
        .map_err(|reason| AvailabilityError::InvalidData {
            path: path.to_path_buf(),
            reason,
        })?;
    Ok(AvailabilityStateImage::Present(file.availability))
}

fn map_atomic_error(error: AtomicWriteError) -> AvailabilityError {
    match error {
        AtomicWriteError::InvalidPath { path, reason } => {
            AvailabilityError::InvalidData { path, reason }
        }
        AtomicWriteError::Io {
            operation,
            path,
            source,
        } => AvailabilityError::Io {
            operation,
            path,
            source,
        },
        AtomicWriteError::PublishedNotDurable { path, reason } => {
            AvailabilityError::PublishedNotDurable { path, reason }
        }
    }
}

async fn availability_entry_exists(path: &Path) -> io::Result<bool> {
    atomic::path_entry_exists(path).await
}

async fn publish_availability_image(
    image: &AvailabilityStateImage,
    project_instance_id: ProjectInstanceId,
    path: &Path,
) -> Result<(), AvailabilityError> {
    match image {
        AvailabilityStateImage::Present(availability) => {
            replace_availability_with_parent_sync(
                availability,
                project_instance_id,
                path,
                |path| async move { sync_parent(&path).await },
            )
            .await
        }
        AvailabilityStateImage::Retired => retire_availability(path).await,
    }
}

async fn retire_availability(path: &Path) -> Result<(), AvailabilityError> {
    match tokio::fs::remove_file(path).await {
        Ok(()) => sync_parent(path)
            .await
            .map_err(|error| AvailabilityError::PublishedNotDurable {
                path: path.to_path_buf(),
                reason: error.to_string(),
            }),
        Err(source) if source.kind() == io::ErrorKind::NotFound => {
            repair_availability_image_durability(&AvailabilityStateImage::Retired, path).await
        }
        Err(source) => Err(AvailabilityError::Io {
            operation: "retire availability state",
            path: path.to_path_buf(),
            source,
        }),
    }
}

async fn repair_availability_image_durability(
    image: &AvailabilityStateImage,
    path: &Path,
) -> Result<(), AvailabilityError> {
    let parent = path
        .parent()
        .ok_or_else(|| AvailabilityError::InvalidData {
            path: path.to_path_buf(),
            reason: "availability path has no parent directory".to_owned(),
        })?;
    if matches!(image, AvailabilityStateImage::Retired) {
        match tokio::fs::symlink_metadata(parent).await {
            Ok(_) => {}
            Err(source) if source.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(source) => {
                return Err(AvailabilityError::Io {
                    operation: "inspect retired availability directory",
                    path: parent.to_path_buf(),
                    source,
                });
            }
        }
    }
    atomic::sync_directory(parent)
        .await
        .map_err(|error| AvailabilityError::PublishedNotDurable {
            path: path.to_path_buf(),
            reason: error.to_string(),
        })
}

async fn replace_availability_with_parent_sync<Sync, SyncFuture>(
    availability: &ProjectAvailability,
    project_instance_id: ProjectInstanceId,
    path: &Path,
    parent_sync: Sync,
) -> Result<(), AvailabilityError>
where
    Sync: FnOnce(PathBuf) -> SyncFuture,
    SyncFuture: Future<Output = Result<(), AvailabilityError>>,
{
    let file = AvailabilityFile {
        version: AVAILABILITY_VERSION,
        project_instance_id,
        availability: availability.clone(),
    };
    let mut content =
        serde_json::to_vec_pretty(&file).map_err(|source| AvailabilityError::InvalidData {
            path: path.to_path_buf(),
            reason: source.to_string(),
        })?;
    content.push(b'\n');

    atomic::replace_file_with_parent_sync(path, AVAILABILITY_FILE_NAME, &content, parent_sync)
        .await
        .map_err(map_atomic_error)
}

async fn sync_parent(path: &Path) -> Result<(), AvailabilityError> {
    atomic::sync_parent(path).await.map_err(map_atomic_error)
}

pub(super) fn deadline(now: SystemTime, duration: Duration) -> Result<SystemTime, String> {
    now.checked_add(duration)
        .ok_or_else(|| "demand expiry exceeds SystemTime range".to_owned())
}
