use crate::cli::TrayCommands;
use crate::error::{CliError, CliResult};

#[cfg(target_os = "macos")]
pub(super) fn handle_tray(command: &TrayCommands) -> CliResult<()> {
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
                    crate::macos::AGENT_BUNDLE_BYTES,
                    None,
                ) {
                    eprintln!(
                        "{} Agent bundle outdated ({reason}), updating...",
                        crate::style::WARN
                    );
                    // Stop the running agent before swapping the bundle.
                    crate::macos::launchctl::stop_agent_best_effort();
                    crate::macos::install_agent_bundle_for_current_user(
                        crate::macos::AGENT_BUNDLE_BYTES,
                    )?;
                }
            }

            crate::macos::launchctl::run_agent_action("start")?;
        }
        TrayCommands::Stop => {
            crate::macos::launchctl::run_agent_action("stop")?;
        }
        TrayCommands::Status => {
            let plist_path = launch_agent_plist_path()?;
            let pinned_daemon_path = read_launch_agent_daemon_path(&plist_path)?;
            let output = crate::macos::launchctl::list_agent_output()?;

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

            crate::macos::launchctl::run_agent_action("stop")?;
            crate::macos::launchctl::run_agent_action("start")?;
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

    let home = dirs::home_dir().context("Could not determine home directory")?;
    Ok(crate::macos::paths::launch_agent_plist_path(&home))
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
