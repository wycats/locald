use anyhow::{Context, Result};
use async_trait::async_trait;
use futures::stream::BoxStream;
use locald_core::config::{ServiceConfig, SiteServiceConfig, TypedServiceConfig};
use locald_core::ipc::{LogEntry, LogStream, ServiceMetrics};
use locald_core::service::{
    RuntimeState, ServiceCommand, ServiceContext, ServiceController, ServiceFactory,
};
use locald_core::state::{HealthStatus, ServiceState};
use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::process::Command;
use tokio::sync::{Mutex, broadcast, watch};
use tracing::{error, info, warn};

use crate::static_server;

#[derive(Debug)]
pub struct SiteService {
    name: String,
    config: SiteServiceConfig,
    project_root: PathBuf,
    port: Option<u16>,
    env: HashMap<String, String>,
    server_handle: Option<tokio::task::JoinHandle<()>>,
    watcher_handle: Option<tokio::task::JoinHandle<()>>,
    initial_build_handle: Option<tokio::task::JoinHandle<()>>,
    stop_requested: watch::Sender<bool>,
    builds_awaiting_exit: Arc<AtomicUsize>,
    log_sender: broadcast::Sender<LogEntry>,
    shared: Arc<Mutex<SharedState>>,
}

#[derive(Debug)]
struct SharedState {
    status: ServiceState,
    health_status: HealthStatus,
}

impl SiteService {
    async fn join_task(
        task: &mut Option<tokio::task::JoinHandle<()>>,
        name: &str,
        timeout: std::time::Duration,
    ) -> Result<()> {
        let Some(handle) = task.as_mut() else {
            return Ok(());
        };
        let result = tokio::time::timeout(timeout, handle)
            .await
            .with_context(|| format!("site {name} task did not stop; ownership retained"))?;
        *task = None;
        match result {
            Ok(()) => Ok(()),
            Err(error) if error.is_cancelled() => Ok(()),
            Err(error) => {
                Err(error).with_context(|| format!("site {name} task failed during stop"))
            }
        }
    }

    async fn stop_with_timeout(&mut self, timeout: std::time::Duration) -> Result<()> {
        // The watcher exits cooperatively after its current build. Aborting a
        // task waiting on a child would discard the only exit confirmation.
        self.stop_requested.send_replace(true);
        if let Some(handle) = &self.server_handle {
            handle.abort();
        }
        let (server, watcher, build) = tokio::join!(
            Self::join_task(&mut self.server_handle, "server", timeout),
            Self::join_task(&mut self.watcher_handle, "watcher", timeout),
            Self::join_task(&mut self.initial_build_handle, "initial build", timeout),
        );
        let mut failures = <[_; 3]>::from((server, watcher, build))
            .into_iter()
            .filter_map(Result::err)
            .map(|error| format!("{error:#}"))
            .collect::<Vec<_>>();
        let unconfirmed = self.builds_awaiting_exit.load(Ordering::Acquire);
        if unconfirmed != 0 {
            failures.push(format!(
                "{unconfirmed} site build process exit(s) are unconfirmed; ownership retained"
            ));
        }
        anyhow::ensure!(failures.is_empty(), "{}", failures.join("; "));

        let mut state = self.shared.lock().await;
        state.status = ServiceState::Stopped;
        state.health_status = HealthStatus::Unknown;
        Ok(())
    }

    #[must_use]
    pub fn new(
        name: String,
        config: SiteServiceConfig,
        project_root: PathBuf,
        port: Option<u16>,
        env: HashMap<String, String>,
    ) -> Self {
        let (tx, _) = broadcast::channel(100);
        let (stop_requested, _) = watch::channel(false);
        Self {
            name,
            config,
            project_root,
            port,
            env,
            server_handle: None,
            watcher_handle: None,
            initial_build_handle: None,
            stop_requested,
            builds_awaiting_exit: Arc::new(AtomicUsize::new(0)),
            log_sender: tx,
            shared: Arc::new(Mutex::new(SharedState {
                status: ServiceState::Stopped,
                health_status: HealthStatus::Unknown,
            })),
        }
    }

