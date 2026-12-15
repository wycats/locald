//! Agent skill & guidance integration (`locald ai`).
//!
//! Embeds the canonical `locald`, `locald-config`, and explicit-only
//! `locald-doctor` skills plus the ambient `AGENTS.md` cue directly from
//! `agent-skills/`, and installs/removes them cleanly for Claude Code, Codex,
//! Antigravity, VS Code Copilot, and Pi without requiring Node or a second
//! repository.

use anyhow::{Context, Result};
use clap::ValueEnum;
use serde::Serialize;
use std::path::{Path, PathBuf};

use crate::error::CliResult;
use crate::style;

const AMBIENT_BLOCK: &str = include_str!("../../../agent-skills/ambient.md");
const SKILL_LOCALD: &str = include_str!("../../../agent-skills/locald/SKILL.md");
const SKILL_LOCALD_CONFIG: &str = include_str!("../../../agent-skills/locald-config/SKILL.md");
const SKILL_LOCALD_DOCTOR: &str = include_str!("../../../agent-skills/locald-doctor/SKILL.md");

const AMBIENT_START_MARKER: &str = "<!-- locald:start -->";
const AMBIENT_END_MARKER: &str = "<!-- locald:end -->";

const CODEX_DOCTOR_SIDECAR: &str = "policy:\n  allow_implicit_invocation: false\n";

const SKILLS: &[(&str, &str, bool)] = &[
    ("locald", SKILL_LOCALD, false),
    ("locald-config", SKILL_LOCALD_CONFIG, false),
    ("locald-doctor", SKILL_LOCALD_DOCTOR, true),
];

/// Supported coding-agent hosts for user-level skill installation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum AiHost {
    /// Claude Code (`~/.claude/skills/`)
    Claude,
    /// Codex (`~/.codex/skills/`)
    Codex,
    /// Google Antigravity (`~/.gemini/config/skills/`)
    Antigravity,
    /// VS Code / GitHub Copilot (`~/.copilot/skills/`)
    Copilot,
    /// Pi (`~/.pi/agent/skills/`)
    Pi,
}

impl AiHost {
    pub const ALL: &[Self] = &[
        Self::Claude,
        Self::Codex,
        Self::Antigravity,
        Self::Copilot,
        Self::Pi,
    ];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Antigravity => "antigravity",
            Self::Copilot => "copilot",
            Self::Pi => "pi",
        }
    }

    #[must_use]
    pub fn skills_dir(self, home: &Path) -> PathBuf {
        match self {
            Self::Claude => home.join(".claude/skills"),
            Self::Codex => home.join(".codex/skills"),
            Self::Antigravity => home.join(".gemini/config/skills"),
            Self::Copilot => home.join(".copilot/skills"),
            Self::Pi => home.join(".pi/agent/skills"),
        }
    }

    #[must_use]
    fn host_root(self, home: &Path) -> PathBuf {
        match self {
            Self::Claude => home.join(".claude"),
            Self::Codex => home.join(".codex"),
            Self::Antigravity => home.join(".gemini/config"),
            Self::Copilot => home.join(".copilot"),
            Self::Pi => home.join(".pi/agent"),
        }
    }
}

#[derive(Debug, Serialize)]
pub struct HostInstallStatus {
    pub host: &'static str,
    pub skills_dir: PathBuf,
    pub detected: bool,
    pub installed_skills: Vec<&'static str>,
}

fn home_dir() -> Result<PathBuf> {
    home::home_dir().context("Could not determine home directory")
}

fn resolve_target_hosts(hosts: &[AiHost], home: &Path) -> Vec<AiHost> {
    if !hosts.is_empty() {
        return hosts.to_vec();
    }
    let detected: Vec<AiHost> = AiHost::ALL
        .iter()
        .copied()
        .filter(|host| host.host_root(home).is_dir())
        .collect();
    if detected.is_empty() {
        AiHost::ALL.to_vec()
    } else {
        detected
    }
}

