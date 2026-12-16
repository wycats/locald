use anyhow::Result;
use std::sync::OnceLock;
use xshell::Shell;

// --- Documentation Verification ---

#[derive(serde::Deserialize)]
struct Manifest {
    root: CommandNode,
}

#[derive(serde::Deserialize, Clone)]
struct CommandNode {
    name: String,
    #[serde(default)]
    aliases: Vec<String>,
    #[serde(default)]
    args: Vec<ArgNode>,
    #[serde(default)]
    subcommands: Vec<CommandNode>,
}

#[derive(serde::Deserialize, Clone)]
struct ArgNode {
    long: Option<String>,
    short: Option<String>,
    #[serde(default)]
    aliases: Vec<String>,
    #[serde(default)]
    global: bool,
    #[serde(default)]
    positional: bool,
}

pub fn verify_docs(sh: &Shell) -> Result<()> {
    println!("Checking documentation...");

    // Check active RFCs
    let rfc_dir = sh.current_dir().join("docs/rfcs");
    let active_rfcs = count_active_rfcs(&rfc_dir)?;

    if active_rfcs == 0 {
        println!("Note: No active RFCs (Stage 2: Available) found.");
        println!("If you are implementing a feature, ensure you have an RFC in Stage 2.");
    } else {
        println!("Found {} active RFC(s).", active_rfcs);
    }

    // Check plan-outline.md
    if !sh.path_exists("docs/agent-context/plan-outline.md") {
        println!("Warning: docs/agent-context/plan-outline.md not found.");
    }

    verify_docs_screenshots(sh)?;
    verify_docs_sidebar(sh)?;
    verify_docs_toml(sh)?;
    verify_docs_cli(sh)?;

    println!("Documentation checks passed.");
    Ok(())
}

fn count_active_rfcs(rfc_dir: &std::path::Path) -> Result<usize> {
    let mut active_rfcs = 0;
    for dir in [rfc_dir.to_path_buf(), rfc_dir.join("stage-2")] {
        if !dir.exists() {
            continue;
        }
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            if path.is_file()
                && path.extension().is_some_and(|ext| ext == "md")
                && !matches!(
                    path.file_name().and_then(|n| n.to_str()),
                    Some("README.md" | "INDEX.md" | "0000-template.md")
                )
            {
                let content = std::fs::read_to_string(&path)?;
                if is_active_rfc(&content) {
                    active_rfcs += 1;
                }
            }
        }
    }
    Ok(active_rfcs)
}

fn is_active_rfc(content: &str) -> bool {
    let mut lines = content.lines();
    let Some(first) = lines.next() else {
        return false;
    };

    if first.trim() == "---" {
        for line in lines {
            let trimmed = line.trim();
            if trimmed == "---" {
                return false;
            }
            if is_active_stage_line(trimmed) {
                return true;
            }
        }
        return false;
    }

    // Legacy files without YAML frontmatter delimiters used a bare `stage: 2` line.
    is_active_stage_line(first.trim()) || lines.any(|l| l.trim().starts_with("stage: 2"))
}

fn is_active_stage_line(trimmed: &str) -> bool {
    trimmed.starts_with("stage: 2")
        || matches!(
            trimmed,
            "stage: proposal" | "stage: accepted" | "stage: available"
        )
}

