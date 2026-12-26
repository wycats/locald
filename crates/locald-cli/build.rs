#![allow(clippy::expect_used)]
#![allow(missing_docs)]
#![allow(clippy::disallowed_methods)]
use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::io::Write as _;
use std::path::{Component, Path, PathBuf};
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
    cargo_features: &'a [&'a str],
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
            spec.cargo_features,
            target,
            target != host,
        )
    })
}

fn build_embedded_release(
    manifest_dir: &Path,
    target_dir: &Path,
    binary_name: &str,
    cargo_features: &[&str],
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

    if !cargo_features.is_empty() {
        cmd.arg("--features").arg(cargo_features.join(","));
    }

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

fn escape_xml(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

fn render_agent_info_plist(short_version: &str, bundle_version: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleIdentifier</key>
    <string>com.locald.agent</string>
    <key>CFBundleExecutable</key>
    <string>locald-agent</string>
    <key>CFBundleName</key>
    <string>locald</string>
    <key>CFBundleDisplayName</key>
    <string>locald</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleShortVersionString</key>
    <string>{}</string>
    <key>CFBundleVersion</key>
    <string>{}</string>
    <key>LSUIElement</key>
    <true/>
    <key>LSMinimumSystemVersion</key>
    <string>13.0</string>
    <key>NSDocumentsFolderUsageDescription</key>
    <string>locald reads project configuration and runs local development services for projects stored in your Documents folder.</string>
    <key>NSDesktopFolderUsageDescription</key>
    <string>locald reads project configuration and runs local development services for projects stored on your Desktop.</string>
    <key>NSDownloadsFolderUsageDescription</key>
    <string>locald reads project configuration and runs local development services for projects stored in your Downloads folder.</string>
</dict>
</plist>
"#,
        escape_xml(short_version),
        escape_xml(bundle_version),
    )
}

#[cfg(unix)]
fn normalized_file_mode(meta: &fs::Metadata) -> u32 {
    use std::os::unix::fs::PermissionsExt;

    if meta.permissions().mode() & 0o111 != 0 {
        0o755
    } else {
        0o644
    }
}

#[cfg(not(unix))]
const fn normalized_file_mode(_meta: &fs::Metadata) -> u32 {
    0o644
}

enum TarEntry {
    Dir(u32),
    File(u32, Vec<u8>),
}

fn collect_bundle_entries(abs_dir: &Path, rel_dir: &Path, out: &mut BTreeMap<PathBuf, TarEntry>) {
    for entry in fs::read_dir(abs_dir).expect("Failed to read locald-agent.app directory") {
        let entry = entry.expect("Failed to read locald-agent.app directory entry");
        let name = entry.file_name();
        let abs_path = entry.path();
        let rel_path = rel_dir.join(&name);
        let meta = fs::symlink_metadata(&abs_path)
            .expect("Failed to inspect locald-agent.app entry metadata");

        assert!(
            !meta.file_type().is_symlink(),
            "Symlinks are not permitted inside locald-agent.app: {}",
            abs_path.display()
        );
        if meta.is_dir() {
            out.insert(rel_path.clone(), TarEntry::Dir(0o755));
            collect_bundle_entries(&abs_path, &rel_path, out);
        } else {
            assert!(
                meta.is_file(),
                "Unsupported file type inside locald-agent.app: {}",
                abs_path.display()
            );
            let mode = normalized_file_mode(&meta);
            let bytes = fs::read(&abs_path).expect("Failed to read locald-agent.app entry bytes");
            out.insert(rel_path, TarEntry::File(mode, bytes));
        }
    }
}

fn pack_deterministic_bundle_tar(bundle_dir: &Path, archive_path: &Path) {
    let mut entries = BTreeMap::new();
    collect_bundle_entries(bundle_dir, Path::new(""), &mut entries);

    let mut builder = tar::Builder::new(Vec::new());
    for (rel_path, entry) in entries {
        let mut header = tar::Header::new_gnu();
        header.set_mtime(0);
        header.set_uid(0);
        header.set_gid(0);
        header
            .set_username("")
            .expect("Failed to clear tar username");
        header
            .set_groupname("")
            .expect("Failed to clear tar groupname");

        match entry {
            TarEntry::Dir(mode) => {
                header.set_entry_type(tar::EntryType::Directory);
                header.set_mode(mode);
                header.set_size(0);
                builder
                    .append_data(&mut header, &rel_path, std::io::empty())
                    .expect("Failed to append directory entry to agent bundle tar");
            }
            TarEntry::File(mode, bytes) => {
                header.set_entry_type(tar::EntryType::Regular);
                header.set_mode(mode);
                header.set_size(bytes.len() as u64);
                builder
                    .append_data(&mut header, &rel_path, bytes.as_slice())
                    .expect("Failed to append file entry to agent bundle tar");
            }
        }
    }

    let tar_bytes = builder
        .into_inner()
        .expect("Failed to finalize deterministic agent bundle tar");
    fs::write(archive_path, tar_bytes).expect("Failed to write locald-agent.app.tar");
}

fn validate_prebuilt_bundle_tar(archive_path: &Path) {
    let file = fs::File::open(archive_path).expect("Failed to open LOCALD_PREBUILT_AGENT_BUNDLE");
    let mut archive = tar::Archive::new(file);
    let mut has_info_plist = false;
    let mut has_executable = false;

    for raw_entry in archive
        .entries()
        .expect("Failed to read LOCALD_PREBUILT_AGENT_BUNDLE tar entries")
    {
        let entry = raw_entry.expect("Failed to inspect entry in LOCALD_PREBUILT_AGENT_BUNDLE");
        let entry_type = entry.header().entry_type();
        assert!(
            matches!(
                entry_type,
                tar::EntryType::Directory | tar::EntryType::Regular
            ),
            "LOCALD_PREBUILT_AGENT_BUNDLE contains unsupported entry type {entry_type:?}"
        );
        let path = entry
            .path()
            .expect("Failed to decode entry path in LOCALD_PREBUILT_AGENT_BUNDLE")
            .into_owned();
        let mut normalized = PathBuf::new();
        for component in path.components() {
            match component {
                Component::CurDir => {}
                Component::Normal(part) => normalized.push(part),
                Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                    println!(
                        "cargo:error=LOCALD_PREBUILT_AGENT_BUNDLE contains unsafe path: {}",
                        path.display()
                    );
                    std::process::exit(1);
                }
            }
        }
        if entry_type == tar::EntryType::Regular {
            if normalized == Path::new("Contents/Info.plist") {
                has_info_plist = true;
            } else if normalized == Path::new("Contents/MacOS/locald-agent") {
                let mode = entry
                    .header()
                    .mode()
                    .expect("Failed to read executable mode in LOCALD_PREBUILT_AGENT_BUNDLE")
                    & 0o7777;
                assert!(
                    mode & 0o111 != 0,
                    "LOCALD_PREBUILT_AGENT_BUNDLE Contents/MacOS/locald-agent is not executable"
                );
                has_executable = true;
            }
        }
    }

    assert!(
        has_info_plist,
        "LOCALD_PREBUILT_AGENT_BUNDLE is missing Contents/Info.plist"
    );
    assert!(
        has_executable,
        "LOCALD_PREBUILT_AGENT_BUNDLE is missing Contents/MacOS/locald-agent"
    );
}

