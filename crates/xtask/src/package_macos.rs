use anyhow::{Context, Result, bail};
use flate2::Compression;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::{self, Permissions};
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use tar::{Archive, Builder, Header};

const ARCHIVE_NAME: &str = "locald-macos-aarch64.tar.gz";
const BUILD_COMMAND: &str =
    "cargo build --locked --release -p locald-cli --bin locald --features channel-stable";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckoutInfo {
    pub commit: String,
    pub tree: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitHubContext {
    #[serde(rename = "GITHUB_REPOSITORY")]
    pub repository: String,
    #[serde(rename = "GITHUB_RUN_ID")]
    pub run_id: String,
    #[serde(rename = "GITHUB_RUN_ATTEMPT")]
    pub run_attempt: String,
    #[serde(rename = "GITHUB_EVENT_NAME")]
    pub event_name: String,
    #[serde(rename = "GITHUB_REF")]
    pub git_ref: String,
    #[serde(rename = "GITHUB_SHA")]
    pub sha: String,
    #[serde(rename = "GITHUB_SERVER_URL")]
    pub server_url: String,
    #[serde(rename = "GITHUB_WORKFLOW")]
    pub workflow: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Provenance {
    pub schema_version: u32,
    pub checkout: CheckoutInfo,
    pub channel: String,
    pub rust_host: String,
    pub rustc_verbose_version: String,
    pub binary_architecture: String,
    pub build_command: String,
    pub github: GitHubContext,
    pub run_url: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BinaryRecord {
    pub name: String,
    pub sha256: String,
    pub mode: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StageManifest {
    pub schema_version: u32,
    pub checkout: CheckoutInfo,
    pub channel: String,
    pub rust_host: String,
    pub rustc_verbose_version: String,
    pub binary_architecture: String,
    pub build_command: String,
    pub github: GitHubContext,
    pub run_url: String,
    pub binary: BinaryRecord,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchiveRecord {
    pub name: String,
    pub sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactReceipt {
    pub schema_version: u32,
    pub checkout: CheckoutInfo,
    pub channel: String,
    pub rust_host: String,
    pub rustc_verbose_version: String,
    pub binary_architecture: String,
    pub build_command: String,
    pub github: GitHubContext,
    pub run_url: String,
    pub binary: BinaryRecord,
    pub archive: ArchiveRecord,
}

pub trait ProvenanceProvider {
    fn platform(&self) -> Result<String>;
    fn rustc_verbose_version(&self) -> Result<String>;
    fn lipo_arches(&self, binary: &Path) -> Result<Vec<String>>;
    fn checkout(&self) -> Result<CheckoutInfo>;
    fn env_var(&self, name: &str) -> Result<String>;
}

pub struct SystemProvenance;

impl ProvenanceProvider for SystemProvenance {
    fn platform(&self) -> Result<String> {
        let output = Command::new("uname")
            .arg("-s")
            .output()
            .context("failed to run `uname -s`")?;
        if !output.status.success() {
            bail!(
                "`uname -s` failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    }

    fn rustc_verbose_version(&self) -> Result<String> {
        let output = Command::new("rustc")
            .arg("-vV")
            .output()
            .context("failed to run `rustc -vV`")?;
        if !output.status.success() {
            bail!(
                "`rustc -vV` failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    }

    fn lipo_arches(&self, binary: &Path) -> Result<Vec<String>> {
        let output = Command::new("/usr/bin/lipo")
            .arg("-archs")
            .arg(binary)
            .output()
            .with_context(|| {
                format!("failed to run `/usr/bin/lipo -archs {}`", binary.display())
            })?;
        if !output.status.success() {
            bail!(
                "`/usr/bin/lipo -archs {}` failed: {}",
                binary.display(),
                String::from_utf8_lossy(&output.stderr)
            );
        }
        Ok(String::from_utf8_lossy(&output.stdout)
            .split_whitespace()
            .map(ToOwned::to_owned)
            .collect())
    }

    fn checkout(&self) -> Result<CheckoutInfo> {
        let commit = run_git_rev_parse("HEAD")?;
        let tree = run_git_rev_parse("HEAD^{tree}")?;
        Ok(CheckoutInfo { commit, tree })
    }

    fn env_var(&self, name: &str) -> Result<String> {
        let val = std::env::var(name)
            .with_context(|| format!("missing required environment variable `{name}`"))?;
        if val.trim().is_empty() {
            bail!("required environment variable `{name}` is empty");
        }
        Ok(val)
    }
}

fn run_git_rev_parse(rev: &str) -> Result<String> {
    let output = Command::new("git")
        .args(["rev-parse", rev])
        .output()
        .with_context(|| format!("failed to run `git rev-parse {rev}`"))?;
    if !output.status.success() {
        bail!(
            "`git rev-parse {rev}` failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

pub fn stage_binary(binary: &Path, stage: &Path) -> Result<()> {
    stage_binary_with(binary, stage, &SystemProvenance)
}

pub fn package_binary(stage: &Path, output: &Path) -> Result<()> {
    package_binary_with(stage, output, &SystemProvenance)
}

pub fn collect_provenance(binary: &Path, provider: &dyn ProvenanceProvider) -> Result<Provenance> {
    let platform = provider.platform()?;
    if platform != "Darwin" {
        bail!("unsupported host platform `{platform}`: expected Darwin");
    }

    let rustc_v = provider.rustc_verbose_version()?;
    let hosts: Vec<String> = rustc_v
        .lines()
        .filter_map(|line| line.strip_prefix("host:"))
        .map(|rest| rest.trim().to_string())
        .collect();
    if hosts.as_slice() != ["aarch64-apple-darwin"] {
        bail!("unsupported rustc host `{hosts:?}`: expected [\"aarch64-apple-darwin\"]");
    }

    let arches = provider.lipo_arches(binary)?;
    if arches.as_slice() != ["arm64"] {
        bail!("unsupported binary architectures `{arches:?}`: expected [\"arm64\"]");
    }

    let event_name = provider.env_var("GITHUB_EVENT_NAME")?;
    if event_name != "push" && event_name != "pull_request" {
        bail!("artifacts are only produced for main/PR CI (got GITHUB_EVENT_NAME={event_name:?})");
    }

    let repository = provider.env_var("GITHUB_REPOSITORY")?;
    let run_id = provider.env_var("GITHUB_RUN_ID")?;
    let run_attempt = provider.env_var("GITHUB_RUN_ATTEMPT")?;
    let git_ref = provider.env_var("GITHUB_REF")?;
    let sha = provider.env_var("GITHUB_SHA")?;
    let server_url = provider.env_var("GITHUB_SERVER_URL")?;
    let workflow = provider.env_var("GITHUB_WORKFLOW")?;
    let run_url = format!("{server_url}/{repository}/actions/runs/{run_id}");

    Ok(Provenance {
        schema_version: 1,
        checkout: provider.checkout()?,
        channel: "stable".to_string(),
        rust_host: hosts[0].clone(),
        rustc_verbose_version: rustc_v,
        binary_architecture: arches[0].clone(),
        build_command: BUILD_COMMAND.to_string(),
        github: GitHubContext {
            repository,
            run_id,
            run_attempt,
            event_name,
            git_ref,
            sha,
            server_url,
            workflow,
        },
        run_url,
    })
}

pub fn stage_binary_with(
    binary: &Path,
    stage: &Path,
    provider: &dyn ProvenanceProvider,
) -> Result<()> {
    let resolved = binary
        .canonicalize()
        .with_context(|| format!("failed to resolve binary path {}", binary.display()))?;
    let meta = fs::metadata(&resolved)
        .with_context(|| format!("failed to stat binary {}", resolved.display()))?;
    if !meta.is_file() {
        bail!("binary `{}` is not a regular file", resolved.display());
    }
    let mode = meta.permissions().mode() & 0o7777;
    if mode & 0o100 == 0 {
        bail!(
            "binary `{}` must be owner-executable (mode {:o})",
            resolved.display(),
            mode
        );
    }

    let provenance = collect_provenance(&resolved, provider)?;
    let source_sha256 = sha256_file(&resolved)?;

    if stage.exists() {
        bail!("stage directory `{}` already exists", stage.display());
    }
    fs::create_dir(stage)
        .with_context(|| format!("failed to create stage directory {}", stage.display()))?;

    let staged_binary = stage.join("locald");
    fs::copy(&resolved, &staged_binary).with_context(|| {
        format!(
            "failed to copy `{}` to `{}`",
            resolved.display(),
            staged_binary.display()
        )
    })?;
    fs::set_permissions(&staged_binary, Permissions::from_mode(mode)).with_context(|| {
        format!(
            "failed to set permissions on staged binary `{}`",
            staged_binary.display()
        )
    })?;

    let staged_sha256 = sha256_file(&staged_binary)?;
    if staged_sha256 != source_sha256 {
        bail!("binary changed while preserving smoke-tested bytes");
    }

    let manifest = StageManifest {
        schema_version: provenance.schema_version,
        checkout: provenance.checkout,
        channel: provenance.channel,
        rust_host: provenance.rust_host,
        rustc_verbose_version: provenance.rustc_verbose_version,
        binary_architecture: provenance.binary_architecture,
        build_command: provenance.build_command,
        github: provenance.github,
        run_url: provenance.run_url,
        binary: BinaryRecord {
            name: "locald".to_string(),
            sha256: source_sha256,
            mode,
        },
    };

    let manifest_json = format!("{}\n", serde_json::to_string_pretty(&manifest)?);
    fs::write(stage.join("manifest.json"), manifest_json)
        .context("failed to write stage/manifest.json")?;
    fs::write(
        stage.join("source-path.txt"),
        resolved.to_string_lossy().as_bytes(),
    )
    .context("failed to write stage/source-path.txt")?;

    Ok(())
}

pub fn package_binary_with(
    stage: &Path,
    output: &Path,
    provider: &dyn ProvenanceProvider,
) -> Result<()> {
    let manifest_bytes = fs::read_to_string(stage.join("manifest.json"))
        .with_context(|| format!("failed to read `{}/manifest.json`", stage.display()))?;
    let manifest: StageManifest =
        serde_json::from_str(&manifest_bytes).context("failed to parse stage/manifest.json")?;
    let source_path_raw = fs::read_to_string(stage.join("source-path.txt"))
        .with_context(|| format!("failed to read `{}/source-path.txt`", stage.display()))?;
    let source_path = PathBuf::from(source_path_raw.trim());

    let staged_binary = stage.join("locald");
    let staged_sha256 = sha256_file(&staged_binary)?;
    let source_sha256 = sha256_file(&source_path)?;
    if staged_sha256 != manifest.binary.sha256 || source_sha256 != manifest.binary.sha256 {
        bail!("binary changed after smoke test");
    }

    let staged_meta = fs::metadata(&staged_binary)
        .with_context(|| format!("failed to stat `{}`", staged_binary.display()))?;
    let staged_mode = staged_meta.permissions().mode() & 0o7777;
    if staged_mode != manifest.binary.mode || (manifest.binary.mode & 0o100) == 0 {
        bail!(
            "staged binary permissions {:o} do not match expected {:o}",
            staged_mode,
            manifest.binary.mode
        );
    }

    let current_checkout = provider.checkout()?;
    if current_checkout != manifest.checkout {
        bail!(
            "checkout changed between stage ({:?}) and package ({:?})",
            manifest.checkout,
            current_checkout
        );
    }

    if output.exists() {
        bail!("output directory `{}` already exists", output.display());
    }
    fs::create_dir(output)
        .with_context(|| format!("failed to create output directory {}", output.display()))?;

    let archive_path = output.join(ARCHIVE_NAME);
    {
        let archive_file = fs::File::create(&archive_path)
            .with_context(|| format!("failed to create `{}`", archive_path.display()))?;
        let encoder = GzEncoder::new(archive_file, Compression::default());
        let mut builder = Builder::new(encoder);

        let binary_bytes = fs::read(&staged_binary)?;
        let mut bin_header = Header::new_gnu();
        bin_header.set_size(binary_bytes.len() as u64);
        bin_header.set_mode(staged_mode);
        bin_header.set_mtime(0);
        bin_header.set_cksum();
        builder
            .append_data(&mut bin_header, "locald", binary_bytes.as_slice())
            .context("failed to append locald to archive")?;

        let mut manifest_header = Header::new_gnu();
        manifest_header.set_size(manifest_bytes.len() as u64);
        manifest_header.set_mode(0o644);
        manifest_header.set_mtime(0);
        manifest_header.set_cksum();
        builder
            .append_data(
                &mut manifest_header,
                "manifest.json",
                manifest_bytes.as_bytes(),
            )
            .context("failed to append manifest.json to archive")?;

        let encoder = builder
            .into_inner()
            .context("failed to finalize tar builder")?;
        encoder.finish().context("failed to finish gzip stream")?;
    }

    verify_archive_binary(&archive_path, &manifest.binary.sha256, manifest.binary.mode)?;

    let archive_sha256 = sha256_file(&archive_path)?;
    let receipt = ArtifactReceipt {
        schema_version: manifest.schema_version,
        checkout: manifest.checkout,
        channel: manifest.channel,
        rust_host: manifest.rust_host,
        rustc_verbose_version: manifest.rustc_verbose_version,
        binary_architecture: manifest.binary_architecture,
        build_command: manifest.build_command,
        github: manifest.github,
        run_url: manifest.run_url,
        binary: manifest.binary,
        archive: ArchiveRecord {
            name: ARCHIVE_NAME.to_string(),
            sha256: archive_sha256.clone(),
        },
    };

    let receipt_path = output.join("artifact.json");
    let receipt_json = format!("{}\n", serde_json::to_string_pretty(&receipt)?);
    fs::write(&receipt_path, receipt_json).context("failed to write output/artifact.json")?;
    let receipt_sha256 = sha256_file(&receipt_path)?;

    let sums = format!("{archive_sha256}  {ARCHIVE_NAME}\n{receipt_sha256}  artifact.json\n");
    fs::write(output.join("SHA256SUMS"), sums).context("failed to write output/SHA256SUMS")?;

    Ok(())
}

fn verify_archive_binary(
    archive_path: &Path,
    expected_sha256: &str,
    expected_mode: u32,
) -> Result<()> {
    let file = fs::File::open(archive_path).with_context(|| {
        format!(
            "failed to open archive `{}` for verification",
            archive_path.display()
        )
    })?;
    let mut archive = Archive::new(GzDecoder::new(file));
    let mut entries = BTreeMap::new();

    for entry in archive.entries().context("failed to read tar entries")? {
        let mut entry = entry?;
        let path = entry.path()?.to_string_lossy().into_owned();
        let mode = entry.header().mode()? & 0o7777;
        let mut bytes = Vec::new();
        entry.read_to_end(&mut bytes)?;
        entries.insert(path, (mode, sha256_bytes(&bytes)));
    }

    let Some((archived_mode, archived_sha256)) = entries.get("locald") else {
        bail!(
            "archive `{}` is missing `locald` member",
            archive_path.display()
        );
    };
    if archived_sha256 != expected_sha256 {
        bail!(
            "archived binary sha256 `{archived_sha256}` does not match staged `{expected_sha256}`"
        );
    }
    if *archived_mode != expected_mode {
        bail!("archived binary mode `{archived_mode:o}` does not match staged `{expected_mode:o}`");
    }
    if !entries.contains_key("manifest.json") {
        bail!(
            "archive `{}` is missing `manifest.json` member",
            archive_path.display()
        );
    }
    Ok(())
}

fn sha256_file(path: &Path) -> Result<String> {
    let bytes = fs::read(path)
        .with_context(|| format!("failed to read `{}` for sha256", path.display()))?;
    Ok(sha256_bytes(&bytes))
}

fn sha256_bytes(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use tempfile::TempDir;

    struct MockProvenance {
        platform: String,
        rustc_v: String,
        arches: Vec<String>,
        commit: String,
        tree: String,
        env: HashMap<String, String>,
    }

    impl MockProvenance {
        fn valid() -> Self {
            let mut env = HashMap::new();
            env.insert("GITHUB_REPOSITORY".into(), "wycats/locald".into());
            env.insert("GITHUB_RUN_ID".into(), "12345".into());
            env.insert("GITHUB_RUN_ATTEMPT".into(), "1".into());
            env.insert("GITHUB_EVENT_NAME".into(), "pull_request".into());
            env.insert("GITHUB_REF".into(), "refs/pull/166/merge".into());
            env.insert("GITHUB_SHA".into(), "deadbeef".into());
            env.insert("GITHUB_SERVER_URL".into(), "https://github.com".into());
            env.insert("GITHUB_WORKFLOW".into(), "CI".into());
            Self {
                platform: "Darwin".into(),
                rustc_v: "rustc 1.97.0\nhost: aarch64-apple-darwin\n".into(),
                arches: vec!["arm64".into()],
                commit: "abc123".into(),
                tree: "tree456".into(),
                env,
            }
        }
    }

    impl ProvenanceProvider for MockProvenance {
        fn platform(&self) -> Result<String> {
            Ok(self.platform.clone())
        }

        fn rustc_verbose_version(&self) -> Result<String> {
            Ok(self.rustc_v.clone())
        }

        fn lipo_arches(&self, _binary: &Path) -> Result<Vec<String>> {
            Ok(self.arches.clone())
        }

        fn checkout(&self) -> Result<CheckoutInfo> {
            Ok(CheckoutInfo {
                commit: self.commit.clone(),
                tree: self.tree.clone(),
            })
        }

        fn env_var(&self, name: &str) -> Result<String> {
            self.env
                .get(name)
                .cloned()
                .with_context(|| format!("missing env {name}"))
        }
    }

    fn write_fake_binary(dir: &Path, name: &str, contents: &[u8], mode: u32) -> PathBuf {
        let path = dir.join(name);
        fs::write(&path, contents).unwrap();
        fs::set_permissions(&path, Permissions::from_mode(mode)).unwrap();
        path
    }

    #[test]
    fn stage_and_package_preserve_smoke_tested_binary_bytes_and_mode() {
        let tmp = TempDir::new().unwrap();
        let bytes = b"\xfe\xed\xfa\xcf-fake-macho-binary-bytes";
        let binary = write_fake_binary(tmp.path(), "locald", bytes, 0o751);
        let stage = tmp.path().join("stage");
        let output = tmp.path().join("output");
        let prov = MockProvenance::valid();

        stage_binary_with(&binary, &stage, &prov).unwrap();
        assert_eq!(fs::read(stage.join("locald")).unwrap(), bytes);
        assert_eq!(
            fs::metadata(stage.join("locald"))
                .unwrap()
                .permissions()
                .mode()
                & 0o7777,
            0o751
        );

        package_binary_with(&stage, &output, &prov).unwrap();

        let archive_path = output.join(ARCHIVE_NAME);
        let file = fs::File::open(&archive_path).unwrap();
        let mut archive = Archive::new(GzDecoder::new(file));
        let mut names = Vec::new();
        let mut archived_binary = Vec::new();
        let mut archived_mode = 0;

        for entry in archive.entries().unwrap() {
            let mut entry = entry.unwrap();
            let name = entry.path().unwrap().to_string_lossy().into_owned();
            if name == "locald" {
                archived_mode = entry.header().mode().unwrap() & 0o7777;
                entry.read_to_end(&mut archived_binary).unwrap();
            }
            names.push(name);
        }

        assert_eq!(names, vec!["locald", "manifest.json"]);
        assert_eq!(archived_binary, bytes);
        assert_eq!(archived_mode, 0o751);

        let receipt_raw = fs::read_to_string(output.join("artifact.json")).unwrap();
        let receipt_value: serde_json::Value = serde_json::from_str(&receipt_raw).unwrap();
        assert_eq!(receipt_value["github"]["GITHUB_SHA"], "deadbeef");
        assert!(!output.join("source-path.txt").exists());

        let receipt: ArtifactReceipt = serde_json::from_str(&receipt_raw).unwrap();
        assert_eq!(receipt.schema_version, 1);
        assert_eq!(receipt.binary.sha256, sha256_bytes(bytes));
        assert_eq!(receipt.binary.mode, 0o751);
        assert_eq!(receipt.archive.name, ARCHIVE_NAME);
        assert_eq!(receipt.archive.sha256, sha256_file(&archive_path).unwrap());
        assert_eq!(
            receipt.run_url,
            "https://github.com/wycats/locald/actions/runs/12345"
        );

        let sums = fs::read_to_string(output.join("SHA256SUMS")).unwrap();
        let expected_sums = format!(
            "{}  {}\n{}  artifact.json\n",
            receipt.archive.sha256,
            ARCHIVE_NAME,
            sha256_file(&output.join("artifact.json")).unwrap()
        );
        assert_eq!(sums, expected_sums);
    }

    #[test]
    fn stage_rejects_non_executable_binary() {
        let tmp = TempDir::new().unwrap();
        let binary = write_fake_binary(tmp.path(), "locald", b"not-exec", 0o644);
        let stage = tmp.path().join("stage");
        let err = stage_binary_with(&binary, &stage, &MockProvenance::valid()).unwrap_err();
        assert!(err.to_string().contains("owner-executable"), "{err}");
    }

    #[test]
    fn stage_rejects_existing_stage_dir() {
        let tmp = TempDir::new().unwrap();
        let binary = write_fake_binary(tmp.path(), "locald", b"exec", 0o755);
        let stage = tmp.path().join("stage");
        fs::create_dir(&stage).unwrap();
        let err = stage_binary_with(&binary, &stage, &MockProvenance::valid()).unwrap_err();
        assert!(err.to_string().contains("already exists"), "{err}");
    }

    #[test]
    fn package_rejects_binary_modified_after_smoke_test() {
        let tmp = TempDir::new().unwrap();
        let binary = write_fake_binary(tmp.path(), "locald", b"original", 0o755);
        let stage = tmp.path().join("stage");
        let output = tmp.path().join("output");
        let prov = MockProvenance::valid();
        stage_binary_with(&binary, &stage, &prov).unwrap();

        fs::write(&binary, b"tampered").unwrap();
        let err = package_binary_with(&stage, &output, &prov).unwrap_err();
        assert!(err.to_string().contains("changed after smoke"), "{err}");
    }

    #[test]
    fn package_rejects_permission_change_after_smoke_test() {
        let tmp = TempDir::new().unwrap();
        let binary = write_fake_binary(tmp.path(), "locald", b"original", 0o755);
        let stage = tmp.path().join("stage");
        let output = tmp.path().join("output");
        let prov = MockProvenance::valid();
        stage_binary_with(&binary, &stage, &prov).unwrap();

        fs::set_permissions(stage.join("locald"), Permissions::from_mode(0o644)).unwrap();
        let err = package_binary_with(&stage, &output, &prov).unwrap_err();
        assert!(err.to_string().contains("permissions"), "{err}");
    }

    #[test]
    fn package_rejects_checkout_mutation_between_stage_and_package() {
        let tmp = TempDir::new().unwrap();
        let binary = write_fake_binary(tmp.path(), "locald", b"original", 0o755);
        let stage = tmp.path().join("stage");
        let output = tmp.path().join("output");
        let prov = MockProvenance::valid();
        stage_binary_with(&binary, &stage, &prov).unwrap();

        let mut mutated = MockProvenance::valid();
        mutated.commit = "different-commit".into();
        let err = package_binary_with(&stage, &output, &mutated).unwrap_err();
        assert!(err.to_string().contains("checkout changed"), "{err}");
    }

    #[test]
    fn provenance_requires_ci_pr_or_push_event() {
        let tmp = TempDir::new().unwrap();
        let binary = write_fake_binary(tmp.path(), "locald", b"exec", 0o755);
        let mut prov = MockProvenance::valid();
        prov.env
            .insert("GITHUB_EVENT_NAME".into(), "workflow_dispatch".into());
        let err = collect_provenance(&binary, &prov).unwrap_err();
        assert!(
            err.to_string()
                .contains("artifacts are only produced for main/PR CI"),
            "{err}"
        );
    }

    #[test]
    fn provenance_requires_apple_silicon_host_and_arm64_binary() {
        let tmp = TempDir::new().unwrap();
        let binary = write_fake_binary(tmp.path(), "locald", b"exec", 0o755);

        let mut wrong_platform = MockProvenance::valid();
        wrong_platform.platform = "Linux".into();
        assert!(collect_provenance(&binary, &wrong_platform).is_err());

        let mut wrong_host = MockProvenance::valid();
        wrong_host.rustc_v = "rustc 1.97.0\nhost: x86_64-apple-darwin\n".into();
        assert!(collect_provenance(&binary, &wrong_host).is_err());

        let mut universal_binary = MockProvenance::valid();
        universal_binary.arches = vec!["x86_64".into(), "arm64".into()];
        assert!(collect_provenance(&binary, &universal_binary).is_err());
    }

    #[test]
    fn workflow_triggers_on_xtask_changes_and_runs_xtask_package_macos() {
        let repo_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let ci_yml = fs::read_to_string(repo_root.join(".github/workflows/ci.yml")).unwrap();
        let build_job = ci_yml
            .split("\n  macos-build:\n")
            .nth(1)
            .expect("macos-build job missing")
            .split("\n  macos-tests:\n")
            .next()
            .expect("macos-tests job missing");

        assert!(
            build_job.contains(
                "needs.changes.outputs.rust == 'true' || needs.changes.outputs.web == 'true'"
            ),
            "macos-build must gate on rust or web changes"
        );

        let filters = ci_yml
            .split("          filters: |\n")
            .nth(1)
            .expect("filters block missing")
            .split("            vscode:")
            .next()
            .expect("vscode filter missing");
        for required_pattern in [
            "- '**/*.rs'",
            "- '**/Cargo.toml'",
            "- '**/Cargo.lock'",
            "- '.cargo/**'",
            "- '.config/nextest.toml'",
            "- '.github/workflows/ci.yml'",
            "- 'locald-dashboard/**'",
            "- 'locald-docs/**'",
            "- 'docs/design/**'",
            "- 'package.json'",
            "- 'pnpm-lock.yaml'",
            "- 'pnpm-workspace.yaml'",
            "- '.npmrc'",
        ] {
            assert!(
                filters.contains(required_pattern),
                "filters must cover {required_pattern}"
            );
        }
        assert!(
            !ci_yml.contains("scripts/ci/"),
            "ci.yml must no longer reference scripts/ci/"
        );
        assert!(
            !ci_yml.contains("package_macos.py"),
            "ci.yml must no longer invoke package_macos.py"
        );

        let order = [
            "name: Setup Rust cache",
            "run: cargo test --locked -p xtask",
            "name: Cache built embedded UI assets",
            "cargo build --locked --release -p locald-cli --bin locald --features channel-stable",
            "Smoke test - version",
            "Smoke test - help",
            "Preserve smoke-tested stable binary",
            "cargo run --locked -p xtask -- ci package-macos stage",
            "Package verified macOS binary",
            "cargo run --locked -p xtask -- ci package-macos package",
            "Upload verified macOS binary",
        ];
        let mut last = 0;
        for marker in order {
            let pos = build_job
                .find(marker)
                .unwrap_or_else(|| panic!("missing marker in macos-build: {marker}"));
            assert!(pos >= last, "out-of-order marker in macos-build: {marker}");
            last = pos;
        }

        for step_name in [
            "Preserve smoke-tested stable binary",
            "Package verified macOS binary",
            "Upload verified macOS binary",
        ] {
            let step = build_job
                .split(&format!("- name: {step_name}"))
                .nth(1)
                .unwrap_or_else(|| panic!("missing step {step_name}"))
                .split("\n      - ")
                .next()
                .unwrap();
            assert!(
                step.contains("if: ${{ steps.gate.outputs.run == 'true' }}"),
                "step `{step_name}` must guard on steps.gate.outputs.run"
            );
            assert!(
                !step.contains("always()"),
                "step `{step_name}` must not use always()"
            );
        }
    }

    #[test]
    fn workflow_runs_parallel_macos_nextest_matrix_with_timeout() {
        let repo_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let ci_yml = fs::read_to_string(repo_root.join(".github/workflows/ci.yml")).unwrap();
        let nextest_toml = fs::read_to_string(repo_root.join(".config/nextest.toml")).unwrap();
        assert!(
            nextest_toml.contains("[profile.ci]") && nextest_toml.contains("slow-timeout"),
            ".config/nextest.toml must define [profile.ci] slow-timeout"
        );

        let tests_job = ci_yml
            .split("\n  macos-tests:\n")
            .nth(1)
            .expect("macos-tests job missing")
            .split("\n  rust-tests-coverage:")
            .next()
            .expect("rust-tests-coverage job missing");
        assert!(
            tests_job.contains(
                "needs.changes.outputs.rust == 'true' || needs.changes.outputs.web == 'true'"
            ),
            "macos-tests must gate on rust or web changes"
        );
        assert!(
            tests_job.contains("taiki-e/install-action@nextest")
                && tests_job.contains("cargo nextest run --profile ci")
                && tests_job.contains("--features channel-stable")
                && tests_job.contains("--all-features"),
            "macos-tests must run nextest for both stable and all-features"
        );
    }
}
