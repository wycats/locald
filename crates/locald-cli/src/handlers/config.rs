use anyhow::Context;
use serde::Serialize;
use std::path::{Path, PathBuf};

use crate::channel;
use crate::cli::ConfigCommands;
use crate::error::{CliError, CliResult};
use crate::handlers::project::resolve_ambient_project_target;
use crate::style;

pub(super) fn handle_config(command: &ConfigCommands) -> CliResult<()> {
    match command {
        ConfigCommands::Show { provenance } => handle_config_show(*provenance),
        ConfigCommands::Schema => handle_config_schema(),
        ConfigCommands::Check { path, json } => handle_config_check(path.as_deref(), *json),
    }
}

#[derive(Debug, Serialize)]
struct CapabilitiesReport {
    contract_version: u32,
    version: &'static str,
    channel: &'static str,
    features: Vec<&'static str>,
    schema_digest: String,
}

fn build_capabilities_report() -> CapabilitiesReport {
    let caps = locald_server::config_loader::ConfigLoader::compiled_capabilities();
    CapabilitiesReport {
        contract_version: 1,
        version: channel::BUILD_VERSION,
        channel: channel::BUILD_CHANNEL,
        features: caps.enabled_feature_ids(),
        schema_digest: caps.config_schema_digest(),
    }
}

pub(super) fn handle_capabilities(json: bool) -> CliResult<()> {
    let report = build_capabilities_report();
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        println!("Version: {}", report.version);
        println!("Channel: {}", report.channel);
        if report.features.is_empty() {
            println!("Features: none (stable)");
        } else {
            println!("Features: {}", report.features.join(", "));
        }
        println!("Schema digest: {}", report.schema_digest);
    }
    Ok(())
}

fn handle_config_schema() -> CliResult<()> {
    let schema = locald_server::config_loader::ConfigLoader::compiled_capabilities()
        .project_config_schema_json()?;
    println!("{schema}");
    Ok(())
}

#[derive(Debug, Serialize)]
struct ConfigCheckReport {
    valid: bool,
    project_path: PathBuf,
    #[serde(skip_serializing_if = "Option::is_none")]
    project_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    declaration: Option<&'static str>,
    services: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

fn check_project_config(project_root: &Path) -> CliResult<ConfigCheckReport> {
    use locald_server::config_loader::ConfigLoader;

    let declaration = if project_root.join("locald.toml").is_file() {
        Some("locald.toml")
    } else if project_root.join("Procfile").is_file() {
        Some("Procfile")
    } else {
        None
    };

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let target = project_root.to_path_buf();
    match rt.block_on(ConfigLoader::load_project_config(&target)) {
        Ok((config, _env)) => {
            let mut services: Vec<String> = config.services.keys().cloned().collect();
            services.sort();
            Ok(ConfigCheckReport {
                valid: true,
                project_path: target,
                project_name: Some(config.project.name),
                declaration,
                services,
                error: None,
            })
        }
        Err(err) => Ok(ConfigCheckReport {
            valid: false,
            project_path: target,
            project_name: None,
            declaration,
            services: Vec::new(),
            error: Some(format!("{err:#}")),
        }),
    }
}

fn handle_config_check(path: Option<&Path>, json: bool) -> CliResult<()> {
    let cwd = std::env::current_dir().context("Failed to get current directory")?;
    let project_root = resolve_ambient_project_target(path, &cwd);
    let report = check_project_config(&project_root)?;

    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
        if !report.valid {
            std::process::exit(1);
        }
        return Ok(());
    }

    if report.valid {
        let name = report.project_name.as_deref().unwrap_or("project");
        let decl = report.declaration.unwrap_or("config");
        println!(
            "{} Configuration valid for {name} ({decl}, {} service(s)).",
            style::CHECK,
            report.services.len()
        );
        Ok(())
    } else {
        let message = report
            .error
            .unwrap_or_else(|| "invalid configuration".to_owned());
        Err(CliError::message(message))
    }
}