#[cfg(unix)]
fn set_file_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
        .expect("Failed to set permissions inside locald-agent.app");
}

#[cfg(not(unix))]
fn set_file_mode(_path: &Path, _mode: u32) {}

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

    // Build version string with channel suffix for non-stable.
    // Format: 0.1.0 (stable), 0.1.0-beta, 0.1.0-nightly.1735567200 (CI / timestamped),
    // or 0.1.0-nightly.dev (local cache-friendly nightly).
    println!("cargo:rerun-if-env-changed=LOCALD_NIGHTLY_TIMESTAMP");
    println!("cargo:rerun-if-env-changed=CI");
    let use_nightly_timestamp = env::var("LOCALD_NIGHTLY_TIMESTAMP").map_or_else(
        |_| env::var("CI").is_ok_and(|value| !value.is_empty()),
        |value| value == "1" || value.eq_ignore_ascii_case("true"),
    );
    let full_version = match channel {
        "beta" => format!("{version}-beta"),
        "nightly" => {
            if use_nightly_timestamp {
                let timestamp = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .expect("Time went backwards")
                    .as_secs();
                format!("{version}-nightly.{timestamp}")
            } else {
                format!("{version}-nightly.dev")
            }
        }
        // "stable" and any unexpected value use the base version.
        _ => version.clone(),
    };
    println!("cargo:rustc-env=LOCALD_BUILD_VERSION={full_version}");

    // Re-run if Cargo.toml changes.
    println!("cargo:rerun-if-changed=Cargo.toml");
    // Only timestamped nightly builds need to re-run build.rs when Rust sources
    // change to refresh the embedded build timestamp in LOCALD_BUILD_VERSION.
    if channel == "nightly" && use_nightly_timestamp {
        println!("cargo:rerun-if-changed=src");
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
        println!("cargo:rerun-if-env-changed=CARGO_FEATURE_EXPERIMENTAL_CONTAINERS");
        println!("cargo:rerun-if-env-changed=CARGO_FEATURE_EXPERIMENTAL_CNB");
        let shim_with_containers = env::var_os("CARGO_FEATURE_EXPERIMENTAL_CONTAINERS").is_some()
            || env::var_os("CARGO_FEATURE_EXPERIMENTAL_CNB").is_some();

        let shim_dir = PathBuf::from("../locald-shim");
        let shim_toml = shim_dir.join("Cargo.toml");
        println!("cargo:rerun-if-changed=../locald-shim/Cargo.toml");

        let shim_version = read_manifest_version(&shim_toml);
        println!("cargo:rustc-env=LOCALD_EXPECTED_SHIM_VERSION={shim_version}");

        let shim_features: &[&str] = if shim_with_containers {
            &["experimental-containers"]
        } else {
            &[]
        };
        let shim_target_dir = if shim_with_containers {
            "shim-target-containers"
        } else {
            "shim-target-stable"
        };

        let shim_bin = resolve_embedded_release(
            &EmbeddedBinarySpec {
                prebuilt_env_var: "LOCALD_PREBUILT_SHIM_PATH",
                manifest_dir: &shim_dir,
                target_dir_name: shim_target_dir,
                binary_name: "locald-shim",
                cargo_features: shim_features,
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

    // Build or embed locald-agent.app and locald-helper when targeting macOS.
    if target_os == "macos" {
        let agent_dir = PathBuf::from("../locald-agent");
        let agent_toml = agent_dir.join("Cargo.toml");
        println!("cargo:rerun-if-changed=../locald-agent/Cargo.toml");

        let agent_version = read_manifest_version(&agent_toml);
        println!("cargo:rustc-env=LOCALD_EXPECTED_AGENT_VERSION={agent_version}");

        let agent_bundle_tar = prebuilt_binary("LOCALD_PREBUILT_AGENT_BUNDLE").map_or_else(
            || {
                let agent_bin = resolve_embedded_release(
                    &EmbeddedBinarySpec {
                        prebuilt_env_var: "LOCALD_PREBUILT_AGENT_PATH",
                        manifest_dir: &agent_dir,
                        target_dir_name: "agent-target",
                        binary_name: "locald-agent",
                        cargo_features: &[],
                        fallback_rerun_paths: &[
                            "../locald-agent/src",
                            "../locald-core/src",
                            "../locald-core/Cargo.toml",
                            "../locald-utils/src",
                            "../locald-utils/Cargo.toml",
                        ],
                    },
                    &out_dir,
                    &target,
                    &host,
                );

                let bundle_dir = out_dir.join("locald-agent.app");
                if bundle_dir.exists() {
                    fs::remove_dir_all(&bundle_dir)
                        .expect("Failed to clean stale locald-agent.app staging dir");
                }
                let contents_dir = bundle_dir.join("Contents");
                let macos_dir = contents_dir.join("MacOS");
                let resources_dir = contents_dir.join("Resources");
                fs::create_dir_all(&macos_dir)
                    .expect("Failed to create locald-agent.app Contents/MacOS");
                fs::create_dir_all(&resources_dir)
                    .expect("Failed to create locald-agent.app Contents/Resources");

                let info_plist_path = contents_dir.join("Info.plist");
                let mut info_file = fs::File::create(&info_plist_path)
                    .expect("Failed to create locald-agent.app Contents/Info.plist");
                info_file
                    .write_all(render_agent_info_plist(&version, &full_version).as_bytes())
                    .expect("Failed to write locald-agent.app Contents/Info.plist");
                set_file_mode(&info_plist_path, 0o644);

                let bundle_executable = macos_dir.join("locald-agent");
                fs::copy(&agent_bin, &bundle_executable)
                    .expect("Failed to copy locald-agent into locald-agent.app");
                set_file_mode(&bundle_executable, 0o755);

                let sign_status = Command::new("codesign")
                    .args(["-s", "-", "--deep", "-f"])
                    .arg(&bundle_dir)
                    .status()
                    .expect("Failed to run codesign for locald-agent.app");
                assert!(sign_status.success(), "Failed to codesign locald-agent.app");

                let archive_path = out_dir.join("locald-agent.app.tar");
                pack_deterministic_bundle_tar(&bundle_dir, &archive_path);
                archive_path
            },
            |prebuilt_bundle| {
                validate_prebuilt_bundle_tar(&prebuilt_bundle);
                prebuilt_bundle
            },
        );

        println!(
            "cargo:rustc-env=LOCALD_EMBEDDED_AGENT_BUNDLE_PATH={}",
            agent_bundle_tar.display()
        );

        let embedded_helper =
            prebuilt_binary("LOCALD_PREBUILT_SIGNED_HELPER_PATH").unwrap_or_else(|| {
                let helper_dir = PathBuf::from("../locald-helper");
                let helper_source = resolve_embedded_release(
                    &EmbeddedBinarySpec {
                        prebuilt_env_var: "LOCALD_PREBUILT_HELPER_PATH",
                        manifest_dir: &helper_dir,
                        target_dir_name: "helper-target",
                        binary_name: "locald-helper",
                        cargo_features: &[],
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
                staged_helper
            });

        println!(
            "cargo:rustc-env=LOCALD_EMBEDDED_HELPER_PATH={}",
            embedded_helper.display()
        );
    }
}