    fn log(&self, message: String, stream: LogStream) {
        Self::log_static(&self.name, &self.log_sender, message, stream);
    }

    fn log_static(
        name: &str,
        sender: &broadcast::Sender<LogEntry>,
        message: String,
        stream: LogStream,
    ) {
        // We prefix the service name with "build:" to distinguish build logs from runtime logs
        // in the unified stream. The frontend can filter on this if needed.
        let entry = LogEntry {
            service: format!("{}:build", name),
            instance_id: None,
            service_name: None,
            service_domain: None,
            stream,
            message,
            timestamp: chrono::Utc::now().timestamp_millis(),
        };
        let _ = sender.send(entry);
    }

    async fn run_build_static(
        name: &str,
        config: &SiteServiceConfig,
        project_root: &PathBuf,
        env: &HashMap<String, String>,
        log_sender: &broadcast::Sender<LogEntry>,
        builds_awaiting_exit: &AtomicUsize,
    ) -> Result<()> {
        if config.build.is_empty() {
            return Ok(());
        }

        Self::log_static(
            name,
            log_sender,
            format!("Running build: {}", config.build),
            LogStream::Stdout,
        );

        let parts: Vec<&str> = config.build.split_whitespace().collect();
        if parts.is_empty() {
            return Ok(());
        }

        let mut cmd = Command::new(parts[0]);
        cmd.args(&parts[1..])
            .current_dir(project_root)
            .envs(env)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let spawn_permit = locald_utils::process_spawn::ProcessSpawnBarrier::global().enter_spawn();
        let child = cmd.spawn().context("Failed to run build command")?;
        // Decrement only after wait confirms exit. A wait error or unexpected
        // task cancellation must keep shutdown fenced even if its handle ends.
        builds_awaiting_exit.fetch_add(1, Ordering::AcqRel);
        drop(spawn_permit);
        let output = child
            .wait_with_output()
            .await
            .context("Failed to wait for build command")?;
        builds_awaiting_exit.fetch_sub(1, Ordering::AcqRel);

        if !output.stdout.is_empty() {
            let stdout = String::from_utf8_lossy(&output.stdout);
            for line in stdout.lines() {
                Self::log_static(name, log_sender, line.to_string(), LogStream::Stdout);
            }
        }

        if !output.stderr.is_empty() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            for line in stderr.lines() {
                Self::log_static(
                    name,
                    log_sender,
                    format!("ERR: {}", line),
                    LogStream::Stderr,
                );
            }
        }

        if output.status.success() {
            Self::log_static(
                name,
                log_sender,
                "Build succeeded".to_string(),
                LogStream::Stdout,
            );
        } else {
            Self::log_static(
                name,
                log_sender,
                "Build failed".to_string(),
                LogStream::Stderr,
            );
            warn!("Build failed for {}", name);
        }

