use anyhow::{Context, Result};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use xshell::{Shell, cmd};

use crate::{ci, docs, util};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CheckOptions {
    pub full: bool,
    pub rust: bool,
    pub dashboard: bool,
    pub docs: bool,
    pub vscode: bool,
    pub tripwire: bool,
    pub pre_push: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResolvedLanes {
    pub dashboard: bool,
    pub docs: bool,
    pub vscode: bool,
    pub rust: bool,
    pub full: bool,
    pub tripwire: bool,
    pub pre_push: bool,
}

impl CheckOptions {
    #[cfg(test)]
    pub const fn all(full: bool) -> Self {
        Self {
            full,
            rust: false,
            dashboard: false,
            docs: false,
            vscode: false,
            tripwire: false,
            pre_push: false,
        }
    }

    pub const fn resolved_lanes(self) -> ResolvedLanes {
        let any_lane = self.rust || self.dashboard || self.docs || self.vscode;
        if !any_lane {
            ResolvedLanes {
                dashboard: true,
                docs: true,
                vscode: self.full,
                rust: true,
                full: self.full,
                tripwire: self.tripwire,
                pre_push: self.pre_push,
            }
        } else {
            ResolvedLanes {
                dashboard: self.dashboard,
                docs: self.docs,
                vscode: self.vscode,
                rust: self.rust,
                full: self.full,
                tripwire: self.tripwire,
                pre_push: self.pre_push,
            }
        }
    }
}

pub fn run(sh: &Shell, opts: CheckOptions) -> Result<()> {
    let lanes = opts.resolved_lanes();
    println!(
        "Running checks (dashboard={}, docs={}, vscode={}, rust={}, full={}, tripwire={}, pre_push={})...",
        lanes.dashboard,
        lanes.docs,
        lanes.vscode,
        lanes.rust,
        lanes.full,
        lanes.tripwire,
        lanes.pre_push
    );

    if lanes.dashboard {
        run_dashboard(sh)?;
    }
    if lanes.docs {
        run_docs(sh)?;
    }
    if lanes.vscode {
        run_vscode(sh)?;
    }
    if lanes.rust {
        run_rust(sh, lanes.full, lanes.tripwire, lanes.pre_push)?;
    }

    println!("All checks passed.");
    Ok(())
}

fn run_dashboard(sh: &Shell) -> Result<()> {
    println!("Running dashboard checks...");
    let repo_root = sh.current_dir();
    ensure_pnpm_deps(
        sh,
        &repo_root,
        &repo_root.join("locald-dashboard"),
        "locald-dashboard",
    )?;
    cmd!(sh, "pnpm --filter locald-dashboard lint").run()?;
    cmd!(sh, "pnpm --filter locald-dashboard check").run()?;
    cmd!(sh, "pnpm --filter locald-dashboard build").run()?;
    Ok(())
}

fn run_docs(sh: &Shell) -> Result<()> {
    println!("Running docs checks...");
    docs::verify_docs(sh)?;

    let repo_root = sh.current_dir();
    ensure_pnpm_deps(
        sh,
        &repo_root,
        &repo_root.join("locald-docs"),
        "locald-docs",
    )?;
    let docs_dist = repo_root.join("locald-docs/dist");

    cmd!(sh, "pnpm --filter locald-docs build")
        .env("LOCALD_DOCS_CHANNEL", "stable")
        .run()?;
    verify_docs_channel_output(&docs_dist, "stable")?;

    cmd!(sh, "pnpm --filter locald-docs build")
        .env("LOCALD_DOCS_CHANNEL", "nightly")
        .run()?;
    verify_docs_channel_output(&docs_dist, "nightly")?;
    Ok(())
}

fn verify_docs_channel_output(docs_dist: &Path, channel: &str) -> Result<()> {
    match channel {
        "stable" => {
            anyhow::ensure!(
                !docs_dist.join("experimental").exists(),
                "stable docs build must not emit dist/experimental"
            );
            anyhow::ensure!(
                !docs_dist.join("reference/builds").exists(),
                "stable docs build must not emit feature-gated dist/reference/builds"
            );
        }
        "nightly" => {
            anyhow::ensure!(
                docs_dist.join("experimental/builds/index.html").is_file(),
                "nightly docs build must emit dist/experimental/builds/index.html"
            );
        }
        other => anyhow::bail!("unknown docs channel `{other}`"),
    }
    Ok(())
}

fn run_vscode(sh: &Shell) -> Result<()> {
    println!("Running VS Code extension checks...");
    let repo_root = sh.current_dir();
    let vscode_dir = repo_root.join("locald-vscode");

    ensure_pnpm_deps(sh, &repo_root, &vscode_dir, "locald-vscode")?;

    let out_dir = vscode_dir.join("out");
    if out_dir.exists() {
        std::fs::remove_dir_all(&out_dir)
            .with_context(|| format!("Failed to clean {}", out_dir.display()))?;
    }
    cmd!(sh, "pnpm --filter locald-vscode test").run()?;

    Ok(())
}

fn run_rust(sh: &Shell, full: bool, tripwire: bool, pre_push: bool) -> Result<()> {
    let effective_pre_push = if pre_push && !full {
        let on_main = cmd!(sh, "git rev-parse --abbrev-ref HEAD")
            .quiet()
            .read()
            .is_ok_and(|branch| branch.trim() == "main");
        if on_main {
            println!("On main branch; running full Rust check suite...");
            false
        } else {
            true
        }
    } else {
        false
    };

    let changed_files = if effective_pre_push {
        changed_files_against_origin_main(sh)
    } else {
        None
    };

    if effective_pre_push
        && let Some(files) = changed_files.as_deref()
        && should_skip_rust_for_host_os(files, std::env::consts::OS)
    {
        println!(
            "Only non-host-platform crate changes detected on {}; deferring cross-platform verification to CI.",
            std::env::consts::OS
        );
        return Ok(());
    }

    if tripwire {
        ci::tripwire(sh, "origin/main".to_string())?;
    }

    println!("Running rustfmt...");
    cmd!(sh, "cargo fmt --all -- --check").run()?;

    println!("Checking generated TypeScript wire types...");
    crate::wire_types::run(sh, true)?;

    let target_root = cargo_target_dir(sh)?;
    let _bindgen_env = prepare_macos_bindgen_env(sh);
    let _embedded_env = prepare_embedded_binaries(sh, &target_root)?;

    println!("Running clippy...");
    cmd!(sh, "cargo clippy -- -D warnings").run()?;
    #[cfg(target_os = "macos")]
    cmd!(
        sh,
        "cargo clippy -p locald-agent -p locald-helper -p locald-helper-protocol -- -D warnings"
    )
    .run()?;

    let use_nextest = has_cargo_nextest(sh);
    if effective_pre_push {
        if use_nextest {
            println!("Running workspace unit tests (pre-push fast tier via cargo-nextest)...");
            cmd!(sh, "cargo nextest run --lib --bins").run()?;
        } else {
            println!("Running workspace unit tests (pre-push fast tier via cargo test)...");
            cmd!(sh, "cargo test --lib --bins").run()?;
        }

        if should_run_stable_cli_snapshots(changed_files.as_deref()) {
            if use_nextest {
                println!("Running stable CLI snapshot tests (locald-cli changed)...");
                cmd!(sh, "cargo nextest run -p locald-cli --test cli").run()?;
            } else {
                println!("Running stable CLI snapshot tests (locald-cli changed)...");
                cmd!(sh, "cargo test -p locald-cli --test cli").run()?;
            }
        }
        return Ok(());
    }

    if use_nextest {
        println!("Running unit & integration tests (default features via cargo-nextest)...");
        cmd!(sh, "cargo nextest run --tests").run()?;
    } else {
        println!("Running unit & integration tests (default features via cargo test)...");
        cmd!(sh, "cargo test --tests").run()?;
    }

    let locald = target_root.join("debug/locald");
    println!("Running IPC verification...");
    let sandbox = CheckSandbox::reserve()?;
    verify_ipc_ping(sh, &locald, sandbox.name())?;
    drop(sandbox);

    // Only targets whose behavior changes under --all-features need a second
    // feature-unified test pass.
    if use_nextest {
        println!("Running experimental CLI tests (locald-cli --all-features via cargo-nextest)...");
        cmd!(
            sh,
            "cargo nextest run -p locald-cli --all-features --bin locald --test cli --test plugin_commands --test plugin_e2e --test regression_symlinks"
        )
        .run()?;
    } else {
        println!("Running experimental CLI tests (locald-cli --all-features via cargo test)...");
        cmd!(
            sh,
            "cargo test -p locald-cli --all-features --bin locald --test cli --test plugin_commands --test plugin_e2e --test regression_symlinks"
        )
        .run()?;
    }

    if full {
        println!("Running full checks (sudo + e2e)...");
        #[cfg(target_os = "linux")]
        let _container_shim_guard = {
            println!("Building container-enabled Linux shim for full E2E checks...");
            cmd!(
                sh,
                "cargo build -p locald-shim --features experimental-containers"
            )
            .run()?;
            let shim_copy = target_root.join("debug/locald-shim-containers");
            std::fs::copy(target_root.join("debug/locald-shim"), &shim_copy)?;
            sh.push_env("LOCALD_PREBUILT_SHIM_PATH", shim_copy)
        };
        cmd!(sh, "cargo build -p locald-cli --all-features").run()?;

        println!("Installing privileged shim (requires sudo)...");
        cmd!(sh, "sudo {locald} --sandbox=prepush admin setup").run()?;
        cmd!(sh, "sudo {locald} --sandbox=prepush admin setup").run()?;

        cmd!(sh, "cargo test -p locald-e2e --tests --all-features").run()?;
    }

    Ok(())
}

fn changed_files_against_origin_main(sh: &Shell) -> Option<Vec<String>> {
    let diff = cmd!(sh, "git diff --name-only origin/main...HEAD")
        .quiet()
        .read()
        .ok()?;
    Some(
        diff.lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(ToOwned::to_owned)
            .collect(),
    )
}

fn is_rust_lane_path(path: &str) -> bool {
    path.ends_with(".rs")
        || path == "Cargo.toml"
        || path == "Cargo.lock"
        || path.ends_with("/Cargo.toml")
        || path.ends_with("/Cargo.lock")
        || path == "clippy.toml"
        || path.starts_with("rust-toolchain")
        || path.starts_with(".cargo/")
        || path == ".config/nextest.toml"
        || path == "docs/surface/cli-manifest.json"
}

fn should_skip_rust_for_host_os(changed_files: &[String], host_os: &str) -> bool {
    let rust_files: Vec<&str> = changed_files
        .iter()
        .map(String::as_str)
        .filter(|path| is_rust_lane_path(path))
        .collect();
    if rust_files.is_empty() {
        return false;
    }

    match host_os {
        "macos" => rust_files.iter().all(|path| {
            path.starts_with("crates/locald-shim/") || path.starts_with("e2e/rust/locald-e2e/")
        }),
        "linux" => rust_files.iter().all(|path| {
            path.starts_with("crates/locald-agent/") || path.starts_with("crates/locald-helper/")
        }),
        _ => false,
    }
}

fn should_run_stable_cli_snapshots(changed_files: Option<&[String]>) -> bool {
    let Some(files) = changed_files else {
        // Fail-safe: if git diff against origin/main is unavailable, run the CLI snapshots.
        return true;
    };
    files.iter().any(|path| {
        path.starts_with("crates/locald-cli/") || path == "docs/surface/cli-manifest.json"
    })
}

fn cargo_target_dir(sh: &Shell) -> Result<PathBuf> {
    if let Some(dir) = std::env::var_os("CARGO_TARGET_DIR").filter(|value| !value.is_empty()) {
        return Ok(sh.current_dir().join(dir));
    }
    let metadata = cmd!(sh, "cargo metadata --no-deps --format-version 1").read()?;
    let json: serde_json::Value = serde_json::from_str(&metadata)?;
    let target_dir = json
        .get("target_directory")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("cargo metadata missing target_directory"))?;
    Ok(PathBuf::from(target_dir))
}

