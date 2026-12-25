#![allow(clippy::unwrap_used)]
#![allow(missing_docs)]
use std::env;
use std::fs;
use std::path::Path;
use std::process::Command;
use std::time::SystemTime;

fn main() {
    // Docs triggers
    println!("cargo:rerun-if-changed=../../locald-docs/dist");
    println!("cargo:rerun-if-changed=../../locald-docs/src");
    println!("cargo:rerun-if-changed=../../locald-docs/astro.config.mjs");
    println!("cargo:rerun-if-changed=../../locald-docs/scripts");
    println!("cargo:rerun-if-changed=../../locald-docs/package.json");
    println!("cargo:rerun-if-env-changed=LOCALD_DOCS_SITE");

    // Feature gating for UI embedding & channel-matched docs.
    // (Cargo sets these env vars automatically when features are enabled.)
    println!("cargo:rerun-if-env-changed=CARGO_FEATURE_UI");
    println!("cargo:rerun-if-env-changed=CARGO_FEATURE_EXPERIMENTAL_PLUGINS");
    println!("cargo:rerun-if-env-changed=CARGO_FEATURE_EXPERIMENTAL_CNB");
    println!("cargo:rerun-if-env-changed=CARGO_FEATURE_EXPERIMENTAL_CONTAINERS");
    println!("cargo:rerun-if-changed=../../features.toml");

    // Dashboard triggers
    println!("cargo:rerun-if-changed=../../locald-dashboard/build");
    println!("cargo:rerun-if-changed=../../locald-dashboard/src");
    println!("cargo:rerun-if-changed=../../locald-dashboard/svelte.config.js");
    println!("cargo:rerun-if-changed=../../locald-dashboard/package.json");

    let manifest_dir = env::var("CARGO_MANIFEST_DIR").unwrap();
    let out_dir = env::var("OUT_DIR").unwrap();
    let assets_root = Path::new(&out_dir).join("assets");

    let ui_enabled = env::var_os("CARGO_FEATURE_UI").is_some();

    // --- Paths ---
    let dashboard_root = Path::new(&manifest_dir).join("../../locald-dashboard");
    let dashboard_dist = dashboard_root.join("build");
    let dashboard_src = dashboard_root.join("src");

    let docs_root = Path::new(&manifest_dir).join("../../locald-docs");
    let docs_dist = docs_root.join("dist");
    let docs_src = docs_root.join("src");
    let docs_destination = assets_root.join("docs");

    if !ui_enabled {
        // Headless build: do not require pnpm/node, and do not mutate assets.
        // The runtime will return a helpful response when UI routes are hit.
        println!("cargo:warning=Building without embedded UI assets (feature 'ui' disabled).");
        return;
    }

    let docs_channel = if env::var_os("CARGO_FEATURE_EXPERIMENTAL_PLUGINS").is_some()
        || env::var_os("CARGO_FEATURE_EXPERIMENTAL_CNB").is_some()
        || env::var_os("CARGO_FEATURE_EXPERIMENTAL_CONTAINERS").is_some()
    {
        "nightly"
    } else {
        "stable"
    };

    // UI build: ensure artifacts exist and are up-to-date, then refresh assets.
    ensure_frontend_artifacts(
        &dashboard_root,
        &dashboard_dist,
        &dashboard_src,
        "locald-dashboard",
        None,
    );
    ensure_frontend_artifacts(
        &docs_root,
        &docs_dist,
        &docs_src,
        "locald-docs",
        Some(docs_channel),
    );

    // Clean up existing generated assets to ensure we don't have stale files.
    if assets_root.exists() {
        fs::remove_dir_all(&assets_root).unwrap();
    }
    fs::create_dir_all(&assets_root).unwrap();

    // --- Copy Dashboard ---
    copy_dir_all(&dashboard_dist, &assets_root).unwrap();

    // --- Copy Docs ---
    fs::create_dir_all(&docs_destination).unwrap();
    copy_dir_all(&docs_dist, &docs_destination).unwrap();
}

const EMBEDDED_DOCS_SITE: &str = "https://docs.locald.localhost";

