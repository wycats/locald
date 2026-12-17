use anyhow::{Context, Result, bail};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use xshell::Shell;

const IDEA_WIP_CAP: usize = 10;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum RfcStage {
    Accepted,
    Available,
    Proposal,
    Idea,
    Recommended,
    Withdrawn,
}

impl RfcStage {
    fn parse(raw: &str) -> Option<Self> {
        match raw {
            "accepted" => Some(Self::Accepted),
            "available" => Some(Self::Available),
            "proposal" => Some(Self::Proposal),
            "idea" => Some(Self::Idea),
            "recommended" => Some(Self::Recommended),
            "withdrawn" => Some(Self::Withdrawn),
            _ => None,
        }
    }

    const fn as_str(self) -> &'static str {
        match self {
            Self::Accepted => "accepted",
            Self::Available => "available",
            Self::Proposal => "proposal",
            Self::Idea => "idea",
            Self::Recommended => "recommended",
            Self::Withdrawn => "withdrawn",
        }
    }

    const fn section_heading(self) -> &'static str {
        match self {
            Self::Accepted => "Stage 2: Accepted",
            Self::Available => "Stage 3: Available",
            Self::Proposal => "Stage 1: Proposal",
            Self::Idea => "Stage 0: Ideas",
            Self::Recommended => "Stage 4: Recommended (Frozen)",
            Self::Withdrawn => "Withdrawn",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Frontmatter {
    stage: RfcStage,
    superseded_by: Option<String>,
    amended_by: Vec<String>,
}

#[derive(Debug, Clone)]
struct RfcEntry {
    id: Option<String>,
    rel_path: String,
    title: String,
    frontmatter: Frontmatter,
    has_withdrawal_note: bool,
}

pub fn generate_index(sh: &Shell) -> Result<()> {
    let rfc_dir = sh.current_dir().join("docs/rfcs");
    let report = scan_and_validate(&rfc_dir)?;
    if !report.errors.is_empty() {
        bail!(
            "Cannot regenerate docs/rfcs/INDEX.md while RFC validation errors exist:\n{}",
            report
                .errors
                .iter()
                .map(|e| format!("  - {e}"))
                .collect::<Vec<_>>()
                .join("\n")
        );
    }

    let rendered = render_index(&report.entries);
    let index_path = rfc_dir.join("INDEX.md");
    std::fs::write(&index_path, rendered)
        .with_context(|| format!("failed to write {}", index_path.display()))?;
    println!("Generated {}", index_path.display());
    Ok(())
}

pub fn check(sh: &Shell, strict_wip: bool) -> Result<()> {
    let rfc_dir = sh.current_dir().join("docs/rfcs");
    check_dir(&rfc_dir, strict_wip)
}

pub fn check_dir(rfc_dir: &Path, strict_wip: bool) -> Result<()> {
    let mut report = scan_and_validate(rfc_dir)?;

    let index_path = rfc_dir.join("INDEX.md");
    let expected_index = render_index(&report.entries);
    match std::fs::read_to_string(&index_path) {
        Ok(actual) if actual == expected_index => {}
        Ok(_) => {
            report.errors.push(
                "docs/rfcs/INDEX.md is out of date; run `cargo xtask rfcs index` to regenerate it"
                    .to_string(),
            );
        }
        Err(_) => {
            report.errors.push(
                "docs/rfcs/INDEX.md is missing; run `cargo xtask rfcs index` to generate it"
                    .to_string(),
            );
        }
    }

    let counts = stage_counts(&report.entries);
    let idea_count = counts.get(&RfcStage::Idea).copied().unwrap_or(0);
    if idea_count > IDEA_WIP_CAP {
        let msg = format!(
            "docs/rfcs/ideas/ has {idea_count} ideas (WIP cap is 8-{IDEA_WIP_CAP}); triage before adding more"
        );
        if strict_wip {
            report.errors.push(msg);
        } else {
            println!("Warning: {msg}");
        }
    }

    if !report.errors.is_empty() {
        println!("RFC checks failed:");
        for err in &report.errors {
            println!("  - {err}");
        }
        bail!(
            "RFC verification failed with {} error(s)",
            report.errors.len()
        );
    }

    println!(
        "RFC corpus valid: {} accepted, {} available, {} proposal, {} ideas, {} recommended, {} withdrawn.",
        counts.get(&RfcStage::Accepted).copied().unwrap_or(0),
        counts.get(&RfcStage::Available).copied().unwrap_or(0),
        counts.get(&RfcStage::Proposal).copied().unwrap_or(0),
        idea_count,
        counts.get(&RfcStage::Recommended).copied().unwrap_or(0),
        counts.get(&RfcStage::Withdrawn).copied().unwrap_or(0),
    );
    Ok(())
}

struct ScanReport {
    entries: Vec<RfcEntry>,
    errors: Vec<String>,
}

fn scan_and_validate(rfc_dir: &Path) -> Result<ScanReport> {
    let mut errors = Vec::new();
    let mut entries = Vec::new();

    if !rfc_dir.is_dir() {
        bail!("RFC directory not found: {}", rfc_dir.display());
    }

    // 1. Disallow legacy stage directories.
    for legacy in [
        "stage-0",
        "stage-1",
        "stage-2",
        "stage-3",
        "stage-4",
        "withdrawn",
    ] {
        let legacy_dir = rfc_dir.join(legacy);
        if legacy_dir.exists() {
            errors.push(format!(
                "legacy directory `{}` must not exist under docs/rfcs/ (use flat XXXX-slug.md or ideas/<slug>.md)",
                legacy
            ));
        }
    }

    // 2. Scan numbered RFCs at root of docs/rfcs/.
    let mut root_files: Vec<PathBuf> = Vec::new();
    for entry in std::fs::read_dir(rfc_dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_file() && path.extension().is_some_and(|ext| ext == "md") {
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if matches!(name, "README.md" | "INDEX.md" | "0000-template.md") {
                continue;
            }
            root_files.push(path);
        }
    }
    root_files.sort();

    let mut seen_ids: BTreeSet<String> = BTreeSet::new();
    for path in root_files {
        let file_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default()
            .to_string();

        let Some(id) = parse_four_digit_prefix(&file_name) else {
            errors.push(format!(
                "docs/rfcs/{file_name}: numbered RFC filename must start with `XXXX-` (4 digits)"
            ));
            continue;
        };

        if !seen_ids.insert(id.clone()) {
            errors.push(format!("duplicate RFC ID `{id}` in docs/rfcs/{file_name}"));
        }

        let content = std::fs::read_to_string(&path)?;
        match parse_frontmatter(&content) {
            Ok(fm) => {
                if fm.stage == RfcStage::Idea {
                    errors.push(format!(
                        "docs/rfcs/{file_name}: `stage: idea` belongs in docs/rfcs/ideas/<slug>.md, not as a numbered RFC"
                    ));
                }
                let title = extract_h1(&content).unwrap_or_else(|| file_name.clone());
                let has_withdrawal_note = content
                    .lines()
                    .any(|l| l.trim().eq_ignore_ascii_case("## Withdrawal Note"));
                entries.push(RfcEntry {
                    id: Some(id),
                    rel_path: file_name,
                    title,
                    frontmatter: fm,
                    has_withdrawal_note,
                });
            }
            Err(err) => {
                errors.push(format!("docs/rfcs/{file_name}: {err}"));
            }
        }
    }

    // 3. Scan Stage 0 ideas under docs/rfcs/ideas/.
    let ideas_dir = rfc_dir.join("ideas");
    if ideas_dir.is_dir() {
        let mut idea_files: Vec<PathBuf> = Vec::new();
        for entry in std::fs::read_dir(&ideas_dir)? {
            let entry = entry?;
            let path = entry.path();
            if path.is_file() && path.extension().is_some_and(|ext| ext == "md") {
                idea_files.push(path);
            }
        }
        idea_files.sort();

        for path in idea_files {
            let file_name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default()
                .to_string();
            let rel_path = format!("ideas/{file_name}");

            if starts_with_digits_dash(&file_name) {
                errors.push(format!(
                    "docs/rfcs/{rel_path}: Stage 0 idea filename must be an unnumbered slug (no leading digits)"
                ));
            }

            let content = std::fs::read_to_string(&path)?;
            let fm = match parse_optional_idea_frontmatter(&content) {
                Ok(fm) => fm,
                Err(err) => {
                    errors.push(format!("docs/rfcs/{rel_path}: {err}"));
                    continue;
                }
            };
            if fm.stage != RfcStage::Idea {
                errors.push(format!(
                    "docs/rfcs/{rel_path}: files in ideas/ must have `stage: idea` (found `{}`)",
                    fm.stage.as_str()
                ));
            }
            let title = extract_h1(&content).unwrap_or_else(|| file_name.clone());
            if title_has_rfc_number_prefix(&title) {
                errors.push(format!(
                    "docs/rfcs/{rel_path}: Stage 0 idea heading `{title}` must not carry a numbered `RFC NN:` prefix"
                ));
            }
            entries.push(RfcEntry {
                id: None,
                rel_path,
                title,
                frontmatter: fm,
                has_withdrawal_note: false,
            });
        }
    }

    // 4. Cross-reference pointer integrity & withdrawal-note checks.
    for entry in &entries {
        if let Some(sup) = &entry.frontmatter.superseded_by {
            if !is_four_digits(sup) {
                errors.push(format!(
                    "docs/rfcs/{}: `superseded_by` value `{sup}` must be a 4-digit RFC ID",
                    entry.rel_path
                ));
            } else if entry.id.as_deref() == Some(sup.as_str()) {
                errors.push(format!(
                    "docs/rfcs/{}: `superseded_by` cannot reference itself (`{sup}`)",
                    entry.rel_path
                ));
            } else if !seen_ids.contains(sup) {
                errors.push(format!(
                    "docs/rfcs/{}: `superseded_by` references nonexistent RFC `{sup}`",
                    entry.rel_path
                ));
            }
        }

        for amd in &entry.frontmatter.amended_by {
            if !is_four_digits(amd) {
                errors.push(format!(
                    "docs/rfcs/{}: `amended_by` entry `{amd}` must be a 4-digit RFC ID",
                    entry.rel_path
                ));
            } else if entry.id.as_deref() == Some(amd.as_str()) {
                errors.push(format!(
                    "docs/rfcs/{}: `amended_by` cannot reference itself (`{amd}`)",
                    entry.rel_path
                ));
            } else if !seen_ids.contains(amd) {
                errors.push(format!(
                    "docs/rfcs/{}: `amended_by` references nonexistent RFC `{amd}`",
                    entry.rel_path
                ));
            }
        }

        if entry.frontmatter.stage == RfcStage::Withdrawn
            && !entry.has_withdrawal_note
            && entry.frontmatter.superseded_by.is_none()
        {
            errors.push(format!(
                "docs/rfcs/{}: withdrawn RFC must include a `## Withdrawal Note` section or `superseded_by:` frontmatter",
                entry.rel_path
            ));
        }
    }

    Ok(ScanReport { entries, errors })
}

fn parse_four_digit_prefix(file_name: &str) -> Option<String> {
    let bytes = file_name.as_bytes();
    if bytes.len() >= 5 && bytes[..4].iter().all(u8::is_ascii_digit) && bytes[4] == b'-' {
        Some(file_name[..4].to_string())
    } else {
        None
    }
}

fn starts_with_digits_dash(file_name: &str) -> bool {
    let digits = file_name.bytes().take_while(u8::is_ascii_digit).count();
    digits > 0 && file_name.as_bytes().get(digits) == Some(&b'-')
}

fn is_four_digits(value: &str) -> bool {
    value.len() == 4 && value.bytes().all(|b| b.is_ascii_digit())
}

fn title_has_rfc_number_prefix(title: &str) -> bool {
    let Some(rest) = title.strip_prefix("RFC ") else {
        return false;
    };
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    digits > 0 && rest.as_bytes().get(digits) == Some(&b':')
}

fn parse_optional_idea_frontmatter(content: &str) -> Result<Frontmatter> {
    let first = content.lines().next().map(str::trim);
    if first != Some("---") {
        return Ok(Frontmatter {
            stage: RfcStage::Idea,
            superseded_by: None,
            amended_by: Vec::new(),
        });
    }
    parse_frontmatter(content)
}

fn parse_frontmatter(content: &str) -> Result<Frontmatter> {
    let mut lines = content.lines();
    if lines.next().map(str::trim) != Some("---") {
        bail!("missing YAML frontmatter opening `---`");
    }

    let mut stage: Option<RfcStage> = None;
    let mut superseded_by: Option<String> = None;
    let mut amended_by: Vec<String> = Vec::new();
    let mut closed = false;

    for raw_line in lines {
        let trimmed = raw_line.trim();
        if trimmed == "---" {
            closed = true;
            break;
        }
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some((key, raw_val)) = trimmed.split_once(':') else {
            bail!("invalid frontmatter line `{trimmed}`");
        };
        let key = key.trim();
        let val = raw_val.trim();
        match key {
            "stage" => {
                let unquoted = strip_quotes(val);
                let parsed = RfcStage::parse(unquoted)
                    .ok_or_else(|| anyhow::anyhow!("unknown `stage` value `{unquoted}`"))?;
                stage = Some(parsed);
            }
            "superseded_by" => {
                let unquoted = strip_quotes(val);
                if !unquoted.is_empty() {
                    superseded_by = Some(unquoted.to_string());
                }
            }
            "amended_by" => {
                amended_by = parse_yaml_inline_list(val)?;
            }
            other => {
                bail!(
                    "unsupported frontmatter key `{other}` (allowed: stage, superseded_by, amended_by)"
                );
            }
        }
    }

    if !closed {
        bail!("unterminated YAML frontmatter (missing closing `---`)");
    }

    let stage =
        stage.ok_or_else(|| anyhow::anyhow!("frontmatter missing required `stage:` key"))?;
    Ok(Frontmatter {
        stage,
        superseded_by,
        amended_by,
    })
}

fn strip_quotes(s: &str) -> &str {
    if s.len() >= 2
        && ((s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\'')))
    {
        &s[1..s.len() - 1]
    } else {
        s
    }
}

