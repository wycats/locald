use crate::style;
use anyhow::Result;
use crossterm::style::Stylize;
#[cfg(not(target_os = "macos"))]
use locald_utils::privileged::AcquireConfig;
use locald_utils::privileged::{CgroupStrategyKind, CleanupMode, DoctorReport, Severity, Status};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::io::IsTerminal;

struct DoctorCompactTheme;

impl cliclack::Theme for DoctorCompactTheme {
    fn format_log(&self, text: &str, symbol: &str) -> String {
        // Default cliclack log formatting intentionally adds an extra trailing
        // spacer line after each log message. For `locald doctor`, that creates
        // too much vertical padding, especially for grouped/nested content.
        self.format_log_with_spacing(text, symbol, false)
    }
}

struct DoctorThemeGuard;

impl DoctorThemeGuard {
    fn install() -> Self {
        cliclack::set_theme(DoctorCompactTheme);
        Self
    }
}

impl Drop for DoctorThemeGuard {
    fn drop(&mut self) {
        cliclack::reset_theme();
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum IntegrationStatus {
    Available,
    Unavailable,
    #[allow(dead_code)]
    Unknown,
}

#[derive(Debug)]
struct OptionalIntegration {
    name: &'static str,
    status: IntegrationStatus,
    dependency: Option<&'static str>,
    impact: &'static str,
    if_needed: Option<&'static str>,
    checked: Option<String>,
}

#[derive(Debug, Default, PartialEq, Eq)]
struct OptionalIntegrationsRollup {
    unavailable: Vec<String>,
    unknown: Vec<String>,
}

pub fn run(json: bool, verbose: bool) -> Result<i32> {
    #[cfg(target_os = "linux")]
    let (shim_bytes, expected_version): (Option<&[u8]>, Option<&str>) = {
        const SHIM_BYTES: &[u8] = include_bytes!(env!("LOCALD_EMBEDDED_SHIM_PATH"));
        (
            Some(SHIM_BYTES),
            option_env!("LOCALD_EXPECTED_SHIM_VERSION"),
        )
    };

    #[cfg(all(not(target_os = "linux"), not(target_os = "macos")))]
    let (shim_bytes, expected_version): (Option<&[u8]>, Option<&str>) = (None, None);

    #[cfg(target_os = "macos")]
    let report = crate::macos::collect_report(verbose)?;

    #[cfg(not(target_os = "macos"))]
    let report = locald_utils::privileged::collect_report(AcquireConfig {
        verbose,
        expected_shim_version: expected_version,
        expected_shim_bytes: shim_bytes,
    })?;

    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        render_human(&report, verbose);
    }

    Ok(i32::from(report.has_critical_failures()))
}

const fn strategy_label(kind: CgroupStrategyKind) -> &'static str {
    match kind {
        CgroupStrategyKind::Systemd => "systemd",
        CgroupStrategyKind::Direct => "direct",
    }
}

fn summarize_resolves(summaries: &[String]) -> String {
    const MAX: usize = 3;

    if summaries.len() <= MAX {
        return summaries.join("; ");
    }

    let head = summaries[..MAX].join("; ");
    format!("{head}; and {} more", summaries.len() - MAX)
}

fn collect_extra_remediations(report: &DoctorReport) -> BTreeMap<Vec<String>, Vec<String>> {
    let mut covered_command_lists: BTreeSet<&[String]> = BTreeSet::new();
    for fix in &report.fixes {
        if !fix.commands.is_empty() {
            covered_command_lists.insert(fix.commands.as_slice());
        }
    }

    let mut extra_command_lists: BTreeMap<Vec<String>, Vec<String>> = BTreeMap::new();
    for problem in &report.problems {
        if problem.status != Status::Fail || problem.remediation.is_empty() {
            continue;
        }
        if covered_command_lists.contains(problem.remediation.as_slice()) {
            continue;
        }
        extra_command_lists
            .entry(problem.remediation.clone())
            .or_default()
            .push(problem.summary.clone());
    }
    extra_command_lists
}

