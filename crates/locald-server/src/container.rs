use anyhow::Result;
#[cfg(feature = "experimental-containers")]
use locald_core::config::{
    CommonServiceConfig, ContainerServiceConfig, ServiceConfig, TypedServiceConfig,
};
#[cfg(feature = "experimental-containers")]
use locald_oci::oci_layout::{get_image_config, pull_image_to_layout, unpack_image_from_layout};
#[cfg(feature = "experimental-containers")]
use locald_oci::runtime::run;
#[cfg(feature = "experimental-containers")]
use locald_oci::runtime_spec::generate_from_service;
#[cfg(feature = "experimental-containers")]
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;
use tokio::sync::Notify;
#[cfg(feature = "experimental-containers")]
use tracing::info;

#[derive(Debug)]
pub struct ContainerManager {
    #[cfg(feature = "experimental-containers")]
    layout_dir: PathBuf,
    #[cfg(feature = "experimental-containers")]
    bundles_dir: PathBuf,
    runs: Mutex<RunState>,
    runs_changed: Notify,
}

#[derive(Debug, Default)]
struct RunState {
    closing: bool,
    active: usize,
    unconfirmed: usize,
}

#[cfg_attr(not(any(feature = "experimental-containers", test)), allow(dead_code))]
struct RunPermit<'a> {
    manager: &'a ContainerManager,
    // Preparation cannot leave a running container. Once execution begins,
    // cancellation or a runtime error cannot establish that its child exited.
    execution_unconfirmed: bool,
}

impl RunPermit<'_> {
    #[cfg_attr(not(any(feature = "experimental-containers", test)), allow(dead_code))]
    async fn execute(&mut self, execution: impl Future<Output = Result<()>>) -> Result<()> {
        self.execution_unconfirmed = true;
        execution.await?;
        self.execution_unconfirmed = false;
        Ok(())
    }
}

impl Drop for RunPermit<'_> {
    fn drop(&mut self) {
        let mut runs = self.manager.run_state();
        runs.active -= 1;
        if self.execution_unconfirmed {
            runs.unconfirmed += 1;
        }
        drop(runs);
        self.manager.runs_changed.notify_waiters();
    }
}

impl ContainerManager {
    #[must_use]
    pub fn new(data_dir: &std::path::Path) -> Self {
        #[cfg(not(feature = "experimental-containers"))]
        let _ = data_dir;
        Self {
            #[cfg(feature = "experimental-containers")]
            layout_dir: data_dir.join("oci-layout"),
            #[cfg(feature = "experimental-containers")]
            bundles_dir: data_dir.join("bundles"),
            runs: Mutex::new(RunState::default()),
            runs_changed: Notify::new(),
        }
    }

    pub fn active_count(&self) -> usize {
        let runs = self.run_state();
        runs.active + runs.unconfirmed
    }

