#![allow(clippy::expect_used)]
#![allow(missing_docs)]
#![allow(clippy::disallowed_methods)]
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn prebuilt_binary(env_var: &str) -> Option<PathBuf> {
    println!("cargo:rerun-if-env-changed={env_var}");
    let raw = env::var_os(env_var)?;
    if raw.is_empty() {
        return None;
    }
    let path = PathBuf::from(&raw);
    let canonical = match fs::canonicalize(&path) {
        Ok(canonical) => canonical,
        Err(error) => {
            println!(
                "cargo:error={env_var} points to `{}` which could not be resolved: {error}",
                path.display()
            );
            std::process::exit(1);
        }
    };
    assert!(
        canonical.is_file(),
        "{env_var} must point to a regular file, got `{}`",
        canonical.display()
    );
    println!("cargo:rerun-if-changed={}", canonical.display());
    Some(canonical)
}

fn embedded_target_dir(out_dir: &Path, name: &str) -> PathBuf {
    if let Some(target_dir) = env::var_os("CARGO_TARGET_DIR").filter(|value| !value.is_empty()) {
        return PathBuf::from(target_dir).join("embedded-build").join(name);
    }
    // Derive `<target_root>/embedded-build/<name>` so nested embedded builds
    // share one target directory across profile/feature OUT_DIR hashes while
    // keeping their own `.cargo-lock` separate from the outer Cargo build.
    let target = env::var("TARGET").ok();
    for ancestor in out_dir.ancestors() {
        if ancestor.file_name().is_some_and(|dir| dir == "build")
            && let Some(profile_dir) = ancestor.parent()
            && let Some(candidate) = profile_dir.parent()
        {
            let target_root = if target
                .as_deref()
                .is_some_and(|triple| candidate.file_name().is_some_and(|dir| dir == triple))
            {
                candidate.parent().unwrap_or(candidate)
            } else {
                candidate
            };
            return target_root.join("embedded-build").join(name);
        }
    }
    out_dir.join(name)
}

fn read_manifest_version(manifest_path: &Path) -> String {
    let content = fs::read_to_string(manifest_path).expect("Failed to read embedded Cargo.toml");
    content
        .lines()
        .find(|line| line.starts_with("version = "))
        .and_then(|line| line.split('"').nth(1))
        .expect("Failed to parse version from Cargo.toml")
        .to_owned()
}

struct EmbeddedBinarySpec<'a> {
    prebuilt_env_var: &'a str,
    manifest_dir: &'a Path,
    target_dir_name: &'a str,
    binary_name: &'a str,
    fallback_rerun_paths: &'a [&'a str],
}

fn resolve_embedded_release(
    spec: &EmbeddedBinarySpec<'_>,
    out_dir: &Path,
    target: &str,
    host: &str,
) -> PathBuf {
    prebuilt_binary(spec.prebuilt_env_var).unwrap_or_else(|| {
        for path in spec.fallback_rerun_paths {
            println!("cargo:rerun-if-changed={path}");
        }
        let target_dir = embedded_target_dir(out_dir, spec.target_dir_name);
        build_embedded_release(
            spec.manifest_dir,
            &target_dir,
            spec.binary_name,
            target,
            target != host,
        )
    })
}

fn build_embedded_release(
    manifest_dir: &Path,
    target_dir: &Path,
    binary_name: &str,
    target: &str,
    is_cross_compiling: bool,
) -> PathBuf {
    let mut cmd = Command::new("cargo");
    cmd.arg("build")
        .arg("--release")
        .arg("--manifest-path")
        .arg(manifest_dir.join("Cargo.toml"))
        .arg("--target-dir")
        .arg(target_dir);

    if is_cross_compiling {
        cmd.arg("--target").arg(target);
    }

    let status = cmd
        .status()
        .expect("Failed to invoke nested cargo build for embedded binary");
    assert!(status.success(), "Failed to build {binary_name}");

    if is_cross_compiling {
        target_dir.join(target).join("release").join(binary_name)
    } else {
        target_dir.join("release").join(binary_name)
    }
}

