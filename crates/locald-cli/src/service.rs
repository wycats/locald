use anyhow::{Context, Result};
use locald_core::config::{
    CommonServiceConfig, ContainerServiceConfig, ExecServiceConfig, LocaldConfig,
    PostgresServiceConfig, ProjectConfig, ServiceConfig, SiteServiceConfig, TypedServiceConfig,
};
use std::collections::{BTreeMap, HashMap};

fn load_or_create_config() -> Result<(std::path::PathBuf, LocaldConfig)> {
    let cwd = std::env::current_dir()?;
    let config_path = cwd.join("locald.toml");

    let config = if config_path.exists() {
        let content = std::fs::read_to_string(&config_path)?;
        toml::from_str(&content).context("Failed to parse existing locald.toml")?
    } else {
        let project_name = cwd
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("my-project")
            .to_string();

        LocaldConfig {
            project: ProjectConfig {
                name: project_name.clone(),
                domain: Some(format!("{project_name}.localhost")),
                workspace: None,
                constellation: None,
            },
            plugins: HashMap::new(),
            services: HashMap::new(),
            worktrees: None,
        }
    };

    Ok((config_path, config))
}

fn save_config(path: &std::path::Path, config: &LocaldConfig) -> Result<()> {
    let toml_string = toml::to_string_pretty(config)?;
    std::fs::write(path, toml_string)?;
    Ok(())
}

fn start_project() -> Result<()> {
    let cwd = std::env::current_dir()?;
    let request = locald_core::IpcRequest::EnsureProject {
        project_path: cwd,
        demand: locald_core::DemandKey::manual_cli(),
        verbose: false,
        launch_path: Some(crate::utils::trusted_launch_path()?),
    };
    match crate::client::send_request(&request)? {
        locald_core::IpcResponse::ProjectEnsured(_) => {
            println!("Project started successfully.");
            Ok(())
        }
        locald_core::IpcResponse::ProjectEnsureSuperseded(result) => {
            let project = result
                .project_name
                .as_deref()
                .unwrap_or_else(|| result.project_path.to_str().unwrap_or("project"));
            anyhow::bail!(
                "{project} did not become Ready because its availability is now {}.",
                result.state
            );
        }
        locald_core::IpcResponse::Error(message) => {
            anyhow::bail!("{message}");
        }
        response => {
            anyhow::bail!("Unexpected response: {response:?}");
        }
    }
}

pub fn add_exec(command: String, name: Option<String>, port: Option<u16>) -> Result<()> {
    let (config_path, mut config) = load_or_create_config()?;
    let service_name = name.unwrap_or_else(|| "web".to_string());

    let service_config = ServiceConfig::Typed(TypedServiceConfig::Exec(ExecServiceConfig {
        common: CommonServiceConfig {
            open_path: None,
            port,
            listeners: Vec::new(),
            generated: BTreeMap::default(),
            domains: None,
            env: HashMap::new(),
            depends_on: Vec::new(),
            health_check: None,
            stop_signal: None,
        },
        command: Some(command),
        workdir: None,
        build: None,
    }));

    config.services.insert(service_name.clone(), service_config);
    save_config(&config_path, &config)?;

    println!("Updated locald.toml with service '{service_name}'");
    start_project()?;

    Ok(())
}

pub fn add_container(
    image: String,
    name: Option<String>,
    container_port: Option<u16>,
    command: Option<String>,
) -> Result<()> {
    let (config_path, mut config) = load_or_create_config()?;
    let service_name = name.unwrap_or_else(|| "redis".to_string());

    let service_config =
        ServiceConfig::Typed(TypedServiceConfig::Container(ContainerServiceConfig {
            common: CommonServiceConfig {
                open_path: None,
                port: None,
                listeners: Vec::new(),
                generated: BTreeMap::default(),
                domains: None,
                env: HashMap::new(),
                depends_on: Vec::new(),
                health_check: None,
                stop_signal: None,
            },
            image,
            command,
            container_port,
            workdir: None,
        }));

    config.services.insert(service_name.clone(), service_config);
    save_config(&config_path, &config)?;

    println!("Updated locald.toml with container service '{service_name}'");
    start_project()?;

    Ok(())
}

pub fn add_postgres(name: &str, version: Option<String>) -> Result<()> {
    let (config_path, mut config) = load_or_create_config()?;

    let service_config =
        ServiceConfig::Typed(TypedServiceConfig::Postgres(PostgresServiceConfig {
            common: CommonServiceConfig {
                open_path: None,
                port: None,
                listeners: Vec::new(),
                generated: BTreeMap::default(),
                domains: None,
                env: HashMap::new(),
                depends_on: Vec::new(),
                health_check: None,
                stop_signal: None,
            },
            version,
        }));

    config.services.insert(name.to_string(), service_config);
    save_config(&config_path, &config)?;

    println!("Updated locald.toml with postgres service '{name}'");
    start_project()?;

    Ok(())
}

pub fn add_site(
    path: &std::path::Path,
    name: Option<String>,
    port: Option<u16>,
    build: Option<String>,
) -> Result<()> {
    let (config_path, mut config) = load_or_create_config()?;
    let service_name = name.unwrap_or_else(|| "site".to_string());

    let service_config = ServiceConfig::Typed(TypedServiceConfig::Site(SiteServiceConfig {
        common: CommonServiceConfig {
            open_path: None,
            port,
            listeners: Vec::new(),
            generated: BTreeMap::default(),
            domains: None,
            env: HashMap::new(),
            depends_on: Vec::new(),
            health_check: None,
            stop_signal: None,
        },
        path: path.to_string_lossy().to_string(),
        build: build.unwrap_or_default(),
        name: String::new(), // Injected at runtime
    }));

    config.services.insert(service_name.clone(), service_config);
    save_config(&config_path, &config)?;

    println!("Updated locald.toml with site service '{service_name}'");
    start_project()?;

    Ok(())
}
