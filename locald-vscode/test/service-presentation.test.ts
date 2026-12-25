import assert from "node:assert/strict";
import test from "node:test";
import type {
  EnsuredServiceStatus,
  ProjectStatusInfo,
  ServiceStatus,
} from "../src/daemon-client.js";
import {
  dashboardProjectUrl,
  defaultServiceWithOrigin,
  managedLifecycleServices,
  managedServiceHealthSummary,
  matchProjectService,
  openedServiceMessage,
  projectStatusPresentation,
  publicationStateLabel,
  restartedServicesMessage,
  serviceDestination,
  serviceTooltipLines,
  servicesWithStableOrigins,
} from "../src/service-presentation.js";

function service(overrides: Partial<ServiceStatus> = {}): ServiceStatus {
  return {
    name: "example:web",
    service_name: "web",
    url: "https://example.localhost",
    port: 3000,
    status: "running",
    health_status: "Healthy",
    health_source: "None",
    domain: "example.localhost",
    service_type: "exec",
    warnings: [],
    ...overrides,
  };
}

const published = service({
  name: "example:workbench",
  service_name: "workbench",
  service_type: "published",
  status: "externally_managed",
  health_status: "Unknown",
  port: null,
  domain: "workbench.example.localhost",
  url: "https://workbench.example.localhost",
  publication: {
    state: "waiting_for_publisher",
    origin: "https://workbench.example.localhost",
    explanation: "Waiting for an external owner.",
    next_step: "Start it through the owning workflow.",
  },
});

function statusInfo(
  overrides: Partial<ProjectStatusInfo> = {},
): ProjectStatusInfo {
  return {
    project_path: "/work/example",
    project_name: "example",
    services: ["example:web"],
    service_details: [service()],
    is_running: true,
    availability: {
      always_on: false,
      demands: [],
      desired: true,
      paused: false,
      reasons: [],
      state: "ready",
    },
    ...overrides,
  };
}

test("published identities do not lower managed health", () => {
  assert.deepEqual(managedServiceHealthSummary([service(), published]), {
    total: 1,
    healthy: 1,
    published: 1,
  });
});

test("published stable origins remain openable while no publisher is active", () => {
  assert.deepEqual(servicesWithStableOrigins([published]), [published]);
});

test("serviceDestination honors publication origin, open_url, url, and sandbox ports", () => {
  assert.equal(
    serviceDestination(
      service({
        url: "https://example.localhost",
        open_url: "https://example.localhost/app",
      }),
    ),
    "https://example.localhost/app",
  );
  const sandbox = service({
    ...published,
    domain: "workbench.example.localhost",
    url: "https://workbench.example.localhost:8443",
    publication: {
      ...published.publication!,
      origin: "https://workbench.example.localhost:8443",
    },
  });
  assert.equal(
    serviceDestination(sandbox),
    "https://workbench.example.localhost:8443",
  );
});

test("publicationStateLabel matches dashboard terminology", () => {
  assert.equal(publicationStateLabel("waiting_for_publisher"), "Waiting for app");
  assert.equal(publicationStateLabel("checking_endpoint"), "Checking connection");
  assert.equal(publicationStateLabel("endpoint_unhealthy"), "Unavailable");
  assert.equal(publicationStateLabel("ready"), "Ready");
  assert.equal(publicationStateLabel("route_paused"), "Paused");
  assert.equal(publicationStateLabel("instance_missing"), "Worktree missing");
});

test("published tooltips explain state and next step", () => {
  assert.deepEqual(serviceTooltipLines(published), [
    "◇ example:workbench  https://workbench.example.localhost — Waiting for app",
    "  Waiting for an external owner.",
    "  Next: Start it through the owning workflow.",
  ]);
});

test("projectStatusPresentation renders lifecycle states truthfully without warning on pause", () => {
  const paused = projectStatusPresentation(
    statusInfo({
      is_running: false,
      service_details: [service({ status: "stopped", health_status: "Unknown" })],
      availability: {
        always_on: false,
        demands: [],
        desired: false,
        paused: true,
        reasons: [],
        state: "paused",
      },
    }),
  );
  assert.equal(paused.text, "$(debug-pause) example · paused");
  assert.match(paused.tooltip, /stays paused until you explicitly resume/i);

  const starting = projectStatusPresentation(
    statusInfo({
      availability: {
        always_on: false,
        demands: [],
        desired: true,
        paused: false,
        reasons: [],
        state: "starting",
      },
    }),
  );
  assert.equal(starting.text, "$(sync~spin) example · starting");

  const draft = projectStatusPresentation(
    statusInfo({
      draft: { configuration: "pnpm dev" },
    }),
  );
  assert.equal(draft.text, "$(server) example · 1 managed · draft");
  assert.match(draft.tooltip, /locald try draft/);
});

test("dashboardProjectUrl links by canonical project path for worktree disambiguation", () => {
  assert.equal(
    dashboardProjectUrl("/work/repo.worktrees/feat"),
    "https://locald.localhost/?project=%2Fwork%2Frepo.worktrees%2Ffeat",
  );
  assert.equal(dashboardProjectUrl(), "https://locald.localhost");
});

test("opening a published origin reports its current availability", () => {
  assert.equal(
    openedServiceMessage(published),
    "Opened the stable origin https://workbench.example.localhost. Waiting for an external owner. Next: Start it through the owning workflow.",
  );
});

test("default open prefers a managed ready service over waiting publication guidance", () => {
  const managed: EnsuredServiceStatus = {
    name: "example:web",
    service_type: "exec",
    status: "running",
    health_status: "Healthy",
    url: "https://example.localhost",
  };
  assert.equal(
    defaultServiceWithOrigin([
      {
        name: published.name,
        service_type: published.service_type,
        status: published.status,
        health_status: published.health_status,
        url: published.url ?? undefined,
        publication: published.publication,
      },
      managed,
    ]),
    managed,
  );
});

test("published-only projects expose no managed restart targets", () => {
  const publishedEnsured: EnsuredServiceStatus = {
    name: published.name,
    service_type: published.service_type,
    status: published.status,
    health_status: published.health_status,
    url: published.url ?? undefined,
    publication: published.publication,
  };
  assert.deepEqual(managedLifecycleServices([publishedEnsured]), []);
  assert.equal(
    restartedServicesMessage(
      [publishedEnsured],
      ["https://workbench.example.localhost"],
    ),
    "No locald-managed services were restarted. 1 published service remains owned by the external workflow. https://workbench.example.localhost",
  );
});

test("matchProjectService resolves structured service_name without colon-suffix collisions", () => {
  const apiWorker = service({
    name: "alpha:api:worker",
    service_name: "api:worker",
  });
  const plainWorker = service({
    name: "alpha:worker",
    service_name: "worker",
  });

  assert.equal(
    matchProjectService([apiWorker, plainWorker], "worker"),
    plainWorker,
  );
  assert.equal(
    matchProjectService([apiWorker, plainWorker], "api:worker"),
    apiWorker,
  );
  assert.equal(
    matchProjectService([apiWorker, plainWorker], "alpha:api:worker"),
    apiWorker,
  );
  const withoutLocal = [
    { name: "alpha:api:worker" },
    { name: "alpha:worker" },
  ];
  assert.equal(matchProjectService(withoutLocal, "worker"), withoutLocal[1]);
});
