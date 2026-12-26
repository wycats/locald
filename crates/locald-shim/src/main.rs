use anyhow::{Context, Result};
use clap::{Args, Parser, Subcommand};
use listeners::get_all;
#[cfg(feature = "experimental-containers")]
use nix::sys::signal::{Signal, kill};
#[cfg(feature = "experimental-containers")]
use nix::unistd::Pid;
use nix::unistd::{Gid, Uid};
use std::env;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};

#[derive(Debug, Parser)]
#[command(name = "locald-shim")]
#[command(about = "Privileged helper for locald (internal protocol)")]
#[command(disable_help_subcommand = true)]
struct Cli {
    /// Print the shim version and exit.
    #[arg(long = "shim-version", action = clap::ArgAction::SetTrue)]
    shim_version: bool,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Execute an OCI bundle.
    #[cfg(feature = "experimental-containers")]
    Bundle {
        #[command(subcommand)]
        command: BundleCommand,
    },

    /// Bind a privileged TCP port and pass the FD over a unix socket.
    Bind(BindArgs),

    /// Privileged admin operations.
    Admin {
        #[command(subcommand)]
        command: AdminCommand,
    },

    /// Debug helpers.
    Debug {
        #[command(subcommand)]
        command: DebugCommand,
    },
}

#[cfg(feature = "experimental-containers")]
#[derive(Debug, Subcommand)]
enum BundleCommand {
    /// Run a bundle as the container init process.
    Run(BundleRunArgs),
}

#[cfg(feature = "experimental-containers")]
#[derive(Debug, Args)]
struct BundleRunArgs {
    /// Path to OCI bundle directory.
    #[arg(long)]
    bundle: PathBuf,

    /// Container identifier.
    #[arg(long)]
    id: String,
}

#[derive(Debug, Args)]
struct BindArgs {
    port: u16,
    socket_path: PathBuf,
}

#[derive(Debug, Subcommand)]
enum AdminCommand {
    /// Synchronize /etc/hosts section for locald domains.
    SyncHosts(AdminSyncHostsArgs),

    /// Non-destructive self-check proving the shim can run with privileges.
    SelfCheck,

    /// Recursively remove a locald-managed directory.
    #[cfg(feature = "experimental-containers")]
    Cleanup(AdminCleanupArgs),

    /// Cgroup v2 operations.
    #[cfg(feature = "experimental-containers")]
    Cgroup {
        #[command(subcommand)]
        command: AdminCgroupCommand,
    },
}

#[derive(Debug, Args)]
struct AdminSyncHostsArgs {
    domains: Vec<String>,
}

#[cfg(feature = "experimental-containers")]
#[derive(Debug, Args)]
struct AdminCleanupArgs {
    path: PathBuf,
}

#[cfg(feature = "experimental-containers")]
#[derive(Debug, Subcommand)]
enum AdminCgroupCommand {
    /// Establish the locald cgroup root (systemd Anchor or direct Driver).
    Setup,

    /// Kill all processes in a locald-managed cgroup and prune it.
    Kill(AdminCgroupKillArgs),
}

#[cfg(feature = "experimental-containers")]
#[derive(Debug, Args)]
struct AdminCgroupKillArgs {
    /// Absolute cgroupsPath (as used by OCI linux.cgroupsPath), e.g.
    /// /locald.slice/locald-default.slice/service-project-web.scope
    #[arg(long)]
    path: String,
}

#[derive(Debug, Subcommand)]
enum DebugCommand {
    /// Show processes listening on a port (requires root for full visibility).
    Port(DebugPortArgs),
}

#[derive(Debug, Args)]
struct DebugPortArgs {
    port: u16,
}