fn env_is_set(name: &str) -> bool {
    std::env::var_os(name).is_some_and(|value| !value.is_empty())
}

/// On macOS, a non-Apple `clang` earlier on `PATH` (for example from Swiftly or
/// Homebrew) may not inject the macOS SDK sysroot automatically when `bindgen`
/// parses system headers such as `xpc/xpc.h`. Populate `BINDGEN_EXTRA_CLANG_ARGS`
/// rather than `SDKROOT` so `cc-rs` crates don't invalidate their caches.
fn prepare_macos_bindgen_env<'a>(sh: &'a Shell) -> Option<xshell::PushEnv<'a>> {
    #[cfg(target_os = "macos")]
    {
        if env_is_set("SDKROOT") || env_is_set("BINDGEN_EXTRA_CLANG_ARGS") {
            return None;
        }
        let sdk_path = cmd!(sh, "xcrun --show-sdk-path").quiet().read().ok()?;
        let sdk_path = sdk_path.trim();
        if sdk_path.is_empty() {
            return None;
        }
        Some(sh.push_env("BINDGEN_EXTRA_CLANG_ARGS", format!("--sysroot={sdk_path}")))
    }

    #[cfg(not(target_os = "macos"))]
    {
        let _ = sh;
        None
    }
}

fn prepare_embedded_binaries<'a>(
    sh: &'a Shell,
    target_root: &Path,
) -> Result<Vec<xshell::PushEnv<'a>>> {
    let mut guards = Vec::new();

    #[cfg(target_os = "macos")]
    {
        let need_agent = !env_is_set("LOCALD_PREBUILT_AGENT_BUNDLE")
            && !env_is_set("LOCALD_PREBUILT_AGENT_PATH");
        let need_helper = !env_is_set("LOCALD_PREBUILT_SIGNED_HELPER_PATH")
            && !env_is_set("LOCALD_PREBUILT_HELPER_PATH");

        let mut packages = Vec::new();
        if need_agent {
            packages.push("locald-agent");
        }
        if need_helper {
            packages.push("locald-helper");
        }

        if !packages.is_empty() {
            println!(
                "Pre-building embedded macOS binaries (debug): {}...",
                packages.join(", ")
            );
            let mut build = cmd!(sh, "cargo build");
            for pkg in &packages {
                build = build.args(["-p", pkg]);
            }
            build.run()?;
        }

        if need_agent {
            guards.push(sh.push_env(
                "LOCALD_PREBUILT_AGENT_PATH",
                target_root.join("debug/locald-agent"),
            ));
        }
        if need_helper {
            guards.push(sh.push_env(
                "LOCALD_PREBUILT_HELPER_PATH",
                target_root.join("debug/locald-helper"),
            ));
        }
    }

    #[cfg(target_os = "linux")]
    {
        if !env_is_set("LOCALD_PREBUILT_SHIM_PATH") {
            println!("Pre-building embedded Linux shim (debug): locald-shim...");
            cmd!(sh, "cargo build -p locald-shim").run()?;
            guards.push(sh.push_env(
                "LOCALD_PREBUILT_SHIM_PATH",
                target_root.join("debug/locald-shim"),
            ));
        }
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    let _ = (sh, target_root);

    Ok(guards)
}