pub fn install_for_host(host: AiHost, home: &Path, dry_run: bool) -> Result<Vec<PathBuf>> {
    let base = host.skills_dir(home);
    let mut written = Vec::new();
    for &(name, content, is_explicit) in SKILLS {
        let skill_dir = base.join(name);
        let skill_file = skill_dir.join("SKILL.md");
        written.push(skill_file.clone());
        if !dry_run {
            std::fs::create_dir_all(&skill_dir)
                .with_context(|| format!("Failed to create {}", skill_dir.display()))?;
            std::fs::write(&skill_file, content)
                .with_context(|| format!("Failed to write {}", skill_file.display()))?;
        }
        // Codex uses an `agents/openai.yaml` sidecar to enforce explicit-only
        // invocation (`policy.allow_implicit_invocation: false`).
        if host == AiHost::Codex && is_explicit {
            let sidecar_dir = skill_dir.join("agents");
            let sidecar_file = sidecar_dir.join("openai.yaml");
            written.push(sidecar_file.clone());
            if !dry_run {
                std::fs::create_dir_all(&sidecar_dir)
                    .with_context(|| format!("Failed to create {}", sidecar_dir.display()))?;
                std::fs::write(&sidecar_file, CODEX_DOCTOR_SIDECAR)
                    .with_context(|| format!("Failed to write {}", sidecar_file.display()))?;
            }
        }
    }
    Ok(written)
}

pub fn remove_for_host(host: AiHost, home: &Path, dry_run: bool) -> Result<Vec<PathBuf>> {
    let base = host.skills_dir(home);
    let mut removed = Vec::new();
    for &(name, _, _) in SKILLS {
        let skill_dir = base.join(name);
        if skill_dir.exists() {
            removed.push(skill_dir.clone());
            if !dry_run {
                std::fs::remove_dir_all(&skill_dir)
                    .with_context(|| format!("Failed to remove {}", skill_dir.display()))?;
            }
        }
    }
    Ok(removed)
}

#[must_use]
pub fn inspect_status(home: &Path) -> Vec<HostInstallStatus> {
    AiHost::ALL
        .iter()
        .copied()
        .map(|host| {
            let skills_dir = host.skills_dir(home);
            let installed_skills = SKILLS
                .iter()
                .filter(|&&(name, _, _)| skills_dir.join(name).join("SKILL.md").is_file())
                .map(|&(name, _, _)| name)
                .collect();
            HostInstallStatus {
                host: host.as_str(),
                skills_dir,
                detected: host.host_root(home).is_dir(),
                installed_skills,
            }
        })
        .collect()
}

/// Upsert the marked ambient cue block (`<!-- locald:start -->` ...
/// `<!-- locald:end -->`) into `<project_root>/AGENTS.md` without disturbing
/// any surrounding content.
pub fn upsert_project_agents_md(project_root: &Path, dry_run: bool) -> Result<PathBuf> {
    let agents_path = project_root.join("AGENTS.md");
    let existing = if agents_path.is_file() {
        std::fs::read_to_string(&agents_path)
            .with_context(|| format!("Failed to read {}", agents_path.display()))?
    } else {
        String::new()
    };

    let marked_block = format!(
        "{AMBIENT_START_MARKER}\n{}\n{AMBIENT_END_MARKER}\n",
        AMBIENT_BLOCK.trim_end()
    );
    let updated = replace_or_append_marked_block(&existing, &marked_block);

    if !dry_run {
        std::fs::write(&agents_path, updated)
            .with_context(|| format!("Failed to write {}", agents_path.display()))?;
    }
    Ok(agents_path)
}

fn replace_or_append_marked_block(existing: &str, marked_block: &str) -> String {
    if let (Some(start), Some(end_marker_start)) = (
        existing.find(AMBIENT_START_MARKER),
        existing.find(AMBIENT_END_MARKER),
    ) && end_marker_start >= start
    {
        let after_end = end_marker_start + AMBIENT_END_MARKER.len();
        let after_newline = if existing[after_end..].starts_with('\n') {
            after_end + 1
        } else {
            after_end
        };
        let mut out = String::with_capacity(existing.len() + marked_block.len());
        out.push_str(&existing[..start]);
        out.push_str(marked_block);
        out.push_str(&existing[after_newline..]);
        return out;
    }

    if existing.trim().is_empty() {
        marked_block.to_owned()
    } else if existing.ends_with("\n\n") {
        format!("{existing}{marked_block}")
    } else if existing.ends_with('\n') {
        format!("{existing}\n{marked_block}")
    } else {
        format!("{existing}\n\n{marked_block}")
    }
}