#[cfg(feature = "experimental-containers")]
fn run_bundle(bundle_path: &Path, container_id: &str) -> Result<i32> {
    let canonical_bundle_path = bundle_path
        .canonicalize()
        .with_context(|| format!("Failed to canonicalize bundle path: {bundle_path:?}"))?;

    // Keep container state inside the bundle directory to remain sandboxed/cleanup-able.
    let state_root = canonical_bundle_path.join(".locald-shim-state");
    std::fs::create_dir_all(&state_root).context("Failed to create shim state root")?;

    let mut container = libcontainer::container::builder::ContainerBuilder::new(
        container_id.to_string(),
        libcontainer::syscall::syscall::SyscallType::Linux,
    )
    .with_root_path(&state_root)?
    .as_init(&canonical_bundle_path)
    .with_systemd(false)
    .with_detach(false)
    .build()?;

    container.start()?;

    let init_pid = container
        .pid()
        .ok_or_else(|| anyhow::anyhow!("libcontainer did not report an init pid"))?;

    let init_pid_raw = init_pid.as_raw();

    // Forward termination-ish signals to the container init process.
    let mut signals = signal_hook::iterator::Signals::new([
        signal_hook::consts::SIGTERM,
        signal_hook::consts::SIGINT,
        signal_hook::consts::SIGQUIT,
        signal_hook::consts::SIGHUP,
    ])
    .context("Failed to register signal handlers")?;

    std::thread::spawn(move || {
        for sig in signals.forever() {
            // Avoid nix::Pid type mismatches (libcontainer depends on a different nix).
            // libc::kill uses the raw pid_t.
            unsafe {
                let _ = libc::kill(init_pid_raw, sig);
            }
        }
    });

    // Wait for the container init process to exit.
    loop {
        let mut status: libc::c_int = 0;
        let res = unsafe { libc::waitpid(init_pid_raw, &mut status, 0) };

        if res < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }

            let _ = std::fs::remove_dir_all(container.root);
            return Err(anyhow::anyhow!("waitpid failed: {err}"));
        }

        // Decode wait status. This is the traditional waitpid encoding:
        // - exited: (status & 0x7f) == 0, code = (status >> 8) & 0xff
        // - signaled: (status & 0x7f) != 0 && (status & 0x7f) != 0x7f
        let status_i32 = status as i32;
        let low = status_i32 & 0x7f;

        if low == 0 {
            let code = (status_i32 >> 8) & 0xff;
            let _ = std::fs::remove_dir_all(container.root);
            return Ok(code);
        }

        // Stopped/continued: keep waiting.
        if low == 0x7f {
            continue;
        }

        let _ = std::fs::remove_dir_all(container.root);
        return Ok(128 + low);
    }
}

fn check_port(port: u16) -> Result<()> {
    println!("Checking port {}...", port);

    let listeners = get_all()
        .map_err(|e| anyhow::anyhow!(e.to_string()))
        .context("Failed to get system listeners")?;

    let mut found = false;
    let mut printed_header = false;

    for listener in listeners {
        if listener.socket.port() == port {
            if !printed_header {
                println!("{:<10} {:<20} {:<20}", "PID", "NAME", "ADDRESS");
                printed_header = true;
            }
            found = true;
            println!(
                "{:<10} {:<20} {:<20}",
                listener.process.pid, listener.process.name, listener.socket
            );
        }
    }

    if !found {
        println!("No process found listening on port {}.", port);
    }

    Ok(())
}

#[cfg(feature = "experimental-containers")]
#[allow(clippy::disallowed_methods)]
fn is_systemd_present() -> bool {
    // A common failure mode in CI/containers is that systemd-related files exist on disk,
    // but systemd is not actually PID 1.
    use std::io::Read;

    let mut buf = String::new();
    let Ok(mut f) = std::fs::File::open("/proc/1/comm") else {
        return false;
    };

    if f.read_to_string(&mut buf).is_err() {
        return false;
    }

    buf.trim() == "systemd"
}

#[cfg(feature = "experimental-containers")]
fn ensure_cgroup2_mount() -> Result<()> {
    // Heuristic: cgroup v2 exposes these files at the mount root.
    let root = Path::new("/sys/fs/cgroup");
    if !root.join("cgroup.controllers").exists() {
        anyhow::bail!(
            "/sys/fs/cgroup does not look like a cgroup v2 mount (missing cgroup.controllers)"
        );
    }
    Ok(())
}

#[cfg(feature = "experimental-containers")]
fn looks_like_systemctl_connectivity_failure(stderr: &str) -> bool {
    // What we see in containers when PID 1 is systemd (host) but the
    // container doesn't have access to systemd's private socket / D-Bus transport.
    let s = stderr.to_lowercase();
    s.contains("failed to connect to system scope bus")
        || s.contains("failed to connect to bus")
        || s.contains("no such file or directory")
}

