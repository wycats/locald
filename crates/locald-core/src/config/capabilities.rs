//! Compiled-capability policy and channel-accurate JSON Schema projection for
//! `LocaldConfig`.
//!
//! `locald-core` keeps the complete configuration grammar parseable so every
//! build can emit precise diagnostics when a `locald.toml` uses an experimental
//! key. This module provides the single shared policy that both config
//! admission (`validate_channel_features`) and authoring schema generation
//! (`locald config schema`) consume.

use crate::config::{LocaldConfig, ServiceConfig, TypedServiceConfig};
use serde::Serialize;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

/// Compiled experimental capabilities of a `locald` executable.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct CompiledCapabilities {
    /// Whether `experimental-plugins` (`[plugins]`) is compiled in.
    pub plugins: bool,
    /// Whether `experimental-cnb` (`[services.*.build]` on exec services) is compiled in.
    pub cnb: bool,
    /// Whether `experimental-containers` (`type = "container"`) is compiled in.
    pub containers: bool,
}

impl CompiledCapabilities {
    /// All experimental features disabled (default stable build).
    #[must_use]
    pub const fn stable() -> Self {
        Self {
            plugins: false,
            cnb: false,
            containers: false,
        }
    }

    /// All experimental features enabled (nightly build).
    #[must_use]
    pub const fn all_experimental() -> Self {
        Self {
            plugins: true,
            cnb: true,
            containers: true,
        }
    }

    /// Canonical feature IDs (matching `features.toml`) enabled in this build.
    #[must_use]
    pub fn enabled_feature_ids(&self) -> Vec<&'static str> {
        let mut features = Vec::new();
        if self.plugins {
            features.push("plugins");
        }
        if self.cnb {
            features.push("cnb");
        }
        if self.containers {
            features.push("containers");
        }
        features
    }

    /// Reject any configuration keys whose owning experimental feature is not
    /// enabled in `self`.
    ///
    /// # Errors
    ///
    /// Returns a human-readable diagnostic naming the first unsupported feature
    /// found in `config`.
    pub fn validate_config(&self, config: &LocaldConfig) -> anyhow::Result<()> {
        if !self.plugins && !config.plugins.is_empty() {
            anyhow::bail!(
                "`[plugins]` requires the `plugins` feature (available in nightly builds)"
            );
        }

        for (service_name, service_config) in &config.services {
            let ServiceConfig::Typed(typed) = service_config;
            if !self.containers && matches!(typed, TypedServiceConfig::Container(_)) {
                anyhow::bail!(
                    "service `{service_name}`: `type = \"container\"` requires the `containers` feature (available in nightly builds)"
                );
            }
            if !self.cnb
                && let TypedServiceConfig::Exec(exec) = typed
                && exec.build.is_some()
            {
                anyhow::bail!(
                    "service `{service_name}`: `build` requires the `cnb` feature (available in nightly builds)"
                );
            }
        }

        Ok(())
    }

    /// Generate the effective `locald.toml` JSON Schema for `self`, omitting
    /// unsupported experimental keys/variants and deprecated compatibility
    /// fields so authoring tools and AI agents only see valid configuration.
    #[must_use]
    pub fn project_config_schema(&self) -> Value {
        let schema = schemars::schema_for!(LocaldConfig);
        let mut root = serde_json::to_value(&schema).unwrap_or_else(|_| Value::Object(Map::new()));

        // Clean root description (strip Rust doctest and experimental examples).
        if let Some(obj) = root.as_object_mut() {
            obj.insert(
                "description".to_string(),
                Value::String(
                    "Root configuration for a locald project (`locald.toml`).".to_string(),
                ),
            );
        }

        // Remove deprecated `worktrees` from authoring suggestions, and remove
        // `plugins` when the `plugins` feature is disabled.
        if let Some(props) = root.get_mut("properties").and_then(Value::as_object_mut) {
            props.remove("worktrees");
            if !self.plugins {
                props.remove("plugins");
            }
        }

        if let Some(defs) = root.get_mut("$defs").and_then(Value::as_object_mut) {
            defs.remove("WorktreesConfig");

            if !self.plugins {
                defs.remove("PluginSource");
            }

            if !self.containers {
                defs.remove("ContainerServiceConfig");
                if let Some(typed_svc) = defs.get_mut("TypedServiceConfig") {
                    remove_container_variant(typed_svc);
                }
                if let Some(svc_cfg) = defs.get_mut("ServiceConfig") {
                    remove_container_variant(svc_cfg);
                }
            }

            if !self.cnb {
                defs.remove("BuildConfig");
                if let Some(exec_cfg) = defs.get_mut("ExecServiceConfig")
                    && let Some(props) = exec_cfg
                        .get_mut("properties")
                        .and_then(Value::as_object_mut)
                {
                    props.remove("build");
                }
                if let Some(typed_svc) = defs.get_mut("TypedServiceConfig") {
                    remove_exec_build_property(typed_svc);
                }
                if let Some(svc_cfg) = defs.get_mut("ServiceConfig") {
                    remove_exec_build_property(svc_cfg);
                }
            }
        }

        root
    }

    /// Return the pretty-printed effective JSON Schema string.
    ///
    /// # Errors
    ///
    /// Returns an error if serialization fails.
    pub fn project_config_schema_json(&self) -> anyhow::Result<String> {
        let value = self.project_config_schema();
        Ok(serde_json::to_string_pretty(&value)?)
    }

    /// Stable SHA-256 hex digest of the effective JSON Schema for caching and
    /// CLI/daemon skew detection.
    #[must_use]
    pub fn config_schema_digest(&self) -> String {
        let canonical = serde_json::to_vec(&self.project_config_schema()).unwrap_or_default();
        let hash = Sha256::digest(&canonical);
        format!("{hash:x}")
    }
}