struct CheckSandbox {
    name: String,
    root: PathBuf,
}

impl CheckSandbox {
    fn reserve() -> Result<Self> {
        let base =
            PathBuf::from(std::env::var_os("HOME").ok_or_else(|| anyhow::anyhow!("HOME not set"))?)
                .join(".local/share/locald/sandboxes");
        Self::reserve_in(&base)
    }

    fn reserve_in(base: &Path) -> Result<Self> {
        let nonce = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos() as u64;
        std::fs::create_dir_all(base)?;
        (0..128_u64)
            .find_map(|offset| {
                // Keep the full control-socket path below Darwin's 104-byte limit.
                let name = format!("c{:016x}", nonce.wrapping_add(offset));
                let root = base.join(&name);
                if root
                    .join("data/locald/daemon/control.sock")
                    .as_os_str()
                    .len()
                    >= 104
                {
                    return Some(Err(anyhow::anyhow!(
                        "HOME is too long for the disposable control socket"
                    )));
                }
                match std::fs::create_dir(&root) {
                    Ok(()) => Some(Ok(Self { name, root })),
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => None,
                    Err(error) => Some(Err(error.into())),
                }
            })
            .ok_or_else(|| anyhow::anyhow!("Could not reserve a fresh check sandbox"))?
    }

