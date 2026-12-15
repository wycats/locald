//! Allow-listed CLI-shaped MCP stdio server (`locald mcp`).
//!
//! Designed for coding-agent hosts whose default shell sandbox (such as
//! Codex's macOS Seatbelt profile) blocks `/tmp/locald.sock`. Exposes two
//! narrow tools so hosts can enforce separate read-only vs. lifecycle-action
//! approval policies:
//!
//! - `locald_read` (`readOnlyHint: true`): passive observation & offline
//!   authoring (`status`, `logs`, `capabilities`, `config schema`,
//!   `config check`, `help`). Always enforces `--no-start` and bounded log
//!   snapshots (default 100 lines, capped at 500).
//! - `locald_action` (`readOnlyHint: false`): everyday project lifecycle
//!   (`up`, `restart`, `stop`) with an explicit `project_path` so a long-lived
//!   stdio server never guesses CWD across git worktrees.
//!
//! Arguments are parsed in non-exiting Clap mode, allow-listed, normalized to
//! `--json`, and dispatched directly to the `locald` executable without a
//! shell. Protocol frames are newline-delimited JSON-RPC 2.0 on stdout; all
//! diagnostics stay on stderr.

use anyhow::Context;
use clap::{Parser, Subcommand};
use serde::Deserialize;
use serde_json::{Value, json};
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::error::CliResult;

const PROTOCOL_VERSION: &str = "2024-11-05";
const SERVER_NAME: &str = "locald";
const DEFAULT_LOG_LINES: usize = 100;
const MAX_LOG_LINES: usize = 500;
const MAX_OUTPUT_BYTES: usize = 256 * 1024;
const MAX_ARGV_LEN: usize = 16;

#[derive(Debug, Parser)]
#[command(
    name = "locald",
    no_binary_name = true,
    disable_help_flag = true,
    disable_help_subcommand = true
)]
struct ReadCommand {
    #[command(subcommand)]
    verb: ReadVerb,
}

#[derive(Debug, Subcommand)]
enum ReadVerb {
    /// Observe project availability and service URLs passively (--no-start)
    Status,
    /// Read bounded recent log lines passively (--no-start)
    Logs {
        /// Optional service name
        service: Option<String>,
        /// Maximum number of recent lines to return (default 100, max 500)
        #[arg(long, short = 'n')]
        lines: Option<usize>,
    },
    /// Report compiled build channel, feature capabilities, and schema digest
    Capabilities,
    /// Offline configuration inspection
    Config {
        #[command(subcommand)]
        sub: ReadConfigVerb,
    },
    /// Show supported MCP verbs and usage
    Help {
        /// Optional verb name
        topic: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
enum ReadConfigVerb {
    /// Print channel-accurate JSON Schema for locald.toml
    Schema,
    /// Validate project configuration offline
    Check,
}

#[derive(Debug, Parser)]
#[command(
    name = "locald",
    no_binary_name = true,
    disable_help_flag = true,
    disable_help_subcommand = true
)]
struct ActionCommand {
    #[command(subcommand)]
    verb: ActionVerb,
}

#[derive(Debug, Subcommand)]
enum ActionVerb {
    /// Ensure the project is ready and return its semantic HTTPS URLs
    Up,
    /// Restart the project or a single named service
    Restart {
        /// Optional service name (omit to restart the whole project)
        name: Option<String>,
    },
    /// Pause the project or stop a single named service
    Stop {
        /// Optional service name (omit to pause the whole project)
        name: Option<String>,
    },
}

#[derive(Debug, Deserialize)]
struct JsonRpcRequest {
    #[allow(dead_code)]
    jsonrpc: Option<String>,
    #[serde(default)]
    id: Option<Value>,
    method: String,
    #[serde(default)]
    params: Value,
}

#[derive(Debug, Deserialize)]
struct ToolCallInput {
    argv: Vec<String>,
    #[serde(default)]
    project_path: Option<String>,
}

/// Normalized, allow-listed invocation ready to execute against `locald`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NormalizedInvocation {
    pub args: Vec<String>,
    pub cwd: Option<PathBuf>,
}