/// Build the native host CLI command to register `locald mcp` for hosts where
/// shell sandboxing can block `/tmp/locald.sock`.
#[must_use]
pub fn mcp_registration_command(
    host: AiHost,
    locald_exe: &Path,
) -> Option<(&'static str, Vec<String>)> {
    let exe = locald_exe.to_string_lossy().into_owned();
    match host {
        AiHost::Codex => Some((
            "codex",
            vec![
                "mcp".to_owned(),
                "add".to_owned(),
                "locald".to_owned(),
                "--".to_owned(),
                exe,
                "mcp".to_owned(),
            ],
        )),
        AiHost::Claude => Some((
            "claude",
            vec![
                "mcp".to_owned(),
                "add".to_owned(),
                "--scope".to_owned(),
                "user".to_owned(),
                "locald".to_owned(),
                "--".to_owned(),
                exe,
                "mcp".to_owned(),
            ],
        )),
        // VS Code Copilot already has native `languageModelTools`; Antigravity
        // and Pi run unsandboxed shells and do not need an MCP transport bridge.
        AiHost::Antigravity | AiHost::Copilot | AiHost::Pi => None,
    }
}

fn register_mcp_for_host(host: AiHost, locald_exe: &Path, dry_run: bool) -> Result<()> {
    let Some((program, args)) = mcp_registration_command(host, locald_exe) else {
        return Ok(());
    };
    let rendered = format!("{program} {}", args.join(" "));
    if dry_run {
        println!(
            "{} Would register MCP server for {}: `{rendered}`",
            style::INFO,
            host.as_str()
        );
        return Ok(());
    }
    let output = std::process::Command::new(program)
        .args(&args)
        .output()
        .with_context(|| format!("Failed to run `{rendered}`"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = stderr.trim();
        if detail.to_ascii_lowercase().contains("already exists") {
            println!(
                "{} MCP server `locald` already registered for {}",
                style::CHECK,
                host.as_str()
            );
            return Ok(());
        }
        anyhow::bail!("`{rendered}` failed: {detail}");
    }
    println!(
        "{} Registered MCP server `locald` for {}",
        style::CHECK,
        host.as_str()
    );
    Ok(())
}

pub fn handle_install(hosts: &[AiHost], mcp: bool, dry_run: bool) -> CliResult<()> {
    let home = home_dir()?;
    let targets = resolve_target_hosts(hosts, &home);
    let locald_exe = if mcp {
        Some(std::env::current_exe().context("Could not resolve locald executable path")?)
    } else {
        None
    };
    for host in targets {
        let paths = install_for_host(host, &home, dry_run)?;
        let verb = if dry_run {
            "Would install"
        } else {
            "Installed"
        };
        println!(
            "{} {verb} {} locald skill file(s) for {} in {}",
            style::CHECK,
            paths.len(),
            host.as_str(),
            host.skills_dir(&home).display()
        );
        if let Some(exe) = locald_exe.as_deref() {
            register_mcp_for_host(host, exe, dry_run)?;
        }
    }
    Ok(())
}

pub fn handle_setup(path: Option<&Path>, dry_run: bool) -> CliResult<()> {
    let cwd = std::env::current_dir().context("Failed to get current directory")?;
    let project_root = crate::handlers::project::resolve_ambient_project_target(path, &cwd);
    let agents_path = upsert_project_agents_md(&project_root, dry_run)?;
    let verb = if dry_run { "Would update" } else { "Updated" };
    println!(
        "{} {verb} locald guidance block in {}",
        style::CHECK,
        agents_path.display()
    );
    Ok(())
}

pub fn handle_status(json: bool) -> CliResult<()> {
    let home = home_dir()?;
    let statuses = inspect_status(&home);
    if json {
        println!("{}", serde_json::to_string_pretty(&statuses)?);
        return Ok(());
    }
    for entry in statuses {
        let state = if entry.installed_skills.is_empty() {
            if entry.detected {
                "not installed (host detected)".to_owned()
            } else {
                "not installed".to_owned()
            }
        } else {
            format!("installed ({})", entry.installed_skills.join(", "))
        };
        println!(
            "{:<12} {:<38} {}",
            entry.host,
            state,
            entry.skills_dir.display()
        );
    }
    Ok(())
}

pub fn handle_remove(hosts: &[AiHost], dry_run: bool) -> CliResult<()> {
    let home = home_dir()?;
    let targets = if hosts.is_empty() {
        AiHost::ALL.to_vec()
    } else {
        hosts.to_vec()
    };
    let mut total = 0usize;
    for host in targets {
        let removed = remove_for_host(host, &home, dry_run)?;
        if !removed.is_empty() {
            total += removed.len();
            let verb = if dry_run { "Would remove" } else { "Removed" };
            println!(
                "{} {verb} {} locald skill(s) for {}",
                style::CHECK,
                removed.len(),
                host.as_str()
            );
        }
    }
    if total == 0 {
        println!("No installed locald skills found.");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn install_status_and_remove_round_trip_including_codex_explicit_sidecar() {
        let tmp = tempfile::tempdir().expect("create tempdir");
        let home = tmp.path();

        install_for_host(AiHost::Codex, home, false).expect("install codex skills");
        install_for_host(AiHost::Claude, home, false).expect("install claude skills");

        assert!(
            home.join(".codex/skills/locald/SKILL.md").is_file(),
            "everyday skill installed"
        );
        assert!(
            home.join(".codex/skills/locald-config/SKILL.md").is_file(),
            "authoring skill installed"
        );
        assert!(
            home.join(".codex/skills/locald-doctor/agents/openai.yaml")
                .is_file(),
            "codex explicit-only sidecar written for locald-doctor"
        );
        assert!(
            !home
                .join(".claude/skills/locald-doctor/agents/openai.yaml")
                .exists(),
            "claude does not receive codex sidecar"
        );

        let statuses = inspect_status(home);
        let codex = statuses
            .iter()
            .find(|s| s.host == "codex")
            .expect("codex status");
        assert_eq!(
            codex.installed_skills,
            vec!["locald", "locald-config", "locald-doctor"]
        );

        let removed = remove_for_host(AiHost::Codex, home, false).expect("remove codex");
        assert_eq!(removed.len(), 3);
        assert!(!home.join(".codex/skills/locald").exists());
    }

    #[test]
    fn upsert_project_agents_md_is_idempotent_and_preserves_surrounding_text() {
        let tmp = tempfile::tempdir().expect("create tempdir");
        let agents_md = tmp.path().join("AGENTS.md");
        std::fs::write(&agents_md, "# My Repo\n\nExisting notes.\n").expect("seed AGENTS.md");

        upsert_project_agents_md(tmp.path(), false).expect("first upsert");
        let first = std::fs::read_to_string(&agents_md).expect("read first");
        assert!(first.contains("# My Repo"));
        assert!(first.contains("Existing notes."));
        assert!(first.contains(AMBIENT_START_MARKER));
        assert!(first.contains(AMBIENT_END_MARKER));
        assert!(first.contains("locald up"));
        // Quarantine check: everyday ambient cue must not mention doctor/helper/sandbox.
        assert!(!first.contains("locald doctor"));
        assert!(!first.contains("--sandbox"));

        upsert_project_agents_md(tmp.path(), false).expect("second upsert");
        let second = std::fs::read_to_string(&agents_md).expect("read second");
        assert_eq!(first, second, "second upsert must be idempotent");
    }

    #[test]
    fn mcp_registration_command_targets_codex_and_claude_only() {
        let exe = Path::new("/Users/me/.local/bin/locald");
        let (codex_bin, codex_args) =
            mcp_registration_command(AiHost::Codex, exe).expect("codex command");
        assert_eq!(codex_bin, "codex");
        assert_eq!(
            codex_args,
            vec![
                "mcp",
                "add",
                "locald",
                "--",
                "/Users/me/.local/bin/locald",
                "mcp"
            ]
        );

        let (claude_bin, claude_args) =
            mcp_registration_command(AiHost::Claude, exe).expect("claude command");
        assert_eq!(claude_bin, "claude");
        assert_eq!(
            claude_args,
            vec![
                "mcp",
                "add",
                "--scope",
                "user",
                "locald",
                "--",
                "/Users/me/.local/bin/locald",
                "mcp"
            ]
        );

        assert!(mcp_registration_command(AiHost::Copilot, exe).is_none());
        assert!(mcp_registration_command(AiHost::Antigravity, exe).is_none());
        assert!(mcp_registration_command(AiHost::Pi, exe).is_none());
    }
}
