//! Environment variable and path utilities.

use std::path::PathBuf;

/// Returns true if the sandbox mode is active.
///
/// This is determined by the `LOCALD_SANDBOX_ACTIVE` environment variable.
pub fn is_sandbox_active() -> bool {
    locald_core::storage::is_sandbox_active()
}

/// Returns the sandbox name, if sandbox mode is active.
///
/// This is determined by the `LOCALD_SANDBOX_NAME` environment variable.
///
/// If sandbox mode is active but no name is set (older environments), this returns
/// `Some("default")`.
pub fn sandbox_name() -> Option<String> {
    if !is_sandbox_active() {
        return None;
    }

    let name = std::env::var("LOCALD_SANDBOX_NAME").ok();
    let trimmed = name.as_deref().unwrap_or("").trim();

    if trimmed.is_empty() {
        Some("default".to_string())
    } else {
        Some(trimmed.to_string())
    }
}

/// Returns the sandbox name, defaulting to "default" when not running in sandbox mode.
pub fn sandbox_name_or_default() -> String {
    sandbox_name().unwrap_or_else(|| "default".to_string())
}

/// Returns the user's home directory.
pub fn get_home_dir() -> Option<PathBuf> {
    directories::UserDirs::new().map(|dirs| dirs.home_dir().to_path_buf())
}

/// Returns the sandbox-aware durable data directory for locald.
pub fn get_xdg_data_home() -> PathBuf {
    locald_core::storage::data_dir()
}

/// Returns the sandbox-aware config directory for locald.
pub fn get_xdg_config_home() -> PathBuf {
    locald_core::storage::config_dir()
}
