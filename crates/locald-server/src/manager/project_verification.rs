//! A checkout is a project-local dependency, never a shared startup gate.
//!
//! Retain catalog identity and domain claims while verification is pending.
//! The native inspector runs in a child so a blocked filesystem/libgit2 call
//! cannot occupy a daemon worker forever. A permit belongs to the child until
//! it is reaped, including after timeout or cancellation of its caller.

#[cfg(test)]
use super::ConfigPublicationHook;
use super::ProcessManager;
use anyhow::{Context, Result};
use locald_core::{
    CatalogPresence, LocatorVerification, ProjectInstanceId, ProjectInstanceOrigin,
    availability_path,
};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex as StdMutex};
use tokio::sync::{Mutex, Notify, OwnedSemaphorePermit, Semaphore};
use tracing::warn;

pub(super) const INSPECTION_LIMIT: usize = 8;
const INSPECTION_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
// Slightly longer than `INSPECTION_TIMEOUT` so legitimate queued callers can
// take over slots freed when timed-out inspectors are reaped, while permanently
// stuck slots still fail closed instead of hanging forever.
pub(super) const INSPECTION_WAIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(6);
const INSPECTOR_STDERR_LIMIT: u64 = 1024;
const CHECKOUT_INSPECTION_BUSY_MESSAGE: &str =
    "checkout verification is busy; retained inspectors must finish before another attempt";
pub(super) const CONFIG_DISCOVERY_BUSY_MESSAGE: &str =
    "checkout verification is busy; retry configuration when an inspector finishes";

#[allow(clippy::redundant_pub_crate)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct VerificationBusyError(pub &'static str);

impl std::fmt::Display for VerificationBusyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for VerificationBusyError {}

#[derive(Debug, Clone, Copy)]
pub(super) enum SlotPolicy {
    Wait(std::time::Duration),
    TryNow,
}

enum VerifiedLocatorAction {
    NoChange,
    Restore(locald_core::ProjectDiscovery),
    MarkMissing,
}

#[derive(Debug)]
pub(super) struct ProjectVerification {
    pending: StdMutex<HashMap<ProjectInstanceId, Arc<Mutex<()>>>>,
    errors: StdMutex<HashMap<ProjectInstanceId, String>>,
    mismatches: StdMutex<HashSet<ProjectInstanceId>>,
    checkout_inspection_slots: Arc<Semaphore>,
    config_discovery_slots: Arc<Semaphore>,
    checkout_inspection_stop: Arc<Notify>,
    #[cfg(test)]
    held: StdMutex<HashMap<ProjectInstanceId, ConfigPublicationHook>>,
    #[cfg(test)]
    inspections: StdMutex<HashMap<ProjectInstanceId, usize>>,
}

impl Default for ProjectVerification {
    fn default() -> Self {
        Self {
            pending: StdMutex::new(HashMap::new()),
            errors: StdMutex::new(HashMap::new()),
            mismatches: StdMutex::new(HashSet::new()),
            checkout_inspection_slots: inspection_slots(),
            config_discovery_slots: inspection_slots(),
            checkout_inspection_stop: Arc::new(Notify::new()),
            #[cfg(test)]
            held: StdMutex::new(HashMap::new()),
            #[cfg(test)]
            inspections: StdMutex::new(HashMap::new()),
        }
    }
}

impl ProjectVerification {
    pub(super) fn notify_stop(&self) {
        self.checkout_inspection_stop.notify_waiters();
    }

    #[cfg(test)]
    pub(super) fn checkout_inspection_slots(&self) -> &Arc<Semaphore> {
        &self.checkout_inspection_slots
    }
}

impl ProcessManager {
    #[cfg(test)]
    pub(super) fn hold_project_verification(
        &self,
        instance: ProjectInstanceId,
        hook: ConfigPublicationHook,
    ) {
        self.project_verification
            .held
            .lock()
            .unwrap()
            .insert(instance, hook);
    }