#[allow(clippy::disallowed_methods)]
fn ensure_frontend_artifacts(
    root: &Path,
    dist: &Path,
    src: &Path,
    name: &str,
    docs_channel: Option<&str>,
) {
    let channel_marker = dist.join(".locald-docs-channel");
    let site_marker = dist.join(".locald-docs-site");
    let channel_mismatch = docs_channel.is_some_and(|expected| {
        // Treat a pre-built dist without a marker as `stable` so CI caches
        // populated before marker-writing don't trigger a pnpm rebuild on
        // Rust-only runs where Node/pnpm aren't installed.
        fs::read_to_string(&channel_marker)
            .map_or_else(|_| expected != "stable", |actual| actual.trim() != expected)
    });
    let site_mismatch = docs_channel.is_some()
        && fs::read_to_string(&site_marker).is_ok_and(|actual| actual.trim() != EMBEDDED_DOCS_SITE);
    let needs_build =
        !dist.exists() || channel_mismatch || site_mismatch || is_dist_stale(root, dist, src);
    let mut skipped_missing_pnpm = false;
    if needs_build && let Err(e) = run_pnpm_build(root, name, docs_channel) {
        if dist.exists() && e.kind() == std::io::ErrorKind::NotFound {
            skipped_missing_pnpm = true;
            println!(
                "cargo:warning=Skipping {name} rebuild because pnpm is unavailable; reusing pre-built assets at {}",
                dist.display()
            );
        } else {
            println!("cargo:error=Failed to build {name} assets via pnpm: {e}");
            std::process::exit(1);
        }
    }

    if let Some(channel) = docs_channel
        && dist.exists()
        && !skipped_missing_pnpm
    {
        if let Err(e) = fs::write(&channel_marker, channel) {
            println!("cargo:warning=Failed to write docs channel marker: {e}");
        }
        if let Err(e) = fs::write(&site_marker, EMBEDDED_DOCS_SITE) {
            println!("cargo:warning=Failed to write docs site marker: {e}");
        }
    }

    if !dist.exists() {
        println!(
            "cargo:error={name} build output not found at {} after build.",
            dist.display()
        );
        std::process::exit(1);
    }
}

#[allow(clippy::disallowed_methods)]
fn run_pnpm_build(
    project_root: &Path,
    name: &str,
    docs_channel: Option<&str>,
) -> std::io::Result<()> {
    let repo_root = project_root.parent().unwrap_or(project_root);

    // Prefer pnpm since the repo uses pnpm-lock.yaml, and skip redundant
    // workspace installs when node_modules is already fresh (e.g. when both
    // locald-dashboard and locald-docs build in the same invocation).
    if pnpm_install_needed(repo_root, project_root) {
        let status = Command::new("pnpm")
            .current_dir(repo_root)
            .env("CI", "1")
            .args(["install", "--frozen-lockfile"])
            .status()?;
        if !status.success() {
            println!("cargo:error=Failed to run 'pnpm install' for {name}");
            std::process::exit(1);
        }
    }

    let mut build_cmd = Command::new("pnpm");
    build_cmd
        .current_dir(repo_root)
        .args(["--filter", name, "build"]);
    if let Some(channel) = docs_channel {
        build_cmd.env("LOCALD_DOCS_CHANNEL", channel);
        build_cmd.env("LOCALD_DOCS_SITE", EMBEDDED_DOCS_SITE);
    }
    let status = build_cmd.status()?;
    if !status.success() {
        println!("cargo:error=Failed to run 'pnpm build' for {name}");
        std::process::exit(1);
    }

    Ok(())
}

fn pnpm_install_needed(repo_root: &Path, pkg_dir: &Path) -> bool {
    let modules_yaml = repo_root.join("node_modules/.modules.yaml");
    if !modules_yaml.is_file() || !pkg_dir.join("node_modules").exists() {
        return true;
    }

    let Ok(modules_mtime) = fs::metadata(&modules_yaml).and_then(|m| m.modified()) else {
        return true;
    };

    [
        repo_root.join("pnpm-lock.yaml"),
        repo_root.join("package.json"),
        pkg_dir.join("package.json"),
    ]
    .iter()
    .any(|path| {
        path.exists()
            && !fs::metadata(path)
                .and_then(|m| m.modified())
                .is_ok_and(|mtime| mtime <= modules_mtime)
    })
}

fn is_dist_stale(root: &Path, dist: &Path, src: &Path) -> bool {
    let Some(dist_time) = get_newest_mtime(dist) else {
        return true;
    };

    let src_time = get_newest_mtime(src);
    let config_time = get_newest_mtime(&root.join("package.json"));
    let astro_config_time = get_newest_mtime(&root.join("astro.config.mjs"));
    let svelte_config_time = get_newest_mtime(&root.join("svelte.config.js"));
    let scripts_time = get_newest_mtime(&root.join("scripts"));
    let lock_time = root
        .parent()
        .and_then(|repo_root| get_newest_mtime(&repo_root.join("pnpm-lock.yaml")));

    let latest_src = [
        src_time,
        config_time,
        astro_config_time,
        svelte_config_time,
        scripts_time,
        lock_time,
    ]
    .into_iter()
    .flatten()
    .max();

    latest_src.is_some_and(|t| t > dist_time)
}

fn get_newest_mtime(path: &Path) -> Option<SystemTime> {
    let mut max_time = None;
    if path.is_file() {
        if let Ok(metadata) = fs::metadata(path)
            && let Ok(modified) = metadata.modified()
        {
            max_time = Some(modified);
        }
    } else if path.is_dir()
        && let Ok(entries) = fs::read_dir(path)
    {
        for entry in entries.flatten() {
            let time = get_newest_mtime(&entry.path());
            if let Some(t) = time
                && max_time.is_none_or(|max| t > max)
            {
                max_time = Some(t);
            }
        }
    }
    max_time
}

fn copy_dir_all(src: &Path, dst: &Path) -> std::io::Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        if ty.is_dir() {
            copy_dir_all(&entry.path(), &dst.join(entry.file_name()))?;
        } else {
            fs::copy(entry.path(), dst.join(entry.file_name()))?;
        }
    }
    Ok(())
}