/// Parse and admit a `locald_read` call, returning either a static help string
/// or a normalized CLI invocation.
pub fn admit_read_call(
    argv: &[String],
    project_path: Option<&str>,
) -> std::result::Result<ReadDispatch, String> {
    validate_argv_bounds(argv)?;
    let parsed = ReadCommand::try_parse_from(argv).map_err(|err| {
        format!(
            "unsupported or invalid locald_read arguments: {err}\nAllowed verbs: status, logs [service] [--lines N], capabilities, config schema, config check, help"
        )
    })?;

    match parsed.verb {
        ReadVerb::Help { topic } => Ok(ReadDispatch::Help(render_help(topic.as_deref()))),
        ReadVerb::Capabilities => Ok(ReadDispatch::Exec(NormalizedInvocation {
            args: vec!["capabilities".to_owned(), "--json".to_owned()],
            cwd: None,
        })),
        ReadVerb::Config {
            sub: ReadConfigVerb::Schema,
        } => Ok(ReadDispatch::Exec(NormalizedInvocation {
            args: vec!["config".to_owned(), "schema".to_owned()],
            cwd: None,
        })),
        ReadVerb::Config {
            sub: ReadConfigVerb::Check,
        } => {
            let root = require_existing_dir(project_path, "config check")?;
            Ok(ReadDispatch::Exec(NormalizedInvocation {
                args: vec![
                    "config".to_owned(),
                    "check".to_owned(),
                    root.to_string_lossy().into_owned(),
                    "--json".to_owned(),
                ],
                cwd: Some(root),
            }))
        }
        ReadVerb::Status => {
            let root = require_existing_dir(project_path, "status")?;
            Ok(ReadDispatch::Exec(NormalizedInvocation {
                args: vec![
                    "status".to_owned(),
                    root.to_string_lossy().into_owned(),
                    "--no-start".to_owned(),
                    "--json".to_owned(),
                ],
                cwd: Some(root),
            }))
        }
        ReadVerb::Logs { service, lines } => {
            let root = require_existing_dir(project_path, "logs")?;
            let clamped = lines.unwrap_or(DEFAULT_LOG_LINES).clamp(1, MAX_LOG_LINES);
            let mut cmd_args = vec![
                "logs".to_owned(),
                "--no-start".to_owned(),
                "--json".to_owned(),
                "--lines".to_owned(),
                clamped.to_string(),
            ];
            if let Some(svc) = service {
                cmd_args.push("--".to_owned());
                cmd_args.push(svc);
            }
            Ok(ReadDispatch::Exec(NormalizedInvocation {
                args: cmd_args,
                cwd: Some(root),
            }))
        }
    }
}

/// Parse and admit a `locald_action` call.
pub fn admit_action_call(
    argv: &[String],
    project_path: Option<&str>,
) -> std::result::Result<NormalizedInvocation, String> {
    validate_argv_bounds(argv)?;
    let parsed = ActionCommand::try_parse_from(argv).map_err(|err| {
        format!(
            "unsupported or invalid locald_action arguments: {err}\nAllowed verbs: up, restart [service], stop [service]"
        )
    })?;
    let root = require_existing_dir(project_path, "locald_action")?;

    let cmd_args = match parsed.verb {
        ActionVerb::Up => vec![
            "up".to_owned(),
            root.to_string_lossy().into_owned(),
            "--json".to_owned(),
        ],
        ActionVerb::Restart { name } => {
            let mut out = vec!["restart".to_owned(), "--json".to_owned()];
            if let Some(svc) = name {
                out.push("--".to_owned());
                out.push(svc);
            }
            out
        }
        ActionVerb::Stop { name } => {
            let mut out = vec!["stop".to_owned(), "--json".to_owned()];
            if let Some(svc) = name {
                out.push("--".to_owned());
                out.push(svc);
            }
            out
        }
    };

    Ok(NormalizedInvocation {
        args: cmd_args,
        cwd: Some(root),
    })
}

#[derive(Debug, PartialEq, Eq)]
pub enum ReadDispatch {
    Help(String),
    Exec(NormalizedInvocation),
}

fn validate_argv_bounds(argv: &[String]) -> std::result::Result<(), String> {
    if argv.is_empty() {
        return Err("argv must be a non-empty array of CLI tokens (e.g. [\"status\"])".to_owned());
    }
    if argv.len() > MAX_ARGV_LEN {
        return Err(format!(
            "argv has {} tokens; maximum allowed is {MAX_ARGV_LEN}",
            argv.len()
        ));
    }
    Ok(())
}

