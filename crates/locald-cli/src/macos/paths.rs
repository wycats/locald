use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use locald_publisher_protocol::INSTALLATION_RECORD_NAME;

pub(crate) const AGENT_LABEL: &str = "com.locald.agent";
pub(crate) const LAUNCH_AGENT_PLIST_REL: &str = "Library/LaunchAgents/com.locald.agent.plist";
pub(crate) const HELPER_SERVICE: &str = "system/com.locald.helper";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SetupOwner {
    pub(super) uid: u32,
    pub(super) gid: u32,
    pub(super) home: PathBuf,
}

#[derive(Debug, Clone)]
pub(super) struct InstallationPaths {
    pub(super) certs: PathBuf,
    pub(super) agent_bundle: PathBuf,
    pub(super) agent_executable: PathBuf,
    pub(super) legacy_agent_binary: PathBuf,
    pub(super) launch_agent: PathBuf,
    pub(super) publisher_installation: PathBuf,
    pub(super) daemon: PathBuf,
}

impl InstallationPaths {
    pub(super) fn publisher_installation_for_owner(owner: &SetupOwner) -> PathBuf {
        owner
            .home
            .join("Library")
            .join("Application Support")
            .join("com.locald.locald")
            .join(INSTALLATION_RECORD_NAME)
    }

    pub(super) fn for_owner(owner: &SetupOwner, daemon: PathBuf) -> Self {
        let data = owner
            .home
            .join("Library")
            .join("Application Support")
            .join("locald");
        let agent_bundle = data.join(locald_utils::agent::AGENT_BUNDLE_NAME);
        let agent_executable = agent_bundle.join(locald_utils::agent::AGENT_EXECUTABLE_REL_PATH);
        let legacy_agent_binary = data.join(locald_utils::agent::AGENT_LEGACY_BINARY_NAME);
        Self {
            certs: data.join("certs"),
            agent_bundle,
            agent_executable,
            legacy_agent_binary,
            launch_agent: launch_agent_plist_path(&owner.home),
            publisher_installation: Self::publisher_installation_for_owner(owner),
            daemon,
        }
    }
}

pub(crate) fn launch_agent_plist_path(home: &Path) -> PathBuf {
    home.join(LAUNCH_AGENT_PLIST_REL)
}

pub(crate) fn launch_agent_service(uid: u32) -> String {
    format!("gui/{uid}/{AGENT_LABEL}")
}

pub(crate) fn gui_domain(uid: u32) -> String {
    format!("gui/{uid}")
}

pub(crate) fn console_user_uid() -> Result<u32> {
    Ok(std::fs::metadata("/dev/console")
        .context("could not inspect /dev/console")?
        .uid())
}
