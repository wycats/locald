//! Scoped transition authority for project instances and locators.
//!
//! Separates the three lifecycle locking scopes so operations receive explicit
//! transition authority instead of hand-assembling lock-order choreography:
//!
//! 1. **Locator transition** (`LocatorTransitionGuard`): serializes config/path
//!    transitions and takes a shared read guard on `runtime_projection_lock`.
//! 2. **Instance transition** (`InstanceTransitionGuard`): acquires the
//!    per-instance availability coordinator runtime lock first, then the
//!    locator transition and shared `runtime_projection_lock` read guard.
//! 3. **Shared publication** (`PublicationGuard`, owned by `PublicationStore`):
//!    short, globally ordered catalog and policy commits.
//!
//! Unrelated project instances progress independently because every per-path
//! and per-instance lock is keyed by canonical path / `ProjectInstanceId` and
//! `runtime_projection_lock` is taken in shared read mode for normal transitions.

use super::ProcessManager;
use locald_core::ProjectInstanceId;
use std::path::{Path, PathBuf};
use tokio::sync::{OwnedMutexGuard, OwnedRwLockReadGuard};

/// Explicit transition authority for a single canonical project locator.
///
/// Fields are ordered so guards drop in reverse acquisition order:
/// `runtime_projection_guard` -> `transition_guard`.
pub(super) struct LocatorTransitionGuard {
    path: PathBuf,
    _runtime_projection_guard: OwnedRwLockReadGuard<()>,
    _transition_guard: OwnedMutexGuard<()>,
}

impl LocatorTransitionGuard {
    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    pub(super) fn path_buf(&self) -> PathBuf {
        self.path.clone()
    }
}

/// Explicit transition authority for one catalogued project instance at its
/// canonical locator.
///
/// Fields are ordered so guards drop in reverse acquisition order:
/// `runtime_projection_guard` -> `transition_guard` -> `availability_guard`.
pub(super) struct InstanceTransitionGuard {
    #[cfg_attr(not(test), allow(dead_code))]
    instance_id: ProjectInstanceId,
    path: PathBuf,
    _runtime_projection_guard: OwnedRwLockReadGuard<()>,
    _transition_guard: OwnedMutexGuard<()>,
    _availability_guard: OwnedMutexGuard<()>,
}

impl InstanceTransitionGuard {
    #[cfg(test)]
    pub(super) const fn instance_id(&self) -> ProjectInstanceId {
        self.instance_id
    }

    #[cfg(test)]
    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    pub(super) fn path_buf(&self) -> PathBuf {
        self.path.clone()
    }
}

impl ProcessManager {
    /// Acquire locator-scoped transition authority in canonical lock order:
    /// `path_transition -> runtime_projection(read)`.
    pub(super) async fn acquire_locator_transition(&self, path: &Path) -> LocatorTransitionGuard {
        let (canonical, transition_lock) = self.transition_lock_for_path(path).await;
        let transition_guard = transition_lock.lock_owned().await;
        let runtime_projection_guard = self.runtime_projection_lock.clone().read_owned().await;
        LocatorTransitionGuard {
            path: canonical,
            _runtime_projection_guard: runtime_projection_guard,
            _transition_guard: transition_guard,
        }
    }

    /// Acquire instance-scoped transition authority in canonical lock order:
    /// `instance_availability -> path_transition -> runtime_projection(read)`.
    ///
    /// Runs `after_availability` immediately after acquiring the per-instance
    /// availability lock and before taking the path/projection locks (for
    /// example, to check shutdown/authorization before queueing on path locks).
    pub(super) async fn acquire_instance_transition<F, Fut>(
        &self,
        instance_id: ProjectInstanceId,
        path: &Path,
        after_availability: F,
    ) -> anyhow::Result<InstanceTransitionGuard>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = anyhow::Result<()>>,
    {
        let coordinator = self.availability.coordinator(instance_id).await;
        let availability_guard = coordinator.runtime.clone().lock_owned().await;
        after_availability().await?;
        let (canonical, transition_lock) = self.transition_lock_for_path(path).await;
        let transition_guard = transition_lock.lock_owned().await;
        let runtime_projection_guard = self.runtime_projection_lock.clone().read_owned().await;
        Ok(InstanceTransitionGuard {
            instance_id,
            path: canonical,
            _runtime_projection_guard: runtime_projection_guard,
            _transition_guard: transition_guard,
            _availability_guard: availability_guard,
        })
    }
}
