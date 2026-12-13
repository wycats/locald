use super::project_commands::EnsureProjectIntent;
use super::{ConfigLoader, ProcessManager, Registry, ServiceRuntime};
use anyhow::{Context, Result, ensure};
use locald_core::{
    ProjectDiscovery, ProjectInstanceId, ProjectInstanceOrigin,
    config::LocaldConfig,
    ipc::EnsureProjectResult,
    project::{DraftInfo, DraftTerminalOutcome},
};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};

impl ProcessManager {
    fn registered_instance_for_discovery(
        registry: &Registry,
        discovery: &ProjectDiscovery,
    ) -> Option<ProjectInstanceId> {
        match discovery.git_project_instance_id() {
            Some(instance_id) => registry
                .instances
                .contains_key(&instance_id)
                .then_some(instance_id),
            None => Self::non_git_instance_for_path(registry, discovery.project_root()),
        }
    }

    fn non_git_instance_for_path(registry: &Registry, path: &Path) -> Option<ProjectInstanceId> {
        registry
            .instances
            .iter()
            .filter(|(_, record)| matches!(record.origin, ProjectInstanceOrigin::NonGit))
            .filter(|(_, record)| {
                record.current_path.as_deref() == Some(path) || record.last_known_path == path
            })
            .max_by_key(|(id, record)| {
                (
                    record.current_path.as_deref() == Some(path),
                    record.last_seen,
                    **id,
                )
            })
            .map(|(id, _)| *id)
    }

    async fn draft_operation(&self, path: &Path) -> tokio::sync::OwnedMutexGuard<()> {
        let lock = self
            .draft_operations
            .lock()
            .await
            .entry(path.to_path_buf())
            .or_insert_with(|| std::sync::Arc::new(tokio::sync::Mutex::new(())))
            .clone();
        lock.lock_owned().await
    }
    pub(super) async fn draft_info(&self, path: &Path) -> Result<Option<DraftInfo>> {
        match self.drafts.read_metadata(path).await {
            Ok(draft) => draft
                .filter(|draft| !draft.saved)
                .map(|draft| draft.info())
                .transpose(),
            Err(error) => {
                tracing::warn!(
                    "Cannot inspect local draft at {}: {error:#}",
                    path.display()
                );
                Ok(None)
            }
        }
    }

    pub(super) async fn load_managed_config(
        &self,
        path: &PathBuf,
    ) -> Result<(LocaldConfig, HashMap<String, String>)> {
        if let Some(draft) = self.drafts.read(path).await? {
            draft.validate_identity()?;
            if !draft.saved {
                ensure!(
                    path.join("locald.toml").symlink_metadata().is_err()
                        && path.join("Procfile").symlink_metadata().is_err(),
                    "configuration appeared in this draft checkout; resolve the conflict before starting it"
                );
                // The first-use draft owns exactly one command, not ancestor services.
                return ConfigLoader::load_draft_config(path, draft.config).await;
            }
        }
        ConfigLoader::load_project_config(path).await
    }

    /// A detached trial has durable policy, never a pretend terminal/editor owner.
    pub(crate) async fn try_project(
        &self,
        path: PathBuf,
        command: String,
        name: String,
        launch_path: String,
    ) -> Result<EnsureProjectResult> {
        ensure!(!command.trim().is_empty(), "empty command");
        ensure!(
            !name.is_empty()
                && name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'),
            "service name must contain letters, digits, hyphens or underscores"
        );
        let path = Self::normalize_ensure_project_root(path).await?;
        self.wait_for_https_proxy_listener().await?;
        let _operation = self.draft_operation(&path).await;
        let (path, transition) = self.transition_lock_for_path(&path).await;
        let guard = transition.lock().await;
        self.ensure_accepting_lifecycle_requests()?;
        let new = if let Some(draft) = self.drafts.read(&path).await? {
            draft.validate_identity()?;
            ensure!(!draft.saved, "this project has been saved; use locald up");
            ensure!(
                draft
                    .config
                    .services
                    .get(&name)
                    .and_then(|service| match service {
                        locald_core::config::ServiceConfig::Typed(
                            locald_core::config::TypedServiceConfig::Exec(exec),
                        ) => exec.command.as_deref(),
                        locald_core::config::ServiceConfig::Typed(_) => None,
                    })
                    == Some(command.as_str()),
                "this checkout already has a different draft; inspect it, then explicitly discard it before trying another command"
            );
            let discovery = Registry::discover(path.clone()).await?;
            let instance = {
                let registry = self.publication.registry().lock().await;
                Self::registered_instance_for_discovery(&registry, &discovery)
            };
            match instance {
                Some(instance) => !self.availability.record_exists(instance).await?,
                None => true,
            }
        } else {
            let discovery = Registry::discover(path.clone()).await?;
            let registry = self.publication.registry().lock().await;
            ensure!(
                Self::registered_instance_for_discovery(&registry, &discovery).is_none()
                    && !registry.unresolved_legacy.contains_key(&path)
                    && !registry.legacy_paths.contains_key(&path),
                "this checkout is already registered; use locald up or inspect its existing registration"
            );
            drop(registry);
            ConfigLoader::validate_draft_context(&path).await?;
            self.drafts.create(&path, command, name).await?;
            true
        };
        drop(guard);
        // Repeated identical requests do not restart an already healthy runtime.
        // Explicit Resume clears a pause; a new draft additionally enables policy.
        let intent = if new {
            EnsureProjectIntent::KeepAvailable
        } else {
            EnsureProjectIntent::Demand(locald_core::DemandKey::explicit_resume())
        };
        let result = self
            .ensure_project_with_intent(path.clone(), intent, Some(launch_path), None, false, None)
            .await;
        // Admission failures can precede catalog registration. Keep that draft
        // visible and explain the failure without repeatedly attempting it.
        if let Err(error) = &result
            && self
                .drafts
                .read(&path)
                .await?
                .is_some_and(|draft| !draft.established && draft.terminal.is_none())
        {
            self.drafts
                .set_terminal(
                    &path,
                    Some((
                        DraftTerminalOutcome::Failed,
                        format!("Could not start this draft: {error:#}"),
                    )),
                )
                .await?;
        }
        result
    }

