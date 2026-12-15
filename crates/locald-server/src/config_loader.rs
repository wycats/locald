mod interpolation;
mod provenance;

#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;

use anyhow::{Context, Result};
use locald_core::config::{
    CommonServiceConfig, EnvLayer, EnvLayerKind, ExecServiceConfig, GlobalConfig, LocaldConfig,
    ProjectConfig, ServiceConfig, TypedServiceConfig, WorkerServiceConfig, merge_env_layers,
};
use serde::Deserialize;
use tracing::info;

pub(crate) use self::interpolation::{
    SERVICE_REFERENCE_PATTERN, ServiceReference, resolve_owned_service_reference,
};
pub use self::provenance::{
    EnvProvenanceReport, Provenance, ProvenancedField, ServiceProvenance, ServiceProvenanceReport,
};

#[derive(Debug, Clone, Deserialize)]
pub struct LayerConfig {
    pub project: Option<ProjectConfig>,
    #[serde(default)]
    pub services: HashMap<String, ServiceConfig>,
}

struct LoadedUpstreamLayer {
    path: PathBuf,
    env_layer: Option<EnvLayer>,
    config: Option<LayerConfig>,
}

#[derive(Debug, Clone)]
pub struct ConfigLoader {
    pub global: GlobalConfig,
    pub global_path: PathBuf,
}

impl ConfigLoader {
    pub async fn load() -> Result<Self> {
        let global_path = Self::global_config_path();
        let global = Self::load_global_config(&global_path).await?;
        Ok(Self {
            global,
            global_path,
        })
    }

    fn global_config_path() -> PathBuf {
        if locald_core::storage::is_sandbox_active() {
            return locald_core::storage::config_dir().join("config.toml");
        }
        // Use BaseDirs::config_dir() + "locald/config.toml" to match the CLI's global_config module.
        directories::BaseDirs::new().map_or_else(
            || PathBuf::from("locald-config.toml"),
            |dirs| dirs.config_dir().join("locald/config.toml"),
        )
    }

    async fn load_global_config(path: &PathBuf) -> Result<GlobalConfig> {
        let mut config: GlobalConfig = if path.exists() {
            let content = tokio::fs::read_to_string(path).await?;
            toml::from_str(&content)?
        } else {
            GlobalConfig::default()
        };

        // Sandbox override from environment
        if locald_core::storage::is_sandbox_active() {
            config.server.sandbox = true;
        }

        Ok(config)
    }

    async fn load_upstream_layers(start_path: &PathBuf) -> Vec<LoadedUpstreamLayer> {
        let discovered = Self::discover_layers(start_path);
        let mut layers = Vec::with_capacity(discovered.len());

        for (path, kind) in discovered {
            let Ok(content) = tokio::fs::read_to_string(&path).await else {
                continue;
            };
            let vars = Self::parse_env_table(&content);
            let env_layer = (!vars.is_empty()).then(|| EnvLayer {
                kind,
                path: path.clone(),
                vars,
            });
            let config = toml::from_str::<LayerConfig>(&content).ok();
            layers.push(LoadedUpstreamLayer {
                path,
                env_layer,
                config,
            });
        }

        layers
    }

    fn merge_service_configs(
        base: &mut HashMap<String, ServiceConfig>,
        override_services: &HashMap<String, ServiceConfig>,
    ) {
        for (name, override_svc) in override_services {
            match base.get_mut(name) {
                Some(base_svc) => {
                    Self::merge_single_service(base_svc, override_svc);
                }
                None => {
                    base.insert(name.clone(), override_svc.clone());
                }
            }
        }
    }

    fn merge_single_service(base: &mut ServiceConfig, override_svc: &ServiceConfig) {
        if let (
            ServiceConfig::Typed(TypedServiceConfig::Exec(b)),
            ServiceConfig::Typed(TypedServiceConfig::Exec(o)),
        ) = (&mut *base, override_svc)
        {
            Self::merge_exec_service(b, o);
            return;
        }
        *base = override_svc.clone();
    }