#[allow(clippy::missing_const_for_fn)] // Non-const on Linux where filesystem/shim probes run.
fn probe_optional_integrations() -> Vec<OptionalIntegration> {
    #[cfg(target_os = "linux")]
    {
        use std::fs::OpenOptions;
        use std::path::Path;

        let mut integrations = Vec::new();

        // Buildpacks (CNB) runs through the privileged shim (OCI), not the Docker daemon.
        let (cnb_available, cnb_checked) = match locald_utils::shim::find() {
            Ok(Some(path)) => match locald_utils::shim::is_privileged(&path) {
                Ok(true) => (
                    true,
                    Some(format!("privileged locald-shim at {}", path.display())),
                ),
                Ok(false) => (
                    false,
                    Some(format!(
                        "locald-shim at {} is not privileged (needs setuid root)",
                        path.display()
                    )),
                ),
                Err(error) => (
                    false,
                    Some(format!(
                        "failed to inspect locald-shim at {}; {error}",
                        path.display()
                    )),
                ),
            },
            Ok(None) => (
                false,
                Some("locald-shim not found next to the locald executable".to_string()),
            ),
            Err(error) => (
                false,
                Some(format!("failed to locate locald-shim; {error}")),
            ),
        };

        if cnb_available {
            integrations.push(OptionalIntegration {
                name: "Buildpacks (CNB)",
                status: IntegrationStatus::Available,
                dependency: Some("privileged locald-shim installed"),
                impact: "buildpack-based builds enabled",
                if_needed: None,
                checked: cnb_checked,
            });
        } else {
            integrations.push(OptionalIntegration {
                name: "Buildpacks (CNB)",
                status: IntegrationStatus::Unavailable,
                dependency: Some("requires privileged locald-shim"),
                impact: "buildpack-based builds will be unavailable",
                if_needed: Some("run locald admin setup"),
                checked: cnb_checked,
            });
        }

        let kvm_path = Path::new("/dev/kvm");
        if kvm_path.exists() {
            match OpenOptions::new().read(true).write(true).open(kvm_path) {
                Ok(_) => integrations.push(OptionalIntegration {
                    name: "Virtualization (KVM)",
                    status: IntegrationStatus::Available,
                    dependency: None,
                    impact: "VM-based workflows enabled",
                    if_needed: None,
                    checked: Some("/dev/kvm".to_string()),
                }),
                Err(error) => integrations.push(OptionalIntegration {
                    name: "Virtualization (KVM)",
                    status: IntegrationStatus::Unavailable,
                    dependency: None,
                    impact: "VM-based workflows will be unavailable",
                    if_needed: Some("enable KVM (/dev/kvm access)"),
                    checked: Some(format!("/dev/kvm; {error}")),
                }),
            }
        } else {
            integrations.push(OptionalIntegration {
                name: "Virtualization (KVM)",
                status: IntegrationStatus::Unavailable,
                dependency: None,
                impact: "VM-based workflows will be unavailable",
                if_needed: Some("enable KVM (/dev/kvm access)"),
                checked: Some("/dev/kvm: not found".to_string()),
            });
        }

        integrations
    }

    #[cfg(not(target_os = "linux"))]
    {
        Vec::new()
    }
}

fn summarize_optional_rollup(integrations: &[OptionalIntegration]) -> OptionalIntegrationsRollup {
    let mut rollup = OptionalIntegrationsRollup::default();
    for integration in integrations {
        match integration.status {
            IntegrationStatus::Unavailable => rollup.unavailable.push(integration.name.to_string()),
            IntegrationStatus::Unknown => rollup.unknown.push(integration.name.to_string()),
            IntegrationStatus::Available => {}
        }
    }
    rollup
}

fn tty_wrap_width() -> usize {
    // `cliclack` renders with its own prefix + guide-lines. Keep some headroom so
    // long details wrap before the terminal hard-wraps mid-word.
    let (_rows, cols) = console::Term::stdout().size();
    let cols = cols as usize;
    // Empirically, cliclack's tree prefixes consume more columns than expected,
    // and terminal hard-wrap mid-word looks terrible. Prefer being conservative.
    cols.saturating_sub(24).max(60)
}

fn wrap_for_tty(text: &str, width: usize) -> Vec<String> {
    let text = text.trim();
    if text.is_empty() {
        return vec![];
    }

    textwrap::wrap(text, textwrap::Options::new(width).break_words(true))
        .into_iter()
        .map(Cow::into_owned)
        .collect()
}

fn tty_remark_wrapped(text: impl AsRef<str>) {
    let width = tty_wrap_width();

    let raw = text.as_ref();
    // Prefer splitting on clause boundaries first, then wrapping each clause.
    // This keeps important tokens (e.g. "unix:///...") intact and avoids
    // terminal hard-wrap in the middle of words.
    let clauses: Vec<&str> = raw.split(';').collect();
    if clauses.len() <= 1 {
        for line in wrap_for_tty(raw, width) {
            let _ = cliclack::log::remark(line);
        }
        return;
    }

    for clause in clauses {
        let clause = clause.trim();
        if clause.is_empty() {
            continue;
        }
        for line in wrap_for_tty(clause, width) {
            let _ = cliclack::log::remark(line);
        }
    }
}