    #[cfg(test)]
    pub(super) fn project_inspection_count(&self, instance: ProjectInstanceId) -> usize {
        self.project_verification
            .inspections
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&instance)
            .copied()
            .unwrap_or(0)
    }

    pub(super) fn project_verification_pending(&self, instance_id: ProjectInstanceId) -> bool {
        self.project_verification
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains_key(&instance_id)
    }

    pub(super) fn project_verification_mismatched(&self, instance_id: ProjectInstanceId) -> bool {
        self.project_verification
            .mismatches
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains(&instance_id)
    }

    pub(super) fn clear_project_verification_state(&self, instance_id: ProjectInstanceId) {
        self.project_verification
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&instance_id);
        self.project_verification
            .errors
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&instance_id);
        self.project_verification
            .mismatches
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&instance_id);
    }

    /// Display the last completed check without starting or waiting for work.
    pub(super) fn project_verification_error(
        &self,
        instance_id: ProjectInstanceId,
    ) -> Option<String> {
        self.project_verification
            .errors
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&instance_id)
            .cloned()
    }

    pub(super) async fn mark_catalog_projects_unverified(&self) {
        let ids = self
            .publication
            .registry()
            .lock()
            .await
            .instances
            .keys()
            .copied()
            .collect::<Vec<_>>();
        let mut pending = self
            .project_verification
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for id in ids {
            pending
                .entry(id)
                .or_insert_with(|| Arc::new(Mutex::new(())));
        }
    }

    /// This must be called outside global publication/runtime locks. The
    /// per-project guard coalesces concurrent recovery/admission requests.
    pub(super) async fn ensure_project_verified(
        &self,
        instance_id: ProjectInstanceId,
    ) -> Result<()> {
        let guard = self
            .project_verification
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&instance_id)
            .cloned();
        let Some(guard) = guard else {
            return Ok(());
        };
        let _guard = guard.lock().await;
        if !self.project_verification_pending(instance_id) {
            return Ok(());
        }
        let result = self.verify_catalogued_project(instance_id).await;
        if let Err(error) = &result {
            self.project_verification
                .errors
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(instance_id, format!("{error:#}"));
        }
        result
    }

    async fn verify_catalogued_project(&self, instance_id: ProjectInstanceId) -> Result<()> {
        self.ensure_accepting_lifecycle_requests()?;
        self.ensure_lifecycle_publication_available()?;
        let record = self
            .publication
            .registry()
            .lock()
            .await
            .instances
            .get(&instance_id)
            .cloned()
            .context("project was removed during verification")?;
        let path = record
            .current_path
            .as_ref()
            .unwrap_or(&record.last_known_path);
        #[cfg(test)]
        {
            let hook = self
                .project_verification
                .held
                .lock()
                .unwrap()
                .get(&instance_id)
                .cloned();
            if let Some(hook) = hook {
                hook.reached.notify_one();
                hook.resume.notified().await;
            }
        }
        let verification = self
            .inspect_catalog_locator_in_pool(
                path,
                &record,
                &self.project_verification.checkout_inspection_slots,
                SlotPolicy::Wait(INSPECTION_WAIT_TIMEOUT),
            )
            .await?;
        let locator_action = match verification {
            LocatorVerification::Verified => {
                if record.current_path.is_none() {
                    VerifiedLocatorAction::Restore(
                        self.discover_config_project(path.clone()).await?,
                    )
                } else {
                    VerifiedLocatorAction::NoChange
                }
            }
            LocatorVerification::Missing => {
                if record.presence == CatalogPresence::Missing && record.current_path.is_none() {
                    // Already recorded Missing in the catalog and confirmed still
                    // absent. Finish verifying its policy and previous runtime so
                    // it displays normal Missing state instead of staying pending.
                    VerifiedLocatorAction::NoChange
                } else {
                    // The previously-Active checkout is gone from disk. Finish
                    // verifying policy and previous runtime, then transition the
                    // catalog record to Missing so it no longer stays stuck in
                    // failed Verifying.
                    VerifiedLocatorAction::MarkMissing
                }
            }
            LocatorVerification::Mismatch => {
                self.project_verification
                    .mismatches
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .insert(instance_id);
                anyhow::bail!(
                    "checkout identity no longer matches project instance {instance_id}; run `locald registry forget {instance_id}` to forget the stale record while preserving project data"
                );
            }
        };

        // Unknown/missing policy is never permission to run. Read it before
        // acquiring shared publication locks, without changing durable intent.
        let policy_path = availability_path(self.availability.data_dir(), instance_id);
        anyhow::ensure!(
            tokio::fs::try_exists(&policy_path).await?,
            "availability policy is missing for project instance {instance_id}"
        );
        self.availability.load(instance_id).await?;
        self.recover_previous_runtime_for_instance(instance_id)
            .await?;
        self.hydrate_project_publisher_availability_state(instance_id)
            .await?;

        let publication = self.publication.lock().await;
        self.ensure_accepting_lifecycle_requests()?;
        self.ensure_lifecycle_publication_available()?;
        anyhow::ensure!(
            self.publication
                .registry()
                .lock()
                .await
                .instances
                .get(&instance_id)
                == Some(&record),
            "project catalog changed during verification; retry with its current identity"
        );
        self.ensure_previous_runtime_recovered(instance_id).await?;
        match locator_action {
            VerifiedLocatorAction::NoChange => {}
            VerifiedLocatorAction::Restore(discovery) => {
                let catalog_base = self.publication.registry().lock().await.clone();
                let mut catalog_target = catalog_base.clone();
                catalog_target.restore_project_at_verified_locator(instance_id, discovery)?;
                self.publish_catalog_transition_locked(&publication, catalog_base, catalog_target)
                    .await
                    .into_result()?;
            }
            VerifiedLocatorAction::MarkMissing => {
                let catalog_base = self.publication.registry().lock().await.clone();
                let mut catalog_target = catalog_base.clone();
                if catalog_target.mark_instance_missing(instance_id)? {
                    self.publish_catalog_transition_locked(
                        &publication,
                        catalog_base,
                        catalog_target,
                    )
                    .await
                    .into_result()?;
                }
            }
        }
        self.publisher
            .authority()
            .finish_project_verification(instance_id)
            .await
            .map_err(|error| anyhow::anyhow!(error.to_string()))?;
        self.clear_project_verification_state(instance_id);
        Ok(())
    }

    /// Check whether a confirmed-Missing instance has returned at its exact
    /// last-known locator during explicit retry or unpaused Always On backoff.
    /// Background checks use non-starving slot acquisition so missing checkouts
    /// never compete with active project verification.
    pub(super) async fn try_restore_missing_project_for_convergence(
        &self,
        instance_id: ProjectInstanceId,
        explicit: bool,
    ) -> Result<Option<PathBuf>> {
        self.ensure_accepting_lifecycle_requests()?;
        self.ensure_lifecycle_publication_available()?;
        let record = {
            let registry = self.publication.registry().lock().await;
            registry.instances.get(&instance_id).cloned()
        };
        let Some(record) = record else {
            return Ok(None);
        };
        if record.presence != CatalogPresence::Missing || record.current_path.is_some() {
            return Ok(None);
        }
        let path = record.last_known_path.clone();
        let policy = if explicit {
            SlotPolicy::Wait(INSPECTION_WAIT_TIMEOUT)
        } else {
            SlotPolicy::TryNow
        };
        let verification = match self
            .inspect_catalog_locator_in_pool(
                &path,
                &record,
                &self.project_verification.checkout_inspection_slots,
                policy,
            )
            .await
        {
            Ok(outcome) => outcome,
            Err(error) if !explicit && error.is::<VerificationBusyError>() => {
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        match verification {
            LocatorVerification::Missing => return Ok(None),
            LocatorVerification::Mismatch => {
                anyhow::bail!("checkout identity no longer matches project instance {instance_id}");
            }
            LocatorVerification::Verified => {}
        }
        let discovery = self.discover_config_project(path.clone()).await?;
        let publication = self.publication.lock().await;
        self.ensure_accepting_lifecycle_requests()?;
        self.ensure_lifecycle_publication_available()?;
        anyhow::ensure!(
            self.publication
                .registry()
                .lock()
                .await
                .instances
                .get(&instance_id)
                == Some(&record),
            "project catalog changed during missing-checkout restoration; retry with its current identity"
        );
        self.ensure_previous_runtime_recovered(instance_id).await?;
        let catalog_base = self.publication.registry().lock().await.clone();
        let mut catalog_target = catalog_base.clone();
        catalog_target.restore_project_at_verified_locator(instance_id, discovery)?;
        self.publish_catalog_transition_locked(&publication, catalog_base, catalog_target)
            .await
            .into_result()?;
        Ok(Some(path))
    }

    /// Active-config / service-start identity recheck. Uses the separate
    /// config-discovery slot pool so saturated startup verification cannot
    /// block foreground `locald try` / `locald up` or verified service starts.
    pub(super) async fn acquire_config_discovery_slot(&self) -> Result<OwnedSemaphorePermit> {
        acquire_slot(
            &self.project_verification.config_discovery_slots,
            SlotPolicy::Wait(INSPECTION_WAIT_TIMEOUT),
            &self.project_verification.checkout_inspection_stop,
            &self.shutting_down,
            CONFIG_DISCOVERY_BUSY_MESSAGE,
        )
        .await
    }

    pub(super) async fn inspect_catalog_locator(
        &self,
        path: &Path,
        record: &locald_core::ProjectInstanceRecord,
    ) -> Result<bool> {
        Ok(matches!(
            self.inspect_catalog_locator_in_pool(
                path,
                record,
                &self.project_verification.config_discovery_slots,
                SlotPolicy::Wait(INSPECTION_WAIT_TIMEOUT),
            )
            .await?,
            LocatorVerification::Verified
        ))
    }

    pub(super) async fn inspect_catalog_locator_in_pool(
        &self,
        path: &Path,
        record: &locald_core::ProjectInstanceRecord,
        slots: &Arc<Semaphore>,
        policy: SlotPolicy,
    ) -> Result<LocatorVerification> {
        #[cfg(test)]
        {
            *self
                .project_verification
                .inspections
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .entry(record.id)
                .or_insert(0) += 1;
        }
        let expected =
            matches!(record.origin, ProjectInstanceOrigin::Git { .. }).then_some(record.id);
        #[cfg(test)]
        {
            // Unit fixtures have no CLI entry point, but still exercise the
            // same bounded slot queue and cancellation ownership as production.
            let permit = acquire_slot(
                slots,
                policy,
                &self.project_verification.checkout_inspection_stop,
                &self.shutting_down,
                CHECKOUT_INSPECTION_BUSY_MESSAGE,
            )
            .await?;
            let path = path.to_path_buf();
            return tokio::spawn(async move {
                let _permit = permit;
                tokio::task::spawn_blocking(move || {
                    locald_core::identity::classify_project_locator(&path, expected)
                })
                .await?
                .map_err(anyhow::Error::from)
            })
            .await?;
        }
        #[cfg(not(test))]
        {
            let mut command = tokio::process::Command::new(std::env::current_exe()?);
            command.arg("__verify-project").arg("--path").arg(path);
            if let Some(expected) = expected {
                command.arg("--git-instance").arg(expected.to_string());
            }
            run_inspector(
                command,
                slots.clone(),
                policy,
                INSPECTION_TIMEOUT,
                self.project_verification.checkout_inspection_stop.clone(),
                self.shutting_down.clone(),
            )
            .await
        }
    }
}

pub(super) fn inspection_slots() -> Arc<Semaphore> {
    Arc::new(Semaphore::new(INSPECTION_LIMIT))
}

pub(super) async fn acquire_slot(
    slots: &Arc<Semaphore>,
    policy: SlotPolicy,
    stop: &Arc<Notify>,
    shutting_down: &Arc<AtomicBool>,
    busy_message: &'static str,
) -> Result<OwnedSemaphorePermit> {
    let cancelled = stop.notified();
    tokio::pin!(cancelled);
    cancelled.as_mut().enable();
    anyhow::ensure!(
        !shutting_down.load(AtomicOrdering::Acquire),
        "daemon is stopping"
    );
    match policy {
        SlotPolicy::TryNow => slots
            .clone()
            .try_acquire_owned()
            .map_err(|_| anyhow::Error::new(VerificationBusyError(busy_message))),
        SlotPolicy::Wait(wait) => {
            if let Ok(permit) = slots.clone().try_acquire_owned() {
                return Ok(permit);
            }
            tokio::select! {
                biased;
                () = &mut cancelled => anyhow::bail!("daemon is stopping"),
                permit = slots.clone().acquire_owned() => {
                    anyhow::ensure!(
                        !shutting_down.load(AtomicOrdering::Acquire),
                        "daemon is stopping"
                    );
                    permit.map_err(|_| anyhow::Error::new(VerificationBusyError(busy_message)))
                }
                () = tokio::time::sleep(wait) => {
                    Err(anyhow::Error::new(VerificationBusyError(busy_message)))
                }
            }
        }
    }
}

#[cfg_attr(test, allow(dead_code))]
async fn run_inspector(
    mut command: tokio::process::Command,
    slots: Arc<Semaphore>,
    policy: SlotPolicy,
    timeout: std::time::Duration,
    stop: Arc<Notify>,
    shutting_down: Arc<AtomicBool>,
) -> Result<LocatorVerification> {
    let permit = acquire_slot(
        &slots,
        policy,
        &stop,
        &shutting_down,
        CHECKOUT_INSPECTION_BUSY_MESSAGE,
    )
    .await?;
    // The spawned owner outlives a cancelled request; no detached native call
    // or child loses its bounded slot merely because its caller went away.
    tokio::spawn(async move {
        use tokio::io::AsyncReadExt;
        let cancelled = stop.notified();
        tokio::pin!(cancelled);
        cancelled.as_mut().enable();
        anyhow::ensure!(
            !shutting_down.load(AtomicOrdering::Acquire),
            "daemon is stopping"
        );
        let mut child = command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .context("could not launch checkout inspector")?;
        let stdout = child
            .stdout
            .take()
            .context("checkout inspector has no output")?;
        let stderr = child
            .stderr
            .take()
            .context("checkout inspector has no error stream")?;
        let read_stdout = tokio::spawn(async move {
            let mut output = Vec::new();
            stdout.take(128).read_to_end(&mut output).await?;
            Ok::<_, std::io::Error>(output)
        });
        let read_stderr = tokio::spawn(async move {
            let mut output = Vec::new();
            stderr
                .take(INSPECTOR_STDERR_LIMIT)
                .read_to_end(&mut output)
                .await?;
            Ok::<_, std::io::Error>(output)
        });
        let status = tokio::select! {
            status = child.wait() => status.ok(),
            () = tokio::time::sleep(timeout) => None,
            () = &mut cancelled => None,
        };
        let status = match status {
            Some(status) => status,
            None => {
                let _ = child.start_kill();
                read_stdout.abort();
                read_stderr.abort();
                // Even an uninterruptible child remains owned and consumes
                // its slot until reaped; retries cannot accumulate workers.
                tokio::spawn(async move {
                    if let Err(error) = child.wait().await {
                        warn!("Checkout inspector could not be reaped; retaining its capacity: {error}");
                        // Uncertain termination does not release capacity for
                        // another native worker. Keep both ownership handles
                        // until the daemon exits rather than guessing success.
                        std::future::pending::<()>().await;
                    }
                    drop(child);
                    drop(permit);
                });
                anyhow::bail!(
                    "checkout verification timed out or was stopped; project remains unverified"
                );
            }
        };
        let mut read_stdout = read_stdout;
        let mut read_stderr = read_stderr;
        let output = match tokio::time::timeout(timeout, &mut read_stdout).await {
            Ok(output) => output??,
            Err(_) => {
                read_stdout.abort();
                read_stderr.abort();
                anyhow::bail!("checkout inspector output did not close");
            }
        };
        let error_bytes = match tokio::time::timeout(timeout, &mut read_stderr).await {
            Ok(Ok(Ok(bytes))) => bytes,
            Ok(_) | Err(_) => {
                read_stderr.abort();
                Vec::new()
            }
        };
        drop(permit);
        if !status.success() {
            let detail = String::from_utf8_lossy(&error_bytes)
                .lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .collect::<Vec<_>>()
                .join("; ");
            if detail.is_empty() {
                anyhow::bail!("checkout inspector failed; project remains unverified");
            }
            anyhow::bail!("checkout inspector failed ({detail}); project remains unverified");
        }
        match output.as_slice() {
            b"verified\n" => Ok(LocatorVerification::Verified),
            b"mismatch\n" => Ok(LocatorVerification::Mismatch),
            b"missing\n" => Ok(LocatorVerification::Missing),
            _ => anyhow::bail!("checkout inspector returned invalid evidence"),
        }
    })
    .await?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn cancelled_inspector_caller_retains_capacity_until_stop_reaps_child() {
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("pid");
        let slots = Arc::new(Semaphore::new(1));
        let stop = Arc::new(Notify::new());
        let shutting_down = Arc::new(AtomicBool::new(false));
        let mut command = tokio::process::Command::new("/bin/sh");
        command
            .args(["-c", "printf '%s' $$ > \"$1\"; exec sleep 30", "inspector"])
            .arg(&pidfile);
        let owner = tokio::spawn(run_inspector(
            command,
            slots.clone(),
            SlotPolicy::Wait(std::time::Duration::from_secs(1)),
            std::time::Duration::from_secs(30),
            stop.clone(),
            shutting_down.clone(),
        ));
        let pid = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                if let Ok(bytes) = tokio::fs::read_to_string(&pidfile).await {
                    if let Ok(pid) = bytes.parse::<i32>() {
                        break pid;
                    }
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        owner.abort();
        assert!(owner.await.unwrap_err().is_cancelled());
        let refused = run_inspector(
            tokio::process::Command::new("/bin/true"),
            slots.clone(),
            SlotPolicy::Wait(std::time::Duration::from_millis(50)),
            INSPECTION_TIMEOUT,
            stop.clone(),
            shutting_down.clone(),
        )
        .await
        .unwrap_err();
        assert!(refused.to_string().contains("busy"));
        assert_eq!(slots.available_permits(), 0);
        shutting_down.store(true, AtomicOrdering::Release);
        stop.notify_waiters();
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while slots.available_permits() == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(
            nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None).is_err(),
            "owned inspector was reaped before releasing capacity"
        );
    }

    #[tokio::test]
    async fn inspector_timeout_reaps_child_and_preserves_bounded_capacity() {
        let slots = Arc::new(Semaphore::new(1));
        let mut command = tokio::process::Command::new("/bin/sh");
        command.arg("-c").arg("exec sleep 30");
        let error = run_inspector(
            command,
            slots.clone(),
            SlotPolicy::Wait(std::time::Duration::from_secs(1)),
            std::time::Duration::from_millis(30),
            Arc::new(Notify::new()),
            Arc::new(AtomicBool::new(false)),
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("timed out"));
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                if slots.available_permits() == 1 {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("timed out inspector reaped");
        let mut command = tokio::process::Command::new("/bin/sh");
        command.arg("-c").arg("printf 'verified\\n'");
        assert_eq!(
            run_inspector(
                command,
                slots,
                SlotPolicy::Wait(std::time::Duration::from_secs(1)),
                std::time::Duration::from_secs(1),
                Arc::new(Notify::new()),
                Arc::new(AtomicBool::new(false))
            )
            .await
            .unwrap(),
            LocatorVerification::Verified
        );
    }

    #[tokio::test]
    async fn inspector_queues_concurrent_burst_and_reports_missing_and_stderr() {
        let slots = Arc::new(Semaphore::new(2));
        let stop = Arc::new(Notify::new());
        let shutting_down = Arc::new(AtomicBool::new(false));
        let outcomes = futures_util::future::join_all((0..12).map(|index| {
            let slots = slots.clone();
            let stop = stop.clone();
            let shutting_down = shutting_down.clone();
            async move {
                let mut command = tokio::process::Command::new("/bin/sh");
                if index % 2 == 0 {
                    command.arg("-c").arg("printf 'verified\\n'");
                } else {
                    command.arg("-c").arg("printf 'missing\\n'");
                }
                run_inspector(
                    command,
                    slots,
                    SlotPolicy::Wait(std::time::Duration::from_secs(5)),
                    std::time::Duration::from_secs(2),
                    stop,
                    shutting_down,
                )
                .await
                .unwrap()
            }
        }))
        .await;
        assert_eq!(outcomes.len(), 12);
        for (index, outcome) in outcomes.into_iter().enumerate() {
            let expected = if index % 2 == 0 {
                LocatorVerification::Verified
            } else {
                LocatorVerification::Missing
            };
            assert_eq!(outcome, expected);
        }

        let mut failing = tokio::process::Command::new("/bin/sh");
        failing
            .arg("-c")
            .arg("printf 'permission denied on checkout\\n' >&2; exit 1");
        let error = run_inspector(
            failing,
            slots,
            SlotPolicy::Wait(std::time::Duration::from_secs(1)),
            std::time::Duration::from_secs(1),
            stop,
            shutting_down,
        )
        .await
        .unwrap_err();
        assert!(
            error.to_string().contains("permission denied on checkout"),
            "unexpected error: {error:#}"
        );
    }
}
