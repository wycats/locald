use std::ffi::OsStr;

use anyhow::{Context, Result};
use tracing::warn;

pub(super) struct StartupPolicy {
    pub(super) sandbox: bool,
    pub(super) http_port_override: Option<u16>,
    pub(super) https_port_override: Option<u16>,
    pub(super) explicit_no_host_suspend_guarantee: bool,
}

#[allow(clippy::similar_names)]
pub(super) async fn load_startup_policy(
    progress: &locald_utils::daemon::Handle,
) -> Result<StartupPolicy> {
    progress.stage("loading configuration");
    let configuration_timing = locald_utils::startup::Timing::begin("startup.configuration");
    let config = crate::config_loader::ConfigLoader::load()
        .await
        .map(|loader| loader.global)
        .unwrap_or_else(|error| {
            warn!("Failed to load global config: {error}. Using defaults.");
            locald_core::config::GlobalConfig::default()
        });
    configuration_timing.complete();

    let http_port_override = std::env::var_os("LOCALD_HTTP_PORT");
    let https_port_override = std::env::var_os("LOCALD_HTTPS_PORT");
    let sandbox = config.server.is_sandbox();
    let explicit_no_host_suspend_guarantee = validate_explicit_no_host_suspend_guarantee(
        sandbox,
        std::env::var_os("LOCALD_SANDBOX_NO_HOST_SUSPEND").as_deref(),
    )?;
    validate_port_override_policy(
        sandbox,
        http_port_override.is_some(),
        https_port_override.is_some(),
    )?;
    let http_port_override = sandbox
        .then(|| parse_sandbox_port_override("LOCALD_HTTP_PORT", http_port_override.as_deref()))
        .transpose()?
        .flatten();
    let https_port_override = sandbox
        .then(|| parse_sandbox_port_override("LOCALD_HTTPS_PORT", https_port_override.as_deref()))
        .transpose()?
        .flatten();

    #[cfg(target_os = "macos")]
    if !sandbox {
        progress.stage("checking privileged helper");
        let helper_probe = locald_utils::startup::measure_async(
            "startup.helper_probe",
            crate::helper_client::probe_helper(),
        )
        .await;
        progress.stage("checking HTTPS trust");
        validate_macos_standard_preflight(locald_utils::cert::is_ca_trusted(), helper_probe)?;
    }

    Ok(StartupPolicy {
        sandbox,
        http_port_override,
        https_port_override,
        explicit_no_host_suspend_guarantee,
    })
}

#[allow(clippy::similar_names)]
pub(super) fn validate_port_override_policy(
    sandbox: bool,
    has_http_override: bool,
    has_https_override: bool,
) -> Result<()> {
    if !sandbox && (has_http_override || has_https_override) {
        anyhow::bail!(
            "LOCALD_HTTP_PORT and LOCALD_HTTPS_PORT are available only in explicit sandbox mode; standard mode always uses HTTP on port 80 and trusted HTTPS on port 443"
        );
    }
    Ok(())
}

pub(super) fn parse_sandbox_port_override(
    name: &str,
    value: Option<&OsStr>,
) -> Result<Option<u16>> {
    let Some(value) = value else {
        return Ok(None);
    };
    let value = value
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("{name} must be a UTF-8 integer from 0 through 65535"))?;
    let port = value.parse::<u16>().with_context(|| {
        format!("{name} must be an integer from 0 through 65535; got `{value}`")
    })?;
    Ok(Some(port))
}

pub(super) const fn publisher_transport_activation_allowed(sandbox: bool) -> bool {
    #[cfg(target_os = "macos")]
    {
        let _ = sandbox;
        true
    }
    #[cfg(target_os = "linux")]
    {
        sandbox
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = sandbox;
        false
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PublisherWakePolicy {
    System,
    #[cfg(target_os = "linux")]
    ExplicitSandboxNoHostSuspendGuarantee,
}

pub(super) const fn publisher_wake_policy(
    sandbox: bool,
    explicit_no_host_suspend_guarantee: bool,
) -> PublisherWakePolicy {
    #[cfg(target_os = "linux")]
    {
        if sandbox && explicit_no_host_suspend_guarantee {
            PublisherWakePolicy::ExplicitSandboxNoHostSuspendGuarantee
        } else {
            PublisherWakePolicy::System
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (sandbox, explicit_no_host_suspend_guarantee);
        PublisherWakePolicy::System
    }
}

pub(super) fn validate_explicit_no_host_suspend_guarantee(
    sandbox: bool,
    value: Option<&OsStr>,
) -> Result<bool> {
    let Some(value) = value else {
        return Ok(false);
    };
    if value != OsStr::new("1") {
        anyhow::bail!("LOCALD_SANDBOX_NO_HOST_SUSPEND must be exactly `1` when set");
    }
    if !sandbox {
        anyhow::bail!(
            "LOCALD_SANDBOX_NO_HOST_SUSPEND requires an effective explicit sandbox; use --sandbox together with --sandbox-no-host-suspend"
        );
    }
    Ok(true)
}

#[cfg(target_os = "macos")]
pub(super) fn validate_macos_standard_preflight(
    ca_trusted: bool,
    helper_probe: Result<()>,
) -> Result<()> {
    if !ca_trusted {
        anyhow::bail!(
            "locald's Root CA is missing or not trusted by macOS. Run `sudo locald admin setup` to repair the installation."
        );
    }
    helper_probe.context(
        "standard-mode privileged-helper preflight failed; run `sudo locald admin setup` to repair the installation",
    )
}