fn parse_yaml_inline_list(val: &str) -> Result<Vec<String>> {
    let trimmed = val.trim();
    if trimmed == "[]" {
        return Ok(Vec::new());
    }
    if !(trimmed.starts_with('[') && trimmed.ends_with(']')) {
        bail!("`amended_by` must be an inline YAML array like `[\"0026\", \"0155\"]`");
    }
    let inner = &trimmed[1..trimmed.len() - 1];
    let mut items = Vec::new();
    for part in inner.split(',') {
        let item = strip_quotes(part.trim());
        if !item.is_empty() {
            items.push(item.to_string());
        }
    }
    Ok(items)
}

fn extract_h1(content: &str) -> Option<String> {
    let mut lines = content.lines();
    if lines.next().map(str::trim) == Some("---") {
        for line in lines.by_ref() {
            if line.trim() == "---" {
                break;
            }
        }
    } else {
        lines = content.lines();
    }

    for line in lines {
        if let Some(title) = line.strip_prefix("# ") {
            let trimmed = title.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

fn stage_counts(entries: &[RfcEntry]) -> BTreeMap<RfcStage, usize> {
    let mut counts = BTreeMap::new();
    for entry in entries {
        *counts.entry(entry.frontmatter.stage).or_insert(0) += 1;
    }
    counts
}

fn render_index(entries: &[RfcEntry]) -> String {
    let mut grouped: BTreeMap<RfcStage, Vec<&RfcEntry>> = BTreeMap::new();
    for entry in entries {
        grouped
            .entry(entry.frontmatter.stage)
            .or_default()
            .push(entry);
    }
    for group in grouped.values_mut() {
        group.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
    }

    let order = [
        RfcStage::Accepted,
        RfcStage::Available,
        RfcStage::Proposal,
        RfcStage::Idea,
        RfcStage::Recommended,
        RfcStage::Withdrawn,
    ];

    let mut out = String::new();
    out.push_str("# RFC Index\n\n");
    out.push_str(
        "Generated stage-grouped listing of all RFCs and Stage 0 ideas (`cargo xtask rfcs index`). See [`README.md`](README.md) for `Current Epic`, `Next Epic`, and the architecture map.\n\n",
    );

    for stage in order {
        let items = grouped.get(&stage).map(Vec::as_slice).unwrap_or(&[]);
        out.push_str(&format!(
            "## {} ({})\n\n",
            stage.section_heading(),
            items.len()
        ));
        if items.is_empty() {
            out.push_str("_None._\n\n");
            continue;
        }
        for item in items {
            let mut badges = Vec::new();
            if let Some(sup) = &item.frontmatter.superseded_by {
                badges.push(format!("superseded by {sup}"));
            }
            if !item.frontmatter.amended_by.is_empty() {
                badges.push(format!(
                    "amended by {}",
                    item.frontmatter.amended_by.join(", ")
                ));
            }
            if badges.is_empty() {
                out.push_str(&format!("- [{}]({})\n", item.title, item.rel_path));
            } else {
                out.push_str(&format!(
                    "- [{}]({}) _({})_\n",
                    item.title,
                    item.rel_path,
                    badges.join("; ")
                ));
            }
        }
        out.push('\n');
    }

    out.trim_end().to_string() + "\n"
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_valid_corpus(root: &Path) -> Result<()> {
        std::fs::create_dir_all(root.join("ideas"))?;
        std::fs::write(root.join("README.md"), "# RFCs\n")?;
        std::fs::write(
            root.join("0000-template.md"),
            "---\nstage: idea\n---\n# Template\n",
        )?;
        std::fs::write(
            root.join("0001-core.md"),
            "---\nstage: recommended\namended_by: [\"0002\"]\n---\n\n# RFC 1: Core\n",
        )?;
        std::fs::write(
            root.join("0002-extension.md"),
            "---\nstage: available\n---\n\n# RFC 2: Extension\n",
        )?;
        std::fs::write(
            root.join("0003-dead-end.md"),
            "---\nstage: withdrawn\nsuperseded_by: \"0002\"\n---\n\n# RFC 3: Dead End\n\n## Withdrawal Note\n\nReplaced by 0002.\n",
        )?;
        std::fs::write(
            root.join("ideas/future-thing.md"),
            "---\nstage: idea\n---\n\n# Future Thing\n",
        )?;
        let report = scan_and_validate(root)?;
        assert!(report.errors.is_empty(), "errors: {:?}", report.errors);
        std::fs::write(root.join("INDEX.md"), render_index(&report.entries))?;
        Ok(())
    }

    #[test]
    fn valid_corpus_and_generated_index_pass_check() -> Result<()> {
        let dir = tempfile::tempdir()?;
        write_valid_corpus(dir.path())?;
        check_dir(dir.path(), true)?;

        let index = std::fs::read_to_string(dir.path().join("INDEX.md"))?;
        assert!(index.contains("## Stage 3: Available (1)"));
        assert!(index.contains("- [RFC 1: Core](0001-core.md) _(amended by 0002)_"));
        assert!(index.contains("- [RFC 3: Dead End](0003-dead-end.md) _(superseded by 0002)_"));
        assert!(index.contains("- [Future Thing](ideas/future-thing.md)"));
        Ok(())
    }

    #[test]
    fn check_rejects_stale_index() -> Result<()> {
        let dir = tempfile::tempdir()?;
        write_valid_corpus(dir.path())?;
        std::fs::write(dir.path().join("INDEX.md"), "# stale\n")?;

        let err = check_dir(dir.path(), true).unwrap_err().to_string();
        assert!(err.contains("RFC verification failed"), "err: {err}");
        Ok(())
    }

    #[test]
    fn check_rejects_broken_pointers_legacy_dirs_and_numbered_ideas() -> Result<()> {
        let dir = tempfile::tempdir()?;
        write_valid_corpus(dir.path())?;
        std::fs::create_dir_all(dir.path().join("stage-0"))?;
        std::fs::write(
            dir.path().join("0004-bad.md"),
            "---\nstage: withdrawn\nsuperseded_by: \"9999\"\n---\n\n# RFC 4: Bad\n",
        )?;
        std::fs::write(
            dir.path().join("ideas/0050-numbered.md"),
            "---\nstage: idea\n---\n\n# RFC 50: Bad Idea\n",
        )?;

        let report = scan_and_validate(dir.path())?;
        let joined = report.errors.join("\n");
        assert!(joined.contains("legacy directory `stage-0`"), "{joined}");
        assert!(joined.contains("nonexistent RFC `9999`"), "{joined}");
        assert!(joined.contains("unnumbered slug"), "{joined}");
        assert!(joined.contains("numbered `RFC NN:` prefix"), "{joined}");
        Ok(())
    }

    #[test]
    fn check_rejects_withdrawn_without_note_or_superseded_by() -> Result<()> {
        let dir = tempfile::tempdir()?;
        write_valid_corpus(dir.path())?;
        std::fs::write(
            dir.path().join("0004-bare-withdrawn.md"),
            "---\nstage: withdrawn\n---\n\n# RFC 4: Bare\n",
        )?;

        let report = scan_and_validate(dir.path())?;
        let joined = report.errors.join("\n");
        assert!(joined.contains("## Withdrawal Note"), "{joined}");
        Ok(())
    }

    #[test]
    fn check_rejects_unknown_frontmatter_key() -> Result<()> {
        let dir = tempfile::tempdir()?;
        write_valid_corpus(dir.path())?;
        std::fs::write(
            dir.path().join("0004-extra.md"),
            "---\nstage: proposal\nepic: bogus\n---\n\n# RFC 4: Extra\n",
        )?;

        let report = scan_and_validate(dir.path())?;
        let joined = report.errors.join("\n");
        assert!(
            joined.contains("unsupported frontmatter key `epic`"),
            "{joined}"
        );
        Ok(())
    }
}