fn handle_config_show(provenance: bool) -> CliResult<()> {
    use locald_server::config_loader::ConfigLoader;

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let loader = rt.block_on(ConfigLoader::load())?;

    if !provenance {
        println!("{}", toml::to_string_pretty(&loader.global)?);
        return Ok(());
    }

    let cwd = std::env::current_dir().context("Failed to get current directory")?;

    println!("[server]");
    println!(
        "sandbox = {}  (from {})",
        loader.global.server.is_sandbox(),
        loader.explain_global("server.sandbox")
    );

    if let Ok(report) = rt.block_on(loader.load_service_provenance_report(&cwd)) {
        for (service_name, service) in report.services {
            let has_any = service.command.is_some()
                || service.workdir.is_some()
                || service.port.is_some()
                || service.depends_on.is_some();

            if !has_any {
                continue;
            }

            println!();
            println!("[services.{service_name}]");

            if let Some(field) = service.command {
                println!(
                    "command = {value:?}  (from {source})",
                    value = field.value,
                    source = field.source.display()
                );
            }

            if let Some(field) = service.workdir {
                println!(
                    "workdir = {value:?}  (from {source})",
                    value = field.value,
                    source = field.source.display()
                );
            }

            if let Some(field) = service.port {
                println!(
                    "port = {value}  (from {source})",
                    value = field.value,
                    source = field.source.display()
                );
            }

            if let Some(field) = service.depends_on {
                println!(
                    "depends_on = {value:?}  (from {source})",
                    value = field.value,
                    source = field.source.display()
                );
            }
        }
    }

    let report = rt.block_on(loader.load_env_provenance_report(&cwd))?;

    println!();
    println!("[env]");
    for (key, var) in report.base.vars {
        println!(
            "{key} = {value:?}  (from {source})",
            value = var.value,
            source = var.source.path.display()
        );
    }

    for (service_name, env) in report.services {
        let overrides: Vec<_> = env
            .vars
            .iter()
            .filter(|(_k, v)| matches!(v.source.kind, locald_core::config::EnvLayerKind::Project))
            .collect();

        if overrides.is_empty() {
            continue;
        }

        println!();
        println!("[services.{service_name}.env]");
        for (key, var) in overrides {
            println!(
                "{key} = {value:?}  (from {source})",
                value = var.value,
                source = var.source.path.display()
            );
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capabilities_report_matches_compiled_features_and_schema_digest() {
        let report = build_capabilities_report();
        assert_eq!(report.contract_version, 1);
        assert_eq!(report.schema_digest.len(), 64);
        #[cfg(not(feature = "experimental-containers"))]
        assert!(!report.features.contains(&"containers"));
        #[cfg(feature = "experimental-containers")]
        assert!(report.features.contains(&"containers"));
    }

    #[test]
    fn check_project_config_validates_valid_and_rejects_invalid_or_gated_configs() {
        let tmp = tempfile::tempdir().expect("create tempdir");
        let ok_dir = tmp.path().join("ok-app");
        std::fs::create_dir_all(&ok_dir).expect("create ok dir");
        std::fs::write(
            ok_dir.join("locald.toml"),
            "[project]\nname = \"ok-app\"\n\n[services.web]\ncommand = \"npm start\"\n",
        )
        .expect("write valid locald.toml");

        let ok = check_project_config(&ok_dir).expect("run check");
        assert!(ok.valid);
        assert_eq!(ok.project_name.as_deref(), Some("ok-app"));
        assert_eq!(ok.declaration, Some("locald.toml"));
        assert_eq!(ok.services, vec!["web"]);

        let bad_dir = tmp.path().join("bad-app");
        std::fs::create_dir_all(&bad_dir).expect("create bad dir");
        std::fs::write(
            bad_dir.join("locald.toml"),
            "[project]\nname = \"bad-app\"\n\n[services.cache]\ntype = \"container\"\nimage = \"redis:7\"\n",
        )
        .expect("write container locald.toml");

        let checked = check_project_config(&bad_dir).expect("run check");
        #[cfg(not(feature = "experimental-containers"))]
        {
            assert!(!checked.valid);
            assert!(
                checked
                    .error
                    .as_deref()
                    .is_some_and(|e| e.contains("containers"))
            );
        }
        #[cfg(feature = "experimental-containers")]
        assert!(checked.valid);
    }
}
