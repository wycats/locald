use crate::client;
use crate::handlers::project::{nearest_project_root, resolve_project_locator};
use anyhow::{Context, Result};
use locald_core::{IpcErrorCode, IpcRequest, IpcResponse};
use std::process::Command;

pub fn run_task(service_name: &str, command: &[String]) -> Result<()> {
    let project_path = if service_name.contains(':') {
        None
    } else {
        let current_dir = std::env::current_dir()?;
        nearest_project_root(&current_dir)
            .map(|root| resolve_project_locator(&root))
            .transpose()
            .map_err(|err| anyhow::anyhow!("{err}"))?
    };

    // Fetch environment
    let env = match client::send_request(&IpcRequest::GetServiceEnv {
        name: service_name.to_owned(),
        project_path,
    })? {
        IpcResponse::ServiceEnv(env) => env,
        IpcResponse::Error(err) => {
            // Check if it's a "Service not found" error and hint about `try`
            if err.code == IpcErrorCode::ServiceNotFound {
                eprintln!("Error: Service '{service_name}' not found.");
                eprintln!("Hint: If you meant to run an ad-hoc command, use `locald try` instead.");
                eprintln!(
                    "      Example: `locald try \"{service_name} {}\"`",
                    command.join(" ")
                );
            }
            anyhow::bail!("Failed to get environment for {service_name}: {err}")
        }
        r => anyhow::bail!("Unexpected response: {r:?}"),
    };

    // Run command
    let status = Command::new("sh")
        .arg("-c")
        .arg(command.join(" "))
        .envs(env)
        .status()
        .context("Failed to execute command")?;

    if !status.success() {
        std::process::exit(status.code().unwrap_or(1));
    }

    Ok(())
}
