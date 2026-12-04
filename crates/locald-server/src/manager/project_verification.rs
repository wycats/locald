//! A checkout is a project-local dependency, never a shared startup gate.
//!
//! Retain catalog identity and domain claims while verification is pending.
//! The native inspector runs in a child so a blocked filesystem/libgit2 call
//! cannot occupy a daemon worker forever. A permit belongs to the child until
//! it is reaped, including after timeout or cancellation of its caller.

#[cfg(test)]
use super::ConfigPublicationHook;
use super::ProcessManager;
use crate::lifecycle_transaction::{
    AttachmentTransactionImages, CatalogTransactionImages, LifecycleTransaction,
    LifecycleTransactionKind,
};
use anyhow::{Context, Result};
use locald_core::{ProjectInstanceId, ProjectInstanceOrigin, availability_path};
use std::collections::HashMap;
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex as StdMutex};
use tokio::sync::{Mutex, Notify, Semaphore};
use tracing::warn;

const INSPECTION_LIMIT: usize = 8;
const INSPECTION_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

#[derive(Debug, Default)]
pub(super) struct ProjectVerification {
    pending: StdMutex<HashMap<ProjectInstanceId, Arc<Mutex<()>>>>,
    errors: StdMutex<HashMap<ProjectInstanceId, String>>,
    #[cfg(test)]
    held: StdMutex<HashMap<ProjectInstanceId, ConfigPublicationHook>>,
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
    pub(super) fn project_verification_pending(&self, instance_id: ProjectInstanceId) -> bool {
        self.project_verification
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains_key(&instance_id)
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
            .registry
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
            .registry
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
        anyhow::ensure!(
            self.inspect_catalog_locator(path, &record).await?,
            "checkout identity no longer matches project instance {instance_id}"
        );
        let restored_locator = if record.current_path.is_none() {
            Some(self.discover_config_project(path.clone()).await?)
        } else {
            None
        };

        // Unknown/missing policy is never permission to run. Read it before
        // acquiring shared publication locks, without changing durable intent.
        let policy_path = availability_path(&self.availability_data_dir, instance_id);
        anyhow::ensure!(
            tokio::fs::try_exists(&policy_path).await?,
            "availability policy is missing for project instance {instance_id}"
        );
        self.load_availability(instance_id).await?;
        self.recover_previous_runtime_for_instance(instance_id)
            .await?;
        self.revalidate_previous_attachment_owners(instance_id)
            .await?;
        self.hydrate_project_publisher_availability_state(instance_id)
            .await?;

        let _attachments = self.attachment_transition_lock.lock().await;
        let _publication = self.lifecycle_publication_lock.lock().await;
        self.ensure_accepting_lifecycle_requests()?;
        self.ensure_lifecycle_publication_available()?;
        anyhow::ensure!(
            self.registry.lock().await.instances.get(&instance_id) == Some(&record),
            "project catalog changed during verification; retry with its current identity"
        );
        self.ensure_previous_runtime_recovered(instance_id).await?;
        if let Some(discovery) = restored_locator {
            let catalog_base = self.registry.lock().await.clone();
            let mut catalog_target = catalog_base.clone();
            catalog_target.restore_project_at_verified_locator(instance_id, discovery)?;
            let attachments = self.attachments.lock().await.snapshot();
            let transaction = LifecycleTransaction::new(
                LifecycleTransactionKind::LifecycleMutation,
                self.availability_now(),
                Some(CatalogTransactionImages::new(catalog_base, catalog_target)?),
                Vec::new(),
                AttachmentTransactionImages::new(attachments.clone(), attachments),
            )?;
            self.create_and_apply_lifecycle_transaction_locked(&transaction)
                .await?;
        }
        self.publisher_authority
            .finish_project_verification(instance_id)
            .await
            .map_err(|error| anyhow::anyhow!(error.to_string()))?;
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
        Ok(())
    }

    pub(super) async fn inspect_catalog_locator(
        &self,
        path: &Path,
        record: &locald_core::ProjectInstanceRecord,
    ) -> Result<bool> {
        let expected =
            matches!(record.origin, ProjectInstanceOrigin::Git { .. }).then_some(record.id);
        #[cfg(test)]
        {
            // Unit fixtures have no CLI entry point. Real child lifecycle is
            // tested below; fixture inspection still runs off the executor.
            let path = path.to_path_buf();
            return tokio::task::spawn_blocking(move || {
                locald_core::identity::verify_project_locator(&path, expected)
            })
            .await?
            .map_err(Into::into);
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
                self.checkout_inspection_slots.clone(),
                INSPECTION_TIMEOUT,
                self.checkout_inspection_stop.clone(),
                self.shutting_down.clone(),
            )
            .await
        }
    }
}

pub(super) fn inspection_slots() -> Arc<Semaphore> {
    Arc::new(Semaphore::new(INSPECTION_LIMIT))
}

async fn run_inspector(
    mut command: tokio::process::Command,
    slots: Arc<Semaphore>,
    timeout: std::time::Duration,
    stop: Arc<Notify>,
    shutting_down: Arc<AtomicBool>,
) -> Result<bool> {
    let permit = slots.try_acquire_owned().context(
        "checkout verification is busy; retained inspectors must finish before another attempt",
    )?;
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
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .context("could not launch checkout inspector")?;
        let stdout = child
            .stdout
            .take()
            .context("checkout inspector has no output")?;
        let read = tokio::spawn(async move {
            let mut output = Vec::new();
            stdout.take(128).read_to_end(&mut output).await?;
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
                read.abort();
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
        let mut read = read;
        let output = match tokio::time::timeout(timeout, &mut read).await {
            Ok(output) => output??,
            Err(_) => {
                read.abort();
                anyhow::bail!("checkout inspector output did not close");
            }
        };
        drop(permit);
        anyhow::ensure!(
            status.success(),
            "checkout inspector failed; project remains unverified"
        );
        match output.as_slice() {
            b"verified\n" => Ok(true),
            b"mismatch\n" => Ok(false),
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
        assert!(
            run_inspector(
                command,
                slots,
                std::time::Duration::from_secs(1),
                Arc::new(Notify::new()),
                Arc::new(AtomicBool::new(false))
            )
            .await
            .unwrap()
        );
    }
}
