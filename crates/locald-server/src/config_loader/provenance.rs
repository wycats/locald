use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;

use anyhow::Result;
use locald_core::config::{
    EnvLayerKind, EnvLayerSource, LocaldConfig, ResolvedEnv, ServiceConfig, TypedServiceConfig,
    merge_env_layers, overlay_env,
};

use super::{ConfigLoader, LayerConfig};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Provenance {
    Default,
    Global(PathBuf),
    Context(PathBuf),
    Workspace(PathBuf),
    Project(PathBuf),
    EnvVar(String),
}

impl std::fmt::Display for Provenance {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Default => write!(f, "default"),
            Self::Global(p) | Self::Context(p) | Self::Workspace(p) | Self::Project(p) => {
                write!(f, "{}", p.display())
            }
            Self::EnvVar(k) => write!(f, "env:{k}"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct EnvProvenanceReport {
    pub base: ResolvedEnv,
    pub services: BTreeMap<String, ResolvedEnv>,
}

#[derive(Debug, Clone)]
pub struct ProvenancedField<T> {
    pub value: T,
    pub source: PathBuf,
}

#[derive(Debug, Clone, Default)]
pub struct ServiceProvenance {
    pub command: Option<ProvenancedField<String>>,
    pub workdir: Option<ProvenancedField<String>>,
    pub port: Option<ProvenancedField<u16>>,
    pub depends_on: Option<ProvenancedField<Vec<String>>>,
}

#[derive(Debug, Clone)]
pub struct ServiceProvenanceReport {
    pub services: BTreeMap<String, ServiceProvenance>,
}

impl ConfigLoader {
    #[must_use]
    pub fn explain_global(&self, key: &str) -> Provenance {
        match key {
            "server.sandbox" => {
                if std::env::var("LOCALD_SANDBOX_ACTIVE").is_ok() {
                    Provenance::EnvVar("LOCALD_SANDBOX_ACTIVE".to_string())
                } else if self.global_path.exists() {
                    Provenance::Global(self.global_path.clone())
                } else {
                    Provenance::Default
                }
            }
            _ => Provenance::Default,
        }
    }

    pub async fn load_env_provenance_report(&self, path: &PathBuf) -> Result<EnvProvenanceReport> {
        let (config, config_source_path) = match Self::read_project_config(path).await {
            Ok(v) => v,
            Err(_) => {
                let mut all_layers = Self::load_effective_env_layers(path).await;
                if let Some(layer) = Self::dotenv_layer(path) {
                    all_layers.push(layer);
                }

                return Ok(EnvProvenanceReport {
                    base: merge_env_layers(&all_layers),
                    services: BTreeMap::new(),
                });
            }
        };

        let mut layers = Self::load_effective_env_layers(path).await;
        if let Some(layer) = Self::dotenv_layer(path) {
            layers.push(layer);
        }

        let base = merge_env_layers(&layers);

        let mut services = BTreeMap::new();
        let project_source = EnvLayerSource {
            kind: EnvLayerKind::Project,
            path: config_source_path,
        };

        for (name, svc) in &config.services {
            let resolved = overlay_env(&base, svc.env(), &project_source);
            services.insert(name.clone(), resolved);
        }

        Ok(EnvProvenanceReport { base, services })
    }

    pub async fn load_service_provenance_report(
        &self,
        path: &PathBuf,
    ) -> Result<ServiceProvenanceReport> {
        let upstream_configs = Self::load_upstream_layers(path)
            .await
            .into_iter()
            .filter_map(|layer| layer.config.map(|cfg| (cfg, layer.path)))
            .collect::<Vec<_>>();
        let (project_config, project_config_path) = Self::read_project_config(path).await?;

        let mut all_layers = upstream_configs;
        let LocaldConfig {
            project,
            plugins: _,
            services,
            worktrees: _,
        } = project_config;
        all_layers.push((
            LayerConfig {
                project: Some(project),
                services,
            },
            project_config_path,
        ));

        let mut all_service_names = HashSet::new();
        for (layer, _) in &all_layers {
            for name in layer.services.keys() {
                all_service_names.insert(name.clone());
            }
        }

        let mut services: BTreeMap<String, ServiceProvenance> = BTreeMap::new();

        for name in all_service_names {
            let mut prov = ServiceProvenance::default();

            for (layer, source_path) in &all_layers {
                if let Some(service) = layer.services.get(&name) {
                    if let Some(command) = Self::service_command(service) {
                        prov.command = Some(ProvenancedField {
                            value: command,
                            source: source_path.clone(),
                        });
                    }
                    if let Some(workdir) = Self::service_workdir(service) {
                        prov.workdir = Some(ProvenancedField {
                            value: workdir,
                            source: source_path.clone(),
                        });
                    }
                    if let Some(port) = service.port() {
                        prov.port = Some(ProvenancedField {
                            value: port,
                            source: source_path.clone(),
                        });
                    }
                    let depends_on = service.depends_on();
                    if !depends_on.is_empty() {
                        prov.depends_on = Some(ProvenancedField {
                            value: depends_on.clone(),
                            source: source_path.clone(),
                        });
                    }
                }
            }
            services.insert(name, prov);
        }

        Ok(ServiceProvenanceReport { services })
    }

    pub(super) fn service_command(service: &ServiceConfig) -> Option<String> {
        match service {
            ServiceConfig::Typed(typed) => match typed {
                TypedServiceConfig::Exec(exec) => exec.command.clone(),
                TypedServiceConfig::Worker(worker) => Some(worker.command.clone()),
                TypedServiceConfig::Container(container) => container.command.clone(),
                TypedServiceConfig::Postgres(_)
                | TypedServiceConfig::Site(_)
                | TypedServiceConfig::Published(_) => None,
            },
        }
    }

    fn service_workdir(service: &ServiceConfig) -> Option<String> {
        match service {
            ServiceConfig::Typed(typed) => match typed {
                TypedServiceConfig::Exec(exec) => exec.workdir.clone(),
                TypedServiceConfig::Worker(worker) => worker.workdir.clone(),
                TypedServiceConfig::Container(container) => container.workdir.clone(),
                TypedServiceConfig::Postgres(_)
                | TypedServiceConfig::Site(_)
                | TypedServiceConfig::Published(_) => None,
            },
        }
    }
}