#[cfg(feature = "experimental-containers")]
#[allow(clippy::disallowed_methods)]
fn write_file(path: &Path, contents: &str) -> Result<()> {
    std::fs::write(path, contents).with_context(|| format!("Failed to write {}", path.display()))
}

#[cfg(feature = "experimental-containers")]
#[allow(clippy::disallowed_methods)]
fn read_to_string(path: &Path) -> Result<String> {
    std::fs::read_to_string(path).with_context(|| format!("Failed to read {}", path.display()))
}

#[cfg(feature = "experimental-containers")]
fn enable_controllers(parent: &Path) -> Result<()> {
    let controllers_path = parent.join("cgroup.controllers");
    let subtree_control_path = parent.join("cgroup.subtree_control");

    let controllers = read_to_string(&controllers_path)?;
    let mut tokens = Vec::new();
    for c in controllers.split_whitespace() {
        tokens.push(format!("+{c}"));
    }

    if tokens.is_empty() {
        // Not necessarily an error, but it means there's nothing to enable.
        return Ok(());
    }

    let value = tokens.join(" ");
    write_file(&subtree_control_path, &value)
}

#[cfg(feature = "experimental-containers")]
#[allow(clippy::disallowed_methods)]
pub(crate) fn cgroup_setup_systemd() -> Result<()> {
    // Write /etc/systemd/system/locald.slice
    let unit_path = Path::new("/etc/systemd/system/locald.slice");
    let unit = "[Unit]\nDescription=Locald Container Runtime Root\n\n[Slice]\nDelegate=yes\n";
    write_file(unit_path, unit)?;

    // Reload systemd so the slice exists.
    let output = std::process::Command::new("systemctl")
        .arg("daemon-reload")
        .output()
        .context("Failed to execute systemctl daemon-reload")?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!(
            "systemctl daemon-reload failed: {}\nstderr: {}",
            output.status,
            stderr.trim()
        );
    }

    // Ensure the slice is actually realized in the cgroup tree.
    let output = std::process::Command::new("systemctl")
        .arg("start")
        .arg("locald.slice")
        .output()
        .context("Failed to execute systemctl start locald.slice")?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!(
            "systemctl start locald.slice failed: {}\nstderr: {}",
            output.status,
            stderr.trim()
        );
    }

    Ok(())
}

#[cfg(feature = "experimental-containers")]
pub(crate) fn cgroup_setup_driver() -> Result<()> {
    ensure_cgroup2_mount()?;
    let root = Path::new("/sys/fs/cgroup");

    // Create /sys/fs/cgroup/locald
    let locald_root = root.join("locald");
    std::fs::create_dir_all(&locald_root)
        .with_context(|| format!("Failed to create {}", locald_root.display()))?;

    // Enable controllers for nesting.
    // 1) Enable at the root
    enable_controllers(root)?;
    // 2) Propagate into /locald
    enable_controllers(&locald_root)?;

    Ok(())
}

#[cfg(feature = "experimental-containers")]
pub(crate) fn cgroup_setup() -> Result<()> {
    if is_systemd_present() {
        match cgroup_setup_systemd() {
            Ok(()) => {
                // Best-effort check: locald.slice should now exist.
                let slice = Path::new("/sys/fs/cgroup/locald.slice");
                if !slice.exists() {
                    // If systemd didn't materialize the slice inside this environment,
                    // fall back to the direct driver setup.
                    cgroup_setup_driver()
                        .context("systemd setup completed but locald.slice did not appear")?;
                }
                Ok(())
            }
            Err(systemd_err) => {
                // systemd may be PID 1 (host) but systemctl is unusable inside this environment.
                // Try direct setup; if that fails, return a combined, actionable error.
                let sysmsg = systemd_err.to_string();

                match cgroup_setup_driver() {
                    Ok(()) => Ok(()),
                    Err(driver_err) => {
                        let mut ctx = String::from(
                            "systemd is PID 1 but systemctl appears unusable in this environment; falling back to direct cgroup setup also failed",
                        );

                        if looks_like_systemctl_connectivity_failure(&sysmsg) {
                            ctx.push_str(
                                ". This is common inside containers where systemd sockets are not available.",
                            );
                        }

                        ctx.push_str(" You may need to run `locald admin setup` on the host.");

                        Err(driver_err)
                            .with_context(|| ctx)
                            .with_context(|| format!("systemd setup error was: {sysmsg}"))
                    }
                }
            }
        }
    } else {
        cgroup_setup_driver()
    }
}