    fn name(&self) -> &str {
        &self.name
    }
}

impl Drop for CheckSandbox {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn verify_ipc_ping(sh: &Shell, locald: &Path, sandbox: &str) -> Result<()> {
    let http = std::net::TcpListener::bind("127.0.0.1:0")?;
    let https = std::net::TcpListener::bind("127.0.0.1:0")?;
    let http_port = http.local_addr()?.port().to_string();
    let https_port = https.local_addr()?.port().to_string();
    drop((http, https));
    let _env_guard_http = sh.push_env("LOCALD_HTTP_PORT", &http_port);
    let _env_guard_https = sh.push_env("LOCALD_HTTPS_PORT", &https_port);

    let mut child = std::process::Command::new(locald)
        .arg("server")
        .arg("start")
        .arg(format!("--sandbox={}", sandbox))
        .env("LOCALD_HTTP_PORT", &http_port)
        .env("LOCALD_HTTPS_PORT", &https_port)
        .spawn()?;

    // Readiness can lag process creation. Retry only against this fresh sandbox.
    let ready_deadline = Instant::now() + Duration::from_secs(30);
    let ping_result = loop {
        let ping = cmd!(sh, "{locald} ping --sandbox={sandbox}").read();
        if ping.as_ref().is_ok_and(|output| output.contains("Pong"))
            || child.try_wait()?.is_some()
            || Instant::now() >= ready_deadline
        {
            break ping;
        }
        std::thread::sleep(Duration::from_millis(100));
    };

