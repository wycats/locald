use anyhow::{Context, Result};
use std::collections::BTreeMap;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};

fn escape_xml(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

pub fn render_agent_info_plist(short_version: &str, bundle_version: &str) -> String {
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
fn set_mode(path: &Path, mode: u32) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
        .with_context(|| format!("Failed to set permissions on {}", path.display()))
}

#[cfg(not(unix))]
fn set_mode(_path: &Path, _mode: u32) -> Result<()> {
    Ok(())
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

pub fn assemble(
    binary: &Path,
    output: &Path,
    short_version: &str,
    build_version: Option<&str>,
) -> Result<()> {
    let link_meta = fs::symlink_metadata(binary)
        .with_context(|| format!("Failed to inspect agent binary at {}", binary.display()))?;
    anyhow::ensure!(
        !link_meta.file_type().is_symlink(),
        "Agent binary must not be a symlink: {}",
        binary.display()
    );
    anyhow::ensure!(
        link_meta.is_file(),
        "Agent binary must be a regular file: {}",
        binary.display()
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        anyhow::ensure!(
            link_meta.permissions().mode() & 0o100 != 0,
            "Agent binary must be owner-executable: {}",
            binary.display()
        );
    }

    let bundle_version = build_version.unwrap_or(short_version);

    if let Some(parent) = output.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).with_context(|| {
            format!("Failed to create parent directory for {}", output.display())
        })?;
    }

    fs::create_dir(output)
        .with_context(|| format!("Failed to create bundle directory {}", output.display()))?;
    set_mode(output, 0o755)?;

    let contents_dir = output.join("Contents");
    let macos_dir = contents_dir.join("MacOS");
    let resources_dir = contents_dir.join("Resources");

    fs::create_dir(&contents_dir)?;
    set_mode(&contents_dir, 0o755)?;
    fs::create_dir(&macos_dir)?;
    set_mode(&macos_dir, 0o755)?;
    fs::create_dir(&resources_dir)?;
    set_mode(&resources_dir, 0o755)?;

    let info_plist_path = contents_dir.join("Info.plist");
    let mut info_file = fs::File::create(&info_plist_path)?;
    info_file.write_all(render_agent_info_plist(short_version, bundle_version).as_bytes())?;
    set_mode(&info_plist_path, 0o644)?;

    let target_binary = macos_dir.join("locald-agent");
    fs::copy(binary, &target_binary).with_context(|| {
        format!(
            "Failed to copy {} to {}",
            binary.display(),
            target_binary.display()
        )
    })?;
    set_mode(&target_binary, 0o755)?;

    Ok(())
}

enum BundleTarEntry {
    Dir(u32),
    File(u32, Vec<u8>),
}

fn collect_bundle_entries(
    abs_dir: &Path,
    rel_dir: &Path,
    out: &mut BTreeMap<PathBuf, BundleTarEntry>,
) -> Result<()> {
    for entry in fs::read_dir(abs_dir)
        .with_context(|| format!("Failed to read directory {}", abs_dir.display()))?
    {
        let entry = entry?;
        let abs_path = entry.path();
        let rel_path = rel_dir.join(entry.file_name());
        let meta = fs::symlink_metadata(&abs_path)
            .with_context(|| format!("Failed to inspect {}", abs_path.display()))?;

        anyhow::ensure!(
            !meta.file_type().is_symlink(),
            "Symlinks are not permitted inside locald-agent.app: {}",
            abs_path.display()
        );
        if meta.is_dir() {
            out.insert(rel_path.clone(), BundleTarEntry::Dir(0o755));
            collect_bundle_entries(&abs_path, &rel_path, out)?;
        } else {
            anyhow::ensure!(
                meta.is_file(),
                "Unsupported file type inside locald-agent.app: {}",
                abs_path.display()
            );
            let mode = normalized_file_mode(&meta);
            let bytes = fs::read(&abs_path)
                .with_context(|| format!("Failed to read {}", abs_path.display()))?;
            out.insert(rel_path, BundleTarEntry::File(mode, bytes));
        }
    }
    Ok(())
}