        Ok(())
    }

    fn start_watcher(&mut self) -> Result<()> {
        use notify::{RecursiveMode, Watcher};
        use std::time::Duration;

        let (tx, mut rx) = tokio::sync::mpsc::channel(100);
        let mut watcher =
            notify::recommended_watcher(move |res: Result<notify::Event, notify::Error>| {
                let _ = tx.blocking_send(res);
            })?;

        watcher.watch(&self.project_root, RecursiveMode::Recursive)?;

        self.log(
            format!("Watching {}", self.project_root.display()),
            LogStream::Stdout,
        );

        let name = self.name.clone();
        let config = self.config.clone();
        let project_root = self.project_root.clone();
        let env = self.env.clone();
        let log_sender = self.log_sender.clone();
        let builds_awaiting_exit = self.builds_awaiting_exit.clone();
        let mut stop_requested = self.stop_requested.subscribe();

        let handle = tokio::spawn(async move {
            let _watcher = watcher; // Keep watcher alive
            let mut debounce_timer: Option<std::pin::Pin<Box<tokio::time::Sleep>>> = None;
            let debounce_duration = Duration::from_millis(500);

            loop {
                if *stop_requested.borrow() {
                    break;
                }
                tokio::select! {
                    biased;
                    _ = stop_requested.changed() => break,
                    Some(res) = rx.recv() => {
                        match res {
                            Ok(event) => {
                                if event.kind.is_modify() || event.kind.is_create() || event.kind.is_remove() {
                                    // Ignore .git, target, node_modules
                                    let ignore = event.paths.iter().any(|p| {
                                        let s = p.to_string_lossy();
                                        s.contains("/.git/") || s.contains("/target/") || s.contains("/node_modules/")
                                    });

                                    if !ignore {
                                        // Reset timer
                                        debounce_timer = Some(Box::pin(tokio::time::sleep(debounce_duration)));
                                    }
                                }
                            }
                            Err(e) => {
                                error!("Watch error: {}", e);
                            }
                        }
                    }
                    _ = async {
                        if let Some(timer) = debounce_timer.as_mut() {
                            timer.await;
                            true
                        } else {
                            std::future::pending().await
                        }
                    } => {
                        debounce_timer = None;
                        let _ = Self::run_build_static(
                            &name,
                            &config,
                            &project_root,
                            &env,
                            &log_sender,
                            &builds_awaiting_exit,
                        )
                        .await;
                    }
                }
            }
        });

        self.watcher_handle = Some(handle);
        Ok(())
    }
}

#[async_trait]
impl ServiceController for SiteService {
    fn id(&self) -> &str {
        &self.name
    }

    #[allow(clippy::unused_async)]
    async fn prepare(&mut self) -> Result<()> {
        let mut state = self.shared.lock().await;
        state.health_status = HealthStatus::Starting;
        state.status = ServiceState::Building;
        Ok(())
    }

    async fn start(&mut self) -> Result<()> {
        info!("Starting site service: {}", self.name);
        anyhow::ensure!(
            self.server_handle.is_none()
                && self.watcher_handle.is_none()
                && self.initial_build_handle.is_none()
                && self.builds_awaiting_exit.load(Ordering::Acquire) == 0,
            "site {} still owns work from its previous start; finish stopping it first",
            self.name
        );
        self.stop_requested.send_replace(false);

        // 1. Start the static server
        let path = self.project_root.join(&self.config.path);
        let port = self.port.unwrap_or(8080);
        let log_sender = self.log_sender.clone();

        let server_handle = tokio::spawn(async move {
            if let Err(e) =
                static_server::run_static_server(port, "127.0.0.1", path, log_sender).await
            {
                error!("Static server failed: {}", e);
            }
        });

        self.server_handle = Some(server_handle);

        // 2. Start watcher
        self.start_watcher()?;

        // 3. Trigger initial build in background
        let name = self.name.clone();
        let config = self.config.clone();
        let project_root = self.project_root.clone();
        let env = self.env.clone();
        let log_sender = self.log_sender.clone();
        let shared = self.shared.clone();
        let builds_awaiting_exit = self.builds_awaiting_exit.clone();

        self.initial_build_handle = Some(tokio::spawn(async move {
            let result = Self::run_build_static(
                &name,
                &config,
                &project_root,
                &env,
                &log_sender,
                &builds_awaiting_exit,
            )
            .await;

            let mut state = shared.lock().await;
            if result.is_ok() {
                state.status = ServiceState::Running;
                state.health_status = HealthStatus::Healthy;
            } else {
                state.health_status = HealthStatus::Unhealthy;
                // We keep it "Building" or "Running" so logs can be seen?
                // If we set it to Stopped, it might disappear or show as stopped.
                // Let's set it to Running but Unhealthy so user can see logs.
                state.status = ServiceState::Running;
            }
        }));

        self.log(
            format!("Serving {} on port {}", self.config.path, port),
            LogStream::Stdout,
        );

        Ok(())
    }