fn render_human(report: &DoctorReport, verbose: bool) {
    let integrations = probe_optional_integrations();
    let optional_rollup = summarize_optional_rollup(&integrations);
    let extra_remediations = collect_extra_remediations(report);

    if style::colors_enabled() && std::io::stdout().is_terminal() {
        render_human_cliclack(
            report,
            verbose,
            &integrations,
            &optional_rollup,
            &extra_remediations,
        );
    } else {
        render_human_plain(
            report,
            verbose,
            &integrations,
            &optional_rollup,
            &extra_remediations,
        );
    }
}

fn render_optional_rollup_plain(rollup: &OptionalIntegrationsRollup) {
    if !rollup.unavailable.is_empty() {
        println!("{} Optional missing (non-blocking):", style::WARN);
        for item in &rollup.unavailable {
            println!("  - {item}");
        }
    }
    if !rollup.unknown.is_empty() {
        println!("{} Optional unknown (non-blocking):", style::WARN);
        for item in &rollup.unknown {
            println!("  - {item}");
        }
    }
}

fn render_optional_rollup_cliclack(rollup: &OptionalIntegrationsRollup) {
    if !rollup.unavailable.is_empty() {
        let _ = cliclack::log::warning("Optional missing (non-blocking):");
        for item in &rollup.unavailable {
            let _ = cliclack::log::remark(item);
        }
    }
    if !rollup.unknown.is_empty() {
        let _ = cliclack::log::info("Optional unknown (non-blocking):");
        for item in &rollup.unknown {
            let _ = cliclack::log::remark(item);
        }
    }
}

fn render_human_plain(
    report: &DoctorReport,
    verbose: bool,
    integrations: &[OptionalIntegration],
    optional_rollup: &OptionalIntegrationsRollup,
    extra_command_lists: &BTreeMap<Vec<String>, Vec<String>>,
) {
    println!(
        "{} Strategy: {} ({})",
        style::PACKAGE,
        strategy_label(report.strategy.cgroup_root).bold(),
        report.strategy.why
    );

    println!(
        "{} Cleanup mode: {}",
        style::PACKAGE,
        match report.mode {
            CleanupMode::Enabled => "enabled".green(),
            CleanupMode::Degraded => "degraded".yellow(),
        }
    );

    if !integrations.is_empty() {
        println!("{} Optional integrations:", style::PACKAGE);
        for integration in integrations {
            let status_label = match integration.status {
                IntegrationStatus::Available => "available".green(),
                IntegrationStatus::Unavailable => "unavailable".yellow(),
                IntegrationStatus::Unknown => "unknown".yellow(),
            };
            println!("- {} (optional): {status_label}", integration.name);
            if let Some(dependency) = integration.dependency {
                println!("  - Dependency: {dependency}");
            }
            println!("  - Impact: {}", integration.impact);
            if let Some(if_needed) = integration.if_needed {
                println!("  - If you need this: {if_needed}");
            }
            if let Some(checked) = integration.checked.as_deref() {
                println!("  - Checked: {checked}");
            }
        }
    }

    let failing: Vec<_> = report
        .problems
        .iter()
        .filter(|problem| problem.status == Status::Fail)
        .collect();
    let passed_count = report
        .problems
        .iter()
        .filter(|problem| problem.status == Status::Pass)
        .count();
    let skipped_count = report
        .problems
        .iter()
        .filter(|problem| problem.status == Status::Skip)
        .count();

    if failing.is_empty() {
        if passed_count > 0 && skipped_count > 0 {
            println!(
                "{} Ready ({passed_count} checks passed, {skipped_count} skipped).",
                style::CHECK
            );
        } else if passed_count > 0 {
            println!("{} Ready ({passed_count} checks passed).", style::CHECK);
        } else {
            println!("{} All critical checks passed (core).", style::CHECK);
        }
        if verbose {
            for problem in &report.problems {
                let status_label = match problem.status {
                    Status::Pass => "PASS".green(),
                    Status::Skip => "SKIP".yellow(),
                    Status::Fail => "FAIL".red(),
                };
                println!(
                    "- [{status_label}] {} ({})",
                    problem.summary,
                    problem.id.as_str().dim()
                );
                if let Some(details) = &problem.details {
                    println!("  {details}");
                }
                for item in &problem.evidence {
                    println!("  {}: {}", item.key.as_str().dim(), item.value);
                }
            }
        }
        render_optional_rollup_plain(optional_rollup);
        return;
    }

    println!("{} Problems:", style::WARN);
    for problem in &failing {
        let sev = match problem.severity {
            Severity::Critical => "critical".red(),
            Severity::Warning => "warning".yellow(),
            Severity::Info => "info".cyan(),
        };

        let status = match problem.status {
            Status::Pass => "PASS".green(),
            Status::Fail => "FAIL".red(),
            Status::Skip => "SKIP".yellow(),
        };

        println!(
            "- [{status}] {sev}: {} ({})",
            problem.summary,
            problem.id.as_str().dim()
        );
        if let Some(details) = &problem.details {
            println!("  {details}");
        }

        if verbose && !problem.evidence.is_empty() {
            for item in &problem.evidence {
                println!("  {}: {}", item.key.as_str().dim(), item.value);
            }
        }
    }

    if report.fixes.is_empty() && extra_command_lists.is_empty() {
        return;
    }

    println!();
    println!("{} Suggested next steps:", style::PACKAGE);

    let fix_group_count = report.fixes.len() + extra_command_lists.len();

    for fix in &report.fixes {
        if fix_group_count == 1 {
            println!("- {}", fix.summary.as_str().bold());
        } else {
            println!("- {}", fix.summary);
        }
        let mut saw_admin_setup = false;
        let mut saw_locald_up = false;

        for cmd in &fix.commands {
            if cmd == "locald admin setup" {
                saw_admin_setup = true;
            }
            if cmd == "locald up" {
                saw_locald_up = true;
            }
            println!("  - {}", cmd.as_str().bold());
        }

        if saw_admin_setup || saw_locald_up {
            println!(
                "  - Next: try a web command with locald try, or run locald up in a configured project."
            );
        }
    }

    for (cmds, summaries) in extra_command_lists {
        println!("- Run:");
        for cmd in cmds {
            println!("  - {}", cmd.as_str().bold());
        }

        if !summaries.is_empty() {
            println!("  - Resolves: {}", summarize_resolves(summaries));
        }
    }

    render_optional_rollup_plain(optional_rollup);
}

