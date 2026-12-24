#[cfg(target_os = "macos")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    macos::run()
}

#[cfg(not(target_os = "macos"))]
fn main() {
    println!("locald-agent is macOS-only");
}

#[cfg(target_os = "macos")]
mod macos {
    use locald_core::state::ServiceState;
    use locald_core::{IpcRequest, IpcResponse, ipc::ServiceType};
    use muda::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
    use objc2_app_kit::{NSApplication, NSApplicationActivationPolicy};
    use objc2_foundation::MainThreadMarker;
    use std::cell::RefCell;
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;
    use tray_icon::{Icon, TrayIconBuilder};

    const DASHBOARD_URL: &str = "https://locald.localhost";
    const LOCALD_DAEMON_PATH_ENV: &str = "LOCALD_DAEMON_PATH";

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum DaemonStatus {
        Checking,
        NotRunning,
        Starting(String),
        Unresponsive(String),
        Running {
            total: usize,
            running: usize,
            published: usize,
        },
    }

    impl DaemonStatus {
        fn label(&self) -> String {
            match self {
                DaemonStatus::Checking => "Status: checking...".to_string(),
                DaemonStatus::NotRunning => "Status: not running".to_string(),
                DaemonStatus::Starting(stage) => format!("Status: starting — {stage}"),
                DaemonStatus::Unresponsive(detail) => format!("Status: not responding — {detail}"),
                DaemonStatus::Running {
                    total,
                    running,
                    published,
                } => {
                    if *total == 0 && *published == 0 {
                        "Status: running (no services)".to_string()
                    } else if *total == 0 {
                        format!("Status: running ({published} published)")
                    } else if *published == 0 {
                        format!("Status: {running}/{total} managed running")
                    } else {
                        format!("Status: {running}/{total} managed running, {published} published")
                    }
                }
            }
        }

        fn can_restart_managed_services(&self) -> bool {
            matches!(self, Self::Running { total, .. } if *total > 0)
        }
    }

    /// Health checks that run without root — detect problems the agent can surface.
    #[derive(Debug, Clone, PartialEq, Eq)]
    struct HealthStatus {
        helper_installed: bool,
        port_80_reachable: bool,
        ca_trusted: bool,
    }

    impl HealthStatus {
        fn is_healthy(&self) -> bool {
            self.helper_installed && self.port_80_reachable && self.ca_trusted
        }

        fn warning_label(&self) -> Option<String> {
            let mut problems = Vec::new();
            if !self.helper_installed {
                problems.push("privileged helper not installed");
            } else if !self.port_80_reachable {
                problems.push("port 80 not reachable");
            }
            if !self.ca_trusted {
                problems.push("HTTPS not trusted");
            }
            if problems.is_empty() {
                None
            } else {
                Some(format!("⚠ {}", problems.join(", ")))
            }
        }
    }

    /// Combined update from the polling thread.
    #[derive(Debug, Clone, PartialEq, Eq)]
    struct PollUpdate {
        daemon: DaemonStatus,
        health: HealthStatus,
    }

    pub fn run() -> Result<(), Box<dyn std::error::Error>> {
        // Initialize NSApplication — required for AppKit event dispatch (menu clicks, etc).
        let mtm = MainThreadMarker::new().expect("locald-agent must run on the main thread");
        let app = NSApplication::sharedApplication(mtm);
        // Accessory = no Dock icon, no app menu, just the menu bar item.
        app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);

        let icon = build_icon()?;

        let menu = Menu::new();
        let status_item = MenuItem::new("Status: checking...", false, None);
        menu.append(&status_item)?;

        // Health warning — hidden when everything is healthy.
        let health_item = MenuItem::new("", false, None);
        menu.append(&health_item)?;

        menu.append(&PredefinedMenuItem::separator())?;

        let open_item = MenuItem::new("Open Dashboard", true, None);
        menu.append(&open_item)?;

        let restart_item = MenuItem::new("Restart Managed Services", false, None);
        menu.append(&restart_item)?;