    fn merge_exec_service(base: &mut ExecServiceConfig, override_svc: &ExecServiceConfig) {
        if let Some(cmd) = &override_svc.command {
            base.command = Some(cmd.clone());
        }
        if let Some(wd) = &override_svc.workdir {
            base.workdir = Some(wd.clone());
        }
        if override_svc.build.is_some() {
            base.build.clone_from(&override_svc.build);
        }
        if override_svc.common.open_path.is_some() {
            base.common
                .open_path
                .clone_from(&override_svc.common.open_path);
        }
        if let Some(port) = override_svc.common.port {
            base.common.port = Some(port);
        }
        if !override_svc.common.listeners.is_empty() {
            base.common
                .listeners
                .clone_from(&override_svc.common.listeners);
        }
        for (name, generated) in &override_svc.common.generated {
            base.common
                .generated
                .insert(name.clone(), generated.clone());
        }
        if override_svc.common.domains.is_some() {
            base.common.domains.clone_from(&override_svc.common.domains);
        }
        if !override_svc.common.depends_on.is_empty() {
            base.common
                .depends_on
                .clone_from(&override_svc.common.depends_on);
        }
        if override_svc.common.health_check.is_some() {
            base.common
                .health_check
                .clone_from(&override_svc.common.health_check);
        }
        if override_svc.common.stop_signal.is_some() {
            base.common
                .stop_signal
                .clone_from(&override_svc.common.stop_signal);
        }
        for (k, v) in &override_svc.common.env {
            base.common.env.insert(k.clone(), v.clone());
        }
    }

    /// Loads configuration for a project from a directory.
    ///
    /// Tries to load `locald.toml` first, falling back to `Procfile`.
    /// Also loads `.env` files if present.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - Neither `locald.toml` nor `Procfile` exists.
    /// - The configuration file cannot be read or parsed.
    pub async fn load_project_config(
        path: &PathBuf,
    ) -> Result<(LocaldConfig, HashMap<String, String>)> {
        Self::load_with_declaration(path, None).await
    }

    pub(crate) async fn validate_draft_context(path: &PathBuf) -> Result<()> {
        let upstream = Self::load_upstream_layers(path).await;
        anyhow::ensure!(
            upstream
                .iter()
                .filter_map(|layer| layer.config.as_ref())
                .all(|config| config.services.is_empty()),
            "managed try requires a checkout without inherited services; configure this project with locald.toml instead"
        );
        Ok(())
    }

    pub(crate) async fn load_draft_config(
        path: &PathBuf,
        config: LocaldConfig,
    ) -> Result<(LocaldConfig, HashMap<String, String>)> {
        Self::load_with_declaration(path, Some(config)).await
    }