fn is_container_branch(branch: &Value) -> bool {
    if branch
        .get("properties")
        .and_then(|p| p.get("type"))
        .and_then(|t| t.get("const"))
        .and_then(Value::as_str)
        == Some("container")
    {
        return true;
    }
    if branch
        .get("properties")
        .and_then(|p| p.get("type"))
        .and_then(|t| t.get("enum"))
        .and_then(Value::as_array)
        .is_some_and(|arr| arr.len() == 1 && arr[0].as_str() == Some("container"))
    {
        return true;
    }
    if branch.get("$ref").and_then(Value::as_str) == Some("#/$defs/ContainerServiceConfig") {
        return true;
    }
    false
}

fn remove_container_variant(node: &mut Value) {
    if let Some(obj) = node.as_object_mut() {
        for key in ["oneOf", "anyOf"] {
            if let Some(variants) = obj.get_mut(key).and_then(Value::as_array_mut) {
                variants.retain(|variant| !is_container_branch(variant));
                for variant in variants.iter_mut() {
                    remove_container_variant(variant);
                }
            }
        }
    }
}

fn remove_exec_build_property(node: &mut Value) {
    if let Some(obj) = node.as_object_mut() {
        let is_site = obj
            .get("properties")
            .and_then(|p| p.get("type"))
            .and_then(|t| t.get("const"))
            .and_then(Value::as_str)
            == Some("site");
        if !is_site
            && let Some(props) = obj.get_mut("properties").and_then(Value::as_object_mut)
            && props.get("build").is_some_and(|b| {
                serde_json::to_string(b)
                    .unwrap_or_default()
                    .contains("BuildConfig")
            })
        {
            props.remove("build");
        }
        for key in ["oneOf", "anyOf", "allOf"] {
            if let Some(variants) = obj.get_mut(key).and_then(Value::as_array_mut) {
                for variant in variants.iter_mut() {
                    remove_exec_build_property(variant);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stable_schema_omits_experimental_keys_and_preserves_site_build() {
        let schema = CompiledCapabilities::stable().project_config_schema();
        let props = schema["properties"].as_object().expect("root properties");
        assert!(!props.contains_key("plugins"));
        assert!(!props.contains_key("worktrees"));
        assert!(props.contains_key("project"));
        assert!(props.contains_key("services"));

        let defs = schema["$defs"].as_object().expect("$defs");
        assert!(!defs.contains_key("PluginSource"));
        assert!(!defs.contains_key("ContainerServiceConfig"));
        assert!(!defs.contains_key("BuildConfig"));
        assert!(!defs.contains_key("WorktreesConfig"));

        // ExecServiceConfig must not advertise `build` on stable.
        let exec_props = defs["ExecServiceConfig"]["properties"]
            .as_object()
            .expect("ExecServiceConfig properties");
        assert!(!exec_props.contains_key("build"));

        // SiteServiceConfig MUST retain its string `build` command on stable.
        let site_props = defs["SiteServiceConfig"]["properties"]
            .as_object()
            .expect("SiteServiceConfig properties");
        assert!(site_props.contains_key("build"));

        // No dangling references to stripped definitions anywhere in the schema.
        let serialized = serde_json::to_string(&schema).expect("serialize schema");
        assert!(!serialized.contains("ContainerServiceConfig"));
        assert!(!serialized.contains("PluginSource"));
        assert!(!serialized.contains("BuildConfig"));
        assert!(!serialized.contains("WorktreesConfig"));
        assert!(!serialized.contains("use locald_core::config::LocaldConfig"));
    }

    #[test]
    fn nightly_schema_includes_experimental_keys_and_differs_in_digest() {
        let stable = CompiledCapabilities::stable();
        let nightly = CompiledCapabilities::all_experimental();
        let schema = nightly.project_config_schema();

        let props = schema["properties"].as_object().expect("root properties");
        assert!(props.contains_key("plugins"));
        let defs = schema["$defs"].as_object().expect("$defs");
        assert!(defs.contains_key("PluginSource"));
        assert!(defs.contains_key("ContainerServiceConfig"));
        assert!(defs.contains_key("BuildConfig"));

        assert_ne!(
            stable.config_schema_digest(),
            nightly.config_schema_digest()
        );
    }

    #[test]
    fn partial_capabilities_project_only_enabled_features() {
        let cnb_only = CompiledCapabilities {
            plugins: false,
            cnb: true,
            containers: false,
        };
        let schema = cnb_only.project_config_schema();
        let defs = schema["$defs"].as_object().expect("$defs");
        assert!(defs.contains_key("BuildConfig"));
        assert!(!defs.contains_key("PluginSource"));
        assert!(!defs.contains_key("ContainerServiceConfig"));
        assert_eq!(cnb_only.enabled_feature_ids(), vec!["cnb"]);
    }
}
