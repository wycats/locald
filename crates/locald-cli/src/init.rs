use anyhow::{Context, Result};
use dialoguer::{Confirm, Input};
use locald_core::config::{
    CommonServiceConfig, ExecServiceConfig, LocaldConfig, ProjectConfig, ServiceConfig,
    TypedServiceConfig,
};
use std::collections::{BTreeMap, HashMap};

pub fn import_procfile(project_dir: &std::path::Path) -> Result<Option<LocaldConfig>> {
    let procfile_path = project_dir.join("Procfile");
    if !procfile_path.is_file() {
        return Ok(None);
    }
    let content = std::fs::read_to_string(&procfile_path)
        .with_context(|| format!("Failed to read {}", procfile_path.display()))?;
    let config = locald_server::config_loader::ConfigLoader::parse_procfile(&content, project_dir);
    Ok(Some(config))
}

pub fn run(name: Option<&str>, yes: bool) -> Result<()> {
    let cwd = std::env::current_dir()?;
    run_in(&cwd, name, yes)
}

pub fn run_in(cwd: &std::path::Path, name: Option<&str>, yes: bool) -> Result<()> {
    let config_path = cwd.join("locald.toml");

    if config_path.exists() {
        if !yes {
            println!("locald.toml already exists in this directory.");
            if !Confirm::new()
                .with_prompt("Do you want to overwrite it?")
                .interact()?
            {
                return Ok(());
            }
        }
    }

    if let Some(mut imported) = import_procfile(cwd)? {
        if let Some(explicit_name) = name {
            explicit_name.clone_into(&mut imported.project.name);
        }
        let count = imported.services.len();
        let should_import = if yes {
            true
        } else {
            println!("Found a Procfile with {count} service(s).");
            Confirm::new()
                .with_prompt("Import services from Procfile into locald.toml?")
                .default(true)
                .interact()?
        };
        if should_import {
            let toml_string = toml::to_string_pretty(&imported)?;
            std::fs::write(&config_path, toml_string)?;
            println!(
                "Imported {} service(s) from Procfile into {}",
                count,
                config_path.display()
            );
            return Ok(());
        }
    }

    let default_name = name.unwrap_or_else(|| {
        cwd.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("my-project")
    });

    if yes {
        let config = LocaldConfig {
            project: ProjectConfig {
                name: default_name.to_owned(),
                domain: Some(format!("{default_name}.localhost")),
                workspace: None,
                constellation: None,
            },
            plugins: std::collections::HashMap::new(),
            services: HashMap::new(),
            worktrees: None,
        };
        let toml_string = toml::to_string_pretty(&config)?;
        std::fs::write(&config_path, toml_string)?;
        println!("Successfully created locald.toml!");
        println!("Run `locald up` to launch your project.");
        return Ok(());
    }

    println!("Initializing new locald project...");

    let project_name: String = Input::new()
        .with_prompt("Project Name")
        .default(default_name.to_string())
        .interact_text()?;

    let domain: String = Input::new()
        .with_prompt("Local Domain (optional)")
        .default(format!("{project_name}.localhost"))
        .allow_empty(true)
        .interact_text()?;

    let domain = if domain.trim().is_empty() {
        None
    } else {
        Some(domain)
    };

    let mut services = HashMap::new();

    loop {
        println!("\n--- Add a Service ---");
        let service_name: String = Input::new()
            .with_prompt("Service Name (e.g., web, api)")
            .default("web".to_string())
            .interact_text()?;

        let command: String = Input::new().with_prompt("Command to run").interact_text()?;

        let port_str: String = Input::new()
            .with_prompt("Port (optional, usually handled by $PORT)")
            .allow_empty(true)
            .interact_text()?;

        let port = if port_str.trim().is_empty() {
            None
        } else {
            Some(port_str.parse::<u16>().context("Invalid port number")?)
        };

        let workdir: String = Input::new()
            .with_prompt("Working Directory (optional)")
            .allow_empty(true)
            .interact_text()?;

        let workdir = if workdir.trim().is_empty() {
            None
        } else {
            Some(workdir)
        };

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
            workdir,
            build: None,
        }));

        services.insert(service_name, service_config);

        if !Confirm::new()
            .with_prompt("Add another service?")
            .default(false)
            .interact()?
        {
            break;
        }
    }

    let config = LocaldConfig {
        project: ProjectConfig {
            name: project_name,
            domain,
            workspace: None,
            constellation: None,
        },
        plugins: std::collections::HashMap::new(),
        services,
        worktrees: None,
    };

    let toml_string = toml::to_string_pretty(&config)?;
    std::fs::write(&config_path, toml_string)?;

    println!("\nSuccessfully created locald.toml!");
    println!("Run `locald up` to launch your project.");

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn import_procfile_returns_none_when_absent_and_parses_services_when_present() {
        let dir = tempfile::tempdir().expect("create tempdir");
        let project_dir = dir.path().join("my-app");
        std::fs::create_dir_all(&project_dir).expect("create project dir");
        assert!(import_procfile(&project_dir).expect("absent").is_none());

        std::fs::write(
            project_dir.join("Procfile"),
            "web: npm run dev\nworker: npm run worker\n",
        )
        .expect("write Procfile");
        let imported = import_procfile(&project_dir)
            .expect("import Procfile")
            .expect("some config");
        assert_eq!(imported.project.name, "my-app");
        assert!(imported.services.contains_key("web"));
        assert!(imported.services.contains_key("worker"));
        let encoded = toml::to_string_pretty(&imported).expect("serialize imported locald.toml");
        assert!(encoded.contains("npm run dev"));
        assert!(encoded.contains("npm run worker"));
    }

    #[test]
    fn run_in_with_yes_imports_procfile_non_interactively_and_honors_name() {
        let dir = tempfile::tempdir().expect("create tempdir");
        let project_dir = dir.path().join("my-app");
        std::fs::create_dir_all(&project_dir).expect("create project dir");
        std::fs::write(project_dir.join("Procfile"), "web: npm run dev\n").expect("write Procfile");

        run_in(&project_dir, Some("custom-name"), true).expect("non-interactive init");
        let content =
            std::fs::read_to_string(project_dir.join("locald.toml")).expect("read locald.toml");
        assert!(content.contains("name = \"custom-name\""));
        assert!(content.contains("npm run dev"));
    }
}