fn render_human_cliclack(
    report: &DoctorReport,
    verbose: bool,
    integrations: &[OptionalIntegration],
    optional_rollup: &OptionalIntegrationsRollup,
    extra_command_lists: &BTreeMap<Vec<String>, Vec<String>>,
) {
    let _theme = DoctorThemeGuard::install();

    let _ = cliclack::log::info(format!(
        "Strategy: {} ({})",
        strategy_label(report.strategy.cgroup_root),
        report.strategy.why
    ));

    let _ = cliclack::log::info(format!(
        "Cleanup mode: {}",
        match report.mode {
            CleanupMode::Enabled => "enabled",
            CleanupMode::Degraded => "degraded",
        }
    ));

    if !integrations.is_empty() {
        render_optional_integrations_cliclack(integrations, verbose);
    }

    let failing: Vec<_> = report
        .problems
        .iter()
        .filter(|problem| problem.status == Status::Fail)
        .collect();
    let passed_count = report
        .problems
        .iter()
        .filter(|problem| problem.status == Status::Pass)
        .count();
    let skipped_count = report
        .problems
        .iter()
        .filter(|problem| problem.status == Status::Skip)
        .count();

    if failing.is_empty() {
        let summary = if passed_count > 0 && skipped_count > 0 {
            format!("Ready ({passed_count} checks passed, {skipped_count} skipped).")
        } else if passed_count > 0 {
            format!("Ready ({passed_count} checks passed).")
        } else {
            "All critical checks passed (core).".to_owned()
        };
        let _ = cliclack::log::success(summary);
        if verbose {
            let width = tty_wrap_width();
            for problem in &report.problems {
                let status_label = match problem.status {
                    Status::Pass => "PASS",
                    Status::Skip => "SKIP",
                    Status::Fail => "FAIL",
                };
                let headline = format!("[{status_label}] {}", problem.summary);
                let _ = cliclack::log::info(wrap_for_tty(&headline, width).join("\n"));
                let _ = cliclack::log::remark(format!("check: {}", problem.id));
                if let Some(details) = &problem.details {
                    tty_remark_wrapped(details);
                }
                for item in &problem.evidence {
                    tty_remark_wrapped(format!("{}: {}", item.key, item.value));
                }
            }
        }
        // Make the last line summarize what won't work, even when core is OK.
        render_optional_rollup_cliclack(optional_rollup);
        return;
    }

    let _ = cliclack::log::warning("Problems:");
    for problem in &failing {
        // Avoid ANSI styling inside wrapped lines: `textwrap` doesn't account for
        // escape sequences when measuring width.
        let sev = match problem.severity {
            Severity::Critical => "critical",
            Severity::Warning => "warning",
            Severity::Info => "info",
        };

        let status = match problem.status {
            Status::Pass => "PASS",
            Status::Fail => "FAIL",
            Status::Skip => "SKIP",
        };

        // Headline (wrapped): keep the summary visible, move IDs/details to nested lines.
        let headline = format!("[{status}] {sev}: {}", problem.summary);
        let width = tty_wrap_width();
        let headline_wrapped = wrap_for_tty(&headline, width).join("\n");
        match (problem.status, problem.severity) {
            (Status::Fail, Severity::Critical) => {
                let _ = cliclack::log::error(headline_wrapped);
            }
            (Status::Fail, Severity::Warning) => {
                let _ = cliclack::log::warning(headline_wrapped);
            }
            _ => {
                let _ = cliclack::log::info(headline_wrapped);
            }
        }

        // Avoid ANSI styling inside wrapped remark lines; it breaks width accounting.
        let _ = cliclack::log::remark(format!("check: {}", problem.id));
        if let Some(details) = &problem.details {
            tty_remark_wrapped(details);
        }

        if verbose && !problem.evidence.is_empty() {
            for item in &problem.evidence {
                tty_remark_wrapped(format!("{}: {}", item.key, item.value));
            }
        }
    }

    if report.fixes.is_empty() && extra_command_lists.is_empty() {
        return;
    }

    let fix_group_count = report.fixes.len() + extra_command_lists.len();
    if fix_group_count == 1 {
        let _ = cliclack::log::info("Fix:");
    } else {
        let _ = cliclack::log::info("Fixes:");
    }

    for fix in &report.fixes {
        if fix_group_count == 1 {
            let _ = cliclack::log::info(fix.summary.as_str().bold());
        } else {
            let _ = cliclack::log::info(&fix.summary);
        }
        let mut saw_admin_setup = false;
        let mut saw_locald_up = false;

        for cmd in &fix.commands {
            if cmd == "locald admin setup" {
                saw_admin_setup = true;
            }
            if cmd == "locald up" {
                saw_locald_up = true;
            }
            let _ = cliclack::log::info(cmd.as_str().bold());
        }

        if saw_admin_setup || saw_locald_up {
            let _ = cliclack::log::info(
                "Next: try a web command with locald try, or run locald up in a configured project.",
            );
        }
    }

    for (cmds, summaries) in extra_command_lists {
        let _ = cliclack::log::info("Run:");
        for cmd in cmds {
            let _ = cliclack::log::info(cmd.as_str().bold());
        }

        if !summaries.is_empty() {
            tty_remark_wrapped(format!("Resolves: {}", summarize_resolves(summaries)));
        }
    }

    // After the actionable Fix block, summarize any missing optional integrations.
    render_optional_rollup_cliclack(optional_rollup);
}