    async fn load_with_declaration(
        path: &PathBuf,
        draft: Option<LocaldConfig>,
    ) -> Result<(LocaldConfig, HashMap<String, String>)> {
        // 1. Discover and read upstream layers once (for both [env] and [services]/[project]).
        let upstream_layers = Self::load_upstream_layers(path).await;
        let env_layers: Vec<EnvLayer> = upstream_layers
            .iter()
            .filter_map(|layer| layer.env_layer.clone())
            .collect();
        let mut workspace_env = HashMap::new();
        for (k, v) in merge_env_layers(&env_layers).vars {
            workspace_env.insert(k, v.value);
        }
        let upstream_configs: Vec<(LayerConfig, PathBuf)> = upstream_layers
            .into_iter()
            .filter_map(|layer| layer.config.map(|cfg| (cfg, layer.path)))
            .collect();

        // 2. Read Project Config
        let mut config = if let Some(config) = draft {
            anyhow::ensure!(
                upstream_configs
                    .iter()
                    .all(|(config, _)| config.services.is_empty()),
                "managed try requires a checkout without inherited services; configure this project with locald.toml instead"
            );
            config
        } else {
            Self::read_project_config(path).await?.0
        };

        // Populate Workspace and Constellation info
        for (layer_config, layer_path) in &upstream_configs {
            let file_name = layer_path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("");

            if file_name == "locald.workspace.toml" {
                let workspace_name = layer_config
                    .project
                    .as_ref()
                    .map(|p| p.name.clone())
                    .or_else(|| {
                        layer_path
                            .parent()
                            .and_then(|p| p.file_name())
                            .map(|n| n.to_string_lossy().to_string())
                    });
                config.project.workspace = workspace_name;
            } else if file_name == ".locald.toml" {
                let constellation_name = layer_config
                    .project
                    .as_ref()
                    .map(|p| p.name.clone())
                    .or_else(|| {
                        layer_path
                            .parent()
                            .and_then(|p| p.file_name())
                            .map(|n| n.to_string_lossy().to_string())
                    });
                config.project.constellation = constellation_name;
            }
        }

        // 3. Merge Upstream Services into Project Config
        let mut merged_services = HashMap::new();
        for (layer_config, _) in upstream_configs {
            Self::merge_service_configs(&mut merged_services, &layer_config.services);
        }
        Self::merge_service_configs(&mut merged_services, &config.services);
        config.services = merged_services;

        // Validate channel-gated features against the effective merged config
        // so inherited services (from .locald.toml, locald.workspace.toml, or
        // global config) cannot bypass early rejection.
        Self::validate_channel_features(&config)?;

        // 4. Load .env if exists
        let dot_env_vars = Self::read_dotenv(path);

        // 5. Merge: Workspace -> .env
        // Workspace envs are defaults, .env overrides them.
        let mut final_env = workspace_env;
        final_env.extend(dot_env_vars);

        Ok((config, final_env))
    }

    async fn read_project_config(path: &PathBuf) -> Result<(LocaldConfig, PathBuf)> {
        let config_path = path.join("locald.toml");
        let procfile_path = path.join("Procfile");

        if config_path.exists() {
            let config_content = tokio::fs::read_to_string(&config_path)
                .await
                .context("Failed to read locald.toml")?;
            tracing::debug!("Parsing locald.toml from {}", config_path.display());
            let config: LocaldConfig =
                toml::from_str(&config_content).context("Failed to parse locald.toml")?;
            Ok((config, config_path))
        } else if procfile_path.exists() {
            let procfile_content = tokio::fs::read_to_string(&procfile_path)
                .await
                .context("Failed to read Procfile")?;
            Ok((Self::parse_procfile(&procfile_content, path), procfile_path))
        } else {
            anyhow::bail!("No locald.toml or Procfile found in {}", path.display());
        }
    }

    /// Reject configuration keys whose owning experimental feature is not
    /// compiled into this binary so stable builds fail fast with clear channel
    /// guidance instead of silently ignoring `[plugins]` or failing mid-start.
    pub fn validate_channel_features(config: &LocaldConfig) -> Result<()> {
        #[cfg(not(feature = "experimental-plugins"))]
        if !config.plugins.is_empty() {
            anyhow::bail!(
                "`[plugins]` requires the `plugins` feature (available in nightly builds)"
            );
        }

        for (service_name, service_config) in &config.services {
            let ServiceConfig::Typed(typed) = service_config;
            #[cfg(not(feature = "experimental-containers"))]
            if matches!(typed, TypedServiceConfig::Container(_)) {
                anyhow::bail!(
                    "service `{service_name}`: `type = \"container\"` requires the `containers` feature (available in nightly builds)"
                );
            }
            #[cfg(not(feature = "experimental-cnb"))]
            if let TypedServiceConfig::Exec(exec) = typed
                && exec.build.is_some()
            {
                anyhow::bail!(
                    "service `{service_name}`: `build` requires the `cnb` feature (available in nightly builds)"
                );
            }
            let _ = (service_name, typed);
        }

        Ok(())
    }