    let _ = cmd!(sh, "{locald} server shutdown --sandbox={sandbox}").run();
    let stop_deadline = Instant::now() + Duration::from_secs(10);
    while child.try_wait()?.is_none() {
        if Instant::now() >= stop_deadline {
            // Only the directly owned disposable child may be terminated.
            child.kill()?;
            child.wait()?;
            anyhow::bail!("Disposable IPC check daemon did not stop within ten seconds");
        }
        std::thread::sleep(Duration::from_millis(25));
    }

    match ping_result {
        Ok(output) if output.contains("Pong") => {
            println!("IPC Ping successful");
            Ok(())
        }
        _ => {
            println!("IPC Ping failed");
            Err(anyhow::anyhow!("IPC Ping failed"))
        }
    }
}

fn has_cargo_nextest(sh: &Shell) -> bool {
    util::which::which("cargo-nextest").is_some()
        || cmd!(sh, "cargo nextest --version").quiet().run().is_ok()
}

fn ensure_pnpm_deps(sh: &Shell, repo_root: &Path, pkg_dir: &Path, filter: &str) -> Result<()> {
    if pnpm_install_needed(repo_root, pkg_dir) {
        println!("Installing {filter} dependencies (pnpm install --frozen-lockfile)...");
        cmd!(sh, "pnpm --filter {filter} install --frozen-lockfile")
            .env("CI", "1")
            .run()?;
    } else {
        println!("Skipping pnpm install for {filter} (node_modules up to date).");
    }
    Ok(())
}

fn pnpm_install_needed(repo_root: &Path, pkg_dir: &Path) -> bool {
    let modules_yaml = repo_root.join("node_modules/.modules.yaml");
    if !modules_yaml.is_file() || !pkg_dir.join("node_modules").exists() {
        return true;
    }

    let Ok(modules_mtime) = std::fs::metadata(&modules_yaml).and_then(|m| m.modified()) else {
        return true;
    };

    is_newer_than(
        &[
            repo_root.join("pnpm-lock.yaml"),
            repo_root.join("package.json"),
            pkg_dir.join("package.json"),
        ],
        modules_mtime,
    )
}

fn is_newer_than(candidates: &[PathBuf], baseline: SystemTime) -> bool {
    candidates.iter().any(|path| {
        path.exists()
            && std::fs::metadata(path)
                .and_then(|m| m.modified())
                .map_or(true, |mtime| mtime > baseline)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use filetime::FileTime;

    #[test]
    fn resolved_lanes_default_to_umbrella() {
        let lanes = CheckOptions::all(false).resolved_lanes();
        assert_eq!(
            lanes,
            ResolvedLanes {
                dashboard: true,
                docs: true,
                vscode: false,
                rust: true,
                full: false,
                tripwire: false,
                pre_push: false,
            }
        );

        let full_lanes = CheckOptions::all(true).resolved_lanes();
        assert_eq!(
            full_lanes,
            ResolvedLanes {
                dashboard: true,
                docs: true,
                vscode: true,
                rust: true,
                full: true,
                tripwire: false,
                pre_push: false,
            }
        );
    }

    #[test]
    fn resolved_lanes_respect_explicit_single_lane_and_tripwire() {
        let docs_only = CheckOptions {
            docs: true,
            ..CheckOptions::default()
        }
        .resolved_lanes();
        assert_eq!(
            docs_only,
            ResolvedLanes {
                dashboard: false,
                docs: true,
                vscode: false,
                rust: false,
                full: false,
                tripwire: false,
                pre_push: false,
            }
        );

        let rust_tripwire = CheckOptions {
            rust: true,
            tripwire: true,
            pre_push: true,
            ..CheckOptions::default()
        }
        .resolved_lanes();
        assert_eq!(
            rust_tripwire,
            ResolvedLanes {
                dashboard: false,
                docs: false,
                vscode: false,
                rust: true,
                full: false,
                tripwire: true,
                pre_push: true,
            }
        );

        let umbrella_tripwire = CheckOptions {
            tripwire: true,
            ..CheckOptions::default()
        }
        .resolved_lanes();
        assert!(umbrella_tripwire.dashboard);
        assert!(umbrella_tripwire.docs);
        assert!(umbrella_tripwire.rust);
        assert!(umbrella_tripwire.tripwire);
        assert!(!umbrella_tripwire.pre_push);
    }

    #[test]
    fn pre_push_skips_non_host_platform_only_rust_diffs() {
        let linux_only = vec![
            "crates/locald-shim/src/main.rs".to_string(),
            "e2e/rust/locald-e2e/tests/daemon_lifecycle.rs".to_string(),
            "docs/notes.md".to_string(),
        ];
        assert!(should_skip_rust_for_host_os(&linux_only, "macos"));
        assert!(!should_skip_rust_for_host_os(&linux_only, "linux"));

        let mixed = vec![
            "crates/locald-shim/src/main.rs".to_string(),
            "crates/locald-core/src/lib.rs".to_string(),
        ];
        assert!(!should_skip_rust_for_host_os(&mixed, "macos"));

        let macos_only = vec![
            "crates/locald-agent/src/main.rs".to_string(),
            "crates/locald-helper/src/main.rs".to_string(),
        ];
        assert!(should_skip_rust_for_host_os(&macos_only, "linux"));
        assert!(!should_skip_rust_for_host_os(&macos_only, "macos"));

        let no_rust = vec!["README.md".to_string()];
        assert!(!should_skip_rust_for_host_os(&no_rust, "macos"));
    }

    #[test]
    fn pre_push_runs_stable_cli_snapshots_only_when_cli_or_manifest_changed() {
        assert!(should_run_stable_cli_snapshots(None));
        assert!(should_run_stable_cli_snapshots(Some(&[
            "crates/locald-cli/src/cli.rs".to_string(),
        ])));
        assert!(should_run_stable_cli_snapshots(Some(&[
            "docs/surface/cli-manifest.json".to_string(),
        ])));
        assert!(!should_run_stable_cli_snapshots(Some(&[
            "crates/locald-server/src/lib.rs".to_string(),
            "crates/xtask/src/check.rs".to_string(),
        ])));
    }

    #[test]
    fn pnpm_install_needed_checks_presence_and_staleness() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let pkg = root.join("locald-docs");
        std::fs::create_dir_all(&pkg)?;
        std::fs::write(root.join("pnpm-lock.yaml"), "lockfileVersion: '9.0'\n")?;
        std::fs::write(root.join("package.json"), "{}\n")?;
        std::fs::write(pkg.join("package.json"), "{}\n")?;

        // Missing node_modules/.modules.yaml
        assert!(pnpm_install_needed(root, &pkg));

        // Root marker exists, but package node_modules is missing
        std::fs::create_dir_all(root.join("node_modules"))?;
        let modules_yaml = root.join("node_modules/.modules.yaml");
        std::fs::write(&modules_yaml, "hoistedDependencies: {}\n")?;
        assert!(pnpm_install_needed(root, &pkg));

        // Both exist and manifests are older than .modules.yaml
        std::fs::create_dir_all(pkg.join("node_modules"))?;
        let old = FileTime::from_unix_time(1_700_000_000, 0);
        let fresh = FileTime::from_unix_time(1_700_000_100, 0);
        filetime::set_file_mtime(root.join("pnpm-lock.yaml"), old)?;
        filetime::set_file_mtime(root.join("package.json"), old)?;
        filetime::set_file_mtime(pkg.join("package.json"), old)?;
        filetime::set_file_mtime(&modules_yaml, fresh)?;
        assert!(!pnpm_install_needed(root, &pkg));

        // Updating package manifest invalidates cache
        let newer = FileTime::from_unix_time(1_700_000_200, 0);
        filetime::set_file_mtime(pkg.join("package.json"), newer)?;
        assert!(pnpm_install_needed(root, &pkg));

        Ok(())
    }

    #[test]
    fn pnpm_install_needed_tracks_vscode_package_manifest() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let vscode = root.join("locald-vscode");
        std::fs::create_dir_all(vscode.join("node_modules"))?;
        std::fs::create_dir_all(root.join("node_modules"))?;
        let modules_yaml = root.join("node_modules/.modules.yaml");
        std::fs::write(&modules_yaml, "hoistedDependencies: {}\n")?;
        std::fs::write(root.join("pnpm-lock.yaml"), "lockfileVersion: '9.0'\n")?;
        std::fs::write(root.join("package.json"), "{}\n")?;
        std::fs::write(vscode.join("package.json"), "{}\n")?;

        let old = FileTime::from_unix_time(1_700_000_000, 0);
        let fresh = FileTime::from_unix_time(1_700_000_100, 0);
        filetime::set_file_mtime(root.join("pnpm-lock.yaml"), old)?;
        filetime::set_file_mtime(root.join("package.json"), old)?;
        filetime::set_file_mtime(vscode.join("package.json"), old)?;
        filetime::set_file_mtime(&modules_yaml, fresh)?;
        assert!(!pnpm_install_needed(root, &vscode));

        let newer = FileTime::from_unix_time(1_700_000_200, 0);
        filetime::set_file_mtime(root.join("pnpm-lock.yaml"), newer)?;
        assert!(pnpm_install_needed(root, &vscode));

        Ok(())
    }

    #[test]
    fn pnpm_install_needed_detects_missing_vscode_node_modules() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let vscode = root.join("locald-vscode");
        std::fs::create_dir_all(&vscode)?;
        std::fs::create_dir_all(root.join("node_modules"))?;
        std::fs::write(
            root.join("node_modules/.modules.yaml"),
            "hoistedDependencies: {}\n",
        )?;
        std::fs::write(root.join("pnpm-lock.yaml"), "lockfileVersion: '9.0'\n")?;
        std::fs::write(root.join("package.json"), "{}\n")?;
        std::fs::write(vscode.join("package.json"), "{}\n")?;

        assert!(pnpm_install_needed(root, &vscode));

        Ok(())
    }

    #[test]
    fn check_sandbox_cleans_up_on_drop() -> Result<()> {
        let tmp = tempfile::tempdir_in("/tmp")?;
        let base = tmp.path().join("sb");
        let root = {
            let sandbox = CheckSandbox::reserve_in(&base)?;
            let root = base.join(sandbox.name());
            assert!(root.is_dir());
            root
        };
        assert!(!root.exists());
        Ok(())
    }

    #[test]
    fn verify_docs_channel_output_enforces_stable_and_nightly_contracts() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dist = tmp.path();

        // Clean stable output passes.
        verify_docs_channel_output(dist, "stable")?;
        // Missing nightly experimental page fails.
        assert!(verify_docs_channel_output(dist, "nightly").is_err());

        // Adding experimental/builds satisfies nightly and fails stable.
        std::fs::create_dir_all(dist.join("experimental/builds"))?;
        std::fs::write(dist.join("experimental/builds/index.html"), "<html></html>")?;
        verify_docs_channel_output(dist, "nightly")?;
        assert!(verify_docs_channel_output(dist, "stable").is_err());

        Ok(())
    }
}