fn verify_docs_screenshots(sh: &Shell) -> Result<()> {
    println!("Checking screenshots...");
    let docs_root = sh.current_dir().join("locald-docs/src/content/docs");
    let screenshots_root = sh.current_dir().join("locald-docs/public/screenshots");

    if !docs_root.exists() || !screenshots_root.exists() {
        println!("Skipping screenshot check (dirs not found)");
        return Ok(());
    }

    let mut referenced = std::collections::HashSet::new();
    let re = regex::Regex::new(r"/(screenshots/[^\s)\]\x22']+\.png)")?;

    for entry in walkdir::WalkDir::new(&docs_root) {
        let entry = entry?;
        if !entry.file_type().is_file() {
            continue;
        }
        let path = entry.path();
        if let Some(ext) = path.extension() {
            if ext == "md" || ext == "mdx" {
                let content = std::fs::read_to_string(path)?;
                for cap in re.captures_iter(&content) {
                    referenced.insert(cap[1].to_string());
                }
            }
        }
    }

    let mut missing = Vec::new();
    for rel in &referenced {
        let file_name = rel.strip_prefix("screenshots/").unwrap_or(rel);
        let path = screenshots_root.join(file_name);
        if !path.exists() {
            missing.push(rel.clone());
        }
    }

    if !missing.is_empty() {
        println!("Missing screenshots:");
        for m in missing {
            println!("  - {}", m);
        }
        return Err(anyhow::anyhow!("Missing screenshots found"));
    }

    // Check for unused
    let mut unused = Vec::new();
    for entry in walkdir::WalkDir::new(&screenshots_root) {
        let entry = entry?;
        if !entry.file_type().is_file() {
            continue;
        }
        let file_name = entry.file_name().to_string_lossy();
        let rel = format!("screenshots/{}", file_name);
        if !referenced.contains(&rel) {
            unused.push(rel);
        }
    }

    if !unused.is_empty() {
        println!("Unused screenshots (warning):");
        for u in unused {
            println!("  - {}", u);
        }
    }

    Ok(())
}

fn verify_docs_sidebar(sh: &Shell) -> Result<()> {
    println!("Checking sidebar links...");
    let config_path = sh.current_dir().join("locald-docs/astro.config.mjs");
    if !config_path.exists() {
        println!("Skipping sidebar check (config not found)");
        return Ok(());
    }

    let content = std::fs::read_to_string(&config_path)?;
    let re = regex::Regex::new(r"\blink\s*:\s*['\x22]([^'\x22]+)['\x22]")?;

    let mut seen = std::collections::HashMap::new();
    let mut dups = std::collections::HashMap::new();

    for cap in re.captures_iter(&content) {
        let link = &cap[1];
        let normalized = if link == "/" {
            "/".to_string()
        } else {
            let l = if !link.starts_with('/') {
                format!("/{}", link)
            } else {
                link.to_string()
            };
            if l.ends_with('/') {
                l
            } else {
                format!("{}/", l)
            }
        };

        if let Some(count) = seen.get_mut(&normalized) {
            *count += 1;
            dups.insert(normalized.clone(), *count);
        } else {
            seen.insert(normalized, 1);
        }
    }

    if !dups.is_empty() {
        println!("Duplicate sidebar links detected:");
        for (link, count) in dups {
            println!("  - {} (occurrences: {})", link, count);
        }
        return Err(anyhow::anyhow!("Duplicate sidebar links found"));
    }

    Ok(())
}

fn verify_docs_toml(sh: &Shell) -> Result<()> {
    println!("Checking documentation TOML blocks...");
    let docs_root = sh.current_dir().join("locald-docs/src/content/docs");
    if !docs_root.exists() {
        println!("Skipping TOML block check (docs dir not found)");
        return Ok(());
    }

    let checked = validate_docs_toml_tree(&docs_root)?;
    println!("Checked {} TOML block(s).", checked);
    Ok(())
}

#[derive(Debug)]
struct TomlBlock {
    start_line: usize,
    content: String,
    requires_full_config: bool,
}