    fn read_dotenv(path: &PathBuf) -> HashMap<String, String> {
        let env_path = path.join(".env");
        let mut dot_env_vars = HashMap::new();

        if env_path.exists() {
            info!("Loading .env from {:?}", env_path);
            if let Ok(iter) = dotenvy::from_path_iter(&env_path) {
                for (k, v) in iter.flatten() {
                    dot_env_vars.insert(k, v);
                }
            }
        }

        dot_env_vars
    }

    fn dotenv_layer(path: &PathBuf) -> Option<EnvLayer> {
        let env_path = path.join(".env");
        if !env_path.exists() {
            return None;
        }

        let vars = Self::read_dotenv(path);
        if vars.is_empty() {
            return None;
        }

        Some(EnvLayer {
            kind: EnvLayerKind::DotEnv,
            path: env_path,
            vars,
        })
    }

    async fn load_effective_env_layers(start_path: &PathBuf) -> Vec<EnvLayer> {
        Self::load_upstream_layers(start_path)
            .await
            .into_iter()
            .filter_map(|layer| layer.env_layer)
            .collect()
    }

    fn discover_layers(start_path: &PathBuf) -> Vec<(PathBuf, EnvLayerKind)> {
        let mut layers = Vec::new();

        // Global
        let global_path = Self::global_config_path();
        if global_path.exists() {
            layers.push((global_path, EnvLayerKind::Global));
        }

        // Context & Workspace
        let mut current = start_path.parent();
        let home_dir = directories::UserDirs::new().map(|d| d.home_dir().to_path_buf());
        let mut parent_layers = Vec::new();

        while let Some(path) = current {
            let is_git_root = path.join(".git").exists();
            let is_home = home_dir.as_ref().is_some_and(|h| h == path);

            let context_config = path.join(".locald.toml");
            if context_config.exists() {
                parent_layers.push((context_config, EnvLayerKind::Context));
            }

            if is_git_root || is_home {
                let workspace_config = path.join("locald.workspace.toml");
                if workspace_config.exists() {
                    parent_layers.push((workspace_config, EnvLayerKind::Workspace));
                }
                break;
            }
            current = path.parent();
        }
        parent_layers.reverse();
        layers.extend(parent_layers);
        layers
    }

    fn parse_env_table(content: &str) -> HashMap<String, String> {
        let Ok(value) = content.parse::<toml::Table>() else {
            return HashMap::new();
        };

        let mut env = HashMap::new();
        let Some(table) = value.get("env").and_then(|v| v.as_table()) else {
            return env;
        };

        for (k, v) in table {
            if let Some(s) = v.as_str() {
                env.insert(k.clone(), s.to_string());
            }
        }

        env
    }

    #[must_use]
    pub fn parse_procfile(content: &str, path: &std::path::Path) -> LocaldConfig {
        let mut services = HashMap::new();
        for line in content.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if let Some((name, command)) = line.split_once(':') {
                let name = name.trim().to_string();
                let command = command.trim().to_string();

                let service_config = if name == "web" {
                    ServiceConfig::Typed(TypedServiceConfig::Exec(ExecServiceConfig {
                        common: CommonServiceConfig {
                            open_path: None,
                            port: None, // Will be assigned
                            listeners: Vec::new(),
                            generated: BTreeMap::new(),
                            domains: None,
                            env: HashMap::new(),
                            depends_on: Vec::new(),
                            health_check: None,
                            stop_signal: None,
                        },
                        command: Some(command),
                        workdir: None,
                        build: None,
                    }))
                } else {
                    ServiceConfig::Typed(TypedServiceConfig::Worker(WorkerServiceConfig {
                        common: CommonServiceConfig {
                            open_path: None,
                            port: None,
                            listeners: Vec::new(),
                            generated: BTreeMap::new(),
                            domains: None,
                            env: HashMap::new(),
                            depends_on: Vec::new(),
                            health_check: None,
                            stop_signal: None,
                        },
                        command,
                        workdir: None,
                    }))
                };

                services.insert(name, service_config);
            }
        }