    async fn stop(&mut self) -> Result<()> {
        info!("Stopping site service: {}", self.name);
        self.stop_with_timeout(std::time::Duration::from_secs(5))
            .await
    }

    async fn read_state(&self) -> RuntimeState {
        let state = self.shared.lock().await;
        RuntimeState {
            pid: None, // No single PID for this service
            port: self.port,
            status: state.status,
            health_status: state.health_status,
        }
    }

    async fn logs(&self) -> BoxStream<'static, LogEntry> {
        let mut rx = self.log_sender.subscribe();
        Box::pin(async_stream::stream! {
            while let Ok(entry) = rx.recv().await {
                yield entry;
            }
        })
    }

    fn get_metadata(&self, key: &str) -> Option<String> {
        match key {
            "port" => self.port.map(|p| p.to_string()),
            _ => None,
        }
    }

    async fn execute_command(&mut self, _cmd: ServiceCommand) -> Result<()> {
        // TODO: Implement rebuild command
        Ok(())
    }

    fn snapshot(&self) -> serde_json::Value {
        serde_json::json!({})
    }

    #[allow(clippy::unused_async)]
    async fn restore(&mut self, _state: serde_json::Value) -> Result<()> {
        Ok(())
    }

    #[allow(clippy::unused_async)]
    async fn metrics(&self) -> Result<Option<ServiceMetrics>> {
        Ok(None)
    }
}

#[derive(Debug, Clone, Copy)]
pub struct SiteFactory;

impl ServiceFactory for SiteFactory {
    fn can_handle(&self, config: &ServiceConfig) -> bool {
        matches!(config, ServiceConfig::Typed(TypedServiceConfig::Site(_)))
    }

    #[allow(clippy::panic)]
    fn create(
        &self,
        name: String,
        config: &ServiceConfig,
        ctx: &ServiceContext,
    ) -> Arc<Mutex<dyn ServiceController>> {
        let site_config = match config {
            ServiceConfig::Typed(TypedServiceConfig::Site(c)) => c.clone(),
            ServiceConfig::Typed(_) | ServiceConfig::Legacy(_) => {
                panic!("Invalid config type for SiteFactory")
            }
        };

        Arc::new(Mutex::new(SiteService::new(
            name,
            site_config,
            ctx.project_root.clone(),
            ctx.bindings.primary_port(),
            ctx.env.clone(),
        )))
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use tempfile::tempdir;

    #[tokio::test]
    async fn stop_waits_for_all_owned_tasks_to_release_their_resources() {
        struct Released(Arc<std::sync::atomic::AtomicUsize>);
        impl Drop for Released {
            fn drop(&mut self) {
                self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        }
        let released = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut service = SiteService::new(
            "stop-tasks".to_owned(),
            SiteServiceConfig::default(),
            PathBuf::from("unused-by-stop-test"),
            None,
            HashMap::new(),
        );
        for task in [
            &mut service.server_handle,
            &mut service.watcher_handle,
            &mut service.initial_build_handle,
        ] {
            let owned = Released(released.clone());
            let mut stop_requested = service.stop_requested.subscribe();
            *task = Some(tokio::spawn(async move {
                let _owned = owned;
                let _ = stop_requested.changed().await;
            }));
        }
        service.stop().await.expect("stop every task");
        assert_eq!(released.load(std::sync::atomic::Ordering::SeqCst), 3);
        assert!(service.server_handle.is_none());
        assert!(service.watcher_handle.is_none());
        assert!(service.initial_build_handle.is_none());
    }

    #[tokio::test]
    async fn stop_reports_a_failed_owned_task() {
        let mut task = Some(tokio::spawn(async { panic!("injected site task failure") }));
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while !task.as_ref().expect("owned task").is_finished() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("fixture task finishes");
        let error = SiteService::join_task(&mut task, "fixture", std::time::Duration::from_secs(1))
            .await
            .expect_err("task failure must not be reported as clean shutdown");
        assert!(error.to_string().contains("task failed during stop"));
        assert!(task.is_none(), "the terminated task has been joined");
    }

    #[tokio::test]
    async fn stop_retains_an_active_build_until_its_child_finishes() {
        let dir = tempdir().expect("create retained-build directory");
        let tool = dir.path().join("build-fixture");
        std::fs::write(
            &tool,
            "#!/bin/sh\n: > started\ni=0\nwhile [ ! -f release ] && [ \"$i\" -lt 500 ]; do\n  /bin/sleep 0.02\n  i=$((i + 1))\ndone\n: > finished\n",
        )
        .expect("write bounded build fixture");
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755))
            .expect("make build fixture executable");
        let mut service = SiteService::new(
            "retained-build".to_owned(),
            SiteServiceConfig {
                build: "./build-fixture".to_owned(),
                ..Default::default()
            },
            dir.path().to_path_buf(),
            None,
            HashMap::new(),
        );
        let config = service.config.clone();
        let project_root = service.project_root.clone();
        let logs = service.log_sender.clone();
        let pending = service.builds_awaiting_exit.clone();
        service.initial_build_handle = Some(tokio::spawn(async move {
            SiteService::run_build_static(
                "retained-build",
                &config,
                &project_root,
                &HashMap::new(),
                &logs,
                &pending,
            )
            .await
            .expect("fixture build finishes");
        }));
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while !dir.path().join("started").exists() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("build starts");

        let error = service
            .stop_with_timeout(std::time::Duration::from_millis(10))
            .await
            .expect_err("an active build prevents successful stop");
        assert!(format!("{error:#}").contains("initial build task did not stop"));
        assert!(service.initial_build_handle.is_some());
        assert_eq!(service.builds_awaiting_exit.load(Ordering::Acquire), 1);
        assert!(!dir.path().join("finished").exists());

        std::fs::write(dir.path().join("release"), "").expect("release fixture build");
        service.stop().await.expect("retry confirms build exit");
        assert!(dir.path().join("finished").exists());
        assert!(service.initial_build_handle.is_none());
        assert_eq!(service.builds_awaiting_exit.load(Ordering::Acquire), 0);
    }