fn validate_docs_toml_tree(docs_root: &std::path::Path) -> Result<usize> {
    let mut errors = Vec::new();
    let mut total_blocks = 0usize;

    for entry in walkdir::WalkDir::new(docs_root) {
        let entry = entry?;
        if !entry.file_type().is_file() {
            continue;
        }
        let path = entry.path();
        if path.to_string_lossy().contains("/internals/rfcs") {
            continue;
        }
        if !matches!(
            path.extension().and_then(|ext| ext.to_str()),
            Some("md" | "mdx")
        ) {
            continue;
        }

        let contents = std::fs::read_to_string(path)?;
        for block in extract_toml_blocks(&contents) {
            total_blocks += 1;
            let toml_str = block.content.trim();
            if toml_str.is_empty() {
                continue;
            }

            if let Err(err) = toml::from_str::<toml::Value>(toml_str) {
                errors.push(format!(
                    "{}:{}: TOML parse failed: {err}\n{toml_str}",
                    path.display(),
                    block.start_line
                ));
                continue;
            }

            if block.requires_full_config {
                if let Err(err) = toml::from_str::<locald_core::config::LocaldConfig>(toml_str) {
                    errors.push(format!(
                        "{}:{}: LocaldConfig parse failed: {err}\n{toml_str}",
                        path.display(),
                        block.start_line
                    ));
                }
            }
        }
    }

    if total_blocks == 0 {
        errors.push(format!(
            "No TOML blocks found under {}",
            docs_root.display()
        ));
    }

    if !errors.is_empty() {
        anyhow::bail!(
            "Documentation TOML validation failed:\n{}",
            errors.join("\n\n")
        );
    }

    Ok(total_blocks)
}

fn extract_toml_blocks(contents: &str) -> Vec<TomlBlock> {
    let mut blocks = Vec::new();
    let mut in_toml = false;
    let mut start_line = 0usize;
    let mut buffer = Vec::new();

    for (index, line) in contents.lines().enumerate() {
        let trimmed = line.trim_start();

        if !in_toml && trimmed.starts_with("```toml") {
            in_toml = true;
            start_line = index + 1;
            buffer.clear();
            continue;
        }

        if in_toml && trimmed.starts_with("```") {
            let content = buffer.join("\n");
            let requires_full_config =
                content.contains("[project]") || content.contains("project =");
            blocks.push(TomlBlock {
                start_line,
                content,
                requires_full_config,
            });
            in_toml = false;
            buffer.clear();
            continue;
        }

        if in_toml {
            buffer.push(line.to_string());
        }
    }

    blocks
}

fn verify_docs_cli(sh: &Shell) -> Result<()> {
    println!("Checking CLI surface docs...");
    let manifest_path = sh.current_dir().join("docs/surface/cli-manifest.json");
    if !manifest_path.exists() {
        println!("Skipping CLI check (manifest not found)");
        return Ok(());
    }

    let manifest: Manifest = serde_json::from_str(&std::fs::read_to_string(&manifest_path)?)?;
    let root = manifest.root;

    // Build global index
    let mut global_long = std::collections::HashSet::new();
    let mut global_short = std::collections::HashSet::new();
    for arg in &root.args {
        if arg.global && !arg.positional {
            if let Some(l) = &arg.long {
                global_long.insert(l.clone());
            }
            if let Some(s) = &arg.short {
                global_short.insert(s.clone());
            }
            for a in &arg.aliases {
                global_long.insert(a.clone());
            }
        }
    }

    let docs_root = sh.current_dir().join("locald-docs/src/content/docs");
    let readme = sh.current_dir().join("README.md");

    let mut files = Vec::new();
    if readme.exists() {
        files.push(readme);
    }
    if docs_root.exists() {
        for entry in walkdir::WalkDir::new(&docs_root) {
            let entry = entry?;
            if entry.file_type().is_file() {
                let path = entry.path();
                if let Some(ext) = path.extension() {
                    if ext == "md" || ext == "mdx" {
                        files.push(path.to_path_buf());
                    }
                }
            }
        }
    }

    let mut errors = Vec::new();

    for file_path in files {
        let content = std::fs::read_to_string(&file_path)?;
        let invocations = extract_locald_invocations(&content);

        for inv in invocations {
            if let Err(e) = validate_invocation(&root, &global_long, &global_short, &inv.tokens) {
                errors.push(format!(
                    "{}:{}: {} (Snippet: {})",
                    file_path.display(),
                    inv.line,
                    e,
                    inv.tokens.join(" ")
                ));
            }
        }
    }

    if !errors.is_empty() {
        println!("CLI surface docs lint failed:");
        for e in errors {
            println!("- {}", e);
        }
        return Err(anyhow::anyhow!("CLI surface docs lint failed"));
    }

    Ok(())
}

struct Invocation {
    line: usize,
    tokens: Vec<String>,
}

