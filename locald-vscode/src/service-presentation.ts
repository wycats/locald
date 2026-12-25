import type {
  EnsuredServiceStatus,
  ProjectLifecycleState,
  ProjectStatusInfo,
  PublicationState,
  PublicationStatus,
  ServiceStatus,
} from "./daemon-client.js";

export function matchProjectService<
  T extends { name: string; service_name?: string | null },
>(services: readonly T[], selector: string): T | undefined {
  // 1. Exact full-name match (e.g. "alpha:api:worker").
  const exactFull = services.find((candidate) => candidate.name === selector);
  if (exactFull) {
    return exactFull;
  }
  // 2. Exact structured local `service_name` match (safe when local names contain colons).
  const exactLocal = services.find(
    (candidate) => candidate.service_name === selector,
  );
  if (exactLocal) {
    return exactLocal;
  }
  // 3. Fallback for projections without `service_name` (e.g. EnsuredServiceStatus):
  // split only on the first `:` (the project:service delimiter), not arbitrary suffixes.
  return services.find((candidate) => {
    if (candidate.service_name != null) {
      return false;
    }
    const firstColon = candidate.name.indexOf(":");
    return firstColon >= 0 && candidate.name.slice(firstColon + 1) === selector;
  });
}

type ServiceIdentityLike = Pick<
  ServiceStatus,
  "name" | "service_name" | "service_type"
>;

export function isPublishedService(
  service: Pick<ServiceStatus, "service_type">,
): boolean {
  return service.service_type === "published";
}

export function managedLifecycleServices<
  T extends Pick<ServiceStatus, "service_type">,
>(services: readonly T[]): T[] {
  return services.filter((service) => !isPublishedService(service));
}

export function serviceDisplayName(
  service: Pick<ServiceIdentityLike, "name" | "service_name">,
): string {
  if (service.service_name) {
    return service.service_name;
  }
  const firstColon = service.name.indexOf(":");
  return firstColon >= 0 ? service.name.slice(firstColon + 1) : service.name;
}

export function managedServiceHealthSummary(services: readonly ServiceStatus[]): {
  total: number;
  healthy: number;
  published: number;
} {
  const managed = managedLifecycleServices(services);
  return {
    total: managed.length,
    healthy: managed.filter((service) => service.health_status === "Healthy")
      .length,
    published: services.length - managed.length,
  };
}

export function serviceDestination(
  service: Pick<ServiceStatus, "publication" | "open_url" | "url" | "domain">,
): string | undefined {
  return (
    service.publication?.origin ??
    service.open_url ??
    service.url ??
    service.domain ??
    undefined
  );
}

export function serviceOpenUrl(
  service: Pick<ServiceStatus, "publication" | "open_url" | "url">,
): string | undefined {
  return service.publication?.origin ?? service.open_url ?? service.url ?? undefined;
}

export function servicesWithStableOrigins(
  services: readonly ServiceStatus[],
): ServiceStatus[] {
  return services.filter(
    (service) =>
      serviceOpenUrl(service) !== undefined &&
      (service.status === "running" || isPublishedService(service)),
  );
}

/**
 * Aligned with `locald-dashboard/src/lib/service-presentation.ts` so every
 * surface uses the same vocabulary for published services.
 */
export function publicationStateLabel(state: PublicationState): string {
  switch (state) {
    case "waiting_for_publisher":
      return "Waiting for app";
    case "checking_endpoint":
      return "Checking connection";
    case "endpoint_unhealthy":
      return "Unavailable";
    case "ready":
      return "Ready";
    case "route_paused":
      return "Paused";
    case "instance_missing":
      return "Worktree missing";
  }
}

export function serviceTooltipLines(service: ServiceStatus): string[] {
  const origin = serviceDestination(service);
  const url = origin ? `  ${origin}` : "";
  if (service.publication) {
    const lines = [
      `◇ ${service.name}${url} — ${publicationStateLabel(service.publication.state)}`,
      `  ${service.publication.explanation}`,
    ];
    if (service.publication.next_step) {
      lines.push(`  Next: ${service.publication.next_step}`);
    }
    return lines;
  }
  const icon = service.status === "running" ? "●" : "○";
  return [`${icon} ${service.name}${url}`];
}

export function dashboardProjectUrl(projectPath?: string): string {
  return projectPath
    ? `https://locald.localhost/?project=${encodeURIComponent(projectPath)}`
    : "https://locald.localhost";
}

export interface ProjectStatusBarPresentation {
  text: string;
  tooltip: string;
}

