use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result};

use super::paths::AGENT_LABEL;

pub(crate) fn service_absent(exit_code: Option<i32>, stderr: &str) -> bool {
    exit_code == Some(113)
        || stderr.contains("No such process")
        || stderr.contains("Could not find service")
        || stderr.contains("Could not find specified service")
}

pub(crate) fn bootout_if_present(service: &str, role: &str) -> Result<()> {
    let output = Command::new("/bin/launchctl")
        .args(["bootout", service])
        .output()
        .with_context(|| format!("failed to run launchctl bootout for {role}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        if service_absent(output.status.code(), &stderr) {
            tracing::debug!(service, role, "existing service was not loaded");
        } else {
            anyhow::bail!("launchctl bootout {service} failed: {}", stderr.trim());
        }
    }
    Ok(())
}

pub(crate) fn enable(service: &str, role: &str) -> Result<()> {
    let output = Command::new("/bin/launchctl")
        .args(["enable", service])
        .output()
        .with_context(|| format!("failed to run launchctl enable for {role}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        if stderr.trim().is_empty() {
            anyhow::bail!(
                "launchctl enable {service} failed with status {}",
                output.status
            );
        }
        anyhow::bail!("launchctl enable {service} failed: {}", stderr.trim());
    }
    Ok(())
}

pub(crate) fn bootstrap(domain: &str, plist: &Path, role: &str) -> Result<()> {
    let output = Command::new("/bin/launchctl")
        .args(["bootstrap", domain])
        .arg(plist)
        .output()
        .with_context(|| format!("failed to run launchctl bootstrap for {role}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        if stderr.trim().is_empty() {
            anyhow::bail!(
                "launchctl bootstrap {domain} failed with status {}",
                output.status
            );
        }
        anyhow::bail!("launchctl bootstrap {domain} failed: {}", stderr.trim());
    }
    Ok(())
}

pub(crate) fn run_agent_action(action: &str) -> Result<()> {
    let status = Command::new("/bin/launchctl")
        .args([action, AGENT_LABEL])
        .status()
        .with_context(|| format!("Failed to run launchctl {action}"))?;

    if !status.success() {
        anyhow::bail!("launchctl {action} failed with status: {status}");
    }
    Ok(())
}

pub(crate) fn stop_agent_best_effort() {
    let _ = Command::new("/bin/launchctl")
        .args(["stop", AGENT_LABEL])
        .output();
}

pub(crate) fn list_agent_output() -> Result<std::process::Output> {
    Command::new("/bin/launchctl")
        .args(["list", AGENT_LABEL])
        .output()
        .context("Failed to run launchctl list")
}