fn require_existing_dir(
    project_path: Option<&str>,
    verb: &str,
) -> std::result::Result<PathBuf, String> {
    let raw = project_path
        .filter(|p| !p.trim().is_empty())
        .ok_or_else(|| {
            format!("`project_path` (absolute path to the checkout) is required for `{verb}`")
        })?;
    let path = PathBuf::from(raw);
    if !path.is_absolute() {
        return Err(format!(
            "`project_path` must be an absolute path, got `{raw}`"
        ));
    }
    if !path.is_dir() {
        return Err(format!(
            "`project_path` does not exist or is not a directory: `{raw}`"
        ));
    }
    Ok(path)
}

fn render_help(topic: Option<&str>) -> String {
    match topic {
        Some("status") => {
            "status (via locald_read): Observe project availability and service URLs passively (--no-start --json). Requires project_path.".to_owned()
        }
        Some("logs") => {
            "logs [service] [--lines N] (via locald_read): Read bounded recent log lines passively (default 100, max 500, --no-start --json). Requires project_path.".to_owned()
        }
        Some("config") => {
            "config schema | config check (via locald_read): Print channel-accurate JSON Schema or validate locald.toml offline.".to_owned()
        }
        Some("up" | "restart" | "stop") => {
            "up | restart [service] | stop [service] (via locald_action): Everyday project lifecycle actions. Requires project_path.".to_owned()
        }
        _ => concat!(
            "locald MCP tools:\n",
            "- locald_read (read-only): argv = [\"status\"] | [\"logs\", \"--lines\", \"100\", \"web\"] | [\"capabilities\"] | [\"config\", \"schema\"] | [\"config\", \"check\"] | [\"help\"]\n",
            "- locald_action (lifecycle): argv = [\"up\"] | [\"restart\", \"web\"] | [\"stop\"] (requires absolute project_path)"
        )
        .to_owned(),
    }
}

fn tool_definitions() -> Value {
    json!({
        "tools": [
            {
                "name": "locald_read",
                "description": "Read-only locald inspection and offline config authoring. Supported argv: [\"status\"], [\"logs\", \"--lines\", \"100\", \"<service>\"], [\"capabilities\"], [\"config\", \"schema\"], [\"config\", \"check\"], [\"help\"]. Pass absolute `project_path` for project-scoped commands.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "argv": {
                            "type": "array",
                            "items": { "type": "string" },
                            "minItems": 1,
                            "description": "CLI tokens excluding `locald`, e.g. [\"status\"] or [\"logs\", \"--lines\", \"80\", \"web\"]."
                        },
                        "project_path": {
                            "type": "string",
                            "description": "Absolute path to the checkout directory (required for status, logs, config check)."
                        }
                    },
                    "required": ["argv"],
                    "additionalProperties": false
                },
                "annotations": {
                    "readOnlyHint": true,
                    "destructiveHint": false,
                    "idempotentHint": true,
                    "openWorldHint": false
                }
            },
            {
                "name": "locald_action",
                "description": "Everyday locald project lifecycle actions. Supported argv: [\"up\"], [\"restart\"], [\"restart\", \"<service>\"], [\"stop\"], [\"stop\", \"<service>\"]. Always requires absolute `project_path`.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "argv": {
                            "type": "array",
                            "items": { "type": "string" },
                            "minItems": 1,
                            "description": "CLI tokens excluding `locald`, e.g. [\"up\"] or [\"restart\", \"web\"]."
                        },
                        "project_path": {
                            "type": "string",
                            "description": "Absolute path to the checkout directory."
                        }
                    },
                    "required": ["argv", "project_path"],
                    "additionalProperties": false
                },
                "annotations": {
                    "readOnlyHint": false,
                    "destructiveHint": false,
                    "idempotentHint": true,
                    "openWorldHint": false
                }
            }
        ]
    })
}

fn execute_invocation(exe: &Path, inv: &NormalizedInvocation) -> (String, bool) {
    let mut cmd = Command::new(exe);
    cmd.args(&inv.args);
    if let Some(cwd) = &inv.cwd {
        cmd.current_dir(cwd);
    }

    match cmd.output() {
        Ok(output) => {
            let stdout = truncate_utf8(&output.stdout, MAX_OUTPUT_BYTES);
            let stderr = truncate_utf8(&output.stderr, MAX_OUTPUT_BYTES);
            let is_error = !output.status.success();
            let text = if !stdout.trim().is_empty() {
                stdout
            } else if !stderr.trim().is_empty() {
                stderr
            } else if is_error {
                format!("locald exited with status {}", output.status)
            } else {
                "{}".to_owned()
            };
            (text, is_error)
        }
        Err(err) => (format!("failed to execute {}: {err}", exe.display()), true),
    }
}