pub fn pack(bundle_dir: &Path, output: &Path) -> Result<()> {
    let root_meta = fs::symlink_metadata(bundle_dir)
        .with_context(|| format!("Failed to inspect {}", bundle_dir.display()))?;
    anyhow::ensure!(
        !root_meta.file_type().is_symlink() && root_meta.is_dir(),
        "Bundle path must be a real directory: {}",
        bundle_dir.display()
    );

    let mut entries = BTreeMap::new();
    collect_bundle_entries(bundle_dir, Path::new(""), &mut entries)?;

    anyhow::ensure!(
        matches!(
            entries.get(Path::new("Contents/Info.plist")),
            Some(BundleTarEntry::File(_, _))
        ),
        "locald-agent.app is missing regular file Contents/Info.plist"
    );

    match entries.get(Path::new("Contents/MacOS/locald-agent")) {
        Some(BundleTarEntry::File(mode, _)) if mode & 0o111 != 0 => {}
        _ => anyhow::bail!("locald-agent.app is missing executable Contents/MacOS/locald-agent"),
    }

    let mut builder = tar::Builder::new(Vec::new());
    for (rel_path, entry) in entries {
        let mut header = tar::Header::new_gnu();
        header.set_mtime(0);
        header.set_uid(0);
        header.set_gid(0);
        header
            .set_username("")
            .context("Failed to clear tar username")?;
        header
            .set_groupname("")
            .context("Failed to clear tar groupname")?;

        match entry {
            BundleTarEntry::Dir(mode) => {
                header.set_entry_type(tar::EntryType::Directory);
                header.set_mode(mode);
                header.set_size(0);
                builder
                    .append_data(&mut header, &rel_path, std::io::empty())
                    .with_context(|| format!("Failed to append {}", rel_path.display()))?;
            }
            BundleTarEntry::File(mode, bytes) => {
                header.set_entry_type(tar::EntryType::Regular);
                header.set_mode(mode);
                header.set_size(bytes.len() as u64);
                builder
                    .append_data(&mut header, &rel_path, bytes.as_slice())
                    .with_context(|| format!("Failed to append {}", rel_path.display()))?;
            }
        }
    }

    let tar_bytes = builder
        .into_inner()
        .context("Failed to finalize deterministic agent bundle tar")?;

    if let Some(parent) = output.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }

    let file_name = output
        .file_name()
        .context("Output tar path has no file name")?
        .to_string_lossy();
    let tmp_output = output.with_file_name(format!(".{file_name}.tmp.{}", std::process::id()));
    fs::write(&tmp_output, &tar_bytes)?;
    if let Err(error) = fs::rename(&tmp_output, output) {
        let _ = fs::remove_file(&tmp_output);
        return Err(error).with_context(|| {
            format!(
                "Failed to move packed bundle archive to {}",
                output.display()
            )
        });
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    fn fake_agent_binary(root: &Path) -> PathBuf {
        let bin = root.join("locald-agent");
        fs::write(&bin, b"fake-mach-o-agent-bytes").unwrap();
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
        bin
    }

    #[test]
    fn assemble_creates_valid_layout_and_info_plist() {
        let temp = tempfile::tempdir().unwrap();
        let bin = fake_agent_binary(temp.path());
        let bundle = temp.path().join("locald-agent.app");

        assemble(&bin, &bundle, "0.1.0-rc.1", None).unwrap();

        let plist = fs::read_to_string(bundle.join("Contents/Info.plist")).unwrap();
        assert!(plist.contains("<string>com.locald.agent</string>"));
        assert!(plist.contains("<string>locald-agent</string>"));
        assert!(plist.contains("<string>0.1.0-rc.1</string>"));
        assert!(plist.contains("<key>LSUIElement</key>\n    <true/>"));

        let exe = bundle.join("Contents/MacOS/locald-agent");
        assert_eq!(fs::read(&exe).unwrap(), b"fake-mach-o-agent-bytes");
        assert_eq!(
            fs::metadata(&exe).unwrap().permissions().mode() & 0o777,
            0o755
        );
        assert_eq!(
            fs::metadata(bundle.join("Contents/Info.plist"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o644
        );
        assert!(bundle.join("Contents/Resources").is_dir());
    }

    #[test]
    fn assemble_rejects_non_executable_symlink_and_existing_output() {
        let temp = tempfile::tempdir().unwrap();
        let bin = fake_agent_binary(temp.path());
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(assemble(&bin, &temp.path().join("a.app"), "0.1.0", None).is_err());

        fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
        let link = temp.path().join("agent-link");
        symlink(&bin, &link).unwrap();
        assert!(assemble(&link, &temp.path().join("b.app"), "0.1.0", None).is_err());

        let bundle = temp.path().join("c.app");
        assemble(&bin, &bundle, "0.1.0", None).unwrap();
        assert!(assemble(&bin, &bundle, "0.1.0", None).is_err());
    }

    #[test]
    fn pack_is_deterministic_strips_metadata_and_keeps_stapled_files() {
        let temp = tempfile::tempdir().unwrap();
        let bin = fake_agent_binary(temp.path());
        let bundle = temp.path().join("locald-agent.app");
        assemble(&bin, &bundle, "0.1.0", Some("0.1.0-rc.1")).unwrap();

        let sig_dir = bundle.join("Contents/_CodeSignature");
        fs::create_dir(&sig_dir).unwrap();
        let code_resources = sig_dir.join("CodeResources");
        fs::write(&code_resources, b"<plist>sig</plist>").unwrap();
        fs::set_permissions(&code_resources, fs::Permissions::from_mode(0o640)).unwrap();

        let stapled = bundle.join("Contents/CodeResources");
        fs::write(&stapled, b"notary-ticket").unwrap();

        let tar_one = temp.path().join("one.tar");
        let tar_two = temp.path().join("two.tar");
        pack(&bundle, &tar_one).unwrap();
        filetime::set_file_mtime(
            &code_resources,
            filetime::FileTime::from_unix_time(1_700_000_000, 0),
        )
        .unwrap();
        pack(&bundle, &tar_two).unwrap();

        assert_eq!(fs::read(&tar_one).unwrap(), fs::read(&tar_two).unwrap());

        let file = fs::File::open(&tar_one).unwrap();
        let mut archive = tar::Archive::new(file);
        let mut names = Vec::new();
        for entry in archive.entries().unwrap() {
            let entry = entry.unwrap();
            let path = entry.path().unwrap().to_string_lossy().into_owned();
            let header = entry.header();
            assert_eq!(header.mtime().unwrap(), 0);
            assert_eq!(header.uid().unwrap(), 0);
            assert_eq!(header.gid().unwrap(), 0);
            assert_eq!(header.username().unwrap(), Some(""));
            assert_eq!(header.groupname().unwrap(), Some(""));
            let expected_mode =
                if header.entry_type().is_dir() || path == "Contents/MacOS/locald-agent" {
                    0o755
                } else {
                    0o644
                };
            assert_eq!(header.mode().unwrap() & 0o777, expected_mode);
            names.push(path);
        }

        let mut sorted = names.clone();
        sorted.sort();
        assert_eq!(names, sorted);
        assert!(names.contains(&"Contents/_CodeSignature/CodeResources".to_string()));
        assert!(names.contains(&"Contents/CodeResources".to_string()));
    }

    #[test]
    fn pack_rejects_symlinks_missing_plist_and_non_executable_agent() {
        let temp = tempfile::tempdir().unwrap();
        let bin = fake_agent_binary(temp.path());
        let bundle = temp.path().join("locald-agent.app");
        assemble(&bin, &bundle, "0.1.0", None).unwrap();

        let symlink_path = bundle.join("Contents/Resources/link");
        symlink("../Info.plist", &symlink_path).unwrap();
        assert!(pack(&bundle, &temp.path().join("bad1.tar")).is_err());
        fs::remove_file(&symlink_path).unwrap();

        let exe = bundle.join("Contents/MacOS/locald-agent");
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(pack(&bundle, &temp.path().join("bad2.tar")).is_err());
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o755)).unwrap();

        fs::remove_file(bundle.join("Contents/Info.plist")).unwrap();
        assert!(pack(&bundle, &temp.path().join("bad3.tar")).is_err());
    }

    #[test]
    fn info_plist_matches_locald_cli_build_rs_template() {
        let build_rs = include_str!("../../locald-cli/build.rs");
        let xtask_plist = render_agent_info_plist("0.1.0&<1>", "0.1.0-rc.1\"'");
        assert!(xtask_plist.contains("<string>0.1.0&amp;&lt;1&gt;</string>"));
        assert!(xtask_plist.contains("<string>0.1.0-rc.1&quot;&apos;</string>"));

        for required_key in [
            "CFBundleIdentifier",
            "CFBundleExecutable",
            "CFBundleName",
            "CFBundleDisplayName",
            "CFBundlePackageType",
            "CFBundleShortVersionString",
            "CFBundleVersion",
            "LSUIElement",
            "LSMinimumSystemVersion",
            "NSDocumentsFolderUsageDescription",
            "NSDesktopFolderUsageDescription",
            "NSDownloadsFolderUsageDescription",
        ] {
            assert!(
                build_rs.contains(required_key),
                "build.rs missing {required_key}"
            );
            assert!(
                xtask_plist.contains(required_key),
                "xtask plist missing {required_key}"
            );
        }
    }
}
