use anyhow::{Context, Result, bail, ensure};
use locald_core::{IpcRequest, IpcResponse, attachments::ProjectStatusInfo};
use std::io::IsTerminal;

/// One argument is shell source. Multiple arguments are literal argv, safely
/// encoded for the existing shell executor rather than joined lossily.
fn shell_command(args: &[String]) -> Result<String> {
    ensure!(!args.is_empty(), "provide a command to try");
    if args.len() == 1 {
        ensure!(!args[0].trim().is_empty(), "empty command");
        return Ok(args[0].clone());
    }
    Ok(args
        .iter()
        .map(|arg| format!("'{}'", arg.replace('\'', "'\\''")))
        .collect::<Vec<_>>()
        .join(" "))
}

pub fn run_managed(args: &[String], name: &str) -> Result<()> {
    let project_path = std::env::current_dir()?.canonicalize()?;
    let response = crate::client::send_request(&IpcRequest::TryProject {
        project_path: project_path.clone(),
        command: shell_command(args)?,
        name: name.to_owned(),
        launch_path: crate::utils::trusted_launch_path()?,
    })?;
    match response {
        IpcResponse::ProjectEnsured(result) => {
            for url in result.urls {
                println!("Ready: {url}");
            }
            println!("Project: {}", project_path.display());
            let status = current_draft()?.context("project status unavailable after readiness")?;
            let on = status
                .availability
                .as_ref()
                .is_some_and(|state| state.always_on);
            println!(
                "\nKeep this project available: {}",
                if on { "On" } else { "Off" }
            );
            if on {
                println!("Runs until you pause it; resumes when locald starts again.");
            }
            let mut dashboard = reqwest::Url::parse("https://locald.localhost/")?;
            dashboard
                .query_pairs_mut()
                .append_pair("project", &project_path.to_string_lossy());
            println!(
                "Draft setup: stored by locald, not saved to locald.toml.\nAvailability and recovery stay the same before and after saving.\n\nDashboard: {dashboard}\nPause: locald stop\nSave: locald save\nLogs: locald logs --follow"
            );
            Ok(())
        }
        IpcResponse::Error(error) => bail!(
            "{error}\nInspect this checkout in the dashboard or with locald logs. Any accepted setup is retained by locald; retrying the same command reuses it."
        ),
        response => bail!("unexpected managed try response: {response:?}"),
    }
}

pub fn current_draft() -> Result<Option<ProjectStatusInfo>> {
    match crate::client::send_request(&IpcRequest::ProjectStatus {
        project_path: std::env::current_dir()?.canonicalize()?,
    })? {
        IpcResponse::ProjectStatus(status) => Ok(status.draft.is_some().then_some(status)),
        IpcResponse::Error(_) => Ok(None),
        response => bail!("unexpected project status: {response:?}"),
    }
}

fn confirm(yes: bool, prompt: &str) -> Result<bool> {
    if yes {
        return Ok(true);
    }
    ensure!(
        std::io::stdin().is_terminal(),
        "review the configuration, then use --yes to confirm non-interactively"
    );
    Ok(dialoguer::Confirm::new()
        .with_prompt(prompt)
        .default(false)
        .interact()?)
}

pub fn save(yes: bool) -> Result<()> {
    let project = current_draft()?.context("no unsaved setup in this checkout")?;
    let draft = project.draft.context("no unsaved setup in this checkout")?;
    println!(
        "{}\n\n{}",
        project.project_path.join("locald.toml").display(),
        draft.configuration
    );
    if !confirm(
        yes,
        "Save this setup to locald.toml? Availability, recovery, and current state will stay unchanged",
    )? {
        return Ok(());
    }
    match crate::client::send_request(&IpcRequest::SaveDraft {
        project_path: project.project_path,
        configuration: draft.configuration,
    })? {
        IpcResponse::Ok => {
            println!("Saved locald.toml. Availability, recovery, and current state are unchanged.");
            Ok(())
        }
        IpcResponse::Error(error) => bail!("{error}"),
        response => bail!("unexpected save response: {response:?}"),
    }
}

pub fn discard(yes: bool) -> Result<()> {
    let project = current_draft()?.context("no unsaved setup in this checkout")?;
    if !confirm(
        yes,
        "Stop this project and discard its unsaved setup? Project files will be kept; export any logs you need first",
    )? {
        return Ok(());
    }
    match crate::client::send_request(&IpcRequest::DiscardDraft {
        project_path: project.project_path,
    })? {
        IpcResponse::Ok => {
            println!("Stopped project and discarded its unsaved setup. Project files were kept.");
            Ok(())
        }
        IpcResponse::Error(error) => bail!("{error}"),
        response => bail!("unexpected discard response: {response:?}"),
    }
}

#[cfg(test)]
mod tests {
    use super::shell_command;
    #[test]
    fn shell_source_and_literal_arguments_keep_their_meaning() {
        assert_eq!(
            shell_command(&["pnpm dev --port \"$PORT\"".into()]).unwrap(),
            "pnpm dev --port \"$PORT\""
        );
        assert_eq!(
            shell_command(&["printf".into(), "%s".into(), "a b'$PORT".into()]).unwrap(),
            "'printf' '%s' 'a b'\\''$PORT'"
        );
        assert!(shell_command(&[]).is_err());
    }
    #[test]
    fn shell_roundtrip_preserves_literal_arguments_and_expands_quoted_source() {
        let args = ["printf", "%s", "two words' $PORT; echo unwanted"].map(str::to_owned);
        let literal = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(shell_command(&args).unwrap())
            .env("PORT", "12345")
            .output()
            .unwrap();
        assert!(literal.status.success());
        assert_eq!(String::from_utf8(literal.stdout).unwrap(), args[2]);
        let source = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(shell_command(&["printf '%s' \"$PORT\"".to_owned()]).unwrap())
            .env("PORT", "12345")
            .output()
            .unwrap();
        assert!(source.status.success());
        assert_eq!(String::from_utf8(source.stdout).unwrap(), "12345");
    }
}