    pub(crate) async fn save_draft(&self, path: PathBuf, reviewed: &str) -> Result<()> {
        let path = Self::normalize_ensure_project_root(path).await?;
        let _operation = self.draft_operation(&path).await;
        let (_, transition) = self.transition_lock_for_path(&path).await;
        let _guard = transition.lock().await;
        self.ensure_accepting_lifecycle_requests()?;
        let draft = self
            .drafts
            .read(&path)
            .await?
            .context("no local draft in this checkout")?;
        ensure!(
            draft.contents()? == reviewed,
            "the draft changed since you reviewed it; review its current configuration before saving"
        );
        ConfigLoader::load_draft_config(&path, draft.config).await?;
        self.drafts.save(&path).await?;
        // Save changes declaration ownership only. The watcher sees an identical
        // service configuration; no availability demand or lifecycle start occurs.
        Ok(())
    }

    pub(crate) async fn discard_draft(&self, path: PathBuf) -> Result<()> {
        let path = Self::normalize_ensure_project_root(path).await?;
        let _operation = self.draft_operation(&path).await;
        let draft = self
            .drafts
            .read(&path)
            .await?
            .context("no local draft in this checkout")?;
        draft.validate_identity()?;
        ensure!(!draft.saved, "saved projects cannot be discarded as drafts");
        // Retain the definition until removal has durably stopped and unregistered
        // the exact instance. A failed removal can then be retried safely.
        self.remove_project(&path).await?;
        self.drafts.remove(&path).await
    }

    /// Called under the instance runtime lock. A completed trial is not a
    /// recurring job. Automatic convergence retains its outcome until retry.
    pub(super) async fn draft_attempt_gate(
        &self,
        path: &Path,
        instance: locald_core::ProjectInstanceId,
        explicit: bool,
    ) -> Result<()> {
        let Some(draft) = self.drafts.read(path).await? else {
            return Ok(());
        };
        // Saving changes declaration ownership, not whether an attempt has
        // reached Ready. Keep tracking failed/finished retries until one does;
        // only an established saved service can use ordinary recovery alone.
        if draft.saved && draft.established {
            self.drafts.remove(path).await?;
            return Ok(());
        }
        if explicit {
            self.drafts.set_terminal(path, None).await?;
            return Ok(());
        }
        if let Some(reason) = draft.terminal {
            anyhow::bail!("{reason}");
        }
        if draft.established {
            return Ok(());
        }
        if let Some((outcome, message)) = self.draft_completed_outcome(instance).await {
            self.drafts
                .set_terminal(path, Some((outcome, message.clone())))
                .await?;
            anyhow::bail!("{message}");
        }
        Ok(())
    }

    pub(super) async fn draft_completed_outcome(
        &self,
        instance: locald_core::ProjectInstanceId,
    ) -> Option<(DraftTerminalOutcome, String)> {
        let controllers = self
            .services
            .lock()
            .await
            .values()
            .filter(|service| service.instance_id == instance)
            .filter_map(|service| match &service.runtime_state {
                ServiceRuntime::Controller(controller) => Some(controller.clone()),
                ServiceRuntime::None => None,
            })
            .collect::<Vec<_>>();
        for controller in controllers {
            let outcome = controller.lock().await.completed_successfully();
            if let Some(success) = outcome {
                return Some(if success {
                    (
                        DraftTerminalOutcome::Succeeded,
                        "Finished. This command exited successfully. Resume explicitly to run it again."
                            .to_owned(),
                    )
                } else {
                    (
                        DraftTerminalOutcome::Failed,
                        "The command exited with an error. Inspect its logs and repair the command before resuming."
                            .to_owned(),
                    )
                });
            }
        }
        None
    }
}