fn render_optional_integrations_cliclack(integrations: &[OptionalIntegration], verbose: bool) {
    let available_count = integrations
        .iter()
        .filter(|item| item.status == IntegrationStatus::Available)
        .count();
    let unavailable_count = integrations
        .iter()
        .filter(|item| item.status == IntegrationStatus::Unavailable)
        .count();
    let unknown_count = integrations
        .iter()
        .filter(|item| item.status == IntegrationStatus::Unknown)
        .count();

    let heading = if unknown_count == 0 {
        format!(
            "Optional integrations: {available_count} available, {unavailable_count} unavailable"
        )
    } else {
        format!(
            "Optional integrations: {available_count} available, {unavailable_count} unavailable, {unknown_count} unknown"
        )
    };

    if unavailable_count > 0 {
        let _ = cliclack::log::warning(heading);
    } else {
        let _ = cliclack::log::info(heading);
    }

    for integration in integrations {
        let status_text = match integration.status {
            IntegrationStatus::Available => "available",
            IntegrationStatus::Unavailable => "unavailable",
            IntegrationStatus::Unknown => "unknown",
        };
        let headline = format!("{} (optional): {status_text}", integration.name);
        match integration.status {
            IntegrationStatus::Available => {
                let _ = cliclack::log::success(headline);
            }
            IntegrationStatus::Unavailable => {
                let _ = cliclack::log::warning(headline);
            }
            IntegrationStatus::Unknown => {
                let _ = cliclack::log::info(headline);
            }
        }

        tty_remark_wrapped(format!("Impact: {}", integration.impact));
        if let Some(if_needed) = integration.if_needed {
            tty_remark_wrapped(format!("If you need this: {if_needed}"));
        }
        if verbose {
            if let Some(dependency) = integration.dependency {
                tty_remark_wrapped(format!("Dependency: {dependency}"));
            }
            if let Some(checked) = integration.checked.as_deref() {
                tty_remark_wrapped(format!("Checked: {checked}"));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use locald_utils::privileged::{FixAdvice, FixKey, Problem, StrategyReport};

    fn sample_report(problems: Vec<Problem>, fixes: Vec<FixAdvice>) -> DoctorReport {
        DoctorReport {
            strategy: StrategyReport {
                cgroup_root: CgroupStrategyKind::Direct,
                why: "test".to_string(),
            },
            mode: CleanupMode::Enabled,
            problems,
            fixes,
        }
    }

    fn problem_with_remediation(status: Status, summary: &str, commands: &[&str]) -> Problem {
        Problem {
            id: summary.to_string(),
            severity: Severity::Critical,
            status,
            summary: summary.to_string(),
            details: None,
            remediation: commands.iter().map(|cmd| (*cmd).to_string()).collect(),
            evidence: vec![],
            fix: None,
        }
    }

    #[test]
    fn extra_remediations_deduplicate_against_fixes_and_group_by_commands() {
        let report = sample_report(
            vec![
                problem_with_remediation(Status::Fail, "covered", &["sudo locald admin setup"]),
                problem_with_remediation(Status::Pass, "passing", &["locald trust"]),
                problem_with_remediation(Status::Fail, "first extra", &["locald trust"]),
                problem_with_remediation(Status::Fail, "second extra", &["locald trust"]),
            ],
            vec![FixAdvice {
                key: FixKey::RunAdminSetup,
                summary: "Run admin setup".to_string(),
                commands: vec!["sudo locald admin setup".to_string()],
            }],
        );

        let extras = collect_extra_remediations(&report);
        assert_eq!(extras.len(), 1);
        assert_eq!(
            extras.get(&vec!["locald trust".to_string()]),
            Some(&vec!["first extra".to_string(), "second extra".to_string()])
        );
    }

    #[test]
    fn failing_checks_exclude_passing_and_skipped_problems() {
        let report = sample_report(
            vec![
                problem_with_remediation(Status::Pass, "ok-1", &[]),
                problem_with_remediation(Status::Skip, "skipped-1", &[]),
                problem_with_remediation(Status::Pass, "ok-2", &[]),
            ],
            vec![],
        );
        let failing_count = report
            .problems
            .iter()
            .filter(|problem| problem.status == Status::Fail)
            .count();
        let passed_count = report
            .problems
            .iter()
            .filter(|problem| problem.status == Status::Pass)
            .count();
        let skipped_count = report
            .problems
            .iter()
            .filter(|problem| problem.status == Status::Skip)
            .count();
        assert_eq!(failing_count, 0);
        assert_eq!(passed_count, 2);
        assert_eq!(skipped_count, 1);
    }

    #[test]
    fn summarize_resolves_caps_at_three_items() {
        let items: Vec<String> = ["a", "b", "c", "d", "e"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        assert_eq!(summarize_resolves(&items[..3]), "a; b; c");
        assert_eq!(summarize_resolves(&items), "a; b; c; and 2 more");
    }

    #[test]
    fn optional_rollup_separates_unavailable_and_unknown() {
        let integrations = vec![
            OptionalIntegration {
                name: "CNB",
                status: IntegrationStatus::Available,
                dependency: None,
                impact: "enabled",
                if_needed: None,
                checked: None,
            },
            OptionalIntegration {
                name: "KVM",
                status: IntegrationStatus::Unavailable,
                dependency: None,
                impact: "disabled",
                if_needed: None,
                checked: None,
            },
            OptionalIntegration {
                name: "Other",
                status: IntegrationStatus::Unknown,
                dependency: None,
                impact: "unknown",
                if_needed: None,
                checked: None,
            },
        ];

        assert_eq!(
            summarize_optional_rollup(&integrations),
            OptionalIntegrationsRollup {
                unavailable: vec!["KVM".to_string()],
                unknown: vec!["Other".to_string()],
            }
        );
    }
}