        // "Run Setup..." — visible only when health checks fail.
        let setup_item = MenuItem::new("Run Setup...", true, None);
        menu.append(&setup_item)?;

        menu.append(&PredefinedMenuItem::separator())?;

        let quit_item = MenuItem::new("Quit", true, None);
        menu.append(&quit_item)?;

        // Initially hide health-related items.
        health_item.set_text("");
        health_item.set_enabled(false);
        setup_item.set_enabled(false);

        let _tray_icon = TrayIconBuilder::new()
            .with_tooltip("locald")
            .with_icon(icon)
            .with_menu(Box::new(menu))
            .build()?;

        let (update_tx, update_rx) = mpsc::channel();

        spawn_poll_thread(update_tx);

        // Use NSApplication::run() for the event loop. This properly handles
        // all system events including display reconfiguration (monitor switching),
        // sleep/wake, and menu bar rebuilds. A manual nextEvent pump misses some
        // of these, causing the tray icon to disappear on display changes.
        //
        // We check our channels (status updates, menu clicks) via an NSTimer
        // callback that fires every 0.5 seconds on the main run loop.
        let menu_events = MenuEvent::receiver();

        // State shared with the timer callback via thread-local RefCell
        // (the callback runs on the main thread, same as NSApplication::run).
        thread_local! {
            static STATE: RefCell<Option<CallbackState>> = const { RefCell::new(None) };
        }

        struct CallbackState {
            update_rx: mpsc::Receiver<PollUpdate>,
            current_daemon: DaemonStatus,
            current_health: HealthStatus,
            status_item: MenuItem,
            health_item: MenuItem,
            setup_item: MenuItem,
            restart_item: MenuItem,
            open_item_id: muda::MenuId,
            restart_item_id: muda::MenuId,
            setup_item_id: muda::MenuId,
            quit_item_id: muda::MenuId,
        }

        STATE.with(|s| {
            *s.borrow_mut() = Some(CallbackState {
                update_rx,
                current_daemon: DaemonStatus::Checking,
                current_health: HealthStatus {
                    helper_installed: true,
                    port_80_reachable: true,
                    ca_trusted: true,
                },
                status_item,
                health_item,
                setup_item: setup_item.clone(),
                restart_item: restart_item.clone(),
                open_item_id: open_item.id().clone(),
                restart_item_id: restart_item.id().clone(),
                setup_item_id: setup_item.id().clone(),
                quit_item_id: quit_item.id().clone(),
            });
        });

        // Schedule a repeating timer on the main run loop.
        let timer_callback = block2::RcBlock::new(
            move |_timer: std::ptr::NonNull<objc2_foundation::NSTimer>| {
                STATE.with(|cell| {
                    let mut borrow = cell.borrow_mut();
                    let Some(state) = borrow.as_mut() else {
                        return;
                    };

                    // Check for poll updates.
                    while let Ok(update) = state.update_rx.try_recv() {
                        if update.daemon != state.current_daemon {
                            state.current_daemon = update.daemon.clone();
                            state.status_item.set_text(state.current_daemon.label());
                            state
                                .restart_item
                                .set_enabled(state.current_daemon.can_restart_managed_services());
                        }
                        if update.health != state.current_health {
                            state.current_health = update.health.clone();
                            if let Some(label) = state.current_health.warning_label() {
                                state.health_item.set_text(label);
                                state.health_item.set_enabled(false);
                                state.setup_item.set_enabled(true);
                            } else {
                                state.health_item.set_text("");
                                state.health_item.set_enabled(false);
                                state.setup_item.set_enabled(false);
                            }
                        }
                    }

                    // Check for menu item clicks.
                    while let Ok(event) = menu_events.try_recv() {
                        if event.id == state.open_item_id {
                            open_dashboard();
                        } else if event.id == state.restart_item_id {
                            restart_all_services();
                        } else if event.id == state.setup_item_id
                            && !state.current_health.is_healthy()
                        {
                            run_admin_setup();
                        } else if event.id == state.quit_item_id {
                            let app =
                                NSApplication::sharedApplication(MainThreadMarker::new().unwrap());
                            app.terminate(None);
                        }
                    }
                });
            },
        );