#[cfg(test)]
#[allow(
    clippy::disallowed_methods,
    reason = "Synchronous fixture setup and assertions on small temporary files"
)]
mod tests {
    use super::*;
    use crate::manager::SharedAvailabilityClock;
    use crate::{
        manager::{HostSet, HostSetWriter},
        state::StateManager,
    };
    use std::sync::Arc;
    use tokio::sync::Mutex;
    struct NoHosts;
    #[async_trait::async_trait]
    impl HostSetWriter for NoHosts {
        async fn replace_complete(&self, _hosts: HostSet) -> Result<()> {
            Ok(())
        }
    }
    async fn manager(root: &Path, reopen: bool) -> ProcessManager {
        let catalog = if reopen {
            Registry::load_from_paths_for_lifecycle_recovery(
                locald_core::CatalogPaths::for_data_dir(root),
                false,
            )
            .await
            .unwrap()
        } else {
            Registry::with_path(root.join("catalog.json"))
        };
        let mut pm = ProcessManager::new_with_availability_data_dir_and_clock(
            root.join("notify.sock"),
            Arc::new(StateManager::with_path(root.join("state.json"))),
            Arc::new(Mutex::new(catalog)),
            None,
            root.join("availability"),
            SharedAvailabilityClock::system(),
        )
        .unwrap();
        pm.set_host_syncer(Arc::new(NoHosts));
        // No real proxy, privileged port, host, trust or helper operation is used.
        pm.set_https_port(Some(443)).await;
        pm
    }
    fn project(root: &Path) -> PathBuf {
        let path = root.join("trial");
        std::fs::create_dir(&path).unwrap();
        // Test child self-expires even if an assertion interrupts cleanup.
        std::fs::write(path.join("server.py"), r"import os, signal, http.server, threading, time
signal.alarm(60)
def fail_when_requested():
    while True:
        if os.path.exists('fail-child'):
            os.unlink('fail-child')
            os._exit(1)
        time.sleep(0.02)
threading.Thread(target=fail_when_requested, daemon=True).start()
print('draft-output-marker', flush=True)
http.server.HTTPServer(('127.0.0.1', int(os.environ['PORT'])), http.server.SimpleHTTPRequestHandler).serve_forever()
").unwrap();
        path.canonicalize().unwrap()
    }
    async fn start(pm: &ProcessManager, path: &Path) -> EnsureProjectResult {
        pm.try_project(
            path.to_owned(),
            "/usr/bin/python3 -u server.py".into(),
            "web".into(),
            "/usr/bin:/bin".into(),
        )
        .await
        .unwrap()
    }
    async fn save(pm: &ProcessManager, path: &Path) {
        let reviewed = pm
            .drafts
            .read(path)
            .await
            .unwrap()
            .unwrap()
            .contents()
            .unwrap();
        pm.save_draft(path.to_owned(), &reviewed).await.unwrap();
    }

    // Exercise real managed HTTP children, with no helper/trust/hosts changes.
    // Both declaration forms enter through Try; Save changes only ownership of
    // the declaration, never the recovery machinery being tested.
    #[tokio::test]
    async fn unrelated_app_recovers_while_checkout_verification_is_held_saved_and_unsaved() {
        use crate::manager::ConfigPublicationHook;
        use std::time::Duration;
        use tokio::sync::Notify;
        for saved in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let mut paths = Vec::new();
            for name in ["waiting", "independent", "paused"] {
                let original = project(dir.path());
                let path = dir.path().join(name);
                std::fs::rename(original, &path).unwrap();
                crate::manager::tests::git(&path, &["init", "--quiet"]);
                paths.push(path.canonicalize().unwrap());
            }
            let pm = manager(dir.path(), false).await;
            for path in &paths {
                start(&pm, path).await;
                if saved {
                    save(&pm, path).await;
                }
            }
            let before = pm.project_status(&paths[0]).await.unwrap();
            let waiting = before.service_details[0].instance_id.unwrap();
            let independent_before = pm.project_status(&paths[1]).await.unwrap();
            let independent = independent_before.service_details[0].instance_id.unwrap();
            pm.project_pause_availability(&paths[2]).await.unwrap();
            pm.shutdown().await.unwrap();
            // A previously missing checkout has returned at its exact recorded
            // locator. Startup must verify and recover it independently too.
            {
                let mut catalog = pm.publication.registry().lock().await;
                for instance in [independent, waiting] {
                    let record = catalog.instances.get_mut(&instance).unwrap();
                    record.current_path = None;
                    record.presence = locald_core::CatalogPresence::Missing;
                }
                catalog.save().await.unwrap();
            }

            let restored = manager(dir.path(), true).await;
            assert_eq!(
                restored.publication.registry().lock().await.instances[&independent].presence,
                locald_core::CatalogPresence::Missing
            );
            restored
                .recover_and_migrate_lifecycle_state()
                .await
                .unwrap();
            restored
                .hydrate_publisher_availability_state()
                .await
                .unwrap();
            restored.prepare_previous_runtime_recovery().await.unwrap();
            let reached = Arc::new(Notify::new());
            let resume = Arc::new(Notify::new());
            restored.hold_project_verification(
                waiting,
                ConfigPublicationHook {
                    reached: reached.clone(),
                    resume: resume.clone(),
                },
            );
            let recovery = tokio::spawn({
                let restored = restored.clone();
                async move { restored.restore_policy_owned_projects().await }
            });
            tokio::time::timeout(Duration::from_secs(3), reached.notified())
                .await
                .unwrap();
            tokio::time::timeout(Duration::from_secs(10), async {
                while !restored.project_runtime_is_ready(independent).await {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .expect("independent app recovers before held checkout is released");
            assert!(restored.project_verification_pending(waiting));
            assert!(!restored.project_runtime_exists(waiting).await);
            let status =
                tokio::time::timeout(Duration::from_secs(2), restored.project_status(&paths[1]))
                    .await
                    .unwrap()
                    .unwrap();
            let port = status.service_details[0].port.unwrap();
            assert!(
                reqwest::get(format!("http://127.0.0.1:{port}/server.py"))
                    .await
                    .unwrap()
                    .status()
                    .is_success()
            );
            assert_eq!(status.service_details[0].instance_id, Some(independent));
            assert_eq!(
                restored.publication.registry().lock().await.instances[&independent].presence,
                locald_core::CatalogPresence::Active
            );
            assert_ne!(
                status.service_details[0].pid,
                independent_before.service_details[0].pid
            );
            assert_eq!(
                status.service_details[0].url,
                independent_before.service_details[0].url
            );
            tokio::time::timeout(Duration::from_secs(2), restored.project_list(None))
                .await
                .unwrap()
                .unwrap();
            assert!(
                restored
                    .project_status(&paths[2])
                    .await
                    .unwrap()
                    .availability
                    .unwrap()
                    .paused
            );

            // Pause must be durable and return even while inspection is held.
            tokio::time::timeout(
                Duration::from_secs(2),
                restored.project_pause_availability(&paths[0]),
            )
            .await
            .unwrap()
            .unwrap();
            assert!(
                restored
                    .availability
                    .load(waiting)
                    .await
                    .unwrap()
                    .snapshot()
                    .await
                    .unwrap()
                    .is_paused()
            );
            let catalog_before = restored.publication.registry().lock().await.clone();
            std::fs::rename(&paths[0], dir.path().join("retired-checkout")).unwrap();
            std::fs::create_dir(&paths[0]).unwrap();
            crate::manager::tests::git(&paths[0], &["init", "--quiet"]);
            let replacement = Registry::discover(paths[0].clone()).await.unwrap();
            assert_ne!(replacement.git_project_instance_id(), Some(waiting));
            resume.notify_one();
            tokio::time::timeout(Duration::from_secs(5), recovery)
                .await
                .unwrap()
                .unwrap();
            assert!(restored.project_verification_pending(waiting));
            assert!(!restored.project_runtime_exists(waiting).await);
            assert_eq!(
                restored.publication.registry().lock().await.instances[&waiting],
                catalog_before.instances[&waiting]
            );
            assert_eq!(
                restored
                    .domain_index()
                    .snapshot()
                    .domains_for_instance(waiting),
                catalog_before.domain_index().domains_for_instance(waiting)
            );
            assert!(
                restored
                    .availability
                    .load(waiting)
                    .await
                    .unwrap()
                    .snapshot()
                    .await
                    .unwrap()
                    .is_paused()
            );
            restored.shutdown().await.unwrap();
            assert_eq!(paths[1].join("locald.toml").exists(), saved);
        }
    }
    #[tokio::test]
    async fn unrelated_app_recovers_with_unresolved_process_ownership_saved_and_unsaved() {
        use locald_core::state::{
            HealthSource, HealthStatus, PersistedServiceState, ServerState, ServiceState,
        };
        use std::os::unix::process::CommandExt;
        use std::time::Duration;

        struct OwnedFixture(std::process::Child);
        impl Drop for OwnedFixture {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }

        for saved in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let mut paths = Vec::new();
            for name in ["unverified-owner", "independent", "paused"] {
                let path = dir.path().join(name);
                std::fs::rename(project(dir.path()), &path).unwrap();
                paths.push(path.canonicalize().unwrap());
            }
            let pm = manager(dir.path(), false).await;
            for path in &paths {
                start(&pm, path).await;
                if saved {
                    save(&pm, path).await;
                }
            }
            let blocked = pm.project_status(&paths[0]).await.unwrap().service_details[0]
                .instance_id
                .unwrap();
            let before = pm.project_status(&paths[1]).await.unwrap();
            let independent = before.service_details[0].instance_id.unwrap();
            pm.project_pause_availability(&paths[2]).await.unwrap();
            pm.shutdown().await.unwrap();

            // This child belongs to the test, not to locald. Its PID alone
            // must never authorize signalling it or starting a replacement.
            let mut unowned = OwnedFixture(
                std::process::Command::new("/bin/sleep")
                    .arg("60")
                    .process_group(0)
                    .spawn()
                    .unwrap(),
            );
            let retained = PersistedServiceState {
                service_key: Some(locald_core::ServiceKey::new(blocked, "web")),
                name: "unverified-owner:web".to_owned(),
                config: locald_core::config::LocaldConfig::default(),
                path: paths[0].clone(),
                pid: Some(unowned.0.id()),
                process_identity: None,
                container_id: None,
                port: None,
                status: ServiceState::Running,
                health_status: HealthStatus::Unknown,
                health_source: HealthSource::None,
            };
            pm.services
                .state_manager()
                .save(&ServerState {
                    services: vec![retained.clone()],
                })
                .await
                .unwrap();
            let restored = manager(dir.path(), true).await;
            restored
                .recover_and_migrate_lifecycle_state()
                .await
                .unwrap();
            restored
                .hydrate_publisher_availability_state()
                .await
                .unwrap();
            restored.prepare_previous_runtime_recovery().await.unwrap();
            tokio::time::timeout(
                Duration::from_secs(10),
                restored.restore_policy_owned_projects(),
            )
            .await
            .expect("uncertain ownership must not hold another project's recovery");
            assert!(restored.project_runtime_is_ready(independent).await);
            assert!(restored.project_verification_pending(blocked));
            assert!(!restored.project_runtime_exists(blocked).await);
            assert!(
                unowned.0.try_wait().unwrap().is_none(),
                "locald must not signal an unowned child"
            );
            let status = restored.project_status(&paths[1]).await.unwrap();
            assert_eq!(status.service_details[0].instance_id, Some(independent));
            assert_eq!(status.service_details[0].url, before.service_details[0].url);
            let port = status.service_details[0].port.unwrap();
            assert!(
                reqwest::get(format!("http://127.0.0.1:{port}/server.py"))
                    .await
                    .unwrap()
                    .status()
                    .is_success()
            );
            assert!(
                restored
                    .project_status(&paths[2])
                    .await
                    .unwrap()
                    .availability
                    .unwrap()
                    .paused
            );
            assert!(!restored.project_status(&paths[2]).await.unwrap().is_running);

            // Pause records intent even when it cannot safely stop an old
            // process. Report that uncertainty and retain all ownership data.
            assert!(
                restored
                    .project_pause_availability(&paths[0])
                    .await
                    .is_err()
            );
            assert!(
                restored
                    .availability
                    .load(blocked)
                    .await
                    .unwrap()
                    .snapshot()
                    .await
                    .unwrap()
                    .is_paused()
            );
            let state = restored.services.state_manager().load().await.unwrap();
            assert!(
                state
                    .services
                    .iter()
                    .any(|item| item.service_key == retained.service_key
                        && item.pid == retained.pid
                        && item.process_identity.is_none())
            );
            assert!(state.services.iter().any(|item| {
                item.service_key
                    .as_ref()
                    .is_some_and(|key| key.instance() == independent)
                    && item.pid == status.service_details[0].pid
            }));
            restored.shutdown().await.unwrap();
            assert!(
                unowned.0.try_wait().unwrap().is_none(),
                "daemon shutdown must also preserve unowned processes"
            );
            assert_eq!(paths[1].join("locald.toml").exists(), saved);
        }
    }

    #[tokio::test]
    async fn changed_review_cannot_save_a_different_draft() {
        let dir = tempfile::tempdir().unwrap();
        let path = project(dir.path());
        let pm = manager(dir.path(), false).await;
        start(&pm, &path).await;
        let before = pm.project_status(&path).await.unwrap();
        assert!(
            pm.save_draft(path.clone(), "a previously reviewed command")
                .await
                .is_err()
        );
        assert!(!path.join("locald.toml").exists());
        assert_eq!(
            before.service_details[0].pid,
            pm.project_status(&path).await.unwrap().service_details[0].pid
        );
        save(&pm, &path).await;
        pm.shutdown().await.unwrap();
    }
    #[tokio::test]
    async fn managed_draft_save_retains_pid_url_logs_and_policy() {
        let dir = tempfile::tempdir().unwrap();
        let path = project(dir.path());
        let pm = manager(dir.path(), false).await;
        let first = start(&pm, &path).await;
        let before = pm.project_status(&path).await.unwrap();
        assert!(before.availability.as_ref().unwrap().always_on);
        assert!(before.availability.as_ref().unwrap().demands.is_empty());
        let pid = before.service_details[0].pid;
        assert!(pid.is_some());
        let repeated = start(&pm, &path).await;
        assert_eq!(first.urls, repeated.urls);
        assert_eq!(
            pid,
            pm.project_status(&path).await.unwrap().service_details[0].pid
        );
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                if pm.logs.has_buffered_log_matching(|record| {
                    record.message.contains("draft-output-marker")
                }) {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("capture actual child output before saving");
        let logs_before = pm.logs.buffered_logs_snapshot();
        save(&pm, &path).await;
        pm.reload_config(path.clone()).await.unwrap();
        let after = pm.project_status(&path).await.unwrap();
        assert!(after.draft.is_none());
        assert_eq!(pid, after.service_details[0].pid);
        assert_eq!(before.service_details[0].url, after.service_details[0].url);
        assert_eq!(
            before.service_details[0].instance_id,
            after.service_details[0].instance_id
        );
        assert!(after.availability.unwrap().always_on);
        for (key, records) in logs_before {
            let retained = pm.logs.buffered_logs_for_key(&key).unwrap();
            assert!(retained.starts_with(&records));
        }
        pm.shutdown().await.unwrap();
    }
    #[tokio::test]
    async fn working_draft_recovers_before_and_after_saving() {
        let dir = tempfile::tempdir().unwrap();
        let path = project(dir.path());
        let pm = manager(dir.path(), false).await;
        start(&pm, &path).await;
        for saved in [false, true] {
            if saved {
                save(&pm, &path).await;
            }
            let before = pm.project_status(&path).await.unwrap();
            let instance = before.service_details[0].instance_id.unwrap();
            // Ask only this disposable child to fail. The controller retains
            // its real exit status; no lifecycle/Pause action supplies recovery.
            std::fs::write(path.join("fail-child"), "").unwrap();
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                while pm.draft_completed_outcome(instance).await.is_none() {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            pm.converge_all_project_availability().await;
            let after = pm.project_status(&path).await.unwrap();
            assert!(after.is_running, "recovery with saved={saved}");
            assert_ne!(before.service_details[0].pid, after.service_details[0].pid);
            assert_eq!(before.service_details[0].url, after.service_details[0].url);
            assert!(
                after
                    .draft
                    .as_ref()
                    .is_none_or(|draft| draft.terminal.is_none())
            );
        }
        pm.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn managed_draft_restarts_but_pause_and_save_stay_paused() {
        let dir = tempfile::tempdir().unwrap();
        let path = project(dir.path());
        let pm = manager(dir.path(), false).await;
        let first = start(&pm, &path).await;
        let instance = pm.project_status(&path).await.unwrap().service_details[0]
            .instance_id
            .unwrap();
        let state = pm
            .availability
            .load(instance)
            .await
            .unwrap()
            .snapshot()
            .await
            .unwrap();
        assert!(
            state.desired_up_at(std::time::SystemTime::now() + std::time::Duration::from_hours(24))
        );
        pm.shutdown().await.unwrap();
        let resumed = manager(dir.path(), true).await;
        resumed.restore_policy_owned_projects().await;
        assert!(resumed.project_status(&path).await.unwrap().is_running);
        assert_eq!(
            first.urls,
            resumed.ensure_project_result(instance).await.unwrap().urls
        );
        resumed.project_pause_availability(&path).await.unwrap();
        resumed.shutdown().await.unwrap();
        let paused = manager(dir.path(), true).await;
        paused.restore_policy_owned_projects().await;
        let status = paused.project_status(&path).await.unwrap();
        assert!(!status.is_running);
        assert!(status.availability.unwrap().paused);
        save(&paused, &path).await;
        assert!(!paused.project_status(&path).await.unwrap().is_running);
        assert!(
            paused
                .project_status(&path)
                .await
                .unwrap()
                .availability
                .unwrap()
                .paused
        );
        paused.shutdown().await.unwrap();
    }
    #[tokio::test]
    async fn managed_draft_rejects_other_commands_and_discard_preserves_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = project(dir.path());
        let pm = manager(dir.path(), false).await;
        start(&pm, &path).await;
        let before = pm.project_status(&path).await.unwrap();
        assert!(
            pm.try_project(
                path.clone(),
                "echo other".into(),
                "web".into(),
                "/usr/bin:/bin".into()
            )
            .await
            .is_err()
        );
        assert_eq!(
            before.service_details[0].pid,
            pm.project_status(&path).await.unwrap().service_details[0].pid
        );
        pm.discard_draft(path.clone()).await.unwrap();
        assert!(path.join("server.py").is_file());
        assert!(!path.join("locald.toml").exists());
        assert!(pm.drafts.read(&path).await.unwrap().is_none());
        assert!(!pm.project_status(&path).await.unwrap().is_running);
        pm.shutdown().await.unwrap();
    }
    #[tokio::test]
    async fn managed_draft_failure_is_retained_without_repeated_execution() {
        let dir = tempfile::tempdir().unwrap();
        let path = project(dir.path());
        let pm = manager(dir.path(), false).await;
        let result = pm
            .try_project(
                path.clone(),
                "echo attempted >> attempts; exit 1".into(),
                "web".into(),
                "/usr/bin:/bin".into(),
            )
            .await;
        assert!(result.is_err());
        assert!(
            pm.drafts
                .read(&path)
                .await
                .unwrap()
                .unwrap()
                .terminal
                .is_some()
        );
        let attempts = std::fs::read_to_string(path.join("attempts")).unwrap();
        pm.converge_all_project_availability().await;
        assert_eq!(
            attempts,
            std::fs::read_to_string(path.join("attempts")).unwrap()
        );
        pm.shutdown().await.unwrap();
        let reopened = manager(dir.path(), true).await;
        reopened.restore_policy_owned_projects().await;
        assert_eq!(
            attempts,
            std::fs::read_to_string(path.join("attempts")).unwrap()
        );
        save(&reopened, &path).await;
        assert!(!reopened.project_status(&path).await.unwrap().is_running);
        reopened.shutdown().await.unwrap();
    }
    #[tokio::test]
    async fn explicit_retry_stays_bounded_until_ready_before_and_after_saving() {
        for saved in [false, true] {
            for exit_code in [0, 1] {
                let dir = tempfile::tempdir().unwrap();
                let path = project(dir.path());
                let pm = manager(dir.path(), false).await;
                let command = format!(
                    "echo attempted >> attempts; if [ ! -e repaired ]; then exit {exit_code}; fi; exec /usr/bin/python3 -u server.py"
                );
                assert!(
                    pm.try_project(path.clone(), command, "web".into(), "/usr/bin:/bin".into())
                        .await
                        .is_err()
                );
                if saved {
                    save(&pm, &path).await;
                }
                // Resume grants one new attempt. Saving must not turn another
                // failed/finished attempt into a recurring job.
                assert!(
                    pm.ensure_project(path.clone(), locald_core::DemandKey::explicit_resume())
                        .await
                        .is_err()
                );
                let attempts = std::fs::read_to_string(path.join("attempts")).unwrap();
                assert_eq!(attempts, "attempted\nattempted\n");
                pm.converge_all_project_availability().await;
                assert_eq!(
                    std::fs::read_to_string(path.join("attempts")).unwrap(),
                    attempts,
                    "passive retry with saved={saved}, exit={exit_code}"
                );
                pm.shutdown().await.unwrap();
                let reopened = manager(dir.path(), true).await;
                reopened.restore_policy_owned_projects().await;
                assert_eq!(
                    std::fs::read_to_string(path.join("attempts")).unwrap(),
                    attempts,
                    "restart with saved={saved}, exit={exit_code}"
                );
                std::fs::write(path.join("repaired"), "").unwrap();
                reopened
                    .ensure_project(path.clone(), locald_core::DemandKey::explicit_resume())
                    .await
                    .unwrap();
                let before = reopened.project_status(&path).await.unwrap();
                assert!(before.is_running);
                let instance = before.service_details[0].instance_id.unwrap();
                std::fs::write(path.join("fail-child"), "").unwrap();
                tokio::time::timeout(std::time::Duration::from_secs(5), async {
                    while reopened.draft_completed_outcome(instance).await.is_none() {
                        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                    }
                })
                .await
                .unwrap();
                reopened.converge_all_project_availability().await;
                let after = reopened.project_status(&path).await.unwrap();
                assert!(after.is_running, "recovery after repair with saved={saved}");
                assert_ne!(before.service_details[0].pid, after.service_details[0].pid);
                assert_eq!(before.service_details[0].url, after.service_details[0].url);
                assert_eq!(
                    std::fs::read_to_string(path.join("attempts")).unwrap(),
                    "attempted\nattempted\nattempted\nattempted\n"
                );
                reopened.shutdown().await.unwrap();
            }
        }
    }
    #[tokio::test]
    async fn draft_domain_collision_retains_diagnostics_without_disturbing_owner() {
        let dir = tempfile::tempdir().unwrap();
        let first = project(dir.path());
        let pm = manager(dir.path(), false).await;
        start(&pm, &first).await;
        let pid = pm.project_status(&first).await.unwrap().service_details[0].pid;
        let sibling = dir.path().join("sibling");
        std::fs::create_dir(&sibling).unwrap();
        let second = project(&sibling);
        assert!(
            pm.try_project(
                second.clone(),
                "/usr/bin/python3 -u server.py".into(),
                "web".into(),
                "/usr/bin:/bin".into()
            )
            .await
            .is_err()
        );
        let projects = pm.project_list(None).await.unwrap();
        let refused = projects
            .iter()
            .find(|entry| entry.project_path == second)
            .expect("failed draft remains inspectable");
        assert!(refused.draft.as_ref().unwrap().terminal.is_some());
        assert_eq!(
            pid,
            pm.project_status(&first).await.unwrap().service_details[0].pid
        );
        pm.discard_draft(second).await.unwrap();
        assert!(pm.project_status(&first).await.unwrap().is_running);
        pm.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn damaged_draft_keeps_other_projects_visible() {
        let dir = tempfile::tempdir().unwrap();
        let path = project(dir.path());
        let pm = manager(dir.path(), false).await;
        start(&pm, &path).await;
        let sibling = dir.path().join("sibling");
        std::fs::create_dir(&sibling).unwrap();
        let other = project(&sibling);
        // A different name avoids an intentionally conflicting semantic domain.
        let renamed = sibling.join("other");
        std::fs::rename(&other, &renamed).unwrap();
        let renamed = renamed.canonicalize().unwrap();
        start(&pm, &renamed).await;
        let drafts = dir.path().join("availability/drafts");
        for entry in std::fs::read_dir(&drafts).unwrap() {
            let file = entry.unwrap().path();
            let record: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
            if record["path"] == path.to_string_lossy().as_ref() {
                std::fs::write(file, "damaged record").unwrap();
            }
        }
        let projects = pm.project_list(None).await.unwrap();
        assert_eq!(projects.len(), 2);
        let damaged = projects
            .iter()
            .find(|entry| entry.project_path == path)
            .unwrap();
        assert!(
            damaged
                .availability
                .as_ref()
                .unwrap()
                .last_error
                .as_ref()
                .unwrap()
                .contains("Cannot read")
        );
        assert!(
            projects
                .iter()
                .find(|entry| entry.project_path == renamed)
                .unwrap()
                .is_running
        );
        pm.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn managed_draft_successful_finite_command_finishes_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = project(dir.path());
        let pm = manager(dir.path(), false).await;
        let result = pm
            .try_project(
                path.clone(),
                "echo once >> attempts; exit 0".into(),
                "web".into(),
                "/usr/bin:/bin".into(),
            )
            .await;
        assert!(result.is_err());
        let status = pm.project_status(&path).await.unwrap();
        let terminal = status.draft.unwrap().terminal.unwrap();
        assert!(
            terminal.starts_with("Finished."),
            "terminal: {terminal}; start result: {result:?}"
        );
        assert!(status.availability.unwrap().next_transition_at.is_none());
        pm.shutdown().await.unwrap();
        let reopened = manager(dir.path(), true).await;
        reopened.restore_policy_owned_projects().await;
        assert_eq!(
            std::fs::read_to_string(path.join("attempts")).unwrap(),
            "once\n"
        );
        save(&reopened, &path).await;
        assert!(!reopened.project_status(&path).await.unwrap().is_running);
        reopened.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn managed_draft_concurrent_try_has_one_service_and_does_not_claim_other_projects() {
        let dir = tempfile::tempdir().unwrap();
        let path = project(dir.path());
        let pm = manager(dir.path(), false).await;
        let (first, second) = tokio::join!(start(&pm, &path), start(&pm, &path));
        assert_eq!(first.urls, second.urls);
        assert_eq!(
            pm.project_status(&path)
                .await
                .unwrap()
                .service_details
                .len(),
            1
        );
        let other = dir.path().join("configured");
        std::fs::create_dir(&other).unwrap();
        let text = "[project]\nname = \"configured\"\n";
        std::fs::write(other.join("locald.toml"), text).unwrap();
        assert!(
            pm.try_project(
                other.clone(),
                "echo no".into(),
                "web".into(),
                "/usr/bin:/bin".into()
            )
            .await
            .is_err()
        );
        assert_eq!(
            std::fs::read_to_string(other.join("locald.toml")).unwrap(),
            text
        );
        assert!(
            pm.drafts
                .read(&other.canonicalize().unwrap())
                .await
                .unwrap()
                .is_none()
        );
        assert!(pm.project_status(&path).await.unwrap().is_running);
        pm.shutdown().await.unwrap();
    }
}
