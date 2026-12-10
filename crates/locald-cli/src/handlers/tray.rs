use crate::cli::TrayCommands;
use crate::error::{CliError, CliResult};

#[cfg(target_os = "macos")]
pub(super) fn handle_tray(command: &TrayCommands) -> CliResult<()> {
    use anyhow::Context;
    use std::io::IsTerminal;

    match command {
        TrayCommands::Start => {
            let plist = launch_agent_plist_path()?;
            if !plist.exists() {
                if std::io::stdin().is_terminal() {
                    let run_setup = dialoguer::Confirm::new()
                        .with_prompt("The tray agent requires admin setup. Run it now?")
                        .default(true)
                        .interact()
                        .unwrap_or(false);

                    if run_setup {
                        let args = [
                            std::ffi::OsString::from("admin"),
                            std::ffi::OsString::from("setup"),
                        ];
                        return Err(super::admin::exec_current_exe_as_root(
                            &args,
                            false,
                            "Failed to run admin setup",
                        ));
                    }
                }

                return Err(CliError::message(
                    "LaunchAgent not installed. Run `locald admin setup` first.",
                ));
            }

            // Verify agent bundle integrity and auto-update if missing or outdated.
            {
                let bundle_path = locald_utils::agent::agent_bundle_path()?;
                if let Err(reason) = locald_utils::agent::verify_bundle_integrity(
                    &bundle_path,
                    crate::macos_setup::AGENT_BUNDLE_BYTES,
                    None,
                ) {
                    eprintln!(
                        "{} Agent bundle outdated ({reason}), updating...",
                        crate::style::WARN
                    );
                    // Stop the running agent before swapping the bundle.
                    #[allow(clippy::disallowed_methods)]
                    let _ = std::process::Command::new("launchctl")
                        .args(["stop", "com.locald.agent"])
                        .output();
                    crate::macos_setup::install_agent_bundle_for_current_user(
                        crate::macos_setup::AGENT_BUNDLE_BYTES,
                    )?;
                }
            }

            run_launchctl("start")?;
        }
        TrayCommands::Stop => {
            run_launchctl("stop")?;
        }
        TrayCommands::Status => {
            let plist_path = launch_agent_plist_path()?;
            let pinned_daemon_path = read_launch_agent_daemon_path(&plist_path)?;

            #[allow(clippy::disallowed_methods)]
            let output = std::process::Command::new("launchctl")
                .args(["list", "com.locald.agent"])
                .output()
                .context("Failed to run launchctl list")?;

            if output.status.success() {
                // launchctl list succeeds when loaded, but the agent
                // may not be running. Check for a PID in the output.
                let stdout = String::from_utf8_lossy(&output.stdout);
                if stdout.contains("\"PID\"") {
                    println!("locald tray agent is running");
                } else {
                    println!("locald tray agent is loaded but not running");
                    println!("  Start it with: locald tray start");
                }
            } else {
                println!("locald tray agent is not loaded");
            }

            match pinned_daemon_path {
                Some(path) => println!("Pinned daemon: {}", path.display()),
                None => println!("Pinned daemon: not configured"),
            }
        }
        TrayCommands::Restart => {
            let plist = launch_agent_plist_path()?;
            if !plist.exists() {
                return Err(CliError::message(
                    "LaunchAgent not installed. Run `locald admin setup` first.",
                ));
            }

            run_launchctl("stop")?;
            run_launchctl("start")?;
        }
    }

    Ok(())
}

#[cfg(not(target_os = "macos"))]
pub(super) fn handle_tray(command: &TrayCommands) -> CliResult<()> {
    let _ = command;
    Err(CliError::message(
        "Tray commands are only supported on macOS.",
    ))
}

#[cfg(target_os = "macos")]
fn launch_agent_plist_path() -> CliResult<std::path::PathBuf> {
    use anyhow::Context;

    Ok(dirs::home_dir()
        .context("Could not determine home directory")?
        .join("Library/LaunchAgents/com.locald.agent.plist"))
}

#[cfg(target_os = "macos")]
fn run_launchctl(action: &str) -> CliResult<()> {
    use anyhow::Context;

    #[allow(clippy::disallowed_methods)]
    let status = std::process::Command::new("launchctl")
        .args([action, "com.locald.agent"])
        .status()
        .with_context(|| format!("Failed to run launchctl {action}"))?;

    if !status.success() {
        return Err(CliError::message(format!(
            "launchctl {action} failed with status: {status}"
        )));
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn read_launch_agent_daemon_path(
    plist_path: &std::path::Path,
) -> anyhow::Result<Option<std::path::PathBuf>> {
    use anyhow::Context;

    let content = match std::fs::read_to_string(plist_path) {
        Ok(content) => content,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).context("Failed to read LaunchAgent plist"),
    };
    Ok(parse_launch_agent_daemon_path(&content).map(std::path::PathBuf::from))
}

#[cfg(target_os = "macos")]
pub(super) fn parse_launch_agent_daemon_path(plist: &str) -> Option<String> {
    let key_start = plist.find("<key>LOCALD_DAEMON_PATH</key>")?;
    let after_key = &plist[key_start..];
    let string_start = after_key.find("<string>")? + "<string>".len();
    let after_string = &after_key[string_start..];
    let string_end = after_string.find("</string>")?;
    let value = unescape_xml(&after_string[..string_end]);
    let value = value.trim();
    if value.is_empty() {
        None
    } else {
        Some(value.to_string())
    }
}

#[cfg(target_os = "macos")]
fn unescape_xml(value: &str) -> String {
    let mut unescaped = String::with_capacity(value.len());
    let mut rest = value;

    while let Some(amp_index) = rest.find('&') {
        unescaped.push_str(&rest[..amp_index]);
        rest = &rest[amp_index..];

        if let Some(stripped) = rest.strip_prefix("&amp;") {
            unescaped.push('&');
            rest = stripped;
        } else if let Some(stripped) = rest.strip_prefix("&lt;") {
            unescaped.push('<');
            rest = stripped;
        } else if let Some(stripped) = rest.strip_prefix("&gt;") {
            unescaped.push('>');
            rest = stripped;
        } else if let Some(stripped) = rest.strip_prefix("&quot;") {
            unescaped.push('"');
            rest = stripped;
        } else if let Some(stripped) = rest.strip_prefix("&apos;") {
            unescaped.push('\'');
            rest = stripped;
        } else {
            unescaped.push('&');
            rest = &rest['&'.len_utf8()..];
        }
    }

    unescaped.push_str(rest);
    unescaped
}