        #[allow(unsafe_code)]
        unsafe {
            use objc2_foundation::NSTimer;
            let _timer =
                NSTimer::scheduledTimerWithTimeInterval_repeats_block(0.5, true, &timer_callback);
        }

        // NSApplication::run() never returns. It properly handles all system
        // events including display reconfiguration.
        app.run();

        // run() never returns, but Rust needs a return value.
        #[allow(unreachable_code)]
        Ok(())
    }

    fn spawn_poll_thread(update_tx: mpsc::Sender<PollUpdate>) {
        thread::spawn(move || {
            let mut last_start_attempt: Option<std::time::Instant> = None;
            let mut ca_trust_cache = CaTrustCache::new();
            let mut last_daemon_pid: Option<u32> = None;
            // The launch itself is owned by its supervisor, not by this
            // handle: any same-user Stop reaches it whether or not the agent
            // is still running. The handle only reports how that ended.
            let mut launch: Option<locald_utils::daemon::Launch> = None;
            loop {
                if let Some(owned) = launch.as_mut() {
                    match owned.try_outcome() {
                        Ok(None) => {}
                        Ok(Some(outcome)) => {
                            if outcome != locald_utils::daemon::LaunchOutcome::DaemonInControl {
                                log_agent_message(&format!(
                                    "locald-agent: {outcome}; log: {}",
                                    owned.log().display()
                                ));
                            }
                            launch = None;
                        }
                        Err(error) => log_agent_message(&format!(
                            "locald-agent: launch observation failed: {error}"
                        )),
                    }
                }
                let (mut daemon, daemon_pid) = poll_daemon_status();
                if daemon == DaemonStatus::NotRunning && launch.is_some() {
                    daemon = DaemonStatus::Starting("launching process".into());
                }

                if daemon == DaemonStatus::NotRunning {
                    let should_start =
                        last_start_attempt.is_none_or(|t| t.elapsed() >= Duration::from_secs(30));
                    if should_start {
                        last_start_attempt = Some(std::time::Instant::now());
                        launch = start_daemon();
                    }
                }

                let daemon_started_or_restarted =
                    daemon_pid_changed(&mut last_daemon_pid, daemon_pid);

                let health = poll_health(&mut ca_trust_cache, daemon_started_or_restarted);
                if update_tx.send(PollUpdate { daemon, health }).is_err() {
                    break;
                }
                #[allow(clippy::disallowed_methods)]
                thread::sleep(Duration::from_secs(3));
            }
        });
    }

    fn daemon_pid_changed(last_daemon_pid: &mut Option<u32>, current_pid: Option<u32>) -> bool {
        let changed = current_pid.is_some() && current_pid != *last_daemon_pid;
        *last_daemon_pid = current_pid;
        changed
    }

    fn poll_daemon_status() -> (DaemonStatus, Option<u32>) {
        let daemon_pid = match send_request(&IpcRequest::GetDaemonIdentity) {
            Ok(IpcResponse::DaemonIdentity(identity)) => Some(identity.pid),
            _ => {
                let status = match locald_utils::daemon::observe(
                    &locald_core::storage::data_dir(),
                    nix::unistd::geteuid().as_raw(),
                ) {
                    Ok(locald_utils::daemon::Observation::Absent) => DaemonStatus::NotRunning,
                    Ok(locald_utils::daemon::Observation::Present(status)) if !status.ready => {
                        DaemonStatus::Starting(status.stage)
                    }
                    Ok(locald_utils::daemon::Observation::Present(status)) => {
                        DaemonStatus::Unresponsive(status.stage)
                    }
                    Ok(locald_utils::daemon::Observation::Unresponsive(error)) => {
                        DaemonStatus::Unresponsive(error)
                    }
                    Err(error) => DaemonStatus::Unresponsive(error.to_string()),
                };
                return (status, None);
            }
        };

        match send_request(&IpcRequest::Status) {
            Ok(IpcResponse::Status(services)) => {
                let published = services
                    .iter()
                    .filter(|service| service.service_type == ServiceType::Published)
                    .count();
                let total = services
                    .iter()
                    .filter(|service| service.service_type != ServiceType::Published)
                    .count();
                let running = services
                    .iter()
                    .filter(|service| {
                        service.service_type != ServiceType::Published
                            && service.status == ServiceState::Running
                    })
                    .count();
                (
                    DaemonStatus::Running {
                        total,
                        running,
                        published,
                    },
                    daemon_pid,
                )
            }
            _ => (DaemonStatus::NotRunning, None),
        }
    }

    const CA_TRUST_VALID_TTL: Duration = Duration::from_secs(300);
    const CA_TRUST_INVALID_TTL: Duration = Duration::from_secs(15);

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    struct FileFingerprint {
        len: u64,
        modified: Option<std::time::SystemTime>,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    struct CaCertFingerprint {
        cert: FileFingerprint,
        key: FileFingerprint,
    }

    /// Caches `is_ca_trusted()` results so the 3-second poll loop does not spawn
    /// `/usr/bin/security` and write temporary PEM files on every tick.
    struct CaTrustCache {
        cached: Option<(bool, std::time::Instant, Option<CaCertFingerprint>)>,
    }

    impl CaTrustCache {
        const fn new() -> Self {
            Self { cached: None }
        }

        fn check(
            &mut self,
            now: std::time::Instant,
            fingerprint: Option<CaCertFingerprint>,
            force_refresh: bool,
            probe: impl FnOnce() -> bool,
        ) -> bool {
            if !force_refresh
                && let Some((trusted, checked_at, cached_fp)) = self.cached
                && cached_fp == fingerprint
            {
                let ttl = if trusted {
                    CA_TRUST_VALID_TTL
                } else {
                    CA_TRUST_INVALID_TTL
                };
                if now.saturating_duration_since(checked_at) < ttl {
                    return trusted;
                }
            }

            let trusted = probe();
            self.cached = Some((trusted, now, fingerprint));
            trusted
        }
    }

    fn file_fingerprint(path: &std::path::Path) -> Option<FileFingerprint> {
        let meta = std::fs::symlink_metadata(path).ok()?;
        Some(FileFingerprint {
            len: meta.len(),
            modified: meta.modified().ok(),
        })
    }

    fn ca_cert_fingerprint_in_dir(certs_dir: &std::path::Path) -> Option<CaCertFingerprint> {
        Some(CaCertFingerprint {
            cert: file_fingerprint(&certs_dir.join("rootCA.pem"))?,
            key: file_fingerprint(&certs_dir.join("rootCA-key.pem"))?,
        })
    }

    fn current_ca_cert_fingerprint() -> Option<CaCertFingerprint> {
        let certs_dir = locald_utils::cert::get_certs_dir().ok()?;
        ca_cert_fingerprint_in_dir(&certs_dir)
    }

    /// Check system health without root.
    fn poll_health(ca_trust_cache: &mut CaTrustCache, force_ca_refresh: bool) -> HealthStatus {
        let helper_installed =
            std::path::Path::new("/Library/PrivilegedHelperTools/com.locald.helper").exists();
        let port_80_reachable = check_port_reachable(80);
        let ca_trusted = ca_trust_cache.check(
            std::time::Instant::now(),
            current_ca_cert_fingerprint(),
            force_ca_refresh,
            locald_utils::cert::is_ca_trusted,
        );
        HealthStatus {
            helper_installed,
            port_80_reachable,
            ca_trusted,
        }
    }

    /// Probe whether port 80 is reachable by attempting a TCP connection.
    /// When the helper has bound port 80 and passed the FD to the server,
    /// this connection succeeds.
    fn check_port_reachable(port: u16) -> bool {
        use std::net::{SocketAddr, TcpStream};

        let addr = SocketAddr::from(([127, 0, 0, 1], port));
        TcpStream::connect_timeout(&addr, Duration::from_millis(200)).is_ok()
    }

    fn send_request(request: &IpcRequest) -> Result<IpcResponse, Box<dyn std::error::Error>> {
        let request_bytes = serde_json::to_vec(request)?;
        let response_bytes = locald_utils::ipc::send_request(&request_bytes)?;
        Ok(serde_json::from_slice(&response_bytes)?)
    }

    fn restart_all_services() {
        let _ = send_request(&IpcRequest::RestartAll);
    }

    fn open_dashboard() {
        #[allow(clippy::disallowed_methods)]
        let _ = std::process::Command::new("open")
            .arg(DASHBOARD_URL)
            .spawn();
    }

    /// Open the explicit administrator setup flow in Terminal.
    fn run_admin_setup() {
        run_admin_setup_via_terminal();
    }

    /// Launch `locald admin setup` in Terminal.app via osascript.
    ///
    /// This opens a new Terminal window where the command auto-escalates
    /// to root (prompts for sudo password in the terminal).
    /// The resolved path is shell-quoted to handle spaces and special characters.
    fn run_admin_setup_via_terminal() {
        let locald_path = locald_path_for_admin_setup();
        let command = format!("{} admin setup", shell_quote(&locald_path));
        // Escape for embedding inside an AppleScript double-quoted string.
        let escaped = command.replace('\\', "\\\\").replace('"', "\\\"");
        let script = format!("tell application \"Terminal\" to do script \"{escaped}\"");
        #[allow(clippy::disallowed_methods)]
        let _ = std::process::Command::new("osascript")
            .args(["-e", &script])
            .spawn();
    }

    /// POSIX single-quote a string for safe shell interpolation.
    fn shell_quote(s: &str) -> String {
        if s.is_empty() {
            return "''".to_string();
        }
        let mut out = String::with_capacity(s.len() + 2);
        out.push('\'');
        for ch in s.chars() {
            if ch == '\'' {
                out.push_str("'\\''");
            } else {
                out.push(ch);
            }
        }
        out.push('\'');
        out
    }

    /// Launch the daemon if it isn't running. Errors are intentionally
    /// swallowed — the poll loop will retry on the next cycle.
    fn start_daemon() -> Option<locald_utils::daemon::Launch> {
        let exe_path = match locald_path_for_daemon_start() {
            Ok(path) => path,
            Err(message) => {
                log_agent_message(&format!("locald-agent: {message}"));
                return None;
            }
        };
        match locald_utils::daemon::launch(
            &locald_core::storage::data_dir(),
            std::path::Path::new(&exe_path),
        ) {
            Ok(launch) => launch,
            Err(error) => {
                log_agent_message(&format!("locald-agent: launch failed: {error}"));
                None
            }
        }
    }

    /// Resolve the locald binary path for running admin setup.
    ///
    /// Prefers `locald` on `PATH`, then an executable pinned into the
    /// LaunchAgent, and finally the legacy install location. This lets a
    /// package upgrade repair an older running agent while retaining the
    /// installed path for locald builds that are not on the agent's `PATH`.
    #[allow(clippy::disallowed_methods)]
    fn locald_path_for_admin_setup() -> String {
        let pinned = std::env::var(LOCALD_DAEMON_PATH_ENV).ok();
        let pinned_is_executable = pinned
            .as_deref()
            .map(str::trim)
            .filter(|path| !path.is_empty())
            .is_some_and(is_executable_file);
        let discovered = if let Ok(output) =
            std::process::Command::new("which").arg("locald").output()
            && output.status.success()
        {
            let path = String::from_utf8_lossy(&output.stdout).trim().to_string();
            (!path.is_empty()).then_some(path)
        } else {
            None
        };
        locald_path_for_admin_setup_from_sources(
            pinned.as_deref(),
            pinned_is_executable,
            discovered.as_deref(),
        )
    }

    fn is_executable_file(path: &str) -> bool {
        use std::os::unix::fs::PermissionsExt;

        std::fs::metadata(path)
            .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
    }

    fn locald_path_for_admin_setup_from_sources(
        pinned: Option<&str>,
        pinned_is_executable: bool,
        discovered: Option<&str>,
    ) -> String {
        discovered
            .map(str::trim)
            .filter(|path| !path.is_empty())
            .or_else(|| {
                pinned
                    .map(str::trim)
                    .filter(|path| !path.is_empty())
                    .filter(|_| pinned_is_executable)
            })
            .unwrap_or("/usr/local/bin/locald")
            .to_string()
    }

    /// Resolve the pinned locald binary path for daemon auto-start.
    ///
    /// The LaunchAgent should provide this. If it does not, the agent skips
    /// daemon auto-start rather than guessing from PATH.
    fn locald_path_for_daemon_start() -> Result<String, String> {
        match std::env::var(LOCALD_DAEMON_PATH_ENV) {
            Ok(value) => locald_path_for_daemon_start_from_value(Some(&value)),
            Err(std::env::VarError::NotPresent) => Err(format!(
                "{LOCALD_DAEMON_PATH_ENV} is not set; skipping daemon auto-start"
            )),
            Err(std::env::VarError::NotUnicode(_)) => Err(format!(
                "{LOCALD_DAEMON_PATH_ENV} is not valid UTF-8; skipping daemon auto-start"
            )),
        }
    }

    fn locald_path_for_daemon_start_from_value(value: Option<&str>) -> Result<String, String> {
        match value {
            Some(path) if !path.trim().is_empty() => Ok(path.trim().to_string()),
            Some(_) => Err(format!(
                "{LOCALD_DAEMON_PATH_ENV} is empty; skipping daemon auto-start"
            )),
            None => Err(format!(
                "{LOCALD_DAEMON_PATH_ENV} is not set; skipping daemon auto-start"
            )),
        }
    }

    fn log_agent_message(message: &str) {
        use std::io::Write;

        if let Ok(mut log_file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open("/tmp/locald.log")
        {
            let _ = writeln!(log_file, "{message}");
        }
    }

    fn build_icon() -> Result<Icon, Box<dyn std::error::Error>> {
        // 44x44 for Retina displays (macOS menu bar is ~22pt, @2x = 44px).
        let size: usize = 44;
        let radius = 8.0_f32;
        let center = (size as f32 - 1.0) / 2.0;
        let mut rgba = Vec::with_capacity(size * size * 4);

        for y in 0..size {
            for x in 0..size {
                let dx = x as f32 - center;
                let dy = y as f32 - center;
                let distance = (dx * dx + dy * dy).sqrt();
                // Anti-alias the edge for a crisp circle.
                let alpha = (radius - distance + 0.5).clamp(0.0, 1.0);
                let a = (alpha * 255.0) as u8;
                // Use a teal that works on both light and dark menu bars.
                rgba.extend_from_slice(&[0x1e, 0x9d, 0xd9, a]);
            }
        }

        Ok(Icon::from_rgba(rgba, size as u32, size as u32)?)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn ca_trust_cache_reuses_valid_result_until_ttl_or_invalidation() {
            let mut cache = CaTrustCache::new();
            let t0 = std::time::Instant::now();
            let fp1 = Some(CaCertFingerprint {
                cert: FileFingerprint {
                    len: 639,
                    modified: None,
                },
                key: FileFingerprint {
                    len: 241,
                    modified: None,
                },
            });
            let fp2 = Some(CaCertFingerprint {
                cert: FileFingerprint {
                    len: 640,
                    modified: None,
                },
                key: FileFingerprint {
                    len: 241,
                    modified: None,
                },
            });
            let fp3 = Some(CaCertFingerprint {
                cert: FileFingerprint {
                    len: 640,
                    modified: None,
                },
                key: FileFingerprint {
                    len: 242,
                    modified: None,
                },
            });
            let mut calls = 0;

            assert!(cache.check(t0, fp1, false, || {
                calls += 1;
                true
            }));
            assert_eq!(calls, 1);

            // Within 5-minute valid TTL with unchanged fingerprint: cached.
            assert!(cache.check(t0 + Duration::from_secs(30), fp1, false, || {
                calls += 1;
                false
            }));
            assert_eq!(calls, 1);

            // Cert fingerprint change invalidates immediately.
            assert!(!cache.check(t0 + Duration::from_secs(33), fp2, false, || {
                calls += 1;
                false
            }));
            assert_eq!(calls, 2);

            // Untrusted result is cached for 15s, then re-probed.
            assert!(!cache.check(t0 + Duration::from_secs(40), fp2, false, || {
                calls += 1;
                true
            }));
            assert_eq!(calls, 2);

            assert!(cache.check(t0 + Duration::from_secs(49), fp2, false, || {
                calls += 1;
                true
            }));
            assert_eq!(calls, 3);

            // Key fingerprint change invalidates immediately.
            assert!(cache.check(t0 + Duration::from_secs(50), fp3, false, || {
                calls += 1;
                true
            }));
            assert_eq!(calls, 4);

            // Forced refresh (e.g. daemon restarted with a new PID) bypasses TTL.
            assert!(cache.check(t0 + Duration::from_secs(52), fp3, true, || {
                calls += 1;
                true
            }));
            assert_eq!(calls, 5);

            // After 5-minute valid TTL expires, re-probes.
            assert!(cache.check(
                t0 + Duration::from_secs(52) + CA_TRUST_VALID_TTL,
                fp3,
                false,
                || {
                    calls += 1;
                    true
                }
            ));
            assert_eq!(calls, 6);
        }

        #[test]
        fn daemon_pid_change_detects_cold_start_and_fast_restart() {
            let mut last_pid = None;
            assert!(!daemon_pid_changed(&mut last_pid, None));
            assert!(daemon_pid_changed(&mut last_pid, Some(100)));
            assert!(!daemon_pid_changed(&mut last_pid, Some(100)));
            // Fast restart within one poll interval changes PID without observing None.
            assert!(daemon_pid_changed(&mut last_pid, Some(200)));
            assert!(!daemon_pid_changed(&mut last_pid, None));
            assert!(daemon_pid_changed(&mut last_pid, Some(200)));
        }

        #[test]
        fn health_all_good() {
            let h = HealthStatus {
                helper_installed: true,
                port_80_reachable: true,
                ca_trusted: true,
            };
            assert!(h.is_healthy());
            assert_eq!(h.warning_label(), None);
        }

        #[test]
        fn health_helper_missing() {
            let h = HealthStatus {
                helper_installed: false,
                port_80_reachable: false,
                ca_trusted: true,
            };
            assert!(!h.is_healthy());
            let label = h.warning_label().unwrap();
            assert!(label.contains("helper not installed"));
        }

        #[test]
        fn health_port_unreachable() {
            let h = HealthStatus {
                helper_installed: true,
                port_80_reachable: false,
                ca_trusted: true,
            };
            assert!(!h.is_healthy());
            let label = h.warning_label().unwrap();
            assert!(label.contains("port 80"));
        }

        #[test]
        fn health_ca_untrusted() {
            let h = HealthStatus {
                helper_installed: true,
                port_80_reachable: true,
                ca_trusted: false,
            };
            assert!(!h.is_healthy());
            let label = h.warning_label().unwrap();
            assert!(label.contains("HTTPS not trusted"));
        }

        #[test]
        fn health_multiple_problems() {
            let h = HealthStatus {
                helper_installed: false,
                port_80_reachable: false,
                ca_trusted: false,
            };
            assert!(!h.is_healthy());
            let label = h.warning_label().unwrap();
            assert!(label.contains("helper not installed"));
            assert!(label.contains("HTTPS not trusted"));
        }

        #[test]
        fn daemon_status_labels() {
            assert_eq!(DaemonStatus::Checking.label(), "Status: checking...");
            assert_eq!(DaemonStatus::NotRunning.label(), "Status: not running");
            assert_eq!(
                DaemonStatus::Running {
                    total: 3,
                    running: 2,
                    published: 0,
                }
                .label(),
                "Status: 2/3 managed running"
            );
            assert_eq!(
                DaemonStatus::Running {
                    total: 0,
                    running: 0,
                    published: 0,
                }
                .label(),
                "Status: running (no services)"
            );
            assert_eq!(
                DaemonStatus::Running {
                    total: 0,
                    running: 0,
                    published: 2,
                }
                .label(),
                "Status: running (2 published)"
            );
            assert_eq!(
                DaemonStatus::Running {
                    total: 3,
                    running: 2,
                    published: 1,
                }
                .label(),
                "Status: 2/3 managed running, 1 published"
            );
            assert!(
                DaemonStatus::Running {
                    total: 3,
                    running: 2,
                    published: 1,
                }
                .can_restart_managed_services()
            );
            assert!(
                !DaemonStatus::Running {
                    total: 0,
                    running: 0,
                    published: 2,
                }
                .can_restart_managed_services()
            );
            assert!(
                DaemonStatus::Running {
                    total: 1,
                    running: 0,
                    published: 2,
                }
                .can_restart_managed_services()
            );
        }

        #[test]
        fn shell_quote_simple_path() {
            assert_eq!(
                shell_quote("/usr/local/bin/locald"),
                "'/usr/local/bin/locald'"
            );
        }

        #[test]
        fn shell_quote_path_with_spaces() {
            assert_eq!(
                shell_quote("/Applications/My App/locald"),
                "'/Applications/My App/locald'"
            );
        }

        #[test]
        fn shell_quote_path_with_single_quote() {
            assert_eq!(shell_quote("it's"), "'it'\\''s'");
        }

        #[test]
        fn shell_quote_empty() {
            assert_eq!(shell_quote(""), "''");
        }

        #[test]
        fn admin_setup_prefers_a_discovered_current_install() {
            assert_eq!(
                locald_path_for_admin_setup_from_sources(
                    Some("  /opt/locald/bin/locald  "),
                    true,
                    Some("/usr/local/bin/locald"),
                ),
                "/usr/local/bin/locald"
            );
        }

        #[test]
        fn admin_setup_falls_back_to_path_then_legacy_location() {
            assert_eq!(
                locald_path_for_admin_setup_from_sources(
                    None,
                    false,
                    Some("/opt/homebrew/bin/locald"),
                ),
                "/opt/homebrew/bin/locald"
            );
            assert_eq!(
                locald_path_for_admin_setup_from_sources(
                    Some("  /opt/locald/bin/locald  "),
                    true,
                    None,
                ),
                "/opt/locald/bin/locald"
            );
            assert_eq!(
                locald_path_for_admin_setup_from_sources(Some("  "), false, None),
                "/usr/local/bin/locald"
            );
        }

        #[test]
        fn admin_setup_ignores_a_stale_pinned_daemon_path() {
            assert_eq!(
                locald_path_for_admin_setup_from_sources(
                    Some("/removed/locald"),
                    false,
                    Some("/opt/homebrew/bin/locald"),
                ),
                "/opt/homebrew/bin/locald"
            );
            assert!(!is_executable_file("/path/that/does/not/exist/locald"));
            assert!(is_executable_file(
                std::env::current_exe()
                    .expect("current executable")
                    .to_str()
                    .expect("UTF-8 executable path")
            ));
        }

        #[test]
        fn daemon_start_path_uses_pinned_env_value() {
            assert_eq!(
                locald_path_for_daemon_start_from_value(Some("/opt/locald/bin/locald")),
                Ok("/opt/locald/bin/locald".to_string())
            );
        }

        #[test]
        fn daemon_start_path_trims_pinned_env_value() {
            assert_eq!(
                locald_path_for_daemon_start_from_value(Some("  /opt/locald/bin/locald  ")),
                Ok("/opt/locald/bin/locald".to_string())
            );
        }

        #[test]
        fn daemon_start_path_rejects_missing_env_value() {
            assert_eq!(
                locald_path_for_daemon_start_from_value(None),
                Err("LOCALD_DAEMON_PATH is not set; skipping daemon auto-start".to_string())
            );
        }

        #[test]
        fn daemon_start_path_rejects_empty_env_value() {
            assert_eq!(
                locald_path_for_daemon_start_from_value(Some("  ")),
                Err("LOCALD_DAEMON_PATH is empty; skipping daemon auto-start".to_string())
            );
        }
    }
}