fn truncate_utf8(bytes: &[u8], max_bytes: usize) -> String {
    if bytes.len() <= max_bytes {
        return String::from_utf8_lossy(bytes).into_owned();
    }
    let slice = &bytes[..max_bytes];
    let mut text = String::from_utf8_lossy(slice).into_owned();
    text.push_str("\n...[output truncated]");
    text
}

fn handle_jsonrpc_message(exe: &Path, request: JsonRpcRequest) -> Option<Value> {
    let id = request.id?;
    let response = match request.method.as_str() {
        "initialize" => json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": {
                    "tools": {}
                },
                "serverInfo": {
                    "name": SERVER_NAME,
                    "version": env!("LOCALD_BUILD_VERSION")
                }
            }
        }),
        "ping" => json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {}
        }),
        "tools/list" => json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": tool_definitions()
        }),
        "tools/call" => handle_tool_call(exe, id, request.params),
        other => json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {
                "code": -32601,
                "message": format!("method not found: {other}")
            }
        }),
    };
    Some(response)
}

fn handle_tool_call(exe: &Path, id: Value, params: Value) -> Value {
    let Some(name) = params.get("name").and_then(Value::as_str) else {
        return json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": -32602, "message": "missing tool name" }
        });
    };
    let raw_args = params
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));
    let input: ToolCallInput = match serde_json::from_value(raw_args) {
        Ok(parsed) => parsed,
        Err(err) => {
            return tool_text_result(id, format!("invalid tool arguments: {err}"), true);
        }
    };

    match name {
        "locald_read" => match admit_read_call(&input.argv, input.project_path.as_deref()) {
            Ok(ReadDispatch::Help(text)) => tool_text_result(id, text, false),
            Ok(ReadDispatch::Exec(inv)) => {
                let (text, is_error) = execute_invocation(exe, &inv);
                tool_text_result(id, text, is_error)
            }
            Err(reason) => tool_text_result(id, reason, true),
        },
        "locald_action" => match admit_action_call(&input.argv, input.project_path.as_deref()) {
            Ok(inv) => {
                let (text, is_error) = execute_invocation(exe, &inv);
                tool_text_result(id, text, is_error)
            }
            Err(reason) => tool_text_result(id, reason, true),
        },
        unknown => json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": -32602, "message": format!("unknown tool: {unknown}") }
        }),
    }
}

fn tool_text_result(id: Value, text: String, is_error: bool) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": {
            "content": [{ "type": "text", "text": text }],
            "isError": is_error
        }
    })
}

/// Run the stdio JSON-RPC 2.0 MCP server until stdin closes.
pub fn run_stdio() -> CliResult<()> {
    let exe = std::env::current_exe().context("failed to resolve locald executable path")?;
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    let mut out = stdout.lock();

    for line in stdin.lock().lines() {
        let line = line.context("failed to read MCP request from stdin")?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let response = match serde_json::from_str::<JsonRpcRequest>(trimmed) {
            Ok(req) => handle_jsonrpc_message(&exe, req),
            Err(err) => Some(json!({
                "jsonrpc": "2.0",
                "id": Value::Null,
                "error": {
                    "code": -32700,
                    "message": format!("parse error: {err}")
                }
            })),
        };
        if let Some(resp) = response {
            writeln!(out, "{}", serde_json::to_string(&resp)?)?;
            out.flush()?;
        }
    }
    Ok(())
}

