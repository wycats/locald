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

    // Execute directly without `sh -c` concatenation so argument quoting is preserved.
    let (program, args) = build_direct_command(command)?;
    let status = Command::new(program)
        .args(args)
        .envs(env)
        .status()
        .with_context(|| format!("Failed to execute command `{program}`"))?;

    if !status.success() {
        std::process::exit(status.code().unwrap_or(1));
    }

    Ok(())
}

fn build_direct_command(command: &[String]) -> Result<(&str, &[String])> {
    let (program, args) = command
        .split_first()
        .context("No command provided to `locald run`")?;
    Ok((program.as_str(), args))
}

#[cfg(test)]
mod tests {
    use super::build_direct_command;

    #[test]
    fn build_direct_command_preserves_quoted_arguments() {
        let argv = vec![
            "psql".to_string(),
            "-c".to_string(),
            "select 1 as \"a b\"".to_string(),
        ];
        let (program, args) = build_direct_command(&argv).expect("split argv");
        assert_eq!(program, "psql");
        assert_eq!(args, &["-c", "select 1 as \"a b\""]);
    }
}
