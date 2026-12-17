mod privileged_startup_tests {
    #[cfg(target_os = "macos")]
    use super::super::policy::validate_macos_standard_preflight;
    use super::super::policy::{
        PublisherWakePolicy, parse_sandbox_port_override, publisher_transport_activation_allowed,
        publisher_wake_policy, validate_explicit_no_host_suspend_guarantee,
        validate_port_override_policy,
    };
    use std::ffi::OsStr;

    #[test]
    fn standard_mode_rejects_all_port_overrides() {
        let error = validate_port_override_policy(false, true, false).unwrap_err();
        assert!(error.to_string().contains("HTTP on port 80"));
        assert!(error.to_string().contains("trusted HTTPS on port 443"));
        assert!(validate_port_override_policy(false, false, true).is_err());
        assert!(validate_port_override_policy(false, true, true).is_err());
        validate_port_override_policy(false, false, false)
            .expect("standard mode without overrides is valid");
    }

    #[test]
    fn sandbox_mode_retains_ephemeral_port_overrides() {
        validate_port_override_policy(true, true, true)
            .expect("sandbox mode may configure both proxy ports");
    }

    #[test]
    fn sandbox_port_overrides_are_strictly_parsed() {
        assert_eq!(
            parse_sandbox_port_override("LOCALD_HTTP_PORT", None).unwrap(),
            None
        );
        assert_eq!(
            parse_sandbox_port_override("LOCALD_HTTP_PORT", Some(OsStr::new("0"))).unwrap(),
            Some(0)
        );
        assert!(
            parse_sandbox_port_override("LOCALD_HTTP_PORT", Some(OsStr::new("not-a-port")))
                .unwrap_err()
                .to_string()
                .contains("LOCALD_HTTP_PORT")
        );
        assert!(
            parse_sandbox_port_override("LOCALD_HTTPS_PORT", Some(OsStr::new("65536")))
                .unwrap_err()
                .to_string()
                .contains("LOCALD_HTTPS_PORT")
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn publisher_transport_is_available_in_standard_and_sandbox_modes_on_macos() {
        assert!(publisher_transport_activation_allowed(false));
        assert!(publisher_transport_activation_allowed(true));
        assert_eq!(
            publisher_wake_policy(false, false),
            PublisherWakePolicy::System
        );
        assert_eq!(
            publisher_wake_policy(true, false),
            PublisherWakePolicy::System
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn publisher_transport_is_available_only_in_explicit_sandbox_mode_on_linux() {
        assert!(!publisher_transport_activation_allowed(false));
        assert!(publisher_transport_activation_allowed(true));
        assert_eq!(
            publisher_wake_policy(false, false),
            PublisherWakePolicy::System
        );
        assert_eq!(
            publisher_wake_policy(true, false),
            PublisherWakePolicy::System
        );
        assert_eq!(
            publisher_wake_policy(false, true),
            PublisherWakePolicy::System
        );
        assert_eq!(
            publisher_wake_policy(true, true),
            PublisherWakePolicy::ExplicitSandboxNoHostSuspendGuarantee
        );
    }

    #[test]
    fn no_host_suspend_marker_requires_the_exact_authenticated_context() {
        assert!(!validate_explicit_no_host_suspend_guarantee(true, None).unwrap());
        assert!(validate_explicit_no_host_suspend_guarantee(true, Some(OsStr::new(""))).is_err());
        assert!(
            validate_explicit_no_host_suspend_guarantee(true, Some(OsStr::new("true"))).is_err()
        );
        assert!(validate_explicit_no_host_suspend_guarantee(false, Some(OsStr::new("1"))).is_err());
        assert!(validate_explicit_no_host_suspend_guarantee(true, Some(OsStr::new("1"))).unwrap());
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    #[test]
    fn publisher_transport_stays_inactive_on_unsupported_platforms() {
        assert!(!publisher_transport_activation_allowed(false));
        assert!(!publisher_transport_activation_allowed(true));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn standard_mode_fails_closed_on_trust_or_helper_preflight() {
        assert!(validate_macos_standard_preflight(false, Ok(())).is_err());
        assert!(
            validate_macos_standard_preflight(true, Err(anyhow::anyhow!("unauthorized")))
                .unwrap_err()
                .to_string()
                .contains("sudo locald admin setup")
        );
        validate_macos_standard_preflight(true, Ok(())).expect("complete installation is ready");
    }

    #[test]
    fn default_env_filter_allows_locald_info_and_drops_noisy_trace_and_debug() {
        use tracing_subscriber::prelude::*;

        let filter = super::super::build_default_env_filter();
        let (tx, mut rx) = tokio::sync::broadcast::channel(16);
        let subscriber = tracing_subscriber::registry()
            .with(filter)
            .with(crate::logging::BroadcastLayer { sender: tx });

        tracing::subscriber::with_default(subscriber, || {
            tracing::trace!(target: "mio::poll", "noisy trace");
            tracing::debug!(target: "hyper_util::client", "noisy debug");
            tracing::debug!(target: "locald_server::manager", "server debug");
            tracing::info!(target: "locald_server::manager", "server info");
            tracing::warn!(target: "hyper_util::client", "hyper warn");
        });

        let mut seen = Vec::new();
        while let Ok(entry) = rx.try_recv() {
            seen.push(entry.message);
        }
        assert_eq!(seen, vec!["server info", "hyper warn"]);
    }
}

mod catalog_writer_lock_tests {
    use super::super::catalog_lock::{
        CatalogWriterLock, INHERITED_CATALOG_WRITER_LOCK_FD, restart_environment,
    };
    use crate::path_entry_exists;
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::MetadataExt as _;

    #[allow(unsafe_code)]
    fn close_on_exec(fd: std::os::fd::RawFd) -> bool {
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        assert_ne!(flags, -1, "read descriptor flags");
        flags & libc::FD_CLOEXEC != 0
    }

    #[test]
    fn catalog_writer_lock_has_one_live_owner() {
        let directory = tempfile::tempdir().expect("create lock test directory");
        let path = directory.path().join("catalog.writer.lock");
        let first = CatalogWriterLock::acquire_at(&path).expect("acquire first writer lock");
        assert_eq!(
            first.file.metadata().expect("inspect lock").mode() & 0o7777,
            0o600
        );

        let error =
            CatalogWriterLock::acquire_at(&path).expect_err("second live writer must be rejected");
        assert!(error.to_string().contains("another locald daemon"));

        drop(first);
        CatalogWriterLock::acquire_at(&path).expect("reacquire released writer lock");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn startup_treats_a_dangling_catalog_symlink_as_existing_state() {
        let directory = tempfile::tempdir().expect("create catalog path fixture");
        let catalog = directory.path().join("catalog.json");
        std::os::unix::fs::symlink(directory.path().join("missing-target"), &catalog)
            .expect("create dangling catalog symlink");

        assert!(
            path_entry_exists(&catalog)
                .await
                .expect("inspect dangling catalog symlink")
        );
        assert!(
            !path_entry_exists(&directory.path().join("absent.json"))
                .await
                .expect("inspect absent catalog path")
        );
    }

    #[test]
    fn restart_handoff_adopts_the_same_lock_and_preserves_exclusion() {
        let directory = tempfile::tempdir().expect("create lock test directory");
        let path = directory.path().join("catalog.writer.lock");
        let first = CatalogWriterLock::acquire_at(&path).expect("acquire writer lock");
        let fd = first.file.as_raw_fd();
        assert!(close_on_exec(fd));

        assert_eq!(first.prepare_for_exec().expect("prepare lock handoff"), fd);
        assert!(!close_on_exec(fd));

        // A successful exec transfers ownership of the still-open descriptor
        // to the replacement image, so model that ownership transfer here.
        std::mem::forget(first);
        let adopted = CatalogWriterLock::adopt_at(&path, fd).expect("adopt inherited lock");
        assert!(close_on_exec(adopted.file.as_raw_fd()));

        let error = CatalogWriterLock::acquire_at(&path)
            .expect_err("adopted writer lock must exclude another owner");
        assert!(error.to_string().contains("another locald daemon"));

        drop(adopted);
        CatalogWriterLock::acquire_at(&path).expect("reacquire released adopted lock");
    }

    #[test]
    #[allow(unsafe_code)]
    fn restart_handoff_rejects_a_descriptor_for_another_file() {
        let directory = tempfile::tempdir().expect("create lock test directory");
        let path = directory.path().join("catalog.writer.lock");
        let other_path = directory.path().join("other.lock");
        std::fs::write(&other_path, []).expect("create other lock file");

        let first = CatalogWriterLock::acquire_at(&path).expect("acquire writer lock");
        let fd = first.prepare_for_exec().expect("prepare lock handoff");
        std::mem::forget(first);

        let error = CatalogWriterLock::adopt_at(&other_path, fd)
            .expect_err("descriptor identity mismatch must fail");
        assert!(error.to_string().contains("does not match"));
        CatalogWriterLock::acquire_at(&path)
            .expect_err("rejected descriptor continues to own the original lock");

        assert_eq!(unsafe { libc::close(fd) }, 0, "close rejected descriptor");
        CatalogWriterLock::acquire_at(&path).expect("reacquire lock after descriptor closes");
    }

    #[test]
    fn restart_environment_contains_one_private_lock_marker() {
        let launch_markers = [
            (locald_utils::daemon::LEASE_FD_ENV, "43".to_owned()),
            ("LOCALD_INTERNAL_DAEMON_LAUNCH", "44:launch".to_owned()),
        ];
        let environment =
            restart_environment(Some(42), &launch_markers).expect("build restart environment");
        let prefix = format!("{INHERITED_CATALOG_WRITER_LOCK_FD}=");
        let markers: Vec<_> = environment
            .iter()
            .filter_map(|entry| entry.to_str().ok())
            .filter(|entry| entry.starts_with(&prefix))
            .collect();

        assert_eq!(markers, vec![format!("{prefix}42")]);
        for (name, value) in launch_markers {
            let prefix = format!("{name}=");
            let markers: Vec<_> = environment
                .iter()
                .filter_map(|entry| entry.to_str().ok())
                .filter(|entry| entry.starts_with(&prefix))
                .collect();
            assert_eq!(markers, vec![format!("{prefix}{value}")]);
        }
    }

    #[test]
    fn supervised_restart_does_not_grant_the_replacement_catalog_access() {
        let launch_markers = [(locald_utils::daemon::LEASE_FD_ENV, "43".to_owned())];
        let environment = restart_environment(None, &launch_markers).unwrap();
        let prefix = format!("{INHERITED_CATALOG_WRITER_LOCK_FD}=");
        assert!(
            environment
                .iter()
                .all(|entry| !entry.to_bytes().starts_with(prefix.as_bytes()))
        );
        assert!(environment.iter().any(|entry| entry.to_bytes()
            == format!("{}=43", locald_utils::daemon::LEASE_FD_ENV).as_bytes()));
    }
}

mod lifecycle_startup_tests {
    use super::super::recovery::select_startup_catalog_authority;
    use crate::catalog_publication::{CatalogPublicationTransaction, host_set_for_catalog};
    use crate::lifecycle_transaction::{
        CatalogTransactionImages, LifecycleJournal, LifecycleTransaction, LifecycleTransactionKind,
        LifecycleTransactionPhase,
    };
    use locald_core::ProjectCatalog;
    use std::time::SystemTime;

    async fn catalog_publication_images(
        directory: &tempfile::TempDir,
    ) -> (ProjectCatalog, ProjectCatalog) {
        let catalog_path = directory.path().join("catalog.json");
        let catalog_base = ProjectCatalog::with_path(catalog_path);
        let project_path = directory.path().join("project");
        std::fs::create_dir(&project_path).expect("create startup publication project");
        let mut catalog_target = catalog_base.clone();
        catalog_target
            .register_project(
                ProjectCatalog::discover(project_path)
                    .await
                    .expect("discover startup publication project"),
                Some("startup-publication".to_owned()),
            )
            .expect("register startup publication project");
        (catalog_base, catalog_target)
    }

    fn publication_transaction(
        catalog_base: ProjectCatalog,
        catalog_target: ProjectCatalog,
    ) -> CatalogPublicationTransaction {
        let previous_hosts =
            host_set_for_catalog(&catalog_base).expect("derive startup previous hosts");
        let candidate_hosts =
            host_set_for_catalog(&catalog_target).expect("derive startup candidate hosts");
        CatalogPublicationTransaction::new(
            catalog_base,
            catalog_target,
            &previous_hosts,
            &candidate_hosts,
        )
        .expect("build startup publication transaction")
    }

    fn lifecycle_transaction_with_catalog(
        catalog_base: ProjectCatalog,
        catalog_target: ProjectCatalog,
    ) -> LifecycleTransaction {
        LifecycleTransaction::new(
            LifecycleTransactionKind::LifecycleMutation,
            SystemTime::now(),
            Some(
                CatalogTransactionImages::new(catalog_base, catalog_target)
                    .expect("prepare startup lifecycle catalog images"),
            ),
            Vec::new(),
        )
        .expect("build startup lifecycle transaction")
    }

    #[tokio::test]
    async fn publication_authority_seeds_a_missing_catalog_and_disables_legacy_bootstrap() {
        let directory = tempfile::tempdir().expect("create startup authority fixture");
        let (catalog_base, catalog_target) = catalog_publication_images(&directory).await;
        let publication = publication_transaction(catalog_base.clone(), catalog_target);
        let lifecycle = LifecycleJournal::at(directory.path())
            .preflight()
            .await
            .expect("preflight empty lifecycle authority");

        let authority = select_startup_catalog_authority(
            catalog_base.storage_path(),
            false,
            Some(&publication),
            &lifecycle,
        )
        .expect("select publication startup authority");

        assert!(!authority.allow_legacy_bootstrap);
        assert_eq!(authority.recovery_catalog, Some(catalog_base));
    }

    #[tokio::test]
    async fn matching_prepared_lifecycle_and_catalog_publication_authority_is_accepted() {
        let directory = tempfile::tempdir().expect("create paired startup authority fixture");
        let (catalog_base, catalog_target) = catalog_publication_images(&directory).await;
        let publication = publication_transaction(catalog_base.clone(), catalog_target.clone());
        let lifecycle_transaction =
            lifecycle_transaction_with_catalog(catalog_base.clone(), catalog_target);
        let lifecycle_journal = LifecycleJournal::at(directory.path());
        lifecycle_journal
            .create(&lifecycle_transaction)
            .await
            .expect("persist paired lifecycle authority");
        let lifecycle = lifecycle_journal
            .preflight()
            .await
            .expect("preflight paired lifecycle authority");

        let authority = select_startup_catalog_authority(
            catalog_base.storage_path(),
            false,
            Some(&publication),
            &lifecycle,
        )
        .expect("accept matching prepared authorities");

        assert!(!authority.allow_legacy_bootstrap);
        assert_eq!(authority.recovery_catalog, Some(catalog_base));
    }

    #[tokio::test]
    async fn mismatched_or_advanced_lifecycle_authority_rejects_catalog_publication() {
        let directory = tempfile::tempdir().expect("create conflicting startup authority fixture");
        let (catalog_base, catalog_target) = catalog_publication_images(&directory).await;
        let publication = publication_transaction(catalog_base.clone(), catalog_target.clone());
        let mismatched_lifecycle =
            lifecycle_transaction_with_catalog(catalog_base.clone(), catalog_base.clone());
        let lifecycle_journal = LifecycleJournal::at(directory.path());
        lifecycle_journal
            .create(&mismatched_lifecycle)
            .await
            .expect("persist mismatched lifecycle authority");
        let lifecycle = lifecycle_journal
            .preflight()
            .await
            .expect("preflight mismatched lifecycle authority");
        let error = select_startup_catalog_authority(
            catalog_base.storage_path(),
            false,
            Some(&publication),
            &lifecycle,
        )
        .expect_err("mismatched authorities must block startup");
        assert!(error.to_string().contains("does not match"));

        let advanced_directory =
            tempfile::tempdir().expect("create advanced startup authority fixture");
        let (advanced_base, advanced_target) =
            catalog_publication_images(&advanced_directory).await;
        let advanced_publication =
            publication_transaction(advanced_base.clone(), advanced_target.clone());
        let matching_lifecycle =
            lifecycle_transaction_with_catalog(advanced_base.clone(), advanced_target);
        let advanced_lifecycle_journal = LifecycleJournal::at(advanced_directory.path());
        advanced_lifecycle_journal
            .create(&matching_lifecycle)
            .await
            .expect("persist matching lifecycle authority");
        advanced_lifecycle_journal
            .advance(
                matching_lifecycle.id(),
                LifecycleTransactionPhase::Prepared,
                LifecycleTransactionPhase::CatalogPublished,
            )
            .await
            .expect("advance lifecycle authority past prepared");
        let lifecycle = advanced_lifecycle_journal
            .preflight()
            .await
            .expect("preflight advanced lifecycle authority");
        let error = select_startup_catalog_authority(
            advanced_base.storage_path(),
            false,
            Some(&advanced_publication),
            &lifecycle,
        )
        .expect_err("advanced lifecycle authority must reject an inner publication journal");
        assert!(error.to_string().contains("after its prepared phase"));
    }
}

mod native_startup_control_tests {
    use super::super::catalog_lock::{CatalogWriterLock, INHERITED_CATALOG_WRITER_LOCK_FD};
    use super::super::{run_with_preflight, run_with_runtime};
    use locald_utils::daemon::{self, Observation};
    use std::time::{Duration, Instant};

    // Only an explicitly selected subprocess enters this fixture. It first
    // reserves both locks, then really execs so the inherited flags match a
    // daemon restart without changing descriptors in the parallel test runner.
    #[test]
    #[allow(unsafe_code, clippy::disallowed_methods)]
    fn inherited_catalog_preflight_fixture() {
        use std::io::Write;
        use std::os::fd::OwnedFd;
        use std::os::unix::net::UnixStream;
        use std::os::unix::process::CommandExt;
        use std::process::{Command, Stdio};

        let Ok(phase) = std::env::var("LOCALD_TEST_INHERITED_CATALOG") else {
            return;
        };
        // Bound the fixture independently if the parent test is interrupted.
        unsafe { nix::libc::alarm(30) };
        if phase == "reserve" {
            let data = locald_core::storage::data_dir();
            let lease = daemon::Lease::reserve(&data).unwrap().unwrap();
            let catalog = CatalogWriterLock::acquire_at(&data.join("catalog.writer.lock")).unwrap();
            let mut command = Command::new(std::env::current_exe().unwrap());
            command
                .args([
                    "--exact",
                    "boot::tests::native_startup_control_tests::inherited_catalog_preflight_fixture",
                    "--nocapture",
                ])
                .env("LOCALD_TEST_INHERITED_CATALOG", "preflight");
            let _descriptors = locald_utils::process_spawn::ProcessSpawnBarrier::global()
                .enter_descriptor_acquisition_before(Instant::now() + Duration::from_secs(2))
                .unwrap();
            command
                .env(
                    daemon::LEASE_FD_ENV,
                    lease.prepare_exec().unwrap().to_string(),
                )
                .env(
                    INHERITED_CATALOG_WRITER_LOCK_FD,
                    catalog.prepare_for_exec().unwrap().to_string(),
                );
            let error = command.exec();
            lease.cancel_exec().unwrap();
            catalog.cancel_exec().unwrap();
            panic!("exec inherited-catalog fixture: {error}");
        }
        assert_eq!(phase, "preflight");
        run_with_preflight("inherited-catalog-test".into(), || {
            let path = std::env::var_os("LOCALD_TEST_HELPER_LIFETIME").unwrap();
            let mut lifetime = UnixStream::connect(std::path::PathBuf::from(path))?;
            let mut command = Command::new("/bin/sleep");
            command
                .arg("8")
                .stdin(Stdio::null())
                .stdout(Stdio::from(OwnedFd::from(lifetime.try_clone()?)))
                .stderr(Stdio::null())
                .env_clear();
            let mut helper = locald_utils::process_spawn::ProcessSpawnBarrier::global()
                .spawn_std_command(&mut command)?;
            drop(command);
            lifetime.write_all(b"started\n")?;
            drop(lifetime);
            // Only the helper now owns the connection's write end. Its EOF
            // proves normal helper exit without signalling a PID from a file.
            let _ = helper.wait();
            loop {
                std::thread::park();
            }
        })
        .unwrap();
    }

    #[test]
    #[allow(clippy::disallowed_methods)]
    fn inherited_catalog_is_secured_before_preflight_spawns_a_child() {
        use std::io::{ErrorKind, Read};
        use std::os::unix::net::UnixListener;

        struct OwnedDaemon(std::process::Child);
        impl Drop for OwnedDaemon {
            fn drop(&mut self) {
                if self.0.try_wait().ok().flatten().is_none() {
                    let _ = self.0.kill();
                    let deadline = Instant::now() + Duration::from_secs(2);
                    while self.0.try_wait().ok().flatten().is_none() && Instant::now() < deadline {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                }
            }
        }

        let root = tempfile::Builder::new()
            .prefix("ld-inherit-")
            .tempdir_in("/tmp")
            .unwrap();
        let data_home = root.path().join("data");
        let data = data_home.join("locald");
        let socket = root.path().join("ipc.sock");
        let lifetime_path = root.path().join("helper.sock");
        let lifetime = UnixListener::bind(&lifetime_path).unwrap();
        lifetime.set_nonblocking(true).unwrap();
        let log = std::fs::File::create(root.path().join("startup.log")).unwrap();
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "boot::tests::native_startup_control_tests::inherited_catalog_preflight_fixture",
                "--nocapture",
            ])
            .env("LOCALD_TEST_INHERITED_CATALOG", "reserve")
            .env("LOCALD_TEST_HELPER_LIFETIME", &lifetime_path)
            .env("LOCALD_SANDBOX_ACTIVE", "1")
            .env("LOCALD_SOCKET", &socket)
            .env("XDG_DATA_HOME", &data_home)
            .env("XDG_CONFIG_HOME", root.path().join("config"))
            .env_remove(daemon::LEASE_FD_ENV)
            .env_remove("LOCALD_INTERNAL_DAEMON_LAUNCH")
            .env_remove(INHERITED_CATALOG_WRITER_LOCK_FD)
            .stdout(log.try_clone().unwrap())
            .stderr(log);
        let mut daemon = OwnedDaemon(
            locald_utils::process_spawn::ProcessSpawnBarrier::global()
                .spawn_std_command(&mut command)
                .unwrap(),
        );
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut helper_lifetime = loop {
            match lifetime.accept() {
                Ok((stream, _)) => break stream,
                Err(error) if error.kind() == ErrorKind::WouldBlock => {}
                Err(error) => panic!("accept helper lifetime: {error}"),
            }
            assert!(
                daemon.0.try_wait().unwrap().is_none() && Instant::now() < deadline,
                "fixture did not spawn its helper: {}",
                std::fs::read_to_string(root.path().join("startup.log")).unwrap()
            );
            std::thread::sleep(Duration::from_millis(10));
        };
        // macOS can inherit O_NONBLOCK from the listener. A read timeout does
        // not clear that flag; establish blocking mode before bounded reads.
        helper_lifetime.set_nonblocking(false).unwrap();
        helper_lifetime
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let mut started = [0; 8];
        helper_lifetime.read_exact(&mut started).unwrap();
        assert_eq!(&started, b"started\n");
        let uid = nix::unistd::geteuid().as_raw();
        let Observation::Present(observed) = daemon::observe(&data, uid).unwrap() else {
            panic!("fixture does not own lifecycle control");
        };
        assert_eq!(observed.pid, daemon.0.id());
        assert!(!observed.ready && !socket.exists());

        // Keep results until the helper exits so even a regression leaves no
        // deliberately orphaned long-running test process behind.
        let stopped = daemon::stop(&data, uid, Duration::from_secs(3));
        let deadline = Instant::now() + Duration::from_secs(3);
        let daemon_exit = loop {
            if let Some(status) = daemon.0.try_wait().unwrap() {
                break status;
            }
            assert!(Instant::now() < deadline, "fixture did not exit after Stop");
            std::thread::sleep(Duration::from_millis(10));
        };
        let catalog = CatalogWriterLock::acquire_at(&data.join("catalog.writer.lock"));
        let read_bounded = |stream: &mut std::os::unix::net::UnixStream, timeout: Duration| {
            let read_deadline = Instant::now() + timeout;
            let mut byte = [0];
            loop {
                let Some(remaining) = read_deadline.checked_duration_since(Instant::now()) else {
                    return Err(std::io::Error::new(
                        ErrorKind::TimedOut,
                        "read deadline elapsed",
                    ));
                };
                stream.set_read_timeout(Some(remaining)).unwrap();
                match stream.read(&mut byte) {
                    Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                    other => return other,
                }
            }
        };
        let helper_before_exit = read_bounded(&mut helper_lifetime, Duration::from_millis(25));
        let still_running = matches!(
            &helper_before_exit,
            Err(error) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut)
        );
        let helper_exit = read_bounded(&mut helper_lifetime, Duration::from_secs(10));
        assert!(
            matches!(helper_exit, Ok(0)),
            "helper must exit normally within the read deadline: {helper_exit:?}; \
             earlier helper observation: {helper_before_exit:?}; Stop result: {stopped:?}"
        );

        assert!(
            stopped.unwrap(),
            "Stop confirms both ownership locks released"
        );
        assert!(daemon_exit.success());
        assert!(
            still_running,
            "the helper must outlive the daemon and catalog acquisition: {helper_before_exit:?}"
        );
        drop(catalog.expect("preflight helper must not inherit the catalog writer lock"));
        assert!(!socket.exists());
    }

    #[test]
    #[allow(unsafe_code)]
    fn runtime_construction_fixture() {
        if std::env::var_os("LOCALD_TEST_BLOCK_RUNTIME").is_none() {
            return;
        }
        // A second, process-owned bound also ends the fixture if its test dies.
        unsafe { nix::libc::alarm(30) };
        run_with_runtime(
            "blocked-runtime-test".into(),
            || Ok(()),
            || {
                let _timing = locald_utils::startup::Timing::begin("fixture.runtime_construction");
                loop {
                    std::thread::park();
                }
            },
        )
        .unwrap();
    }

    #[test]
    #[allow(clippy::disallowed_methods)]
    fn supervisor_can_stop_a_launch_stuck_constructing_its_runtime() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::Builder::new()
            .prefix("ld-runtime-")
            .tempdir_in("/tmp")
            .unwrap();
        let data = root.path().join("data/locald");
        let wrapper = root.path().join("candidate");
        let quote = |path: &std::path::Path| {
            format!("'{}'", path.display().to_string().replace('\'', "'\\''"))
        };
        std::fs::write(&wrapper, format!(
            "#!/bin/sh\nexport LOCALD_TEST_BLOCK_RUNTIME=1 LOCALD_SANDBOX_ACTIVE=1\nexport XDG_DATA_HOME={} XDG_CONFIG_HOME={} LOCALD_SOCKET={}\nexec {} --exact boot::tests::native_startup_control_tests::runtime_construction_fixture --nocapture\n",
            quote(&root.path().join("data")), quote(&root.path().join("config")),
            quote(&root.path().join("ipc.sock")), quote(&std::env::current_exe().unwrap()),
        )).unwrap();
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut attempt = daemon::launch(&data, &wrapper).unwrap().unwrap();
        let uid = nix::unistd::geteuid().as_raw();
        let deadline = Instant::now() + Duration::from_secs(10);
        let observed = loop {
            let log = std::fs::read_to_string(attempt.log()).unwrap_or_default();
            if log.contains("fixture.runtime_construction")
                && let Ok(Observation::Present(status)) = daemon::observe(&data, uid)
            {
                break status;
            }
            if Instant::now() >= deadline {
                let _ = daemon::stop(&data, uid, Duration::from_secs(3));
                panic!("runtime fixture did not enter: {log}");
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        assert!(observed.supervisor.is_some());
        assert!(!observed.ready);
        assert_eq!(observed.instance, attempt.id());
        assert!(daemon::launch(&data, &wrapper).unwrap().is_none());
        assert!(daemon::stop(&data, uid, Duration::from_secs(3)).unwrap());
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if let Some(outcome) = attempt.try_outcome().unwrap() {
                assert_eq!(outcome, daemon::LaunchOutcome::Stopped);
                break;
            }
            assert!(
                Instant::now() < deadline,
                "supervisor did not reap its candidate"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        let retained = std::fs::read_to_string(attempt.log()).unwrap();
        let operations: Vec<_> = retained
            .lines()
            .filter(|line| line.contains("fixture.runtime_construction"))
            .collect();
        assert_eq!(operations.len(), 1, "{retained}");
        assert!(!operations[0].contains("return"));
        assert!(!root.path().join("ipc.sock").exists());
        assert!(matches!(
            daemon::observe(&data, uid).unwrap(),
            Observation::Absent
        ));
        let replacement = daemon::Lease::reserve(&data)
            .unwrap()
            .expect("reaped launch releases ownership");
        drop(replacement);
    }

    // Runs only in the explicitly isolated subprocess below. The permanently
    // blocked native worker models the XPC cleanup boundary, not an async sleep.
    #[test]
    fn blocked_startup_fixture() {
        if std::env::var_os("LOCALD_TEST_BLOCK_STARTUP").is_none() {
            return;
        }
        run_with_preflight("blocked-startup-test".into(), || {
            loop {
                std::thread::park();
            }
        })
        .unwrap();
    }

    #[test]
    fn stop_exits_a_blocked_native_startup_without_application_ipc() {
        blocked_startup(false);
    }

    #[test]
    fn sigterm_exits_a_blocked_native_startup_without_application_ipc() {
        blocked_startup(true);
    }

    #[allow(clippy::disallowed_methods)]
    fn blocked_startup(signal: bool) {
        let root = tempfile::tempdir().unwrap();
        let data_home = root.path().join("data");
        let data = data_home.join("locald");
        let socket = root.path().join("ipc.sock");
        let log = std::fs::File::create(root.path().join("startup.log")).unwrap();
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "boot::tests::native_startup_control_tests::blocked_startup_fixture",
                "--nocapture",
            ])
            .env("LOCALD_TEST_BLOCK_STARTUP", "1")
            .env("LOCALD_SANDBOX_ACTIVE", "1")
            .env("LOCALD_SOCKET", &socket)
            .env("XDG_DATA_HOME", &data_home)
            .env("XDG_CONFIG_HOME", root.path().join("config"))
            .env_remove(daemon::LEASE_FD_ENV)
            .env_remove(INHERITED_CATALOG_WRITER_LOCK_FD)
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .spawn()
            .unwrap();
        let uid = nix::unistd::geteuid().as_raw();
        let deadline = Instant::now() + Duration::from_secs(10);
        let observed = loop {
            if let Ok(Observation::Present(status)) = daemon::observe(&data, uid)
                && status.stage == "checking installation"
                && std::fs::read_to_string(root.path().join("startup.log"))
                    .unwrap_or_default()
                    .contains("startup.installation_preflight")
            {
                break status;
            }
            if child.try_wait().unwrap().is_some() || Instant::now() > deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!(
                    "fixture never reached blocked startup: {}",
                    std::fs::read_to_string(root.path().join("startup.log")).unwrap()
                );
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        assert_eq!(observed.pid, child.id());
        assert!(!observed.ready);
        assert!(!socket.exists());
        assert!(
            daemon::launch(&data, std::path::Path::new("/does-not-exist"))
                .unwrap()
                .is_none()
        );
        let stopped = Instant::now();
        if signal {
            nix::sys::signal::kill(
                nix::unistd::Pid::from_raw(i32::try_from(child.id()).unwrap()),
                nix::sys::signal::Signal::SIGTERM,
            )
            .unwrap();
        } else {
            daemon::stop(&data, uid, Duration::from_secs(3)).unwrap();
        }
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                assert!(status.success());
                break;
            }
            if stopped.elapsed() > Duration::from_secs(3) {
                let _ = child.kill();
                let _ = child.wait();
                panic!("Stop did not end blocked startup");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            !socket.exists(),
            "no request listener or project activation after early Stop"
        );
        assert!(matches!(
            daemon::observe(&data, uid).unwrap(),
            Observation::Absent
        ));
        let retained = std::fs::read_to_string(root.path().join("startup.log")).unwrap();
        let preflight_records: Vec<_> = retained
            .lines()
            .filter(|line| line.contains("startup.installation_preflight"))
            .collect();
        assert_eq!(preflight_records.len(), 1, "{retained}");
        assert!(preflight_records[0].contains("operation_id"), "{retained}");
        assert!(preflight_records[0].contains("invocation_id"), "{retained}");
        assert!(
            !preflight_records[0].contains("return"),
            "a terminated blocked worker must not claim its operation returned: {retained}"
        );
    }
}