/// Convenience helper for `Result` callers in tests.
#[cfg(test)]
fn dispatch_for_test(exe: &Path, raw: &str) -> anyhow::Result<Option<Value>> {
    let req: JsonRpcRequest = serde_json::from_str(raw)?;
    Ok(handle_jsonrpc_message(exe, req))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn admit_read_allows_passive_verbs_and_rejects_mutations_or_privileged_commands() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().to_string_lossy().to_string();

        // Offline commands work without project_path.
        assert_eq!(
            admit_read_call(&["capabilities".to_owned()], None).expect("capabilities"),
            ReadDispatch::Exec(NormalizedInvocation {
                args: vec!["capabilities".to_owned(), "--json".to_owned()],
                cwd: None,
            })
        );
        assert_eq!(
            admit_read_call(&["config".to_owned(), "schema".to_owned()], None)
                .expect("config schema"),
            ReadDispatch::Exec(NormalizedInvocation {
                args: vec!["config".to_owned(), "schema".to_owned()],
                cwd: None,
            })
        );

        // Status forces --no-start --json and requires project_path.
        assert!(admit_read_call(&["status".to_owned()], None).is_err());
        let status = admit_read_call(&["status".to_owned()], Some(&root)).expect("status");
        assert_eq!(
            status,
            ReadDispatch::Exec(NormalizedInvocation {
                args: vec![
                    "status".to_owned(),
                    root.clone(),
                    "--no-start".to_owned(),
                    "--json".to_owned(),
                ],
                cwd: Some(tmp.path().to_path_buf()),
            })
        );

        // Logs clamps line limit and rejects --follow.
        let logs = admit_read_call(
            &[
                "logs".to_owned(),
                "web".to_owned(),
                "--lines".to_owned(),
                "9999".to_owned(),
            ],
            Some(&root),
        )
        .expect("logs");
        assert_eq!(
            logs,
            ReadDispatch::Exec(NormalizedInvocation {
                args: vec![
                    "logs".to_owned(),
                    "--no-start".to_owned(),
                    "--json".to_owned(),
                    "--lines".to_owned(),
                    MAX_LOG_LINES.to_string(),
                    "--".to_owned(),
                    "web".to_owned(),
                ],
                cwd: Some(tmp.path().to_path_buf()),
            })
        );
        assert!(
            admit_read_call(&["logs".to_owned(), "--follow".to_owned()], Some(&root)).is_err(),
            "follow must be rejected in MCP"
        );

        // Mutations and privileged verbs must be rejected by locald_read.
        for forbidden in [
            vec!["up"],
            vec!["stop"],
            vec!["restart"],
            vec!["admin", "setup"],
            vec!["server", "shutdown"],
            vec!["try", "echo hi"],
            vec!["run", "web", "sh"],
            vec!["--sandbox", "foo", "status"],
        ] {
            let argv: Vec<String> = forbidden.into_iter().map(str::to_owned).collect();
            assert!(
                admit_read_call(&argv, Some(&root)).is_err(),
                "locald_read must reject {argv:?}"
            );
        }
    }

    #[test]
    fn admit_action_requires_project_path_and_blocks_non_everyday_verbs() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().to_string_lossy().to_string();

        assert!(admit_action_call(&["up".to_owned()], None).is_err());
        let up = admit_action_call(&["up".to_owned()], Some(&root)).expect("up");
        assert_eq!(up.args, vec!["up", &root, "--json"]);

        let restart = admit_action_call(&["restart".to_owned(), "web".to_owned()], Some(&root))
            .expect("restart web");
        assert_eq!(restart.args, vec!["restart", "--json", "--", "web"]);

        for forbidden in [
            vec!["admin", "setup"],
            vec!["server", "restart"],
            vec!["try", "npm start"],
            vec!["run", "web", "id"],
            vec!["selfupgrade"],
            vec!["ai", "install"],
        ] {
            let argv: Vec<String> = forbidden.into_iter().map(str::to_owned).collect();
            assert!(
                admit_action_call(&argv, Some(&root)).is_err(),
                "locald_action must reject {argv:?}"
            );
        }
    }

    #[test]
    fn jsonrpc_initialize_and_tools_list_advertise_split_read_and_action_tools() {
        let fake_exe = Path::new("/nonexistent/locald");
        let init = dispatch_for_test(
            fake_exe,
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#,
        )
        .expect("dispatch init")
        .expect("init response");
        assert_eq!(init["result"]["serverInfo"]["name"], "locald");

        let list = dispatch_for_test(
            fake_exe,
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}"#,
        )
        .expect("dispatch list")
        .expect("list response");
        let tools = list["result"]["tools"].as_array().expect("tools array");
        assert_eq!(tools.len(), 2);
        assert_eq!(tools[0]["name"], "locald_read");
        assert_eq!(tools[0]["annotations"]["readOnlyHint"], true);
        assert_eq!(tools[1]["name"], "locald_action");
        assert_eq!(tools[1]["annotations"]["readOnlyHint"], false);
    }
}