    #[tokio::test]
    async fn stop_rejects_unconfirmed_child_exit_even_after_tasks_end() {
        let mut service = SiteService::new(
            "unconfirmed-build".to_owned(),
            SiteServiceConfig::default(),
            PathBuf::from("unused-by-stop-test"),
            None,
            HashMap::new(),
        );
        service.builds_awaiting_exit.store(1, Ordering::Release);
        let error = service
            .stop()
            .await
            .expect_err("lost wait confirmation fences shutdown");
        assert!(
            error
                .to_string()
                .contains("build process exit(s) are unconfirmed")
        );
        assert_eq!(service.builds_awaiting_exit.load(Ordering::Acquire), 1);
    }

    #[tokio::test]
    async fn site_build_resolves_commands_from_service_context_path() {
        let dir = tempdir().expect("create site PATH test directory");
        let bin = dir.path().join("toolchain-bin");
        std::fs::create_dir(&bin).expect("create injected PATH directory");
        let tool = bin.join("site-build-tool");
        std::fs::write(&tool, "#!/bin/sh\necho site-path-ok\n").expect("write site build tool");
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755))
            .expect("make site build tool executable");

        let config = SiteServiceConfig {
            build: "site-build-tool".to_owned(),
            ..Default::default()
        };
        let (logs, mut receiver) = broadcast::channel(10);
        SiteService::run_build_static(
            "docs",
            &config,
            &dir.path().to_path_buf(),
            &HashMap::from([("PATH".to_owned(), bin.display().to_string())]),
            &logs,
            &AtomicUsize::new(0),
        )
        .await
        .expect("run site build through injected PATH");

        let messages = std::iter::from_fn(|| receiver.try_recv().ok())
            .map(|entry| entry.message)
            .collect::<Vec<_>>();
        assert!(messages.iter().any(|message| message == "site-path-ok"));
    }
}