fn extract_locald_invocations(content: &str) -> Vec<Invocation> {
    let mut invocations = Vec::new();
    let mut in_fence = false;
    let mut fence_lang = String::new();

    static ENV_ASSIGNMENT_RE: OnceLock<regex::Regex> = OnceLock::new();
    let env_assignment_re =
        ENV_ASSIGNMENT_RE.get_or_init(|| regex::Regex::new(r"^[A-Za-z_][A-Za-z0-9_]*=").unwrap());

    for (i, line) in content.lines().enumerate() {
        let line_trim = line.trim();
        if line_trim.starts_with("```") {
            if !in_fence {
                in_fence = true;
                fence_lang = line_trim.trim_start_matches("```").trim().to_lowercase();
            } else {
                in_fence = false;
                fence_lang.clear();
            }
            continue;
        }

        if !in_fence {
            continue;
        }

        if !fence_lang.is_empty()
            && !["bash", "sh", "shell", "zsh", "console", "terminal", ""]
                .contains(&fence_lang.as_str())
        {
            continue;
        }

        let cleaned = strip_comment(&strip_prompt(line)).trim().to_string();
        if cleaned.is_empty() {
            continue;
        }

        let mut tokens = shlex(&cleaned);
        if tokens.is_empty() {
            continue;
        }

        // Skip env vars
        while !tokens.is_empty() && tokens[0].contains('=') && !tokens[0].starts_with('-') {
            if env_assignment_re.is_match(&tokens[0]) {
                tokens.remove(0);
            } else {
                break;
            }
        }

        if tokens.is_empty() {
            continue;
        }
        if tokens[0] == "sudo" {
            tokens.remove(0);
        }
        if tokens.is_empty() {
            continue;
        }

        if tokens[0] != "locald" {
            continue;
        }

        invocations.push(Invocation {
            line: i + 1,
            tokens,
        });
    }
    invocations
}

fn validate_invocation(
    root: &CommandNode,
    global_long: &std::collections::HashSet<String>,
    global_short: &std::collections::HashSet<String>,
    tokens: &[String],
) -> Result<()> {
    let mut tokens = tokens.to_vec();
    tokens.remove(0); // consume locald

    let mut current = root;

    // Greedy descent
    while !tokens.is_empty() {
        let next = &tokens[0];
        if next.starts_with('-') {
            break;
        } // Flag

        // Find subcommand
        let mut found = None;
        for sub in &current.subcommands {
            if sub.name == *next || sub.aliases.contains(next) {
                found = Some(sub);
                break;
            }
        }

        if let Some(sub) = found {
            current = sub;
            tokens.remove(0);
        } else {
            break; // Positional or unknown
        }
    }

    // Validate flags
    for token in tokens {
        if token == "--" {
            break;
        }
        if !token.starts_with('-') {
            break;
        } // Stop at first non-flag (positional or value)

        if token.starts_with("--") {
            let name = token.trim_start_matches("--").split('=').next().unwrap();
            if global_long.contains(name) {
                continue;
            }

            let mut found = false;
            for arg in &current.args {
                if let Some(l) = &arg.long {
                    if l == name {
                        found = true;
                        break;
                    }
                }
                for a in &arg.aliases {
                    if a == name {
                        found = true;
                        break;
                    }
                }
            }
            if !found {
                return Err(anyhow::anyhow!("Unknown flag: --{}", name));
            }
        } else {
            // Short flags
            let cluster = token.trim_start_matches('-');
            for ch in cluster.chars() {
                let s = ch.to_string();
                if global_short.contains(&s) {
                    continue;
                }

                let mut found = false;
                for arg in &current.args {
                    if let Some(sh) = &arg.short {
                        if sh == &s {
                            found = true;
                            break;
                        }
                    }
                }
                if !found {
                    return Err(anyhow::anyhow!("Unknown flag: -{}", ch));
                }
            }
        }
    }

    Ok(())
}