fn main() {
    let version = env::var("CARGO_PKG_VERSION").expect("CARGO_PKG_VERSION not set");

    // Determine channel from features.
    // Note: Due to Cargo's feature unification, building with `--features channel-nightly`
    // enables all three channel features (nightly depends on beta depends on stable).
    let channel = if env::var("CARGO_FEATURE_CHANNEL_NIGHTLY").is_ok() {
        "nightly"
    } else if env::var("CARGO_FEATURE_CHANNEL_BETA").is_ok() {
        "beta"
    } else {
        "stable"
    };
    println!("cargo:rustc-env=LOCALD_CHANNEL={channel}");

    // Re-run if Cargo.toml or CLI sources change.
    println!("cargo:rerun-if-changed=Cargo.toml");
    println!("cargo:rerun-if-changed=src");
    // Embedded launchers also compile locald-utils. Rebuild when lifecycle
    // control changes, even when the agent/shim entry point is unchanged.
    println!("cargo:rerun-if-changed=../locald-utils/src");
    println!("cargo:rerun-if-changed=../locald-utils/Cargo.toml");
    // Only nightly builds embed a build timestamp in LOCALD_BUILD_VERSION.
    if channel == "nightly" {
        println!("cargo:rerun-if-changed=../locald-server/src");
        println!("cargo:rerun-if-changed=../locald-builder/src");
        println!("cargo:rerun-if-changed=../locald-core/src");
    }

    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR not set"));
    let target = env::var("TARGET").expect("TARGET not set");
    let host = env::var("HOST").expect("HOST not set");

    // Build or embed locald-shim when targeting Linux.
    // Use CARGO_CFG_TARGET_OS (not host OS) so cross-compilation works cleanly.
    if target_os == "linux" {
        let shim_dir = PathBuf::from("../locald-shim");
        let shim_toml = shim_dir.join("Cargo.toml");
        println!("cargo:rerun-if-changed=../locald-shim/Cargo.toml");

        let shim_version = read_manifest_version(&shim_toml);
        println!("cargo:rustc-env=LOCALD_EXPECTED_SHIM_VERSION={shim_version}");

        let shim_bin = resolve_embedded_release(
            &EmbeddedBinarySpec {
                prebuilt_env_var: "LOCALD_PREBUILT_SHIM_PATH",
                manifest_dir: &shim_dir,
                target_dir_name: "shim-target",
                binary_name: "locald-shim",
                fallback_rerun_paths: &[
                    "../locald-shim/src",
                    "../locald-hosts/src",
                    "../locald-hosts/Cargo.toml",
                ],
            },
            &out_dir,
            &target,
            &host,
        );
        println!(
            "cargo:rustc-env=LOCALD_EMBEDDED_SHIM_PATH={}",
            shim_bin.display()
        );
    }

    // Build or embed locald-agent and locald-helper when targeting macOS.
    if target_os == "macos" {
        let agent_dir = PathBuf::from("../locald-agent");
        let agent_toml = agent_dir.join("Cargo.toml");
        println!("cargo:rerun-if-changed=../locald-agent/Cargo.toml");

        let agent_version = read_manifest_version(&agent_toml);
        println!("cargo:rustc-env=LOCALD_EXPECTED_AGENT_VERSION={agent_version}");

        let agent_bin = resolve_embedded_release(
            &EmbeddedBinarySpec {
                prebuilt_env_var: "LOCALD_PREBUILT_AGENT_PATH",
                manifest_dir: &agent_dir,
                target_dir_name: "agent-target",
                binary_name: "locald-agent",
                fallback_rerun_paths: &[
                    "../locald-agent/src",
                    "../locald-core/src",
                    "../locald-core/Cargo.toml",
                ],
            },
            &out_dir,
            &target,
            &host,
        );
        println!(
            "cargo:rustc-env=LOCALD_EMBEDDED_AGENT_PATH={}",
            agent_bin.display()
        );

        let helper_dir = PathBuf::from("../locald-helper");
        let helper_source = resolve_embedded_release(
            &EmbeddedBinarySpec {
                prebuilt_env_var: "LOCALD_PREBUILT_HELPER_PATH",
                manifest_dir: &helper_dir,
                target_dir_name: "helper-target",
                binary_name: "locald-helper",
                fallback_rerun_paths: &[
                    "../locald-helper/src",
                    "../locald-helper/Cargo.toml",
                    "../locald-helper-protocol/src",
                    "../locald-helper-protocol/Cargo.toml",
                    "../locald-hosts/src",
                    "../locald-hosts/Cargo.toml",
                    "../../vendor/xpc-connection/src",
                    "../../vendor/xpc-connection/Cargo.toml",
                ],
            },
            &out_dir,
            &target,
            &host,
        );

        // Stage a copy in OUT_DIR before ad-hoc signing so we never mutate the
        // prebuilt/cached source binary's mtime or signature in place.
        let staged_helper = out_dir.join("locald-helper");
        fs::copy(&helper_source, &staged_helper)
            .expect("Failed to copy locald-helper into OUT_DIR for codesigning");

        let sign_status = Command::new("codesign")
            .args(["-s", "-", "-f"])
            .arg(&staged_helper)
            .status()
            .expect("Failed to run codesign");
        assert!(sign_status.success(), "Failed to codesign locald-helper");

        println!(
            "cargo:rustc-env=LOCALD_EMBEDDED_HELPER_PATH={}",
            staged_helper.display()
        );
    }

    // Build version string with channel suffix for non-stable.
    // Format: 0.1.0 (stable), 0.1.0-beta, 0.1.0-nightly.1735567200
    let full_version = match channel {
        "beta" => format!("{version}-beta"),
        "nightly" => {
            let timestamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("Time went backwards")
                .as_secs();
            format!("{version}-nightly.{timestamp}")
        }
        // "stable" and any unexpected value use the base version.
        _ => version,
    };

    println!("cargo:rustc-env=LOCALD_BUILD_VERSION={full_version}");
}