export function projectStatusPresentation(
  info: ProjectStatusInfo,
): ProjectStatusBarPresentation {
  const name = info.project_name ?? "locald";
  const services = info.service_details ?? [];
  const summary = managedServiceHealthSummary(services);
  const total = services.length === 0 ? info.services.length : summary.total;
  const healthy = summary.healthy;
  const published = summary.published;
  const state: ProjectLifecycleState | undefined = info.availability?.state;

  const text = formatProjectStatusBarText(
    name,
    state,
    total,
    healthy,
    published,
    info.draft != null,
  );
  const tooltip = buildProjectStatusTooltip(name, services, info);
  return { text, tooltip };
}

function formatProjectStatusBarText(
  name: string,
  state: ProjectLifecycleState | undefined,
  total: number,
  healthy: number,
  published: number,
  isDraft: boolean,
): string {
  const draftSuffix = isDraft ? " · draft" : "";

  switch (state) {
    case "paused":
      return `$(debug-pause) ${name} · paused`;
    case "stopped":
      return `$(circle-outline) ${name} · stopped`;
    case "cooling_down":
      return `$(clock) ${name} · cooling down`;
    case "verifying":
    case "starting":
      return `$(sync~spin) ${name} · starting`;
    case "failed":
      return `$(warning) ${name} · failed`;
    case "missing":
      return `$(warning) ${name} · missing`;
    case "degraded":
      return total > 0
        ? `$(warning) ${name} · ${healthy}/${total} managed`
        : `$(warning) ${name} · degraded`;
    case "ready":
    case undefined:
      if (total === 0 && published === 0) {
        return `$(server) ${name}${draftSuffix}`;
      }
      if (total === 0) {
        return `$(server) ${name} · ${published} published`;
      }
      if (healthy === total) {
        const publishedSuffix =
          published > 0 ? ` · ${published} published` : "";
        return `$(server) ${name} · ${total} managed${publishedSuffix}${draftSuffix}`;
      }
      return `$(warning) ${name} · ${healthy}/${total} managed`;
  }
}

function buildProjectStatusTooltip(
  name: string,
  services: readonly ServiceStatus[],
  info: ProjectStatusInfo,
): string {
  const lines: string[] = [
    info.draft ? `${name} (unsaved locald try draft)` : name,
  ];
  const availability = info.availability;
  if (availability) {
    if (availability.paused) {
      lines.push("Paused — stays paused until you explicitly resume.");
    } else if (availability.always_on) {
      lines.push("Always On is enabled.");
    } else if (availability.state === "cooling_down") {
      lines.push("Cooling down after editor demand ended.");
    } else if (availability.state === "stopped") {
      lines.push("Stopped.");
    } else {
      lines.push("Running for this VS Code window.");
    }
    if (availability.last_error) {
      lines.push(`Last error: ${availability.last_error}`);
    }
    for (const reason of availability.reasons) {
      if (reason.message) {
        lines.push(`- ${reason.message}`);
      }
    }
  }
  if (services.length > 0 || info.services.length > 0) {
    lines.push("");
    for (const service of services) {
      lines.push(...serviceTooltipLines(service));
    }
    if (services.length === 0) {
      for (const serviceName of info.services) {
        lines.push(`● ${serviceName}`);
      }
    }
  }
  return lines.join("\n");
}

export function openedServiceMessage(service: {
  url?: string | null;
  open_url?: string | null;
  publication?: PublicationStatus | null;
}): string {
  const url =
    service.publication?.origin ??
    service.open_url ??
    service.url ??
    "the service origin";
  if (!service.publication) {
    return `Opened ${url} in browser.`;
  }

  const nextStep = service.publication.next_step
    ? ` Next: ${service.publication.next_step}`
    : "";
  return `Opened the stable origin ${url}. ${service.publication.explanation}${nextStep}`;
}

export function defaultServiceWithOrigin(
  services: readonly EnsuredServiceStatus[],
): EnsuredServiceStatus | undefined {
  return (
    services.find((service) => service.url && !isPublishedService(service)) ??
    services.find(
      (service) => service.url && service.publication?.state === "ready",
    ) ??
    services.find((service) => service.url)
  );
}

export function restartedServicesMessage(
  services: readonly Pick<ServiceStatus, "service_type">[],
  urls: readonly string[],
): string {
  const published = services.filter((service) =>
    isPublishedService(service),
  ).length;
  const managed = managedLifecycleServices(services).length;
  const publicationNote =
    published > 0
      ? ` ${published} published service${published === 1 ? " remains" : "s remain"} owned by the external workflow.`
      : "";
  const origins = urls.length > 0 ? ` ${urls.join(" ")}` : "";
  const outcome =
    managed > 0
      ? "Managed services restarted and ready."
      : "No locald-managed services were restarted.";
  return `${outcome}${publicationNote}${origins}`;
}
