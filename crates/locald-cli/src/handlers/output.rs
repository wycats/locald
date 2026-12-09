use locald_core::ProjectAvailabilityStatus;
use locald_core::ipc::{EnsureProjectResult, EnsureProjectSuperseded, PublicationState};
use locald_core::project::{ProjectListEntry, ProjectSection, ProjectStatusInfo};

use crate::error::{CliError, CliResult};

pub(super) const LEGACY_AVAILABILITY_MESSAGE: &str = "Availability: unavailable (the running daemon does not provide semantic lifecycle status; run `sudo locald admin setup` to reinstall and restart locald)";

pub(super) const fn section_label(section: ProjectSection) -> &'static str {
    match section {
        ProjectSection::Active => "active",
        ProjectSection::AlwaysOn => "always-on",
        ProjectSection::Recent => "recent",
    }
}

pub(super) fn project_readiness_error(message: impl std::fmt::Display) -> CliError {
    CliError::message(format!("Failed to make project ready: {message}"))
}

pub(super) fn project_superseded_error(result: &EnsureProjectSuperseded) -> CliError {
    let project = result
        .project_name
        .as_deref()
        .unwrap_or_else(|| result.project_path.to_str().unwrap_or("project"));
    let mut message = format!(
        "{project} did not become Ready because its availability is now {}.",
        result.state
    );
    for reason in &result.reasons {
        message.push_str("\n  - ");
        message.push_str(&reason.message);
    }
    CliError::expected(message)
}

fn format_status_time(time: std::time::SystemTime) -> String {
    let time: chrono::DateTime<chrono::Local> = time.into();
    time.format("%Y-%m-%d %H:%M:%S %Z").to_string()
}

pub(super) fn print_ensure_result(result: &EnsureProjectResult, verbose: bool) -> CliResult<()> {
    let project = result
        .project_name
        .as_deref()
        .unwrap_or_else(|| result.project_path.to_str().unwrap_or("project"));
    let pending_publications = result
        .services
        .iter()
        .filter_map(|service| {
            service
                .publication
                .as_ref()
                .filter(|publication| publication.state != PublicationState::Ready)
                .map(|publication| (service, publication))
        })
        .collect::<Vec<_>>();
    let managed_services = result
        .services
        .iter()
        .filter(|service| service.publication.is_none())
        .count();
    if pending_publications.is_empty() {
        cliclack::outro(format!("{project} is Ready"))?;
    } else {
        let count = pending_publications.len();
        let noun = if count == 1 { "service" } else { "services" };
        let verb = if count == 1 { "requires" } else { "require" };
        let owner = if count == 1 { "its" } else { "their" };
        let readiness = if managed_services == 0 {
            format!("{project} is registered")
        } else {
            format!("{project}'s locald-managed services are Ready")
        };
        cliclack::outro(format!(
            "{readiness}; {count} published {noun} still {verb} {owner} owning workflow"
        ))?;
    }
    for url in &result.urls {
        println!("  {url}");
    }
    for (service, publication) in pending_publications {
        println!(
            "  {}: {} — {}",
            service.name, publication.state, publication.explanation
        );
        if let Some(next_step) = &publication.next_step {
            println!("    {next_step}");
        }
    }
    if verbose {
        for service in &result.services {
            if let Some(publication) = &service.publication {
                println!(
                    "  {}: externally managed ({})",
                    service.name, publication.state
                );
            } else {
                println!(
                    "  {}: {} ({})",
                    service.name, service.status, service.health_status
                );
            }
        }
    }
    Ok(())
}

fn print_availability(availability: &ProjectAvailabilityStatus) {
    let desired = if availability.desired { "up" } else { "down" };
    println!("Availability: {} (desired {desired})", availability.state);
    for reason in &availability.reasons {
        println!("  - {}", reason.message);
    }
    if let Some(next_transition_at) = availability.next_transition_at {
        let label = availability_deadline_label(availability);
        println!("{label}: {}", format_status_time(next_transition_at));
    }
}

pub(super) fn availability_deadline_label(
    availability: &ProjectAvailabilityStatus,
) -> &'static str {
    if availability.desired
        && availability.last_error.is_some()
        && !availability_deadline_is_final_demand_expiry(availability)
    {
        "Next retry"
    } else {
        "Next transition"
    }
}

fn availability_deadline_is_final_demand_expiry(availability: &ProjectAvailabilityStatus) -> bool {
    if availability.always_on || availability.paused || availability.demands.is_empty() {
        return false;
    }
    availability
        .demands
        .iter()
        .map(|demand| demand.expires_at)
        .collect::<Option<Vec<_>>>()
        .and_then(|expiries| expiries.into_iter().max())
        == availability.next_transition_at
}

pub(super) fn is_semantic_status_url(url: &str) -> bool {
    let Some((_, remainder)) = url.split_once("://") else {
        return false;
    };
    let authority = remainder.split('/').next().unwrap_or(remainder);
    !matches!(authority, "localhost" | "127.0.0.1" | "[::1]")
        && !authority.starts_with("localhost:")
        && !authority.starts_with("127.0.0.1:")
        && !authority.starts_with("[::1]:")
}

pub(super) fn print_project_status(info: &ProjectStatusInfo) {
    let project = info
        .project_name
        .as_deref()
        .unwrap_or_else(|| info.project_path.to_str().unwrap_or("project"));
    println!("{project}");
    if let Some(availability) = &info.availability {
        print_availability(availability);
    } else {
        println!("{LEGACY_AVAILABILITY_MESSAGE}");
    }
    let urls = info
        .service_details
        .iter()
        .filter_map(|service| service.url.as_deref())
        .filter(|url| is_semantic_status_url(url))
        .collect::<std::collections::BTreeSet<_>>();
    if !urls.is_empty() {
        println!("URLs:");
        for url in urls {
            println!("  {url}");
        }
    }
    if !info.service_details.is_empty() {
        println!("Services:");
        for service in &info.service_details {
            if let Some(publication) = &service.publication {
                println!(
                    "  {}: externally managed ({})",
                    service.name, publication.state
                );
                println!("    Origin: {}", publication.origin);
                println!("    {}", publication.explanation);
                if let Some(next_step) = &publication.next_step {
                    println!("    Next: {next_step}");
                }
            } else {
                println!(
                    "  {}: {} ({})",
                    service.name, service.status, service.health_status
                );
            }
        }
    }
}

pub(super) fn print_project_list(entries: &[ProjectListEntry]) {
    if entries.is_empty() {
        println!("No projects found.");
        return;
    }
    println!("{:<12} {:<14} NAME", "SECTION", "STATE");
    for entry in entries {
        let section = section_label(entry.section);
        let state = entry
            .availability
            .as_ref()
            .map_or_else(|| "Legacy".to_owned(), |status| status.state.to_string());
        let name = entry
            .project_name
            .as_deref()
            .unwrap_or_else(|| entry.project_path.to_str().unwrap_or("project"));
        println!("{section:<12} {state:<14} {name}");
    }
}
