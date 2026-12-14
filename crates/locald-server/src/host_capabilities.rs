//! Platform host capabilities constructed for daemon boot, proxy binding, and
//! complete hosts-file publication.
//!
//! Consumers (`proxy`, `catalog_publication_store`) invoke these narrowly scoped
//! capability entry points instead of embedding platform `#[cfg]` dispatch.

#![allow(clippy::redundant_pub_crate)]

use anyhow::Result;
use locald_hosts::HostSet;
use std::sync::Arc;

#[cfg(all(unix, not(target_os = "macos")))]
use tracing::info;

use crate::manager::HostSetWriter;

/// Acquire a privileged TCP listener (`port < 1024`) through the installed
/// platform capability (macOS XPC helper or Linux setuid `locald-shim`).
pub(crate) async fn bind_privileged_port(port: u16) -> Result<std::net::TcpListener> {
    #[cfg(target_os = "macos")]
    {
        crate::helper_client::bind_privileged_port(port).await
    }
    #[cfg(not(target_os = "macos"))]
    {
        crate::shim_client::bind_privileged_port(port).await
    }
}

/// Construct the standard-mode complete host-set writer for the current host
/// platform.
pub(crate) fn standard_host_set_writer() -> Arc<dyn HostSetWriter> {
    Arc::new(PlatformHostSetWriter)
}

/// Construct the explicit sandbox-mode no-op host-set writer.
pub(crate) fn sandbox_host_set_writer() -> Arc<dyn HostSetWriter> {
    Arc::new(SandboxHostSetWriter)
}

struct PlatformHostSetWriter;

#[async_trait::async_trait]
impl HostSetWriter for PlatformHostSetWriter {
    async fn replace_complete(&self, hosts: HostSet) -> Result<()> {
        #[cfg(target_os = "macos")]
        {
            return crate::helper_client::sync_hosts(hosts.as_strings()).await;
        }

        #[cfg(all(unix, not(target_os = "macos")))]
        {
            let shim_path = match locald_utils::shim::find_privileged()? {
                Some(path) => path,
                None => {
                    anyhow::bail!(
                        "locald-shim is not installed or not setuid root. Run `sudo locald admin setup` to configure it."
                    );
                }
            };

            info!("Auto-syncing hosts using {}", shim_path.display());

            let output = tokio::time::timeout(std::time::Duration::from_secs(10), async {
                let mut command = locald_utils::shim::tokio_command(&shim_path);
                command
                    .arg("admin")
                    .arg("sync-hosts")
                    .args(hosts.iter())
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::piped());
                let child = locald_utils::process_spawn::ProcessSpawnBarrier::global()
                    .spawn_tokio_command(&mut command)?;
                child.wait_with_output().await
            })
            .await??;

            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                let stderr = stderr.trim();
                if stderr.is_empty() {
                    anyhow::bail!("Failed to sync hosts");
                }
                anyhow::bail!("Failed to sync hosts: {}", stderr);
            }

            return Ok(());
        }

        #[cfg(not(unix))]
        {
            let _ = hosts;
            anyhow::bail!(
                "standard-mode hosts publication is unsupported on this platform; use explicit sandbox mode"
            );
        }
    }
}

struct SandboxHostSetWriter;

#[async_trait::async_trait]
impl HostSetWriter for SandboxHostSetWriter {
    async fn replace_complete(&self, _hosts: HostSet) -> Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn sandbox_host_set_writer_accepts_empty_and_nonempty_sets() {
        let writer = sandbox_host_set_writer();
        writer
            .replace_complete(HostSet::default())
            .await
            .expect("sandbox host writer accepts empty host set");
    }
}