#[cfg(feature = "experimental-containers")]
fn validate_locald_cgroup_path(path: &str) -> Result<()> {
    if !path.starts_with('/') {
        anyhow::bail!("cgroup path must be absolute (start with /)");
    }

    // Guardrails: only allow locald-managed roots.
    if !(path.starts_with("/locald.slice/") || path.starts_with("/locald/")) {
        anyhow::bail!("refusing to operate on non-locald cgroup path: {path}");
    }

    // Disallow parent traversal.
    if path.split('/').any(|c| c == "..") {
        anyhow::bail!("cgroup path must not contain ..");
    }

    Ok(())
}

#[cfg(feature = "experimental-containers")]
fn cgroup_mount_path(cgroups_path: &str) -> Result<PathBuf> {
    validate_locald_cgroup_path(cgroups_path)?;
    let rel = cgroups_path.trim_start_matches('/');
    Ok(Path::new("/sys/fs/cgroup").join(rel))
}

#[cfg(feature = "experimental-containers")]
fn collect_cgroup_dirs(root: &Path) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    if !root.exists() {
        return Ok(out);
    }

    out.push(root.to_path_buf());
    for entry in std::fs::read_dir(root)
        .with_context(|| format!("Failed to read cgroup directory {}", root.display()))?
    {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            out.extend(collect_cgroup_dirs(&path)?);
        }
    }
    Ok(out)
}

#[cfg(feature = "experimental-containers")]
fn kill_all_pids_in_dir(dir: &Path) -> Result<()> {
    let procs_path = dir.join("cgroup.procs");
    if !procs_path.exists() {
        return Ok(());
    }

    let content = read_to_string(&procs_path)?;
    for line in content.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }

        let pid_i32: i32 = line
            .parse()
            .with_context(|| format!("Invalid pid in {}: {line}", procs_path.display()))?;

        // Best-effort kill; ignore ESRCH.
        match kill(Pid::from_raw(pid_i32), Signal::SIGKILL) {
            Ok(()) => {}
            Err(nix::errno::Errno::ESRCH) => {}
            Err(e) => {
                return Err(anyhow::anyhow!(
                    "Failed to SIGKILL pid {pid_i32} from {}: {e}",
                    procs_path.display()
                ));
            }
        }
    }
    Ok(())
}

#[cfg(feature = "experimental-containers")]
pub(crate) fn cgroup_kill_and_prune(cgroups_path: &str) -> Result<()> {
    ensure_cgroup2_mount()?;
    let dir = cgroup_mount_path(cgroups_path)?;

    if !dir.exists() {
        // Already gone, nothing to do.
        return Ok(());
    }

    let kill_path = dir.join("cgroup.kill");
    if kill_path.exists() {
        // Preferred: kernel-level kill of entire subtree.
        write_file(&kill_path, "1")?;
    } else {
        // Fallback: recursively enumerate cgroup.procs and SIGKILL.
        // Note: this is a best-effort implementation; it is intentionally conservative and
        // avoids freezer semantics.
        let dirs = collect_cgroup_dirs(&dir)?;
        for d in dirs.into_iter().rev() {
            kill_all_pids_in_dir(&d)?;
        }
    }

    // Best-effort cleanup.
    if let Err(e) = std::fs::remove_dir_all(&dir) {
        return Err(anyhow::anyhow!(e)).context("Failed to remove cgroup directory after kill");
    }

    Ok(())
}

pub(crate) fn update_hosts_file(domains: &[String]) -> Result<()> {
    update_hosts_file_at(Path::new("/etc/hosts"), domains)
}

fn update_hosts_file_at(path: &Path, domains: &[String]) -> Result<()> {
    let host_set = locald_hosts::HostSet::try_from_strings(domains.iter().map(String::as_str))
        .context("refusing invalid locald hosts-file domain set")?;
    locald_hosts::replace_hosts_file(path, &host_set)
        .with_context(|| format!("Failed to atomically replace {}", path.display()))
}