fn shlex(line: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut chars = line.chars().peekable();

    while let Some(ch) = chars.next() {
        if ch == '\\' && !in_single {
            if let Some(next) = chars.next() {
                cur.push(next);
            }
            continue;
        }
        if !in_double && ch == '\'' {
            in_single = !in_single;
            continue;
        }
        if !in_single && ch == '"' {
            in_double = !in_double;
            continue;
        }
        if !in_single && !in_double && ch.is_whitespace() {
            if !cur.is_empty() {
                tokens.push(cur);
                cur = String::new();
            }
            continue;
        }
        cur.push(ch);
    }
    if !cur.is_empty() {
        tokens.push(cur);
    }
    tokens
}

fn strip_prompt(line: &str) -> String {
    let line = line.trim_start();
    if let Some(stripped) = line.strip_prefix("$ ") {
        stripped.to_string()
    } else {
        line.to_string()
    }
}

fn strip_comment(line: &str) -> String {
    let mut in_single = false;
    let mut in_double = false;
    let mut chars = line.char_indices();

    while let Some((i, ch)) = chars.next() {
        if ch == '\\' {
            chars.next();
            continue;
        }
        if !in_double && ch == '\'' {
            in_single = !in_single;
        } else if !in_single && ch == '"' {
            in_double = !in_double;
        } else if !in_single && !in_double && ch == '#' {
            return line[..i].trim_end().to_string();
        }
    }
    line.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shlex_handles_quotes_and_escapes() {
        assert_eq!(
            shlex("locald run web echo 'hello world'"),
            vec![
                "locald".to_string(),
                "run".to_string(),
                "web".to_string(),
                "echo".to_string(),
                "hello world".to_string(),
            ]
        );

        assert_eq!(
            shlex("echo \\\"hi\\\""),
            vec!["echo".to_string(), "\"hi\"".to_string()]
        );
    }

    #[test]
    fn strip_comment_ignores_hash_inside_quotes() {
        assert_eq!(
            strip_comment("echo '#not-a-comment' # comment"),
            "echo '#not-a-comment'"
        );
        assert_eq!(
            strip_comment("echo \"#not-a-comment\" # comment"),
            "echo \"#not-a-comment\""
        );
    }

    #[test]
    fn strip_prompt_removes_dollar_prefix() {
        assert_eq!(strip_prompt("$ locald ping"), "locald ping");
        assert_eq!(strip_prompt("locald ping"), "locald ping");
    }

    #[test]
    fn count_active_rfcs_counts_flat_proposal_accepted_and_available() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let rfc_root = dir.path();

        std::fs::write(
            rfc_root.join("0001-accepted.md"),
            "---\nstage: accepted\n---\n",
        )?;
        std::fs::write(
            rfc_root.join("0002-proposal.md"),
            "---\nstage: proposal\n---\n",
        )?;
        std::fs::write(
            rfc_root.join("0003-available.md"),
            "---\nstage: available\n---\n",
        )?;

        assert_eq!(count_active_rfcs(rfc_root)?, 3);
        Ok(())
    }

    #[test]
    fn count_active_rfcs_ignores_frozen_and_non_rfc_files() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let rfc_root = dir.path();
        std::fs::create_dir_all(rfc_root.join("ideas"))?;

        std::fs::write(
            rfc_root.join("0001-recommended.md"),
            "---\nstage: recommended\n---\n",
        )?;
        std::fs::write(
            rfc_root.join("0002-withdrawn.md"),
            "---\nstage: withdrawn\n---\n",
        )?;
        std::fs::write(
            rfc_root.join("ideas/9999-idea.md"),
            "---\nstage: idea\n---\n",
        )?;
        std::fs::write(rfc_root.join("README.md"), "---\nstage: accepted\n---\n")?;
        std::fs::write(rfc_root.join("INDEX.md"), "---\nstage: accepted\n---\n")?;
        std::fs::write(
            rfc_root.join("0000-template.md"),
            "---\nstage: accepted\n---\n",
        )?;
        std::fs::write(
            rfc_root.join("0003-notes.txt"),
            "---\nstage: accepted\n---\n",
        )?;

        assert_eq!(count_active_rfcs(rfc_root)?, 0);
        Ok(())
    }

    #[test]
    fn count_active_rfcs_ignores_stage_lines_outside_frontmatter() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let rfc_root = dir.path();

        std::fs::write(
            rfc_root.join("0001-body-only.md"),
            "# RFC 1: Example\n\n```yaml\nstage: accepted\n```\n",
        )?;
        std::fs::write(
            rfc_root.join("0002-recommended-with-example.md"),
            "---\nstage: recommended\n---\n\n```yaml\nstage: accepted\n```\n",
        )?;
        std::fs::write(
            rfc_root.join("0003-frontmatter.md"),
            "---\nstage: accepted\n---\n\n# RFC\n",
        )?;

        assert_eq!(count_active_rfcs(rfc_root)?, 1);
        Ok(())
    }

    #[test]
    fn count_active_rfcs_checks_root_and_legacy_stage_2_dir() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let rfc_root = dir.path();
        std::fs::create_dir_all(rfc_root.join("stage-2"))?;
        std::fs::create_dir_all(rfc_root.join("stage-1"))?;

        std::fs::write(rfc_root.join("0001-root.md"), "---\nstage: accepted\n---\n")?;
        std::fs::write(rfc_root.join("stage-2/0002-active.md"), "stage: 2\n")?;
        std::fs::write(rfc_root.join("stage-1/0003-draft.md"), "stage: 2\n")?;
        std::fs::write(rfc_root.join("stage-2/0004-notes.txt"), "stage: 2\n")?;

        assert_eq!(count_active_rfcs(rfc_root)?, 2);
        Ok(())
    }

    #[test]
    fn count_active_rfcs_tolerates_indented_and_padded_frontmatter() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let rfc_root = dir.path();

        std::fs::write(
            rfc_root.join("0001-padded.md"),
            "---\nstage: accepted   \n---\n\n# RFC\n",
        )?;
        std::fs::write(
            rfc_root.join("0002-indented.md"),
            "---\n  stage: proposal\n---\n\n# RFC\n",
        )?;

        assert_eq!(count_active_rfcs(rfc_root)?, 2);
        Ok(())
    }

    #[test]
    fn validate_docs_toml_tree_accepts_valid_snippets_and_full_configs() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let docs_root = dir.path();
        std::fs::create_dir_all(docs_root.join("reference"))?;
        std::fs::create_dir_all(docs_root.join("internals/rfcs"))?;

        std::fs::write(
            docs_root.join("reference/sample.md"),
            "# Sample\n\n```toml\n[project]\nname = \"demo\"\n\n[services.web]\ncommand = \"npm run dev\"\n```\n\n```toml\nhealth_check = { type = \"http\", path = \"/healthz\" }\n```\n",
        )?;
        // RFC design sketches under internals/rfcs are intentionally skipped.
        std::fs::write(
            docs_root.join("internals/rfcs/sketch.md"),
            "```toml\n[service \"frontend\"]\ncommand = \"npm run dev\"\n```\n",
        )?;

        assert_eq!(validate_docs_toml_tree(docs_root)?, 2);
        Ok(())
    }

    #[test]
    fn validate_docs_toml_tree_rejects_duplicate_keys() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let docs_root = dir.path();
        std::fs::write(
            docs_root.join("dup.md"),
            "```toml\nhealth_check = { type = \"http\", path = \"/healthz\" }\nhealth_check = \"curl -f http://localhost:$PORT/health\"\n```\n",
        )?;

        let err = validate_docs_toml_tree(docs_root).unwrap_err().to_string();
        assert!(err.contains("TOML parse failed"), "unexpected error: {err}");
        assert!(err.contains("duplicate key"), "unexpected error: {err}");
        Ok(())
    }

    #[test]
    fn validate_docs_toml_tree_rejects_invalid_locald_config() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let docs_root = dir.path();
        std::fs::write(
            docs_root.join("bad-config.md"),
            "```toml\n[project]\nname = 123\n```\n",
        )?;

        let err = validate_docs_toml_tree(docs_root).unwrap_err().to_string();
        assert!(
            err.contains("LocaldConfig parse failed"),
            "unexpected error: {err}"
        );
        Ok(())
    }
}