    fn run_state(&self) -> MutexGuard<'_, RunState> {
        self.runs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    #[cfg_attr(not(any(feature = "experimental-containers", test)), allow(dead_code))]
    fn admit_run(&self) -> Result<RunPermit<'_>> {
        let mut runs = self.run_state();
        anyhow::ensure!(
            !runs.closing,
            "locald is shutting down; a new ad hoc container run cannot start"
        );
        runs.active += 1;
        Ok(RunPermit {
            manager: self,
            execution_unconfirmed: false,
        })
    }

    /// Close admission atomically against registration, including requests
    /// accepted by IPC before its listener stopped.
    pub fn begin_shutdown(&self) {
        self.run_state().closing = true;
    }

    /// Wait for admitted runs without terminating their processes. Incomplete
    /// or unconfirmed work keeps the daemon's ownership and blocks restart.
    pub async fn shutdown(&self) -> Result<()> {
        self.shutdown_with_timeout(Duration::from_secs(5)).await
    }

    async fn shutdown_with_timeout(&self, timeout: Duration) -> Result<()> {
        self.begin_shutdown();
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            // Register before reading the count so completion cannot be lost
            // between observing active work and awaiting its notification.
            let changed = self.runs_changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            let (active, unconfirmed) = {
                let runs = self.run_state();
                (runs.active, runs.unconfirmed)
            };
            anyhow::ensure!(
                unconfirmed == 0,
                "shutdown cannot confirm exit of {unconfirmed} ad hoc container run(s); retaining ownership because runtime exit verification is unavailable"
            );
            if active == 0 {
                return Ok(());
            }
            if tokio::time::timeout_at(deadline, changed).await.is_err() {
                let runs = self.run_state();
                // Completion can race the deadline. The locked observation
                // decides whether cleanup actually remains outstanding.
                anyhow::ensure!(
                    runs.active == 0 && runs.unconfirmed == 0,
                    "shutdown is waiting for {} active ad hoc container run(s), with {} unconfirmed exit(s); retaining ownership; let them finish before retrying Stop",
                    runs.active,
                    runs.unconfirmed
                );
                return Ok(());
            }
        }
    }

    #[cfg(feature = "experimental-containers")]
    pub async fn run(
        &self,
        image: &str,
        command: Option<Vec<String>>,
        _interactive: bool,
        _detached: bool,
        log_tx: Option<tokio::sync::mpsc::Sender<(String, bool)>>,
    ) -> Result<()> {
        let mut permit = self.admit_run()?;

        // 1. Pull Image
        info!("Pulling image {}...", image);
        let _digest = pull_image_to_layout(image, &self.layout_dir).await?;

        // 2. Prepare Bundle
        let container_id = uuid::Uuid::new_v4().to_string();
        let bundle_path = self.bundles_dir.join(&container_id);
        let rootfs_path = bundle_path.join("rootfs");

        info!("Unpacking image to {:?}...", rootfs_path);
        unpack_image_from_layout(image, &self.layout_dir, &rootfs_path).await?;

        // 3. Generate Spec
        info!("Generating runtime spec...");
        let image_config = get_image_config(image, &self.layout_dir).await?;
        let uid = nix::unistd::Uid::current().as_raw();
        let gid = nix::unistd::Gid::current().as_raw();

        let service_config =
            ServiceConfig::Typed(TypedServiceConfig::Container(ContainerServiceConfig {
                common: CommonServiceConfig::default(),
                image: image.to_string(),
                command: command.map(|c| c.join(" ")),
                container_port: None,
                workdir: None,
            }));

        #[cfg(target_os = "linux")]
        let cgroup_path =
            locald_utils::cgroup::maybe_cgroup_path_for_leaf(&format!("adhoc-{container_id}"));
        #[cfg(not(target_os = "linux"))]
        let cgroup_path: Option<String> = None;

        let spec = generate_from_service(
            &service_config,
            &image_config,
            &rootfs_path,
            uid,
            gid,
            0, // container uid (root)
            0, // container gid (root)
            cgroup_path.as_deref(),
        )?;

        let config_path = bundle_path.join("config.json");
        let config_file = std::fs::File::create(&config_path)?;
        serde_json::to_writer(config_file, &spec)?;

        // 4. Run
        info!("Running container {}...", container_id);
        // For now, we run in foreground (blocking).
        // TODO: Handle detached/interactive
        permit
            .execute(run(&bundle_path, &container_id, log_tx))
            .await?;

        // 5. Cleanup
        info!("Cleaning up container {}...", container_id);
        if let Err(e) = std::fs::remove_dir_all(&bundle_path) {
            tracing::warn!("Failed to cleanup bundle: {e}. Attempting privileged cleanup...");
            // We need to use ShimRuntime here, but it's in locald-builder.
            // locald-server depends on locald-builder.
            // However, this function is not async, but ShimRuntime::cleanup_path is async.
            // We are in an async context (run is async), so we can await.
            // Wait, run is async.

            locald_builder::ShimRuntime::cleanup_path(&bundle_path).await?;
        }

        Ok(())
    }

    #[cfg(not(feature = "experimental-containers"))]
    pub fn run(
        &self,
        _image: &str,
        _command: Option<Vec<String>>,
        _interactive: bool,
        _detached: bool,
        _log_tx: Option<tokio::sync::mpsc::Sender<(String, bool)>>,
    ) -> std::future::Ready<Result<()>> {
        std::future::ready(Err(anyhow::anyhow!(
            "ad hoc container execution requires a build with the `experimental-containers` feature enabled"
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[tokio::test]
    async fn shutdown_closes_admission_and_waits_for_an_already_admitted_run() {
        let dir = tempfile::tempdir().unwrap();
        let manager = Arc::new(ContainerManager::new(dir.path()));
        let running = manager.admit_run().unwrap();
        let shutdown = tokio::spawn({
            let manager = manager.clone();
            async move { manager.shutdown().await }
        });
        tokio::time::timeout(Duration::from_secs(1), async {
            while !manager.run_state().closing {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("shutdown closes admission");
        assert!(
            manager.admit_run().is_err(),
            "late IPC work must be rejected"
        );
        assert_eq!(manager.active_count(), 1);
        assert!(!shutdown.is_finished());
        drop(running);
        tokio::time::timeout(Duration::from_secs(1), shutdown)
            .await
            .expect("completion wakes shutdown")
            .expect("shutdown task completes")
            .expect("admitted run is drained");
        assert_eq!(manager.active_count(), 0);
        assert!(
            manager.admit_run().is_err(),
            "shutdown never reopens admission"
        );
    }

    #[tokio::test]
    async fn shutdown_timeout_retains_active_work_for_an_explicit_retry() {
        let dir = tempfile::tempdir().unwrap();
        let manager = ContainerManager::new(dir.path());
        let running = manager.admit_run().unwrap();
        let error = manager
            .shutdown_with_timeout(Duration::from_millis(1))
            .await
            .expect_err("running work cannot count as drained");
        assert!(error.to_string().contains("1 active ad hoc container"));
        assert_eq!(manager.active_count(), 1);
        drop(running);
        manager
            .shutdown()
            .await
            .expect("later Stop confirms completion");
        assert_eq!(manager.active_count(), 0);
    }

    #[tokio::test]
    async fn cancelled_execution_keeps_shutdown_fenced() {
        let dir = tempfile::tempdir().unwrap();
        let manager = Arc::new(ContainerManager::new(dir.path()));
        let (entered, started) = tokio::sync::oneshot::channel();
        let run = tokio::spawn({
            let manager = manager.clone();
            async move {
                let mut permit = manager.admit_run().unwrap();
                permit
                    .execute(async {
                        entered.send(()).unwrap();
                        std::future::pending::<Result<()>>().await
                    })
                    .await
            }
        });
        tokio::time::timeout(Duration::from_secs(1), started)
            .await
            .expect("execution begins")
            .expect("execution signals entry");
        run.abort();
        assert!(run.await.unwrap_err().is_cancelled());
        assert_eq!(manager.active_count(), 1);
        let error = manager
            .shutdown()
            .await
            .expect_err("lost runtime wait is not exit proof");
        assert!(error.to_string().contains("cannot confirm exit of 1"));
        assert_eq!(manager.active_count(), 1);
        assert!(manager.admit_run().is_err());
    }

    #[tokio::test]
    async fn confirmed_execution_and_preparation_failure_release_their_admissions() {
        let dir = tempfile::tempdir().unwrap();
        let manager = ContainerManager::new(dir.path());
        let preparation = manager.admit_run().unwrap();
        drop(preparation);
        assert_eq!(manager.active_count(), 0);
        let mut execution = manager.admit_run().unwrap();
        execution.execute(async { Ok(()) }).await.unwrap();
        drop(execution);
        manager.shutdown().await.expect("confirmed exit is drained");
        assert_eq!(manager.active_count(), 0);
    }

    #[tokio::test]
    async fn runtime_error_does_not_claim_that_a_container_exited() {
        let dir = tempfile::tempdir().unwrap();
        let manager = ContainerManager::new(dir.path());
        let mut permit = manager.admit_run().unwrap();
        let error = permit
            .execute(async { anyhow::bail!("injected runtime wait failure") })
            .await
            .expect_err("runtime error surfaces");
        assert!(error.to_string().contains("injected runtime wait failure"));
        drop(permit);
        assert_eq!(manager.active_count(), 1);
        assert!(manager.shutdown().await.is_err());
    }

    #[cfg(not(feature = "experimental-containers"))]
    #[tokio::test]
    async fn stable_build_rejects_ad_hoc_container_runs() {
        let dir = tempfile::tempdir().unwrap();
        let manager = ContainerManager::new(dir.path());
        let error = manager
            .run("alpine:latest", None, false, false, None)
            .await
            .expect_err("stable build must quarantine ad hoc container runs");
        assert!(error.to_string().contains("experimental-containers"));
    }
}