fn main() -> Result<()> {
    // Sanitize environment: Unset LOCALD_SHIM_ACTIVE to prevent spoofing
    // SAFETY: This is safe because we are single-threaded at this point.
    unsafe {
        env::remove_var("LOCALD_SHIM_ACTIVE");
    }

    let cli = Cli::parse();
    if cli.shim_version {
        println!("{}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }

    let Some(command) = cli.command else {
        // clap will print help for `--help`; this is just for the no-args case.
        anyhow::bail!("Missing command. Run with --help for usage.");
    };

    // Determine the real user (who ran the shim)
    let _real_uid = Uid::current();
    let _real_gid = Gid::current();

    // We expect to be setuid root
    let effective_uid = Uid::effective();
    if !effective_uid.is_root() {
        // If not root, we cannot perform privileged operations.
        // We must NOT exec locald, as that creates a loop if locald called us.
        eprintln!("locald-shim must be setuid root to function.");
        eprintln!("Current effective UID: {}", effective_uid);
        eprintln!("Please run sudo locald admin setup to fix permissions.");
        std::process::exit(1);
    }

    match command {
        #[cfg(feature = "experimental-containers")]
        Commands::Bundle {
            command: BundleCommand::Run(args),
        } => {
            let code = run_bundle(&args.bundle, &args.id)?;
            std::process::exit(code);
        }
        Commands::Bind(args) => {
            // Case: Bind - Run as root
            // Bind a privileged port and pass the FD to locald via Unix socket.
            let listener = std::net::TcpListener::bind(format!("0.0.0.0:{}", args.port))
                .with_context(|| format!("Failed to bind to port {}", args.port))?;

            let stream =
                std::os::unix::net::UnixStream::connect(&args.socket_path).with_context(|| {
                    format!("Failed to connect to socket {}", args.socket_path.display())
                })?;

            let fd = listener.as_raw_fd();
            let stream_fd = stream.as_raw_fd();

            let iov = [std::io::IoSlice::new(b"fd")];
            let cmsgs = [nix::sys::socket::ControlMessage::ScmRights(&[fd])];

            nix::sys::socket::sendmsg::<nix::sys::socket::UnixAddr>(
                stream_fd,
                &iov,
                &cmsgs,
                nix::sys::socket::MsgFlags::empty(),
                None,
            )
            .context("Failed to send file descriptor")?;

            Ok(())
        }
        Commands::Admin {
            command: AdminCommand::SyncHosts(args),
        } => {
            update_hosts_file(&args.domains)?;
            Ok(())
        }
        Commands::Admin {
            command: AdminCommand::SelfCheck,
        } => {
            // At this point we already verified effective UID is root.
            // Perform a minimal, non-destructive probe to catch common “looks installed
            // but can’t actually do privileged work” failures (e.g. nosuid setuid ignored).
            //
            // Keep this intentionally conservative: it should not create long-lived state.
            #[cfg(feature = "experimental-containers")]
            {
                let root = Path::new("/sys/fs/cgroup");
                let controllers = root.join("cgroup.controllers");
                if controllers.exists() {
                    let _ = read_to_string(&controllers)
                        .context("Failed to read /sys/fs/cgroup/cgroup.controllers")?;
                }
            }

            Ok(())
        }
        #[cfg(feature = "experimental-containers")]
        Commands::Admin {
            command: AdminCommand::Cleanup(args),
        } => {
            let path = &args.path;

            if !path.is_absolute() {
                anyhow::bail!("Cleanup path must be absolute");
            }

            let is_safe = path.components().any(|c| c.as_os_str() == ".locald");
            if !is_safe {
                anyhow::bail!("Cleanup path must be within a .locald directory");
            }

            std::fs::remove_dir_all(path).context("Failed to remove directory")?;
            Ok(())
        }
        #[cfg(feature = "experimental-containers")]
        Commands::Admin {
            command:
                AdminCommand::Cgroup {
                    command: AdminCgroupCommand::Setup,
                },
        } => {
            cgroup_setup()?;
            Ok(())
        }
        #[cfg(feature = "experimental-containers")]
        Commands::Admin {
            command:
                AdminCommand::Cgroup {
                    command: AdminCgroupCommand::Kill(args),
                },
        } => {
            cgroup_kill_and_prune(&args.path)?;
            Ok(())
        }
        Commands::Debug {
            command: DebugCommand::Port(args),
        } => {
            check_port(args.port)?;
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Cli, update_hosts_file_at};
    use clap::Parser;

    #[test]
    fn stable_subcommands_parse_and_retired_subcommands_are_rejected() {
        assert!(Cli::try_parse_from(["locald-shim", "--shim-version"]).is_ok());
        assert!(Cli::try_parse_from(["locald-shim", "bind", "80", "/tmp/fd.sock"]).is_ok());
        assert!(
            Cli::try_parse_from(["locald-shim", "admin", "sync-hosts", "app.localhost"]).is_ok()
        );
        assert!(Cli::try_parse_from(["locald-shim", "admin", "self-check"]).is_ok());
        assert!(Cli::try_parse_from(["locald-shim", "debug", "port", "80"]).is_ok());

        assert!(Cli::try_parse_from(["locald-shim", "admin", "trust"]).is_err());
        assert!(Cli::try_parse_from(["locald-shim", "admin", "install-polkit"]).is_err());
    }

    #[test]
    fn container_and_cgroup_subcommands_follow_feature_gate() {
        let bundle = Cli::try_parse_from([
            "locald-shim",
            "bundle",
            "run",
            "--bundle",
            "/tmp/b",
            "--id",
            "svc",
        ]);
        let cgroup = Cli::try_parse_from(["locald-shim", "admin", "cgroup", "setup"]);
        let cleanup = Cli::try_parse_from(["locald-shim", "admin", "cleanup", "/tmp/.locald/x"]);

        #[cfg(feature = "experimental-containers")]
        {
            assert!(bundle.is_ok());
            assert!(cgroup.is_ok());
            assert!(cleanup.is_ok());
        }

        #[cfg(not(feature = "experimental-containers"))]
        {
            assert!(bundle.is_err());
            assert!(cgroup.is_err());
            assert!(cleanup.is_err());
        }
    }

    #[test]
    fn empty_host_sync_removes_the_managed_section_atomically() {
        let directory = tempfile::tempdir().expect("create hosts fixture directory");
        let path = directory.path().join("hosts");
        let current =
            "127.0.0.1 localhost\n# BEGIN locald\n127.0.0.1 old.localhost\n# END locald\n";
        std::fs::write(&path, current).expect("write hosts fixture");

        update_hosts_file_at(&path, &[]).expect("remove managed host set");
        let updated = std::fs::read_to_string(&path).expect("read hosts fixture");

        assert_eq!(updated, "127.0.0.1 localhost\n");
        update_hosts_file_at(&path, &[]).expect("empty host sync remains idempotent");
        assert_eq!(
            std::fs::read_to_string(&path).expect("reread hosts fixture"),
            updated
        );
    }

    #[test]
    fn nonempty_host_sync_replaces_the_complete_managed_set() {
        let directory = tempfile::tempdir().expect("create hosts fixture directory");
        let path = directory.path().join("hosts");
        let current =
            "127.0.0.1 localhost\n# BEGIN locald\n127.0.0.1 old.localhost\n# END locald\n";
        std::fs::write(&path, current).expect("write hosts fixture");

        update_hosts_file_at(&path, &["custom.example.test".to_owned()])
            .expect("replace complete host set");
        let updated = std::fs::read_to_string(&path).expect("read hosts fixture");

        assert!(!updated.contains("old.localhost"));
        assert!(updated.contains("127.0.0.1 custom.example.test"));
        assert_eq!(updated.matches("# BEGIN locald").count(), 1);
    }

    #[test]
    fn host_sync_rejects_malformed_positional_domains_before_writing() {
        let directory = tempfile::tempdir().expect("create hosts fixture directory");
        let path = directory.path().join("hosts");
        let current = "127.0.0.1 localhost\n";
        std::fs::write(&path, current).expect("write hosts fixture");

        let error = update_hosts_file_at(
            &path,
            &["app.localhost\n127.0.0.1 injected.example".to_owned()],
        )
        .expect_err("newline injection must be rejected");

        assert!(
            error
                .to_string()
                .contains("invalid locald hosts-file domain set")
        );
        assert_eq!(
            std::fs::read_to_string(path).expect("read unchanged hosts fixture"),
            current
        );
    }
}