        let project_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("app")
            .to_string();

        LocaldConfig {
            project: ProjectConfig {
                name: project_name,
                domain: None,
                workspace: None,
                constellation: None,
            },
            plugins: HashMap::new(),
            services,
            worktrees: None,
        }
    }
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod channel_feature_tests {
    use super::*;

    #[test]
    fn channel_feature_validation_rejects_uncompiled_experimental_config_keys() {
        let plugins_cfg: LocaldConfig = toml::from_str(
            r#"
[project]
name = "demo"

[plugins]
redis = { path = "./plugins/redis.wasm" }
"#,
        )
        .expect("parse plugins config");
        #[cfg(not(feature = "experimental-plugins"))]
        {
            let err = ConfigLoader::validate_channel_features(&plugins_cfg)
                .expect_err("stable build must reject [plugins]");
            assert!(err.to_string().contains("plugins"));
        }
        #[cfg(feature = "experimental-plugins")]
        ConfigLoader::validate_channel_features(&plugins_cfg)
            .expect("nightly build accepts [plugins]");

        let container_cfg: LocaldConfig = toml::from_str(
            r#"
[project]
name = "demo"

[services.cache]
type = "container"
image = "redis:7"
"#,
        )
        .expect("parse container config");
        #[cfg(not(feature = "experimental-containers"))]
        {
            let err = ConfigLoader::validate_channel_features(&container_cfg)
                .expect_err("stable build must reject container services");
            assert!(err.to_string().contains("containers"));
        }
        #[cfg(feature = "experimental-containers")]
        ConfigLoader::validate_channel_features(&container_cfg)
            .expect("nightly build accepts container services");

        let cnb_cfg: LocaldConfig = toml::from_str(
            r#"
[project]
name = "demo"

[services.web]
command = "npm start"
build = { buildpacks = ["heroku/nodejs"] }
"#,
        )
        .expect("parse cnb config");
        #[cfg(not(feature = "experimental-cnb"))]
        {
            let err = ConfigLoader::validate_channel_features(&cnb_cfg)
                .expect_err("stable build must reject CNB build config");
            assert!(err.to_string().contains("cnb"));
        }
        #[cfg(feature = "experimental-cnb")]
        ConfigLoader::validate_channel_features(&cnb_cfg)
            .expect("nightly build accepts CNB build config");
    }

    #[tokio::test]
    async fn inherited_experimental_services_are_validated_after_layer_merge() {
        let root = tempfile::tempdir().expect("create tempdir");
        let workspace_dir = root.path().join("ws");
        let project_dir = workspace_dir.join("app");
        std::fs::create_dir_all(&project_dir).expect("create project dir");
        std::fs::create_dir_all(workspace_dir.join(".git")).expect("mark workspace git root");

        std::fs::write(
            workspace_dir.join("locald.workspace.toml"),
            r#"
[project]
name = "ws"

[services.cache]
type = "container"
image = "redis:7"
"#,
        )
        .expect("write workspace config");

        std::fs::write(
            project_dir.join("locald.toml"),
            r#"
[project]
name = "app"

[services.web]
command = "npm start"
"#,
        )
        .expect("write project config");

        let result = ConfigLoader::load_project_config(&project_dir).await;
        #[cfg(not(feature = "experimental-containers"))]
        {
            let err = result.expect_err("stable build must reject inherited container service");
            assert!(err.to_string().contains("containers"));
        }
        #[cfg(feature = "experimental-containers")]
        {
            let (cfg, _) = result.expect("nightly build accepts inherited container service");
            assert!(cfg.services.contains_key("cache"));
        }
    }
}
