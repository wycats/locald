import { createServer } from "node:http";
import { readFile, stat } from "node:fs/promises";
import { dirname, extname, resolve, sep } from "node:path";
import { fileURLToPath } from "node:url";

const here = dirname(fileURLToPath(import.meta.url));
const buildRoot = resolve(here, "../../../../locald-dashboard/build");
// Two checkouts share the name "shop". "plan" opens a page below its origin.
// "reader" is a failed project whose command names a missing executable.
const checkouts = [
  { name: "shop", path: "/fixture/feature-a/shop", host: "feature-a" },
  { name: "shop", path: "/fixture/feature-b/shop", host: "feature-b" },
  { name: "plan", path: "/fixture/plan", host: "plan" },
  { name: "reader", path: "/fixture/reader", host: "reader" },
];
export const fixtureIds = checkouts.map((_, index) => `00000000-0000-0000-0000-00000000000${index + 1}`);
export const missingExecutable = "/opt/homebrew/Cellar/node/25.8.2/bin/node";
export const failedReadiness =
  "service `reader:reader` failed readiness: runtime stopped before satisfying TCP probe on the assigned endpoint; last readiness was starting (none)";

function managed(index, serviceName, overrides = {}) {
  const { name, path, host } = checkouts[index];
  return {
    name: `${name}:${serviceName}`,
    instance_id: fixtureIds[index],
    service_name: serviceName,
    service_type: "exec",
    pid: 1200 + index,
    port: 3000,
    status: "running",
    url: `https://${serviceName.replaceAll(":", "-")}.${host}.locald-fixture.invalid`,
    connection_url: null,
    domain: null,
    health_status: "healthy",
    health_source: "tcp",
    path,
    workspace: name,
    constellation: null,
    warnings: [],
    ...overrides,
  };
}

export const publicationDefaults = {
  "waiting_for_publisher": {
    "explanation": "The stable service identity is declared, but no external publisher currently fulfills it.",
    "next_step": "Start the service with its owning workflow."
  },
  "checking_endpoint": {
    "explanation": "The owning workflow has published an exact endpoint, but locald has not authorized it for routing yet.",
    "next_step": "Wait for locald to verify the published endpoint."
  },
  "endpoint_unhealthy": {
    "explanation": "The owning workflow is publishing this service, but its exact endpoint is unhealthy.",
    "next_step": "Inspect the owning workflow and its `/api/health` endpoint."
  },
  "ready": {
    "explanation": "The owning workflow is publishing a healthy endpoint through this stable origin.",
    "next_step": null
  },
  "route_paused": {
    "explanation": "The project route is paused; locald is preserving this published origin without routing it.",
    "next_step": "Resume the project to allow its owning workflow to restore publication."
  },
  "instance_missing": {
    "explanation": "The worktree for this published service is missing; locald is preserving its stable origin without routing it.",
    "next_step": "Restore the worktree, or explicitly forget the project if this identity is no longer needed."
  }
};

function published(serviceName, state) {
  const { explanation, next_step: nextStep } = publicationDefaults[state];
  const origin = `https://${serviceName}.published.locald-fixture.invalid`;
  return managed(1, serviceName, {
    service_type: "published",
    status: "externally_managed",
    pid: null,
    port: null,
    // Deliberately different: the canonical publication origin owns navigation.
    url: `http://${serviceName}.endpoint.locald-fixture.invalid:45000`,
    publication: { state, origin, explanation, next_step: nextStep },
  });
}

export function fixtureServices() {
  return [
    managed(0, "web:preview", {
      url: "https://a-deliberately-long-web-service-hostname.feature-a.locald-fixture.invalid",
    }),
    managed(0, "api", { status: "stopped", pid: null, health_status: "unknown" }),
    managed(0, "docs", { status: "building", pid: null, health_status: "unknown" }),
    managed(0, "worker", { service_type: "worker", url: null, port: null }),
    managed(0, "database", { service_type: "postgres", url: null, connection_url: "postgres://fixture.invalid/shop" }),
    managed(1, "web:preview", { url: "http://web.feature-b.locald-fixture.invalid:54406" }),
    published("workbench", "ready"),
    published("storybook", "waiting_for_publisher"),
    published("design", "route_paused"),
    // The app lives below the origin; open_url is the browser destination and
    // url keeps its meaning as the service origin.
    managed(2, "whiteboard", {
      url: "https://plan.locald-fixture.invalid",
      open_url: "https://plan.locald-fixture.invalid/references/design-polish/active-composition-agenda-v1.html",
    }),
    managed(3, "reader", { status: "stopped", pid: null, health_status: "unhealthy" }),
  ];
}

// The daemon sends one record per output line with the newline removed. A
// service running under a terminal keeps the carriage return, so it does here.
function record(service, message, { timestamp = 1788652800, stream = "stdout" } = {}) {
  return { timestamp, service: service.name, instance_id: service.instance_id,
    service_name: service.service_name, stream, message };
}

/** Output a terminal program really produces: controls, color, blank padding and literal escapes. */
export const rawOutput = [
  "\x1b[2J\x1b[H\x1b[33mwarning\x1b[0m: fixture build started\r",
  "\r", "\r", "\r", "\r", "\r",
  "literal \\n and \\x1b[0m stay literal\r",
  "  two leading spaces\tand a tab\r",
];

export function fixtureLogs(services = fixtureServices()) {
  // An app-managed service keeps its own output; locald captures none for it.
  return services.filter((service) => service.service_type !== "published").flatMap((service) => {
    const lines = [`Isolated fixture: ${service.name} in ${service.path}\r`];
    if (service.instance_id === fixtureIds[0] && service.service_name === "web:preview") lines.push(...rawOutput);
    if (service.instance_id === fixtureIds[2]) lines.push(...Array(24).fill("\r"), "VITE ready in 142 ms\r");
    if (service.instance_id === fixtureIds[3]) {
      lines.push("> reader@0.0.0 dev\r", ...Array(3).fill(`sh: ${missingExecutable}: No such file or directory\r`));
    }
    return lines.map((message, index) => record(service, message,
      service.instance_id === fixtureIds[3] ? { timestamp: 1788652800 + index * 300, stream: "stderr" } : {}));
  });
}

function fixtureProjects() {
  return checkouts.map(({ name, path }, index) => {
    const failed = index === 3;
    return {
      project_path: path,
      project_name: name,
      attachments: [],
      is_running: !failed,
      section: failed ? "AlwaysOn" : "Active",
      availability: failed
        ? {
            desired: true,
            state: "failed",
            always_on: true,
            paused: false,
            reasons: [
              { code: "convergence_failed", message: "locald could not bring this project to its desired state." },
              { code: "always_on", message: "Always On policy is enabled." },
            ],
            demands: [],
            last_error: failedReadiness,
            // Always in the future, so the page reports a pending retry.
            next_transition_at: { secs_since_epoch: Math.floor(Date.now() / 1000) + 170, nanos_since_epoch: 0 },
          }
        : { desired: true, state: "ready", always_on: false, paused: false, reasons: [], demands: [] },
    };
  });
}

const mime = {
  ".html": "text/html; charset=utf-8", ".js": "text/javascript; charset=utf-8",
  ".css": "text/css; charset=utf-8", ".json": "application/json", ".svg": "image/svg+xml",
  ".png": "image/png", ".ico": "image/x-icon", ".woff2": "font/woff2",
};

export async function startFixtureServer({ port = 0, root = buildRoot } = {}) {
  await stat(resolve(root, "index.html"));
  let services = fixtureServices();
  let projects = fixtureProjects();
  let logRecords = fixtureLogs(services);
  let requests = [];
  let unexpected = [];
  const streams = new Set();
  const send = (response, status, body) => {
    response.writeHead(status, { "Content-Type": "application/json", "Cache-Control": "no-store" });
    response.end(JSON.stringify(body));
  };
  const event = (response, message) => response.write(`data: ${JSON.stringify(message)}\n\n`);
  const broadcast = (message) => { for (const response of streams) event(response, message); };
  const server = createServer(async (request, response) => {
    const url = new URL(request.url, "http://fixture.invalid");
    try {
      if (request.method === "GET" && url.pathname === "/__fixture/health") return send(response, 200, { fixture: "service-cards" });
      if (request.method === "GET" && url.pathname === "/__fixture/requests") return send(response, 200, { requests, unexpected });
      if (request.method === "POST" && url.pathname === "/__fixture/reset") {
        services = fixtureServices(); projects = fixtureProjects(); logRecords = fixtureLogs(services); requests = []; unexpected = [];
        return send(response, 200, { ok: true });
      }
      if (request.method === "POST" && url.pathname === "/__fixture/draft") {
        let body = "";
        for await (const chunk of request) body += chunk;
        const input = JSON.parse(body);
        const project = projects.find((item) => item.project_path === input.path);
        if (!project) return send(response, 404, { error: "Unknown fixture checkout" });
        project.draft = input.draft;
        return send(response, 200, { ok: true });
      }
      if (request.method === "POST" && ["/api/projects/save-draft", "/api/projects/discard-draft"].includes(url.pathname)) {
        let body = "";
        for await (const chunk of request) body += chunk;
        const input = JSON.parse(body);
        requests.push({ method: request.method, path: url.pathname, body: input });
        const project = projects.find((item) => item.project_path === input.path);
        if (!project?.draft) return send(response, 409, { error: "No draft" });
        if (url.pathname.endsWith("save-draft")) delete project.draft;
        else { projects = projects.filter((item) => item !== project); services = services.filter((item) => item.path !== input.path); }
        return send(response, 200, { ok: true });
      }
      if (request.method === "POST" && url.pathname === "/__fixture/availability") {
        let body = "";
        for await (const chunk of request) body += chunk;
        const input = JSON.parse(body);
        const project = projects.find((item) => item.project_path === input.path);
        if (!project) return send(response, 404, { error: "Unknown fixture checkout" });
        project.availability = input.availability;
        return send(response, 200, { ok: true });
      }
      // Every record sent so far, exactly as sent, for comparison with what the page retained.
      if (request.method === "GET" && url.pathname === "/__fixture/logs") return send(response, 200, logRecords);
      const identified = (item) => item.instance_id === url.searchParams.get("instance") && item.service_name === url.searchParams.get("service");
      if (request.method === "POST" && url.pathname === "/__fixture/log") {
        const service = services.find(identified);
        if (!service) return send(response, 400, { error: "Unknown fixture service" });
        let body = "";
        for await (const chunk of request) body += chunk;
        const input = JSON.parse(body);
        const entry = record(service, input.message, { timestamp: input.timestamp, stream: input.stream });
        logRecords.push(entry);
        broadcast({ type: "Log", data: entry });
        return send(response, 200, entry);
      }
      if (request.method === "POST" && url.pathname === "/__fixture/remove-service") {
        if (!services.some(identified)) return send(response, 400, { error: "Unknown fixture service" });
        services = services.filter((item) => !identified(item));
        broadcast({ type: "ServiceListChanged" });
        return send(response, 200, { ok: true });
      }
      if (request.method === "POST" && url.pathname === "/__fixture/condition") {
        const service = services.find(identified);
        if (!service || service.service_type === "published") return send(response, 400, { error: "Unknown managed fixture service" });
        let body = "";
        for await (const chunk of request) body += chunk;
        const { status, health_status } = JSON.parse(body);
        if (!["running", "stopped", "building"].includes(status) || !["healthy", "unhealthy", "unknown", "starting"].includes(health_status)) return send(response, 400, { error: "Unknown fixture condition" });
        Object.assign(service, { status, health_status });
        broadcast({ type: "ServiceUpdate", data: service });
        return send(response, 200, { ok: true });
      }
      if (request.method === "POST" && url.pathname === "/__fixture/publication") {
        const state = url.searchParams.get("state");
        if (!Object.hasOwn(publicationDefaults, state)) return send(response, 400, { error: "Unknown fixture state" });
        const service = services.find((item) => item.service_name === "storybook");
        service.publication = { ...service.publication, state, ...publicationDefaults[state] };
        broadcast({ type: "ServiceUpdate", data: service });
        return send(response, 200, { ok: true });
      }
      if (request.method === "GET" && url.pathname === "/api/state") return send(response, 200, services);
      if (request.method === "GET" && url.pathname === "/api/projects") return send(response, 200, projects);
      if (request.method === "POST" && url.pathname === "/api/projects/always-on") {
        let body = "";
        for await (const chunk of request) body += chunk;
        const input = JSON.parse(body);
        const project = projects.find((item) => item.project_path === input.path);
        if (!project?.availability || typeof input.enabled !== "boolean") return send(response, 400, { error: "Unknown fixture policy" });
        requests.push({ method: "POST", path: url.pathname, body: input });
        // Match the real enable action: enabling crosses the pause barrier.
        // The UI must require explicit Resume before enabling from a paused view.
        project.availability.always_on = input.enabled;
        if (input.enabled) project.availability.paused = false;
        return send(response, 200, { ok: true });
      }
      if (request.method === "GET" && url.pathname === "/api/events") {
        response.writeHead(200, { "Content-Type": "text/event-stream", "Cache-Control": "no-cache", Connection: "keep-alive" });
        response.flushHeaders();
        streams.add(response);
        event(response, { type: "LogReplayStarted" });
        for (const entry of logRecords) event(response, { type: "Log", data: entry });
        event(response, { type: "LogReplayFinished" });
        const heartbeat = setInterval(() => response.write(": fixture heartbeat\n\n"), 15000);
        response.on("close", () => { clearInterval(heartbeat); streams.delete(response); });
        return;
      }
      const action = url.pathname.match(/^\/api\/instances\/([^/]+)\/services\/([^/]+)\/(start|stop|restart|reset)$/);
      if (request.method === "POST" && action) {
        const [, encodedInstance, encodedName, kind] = action;
        const instance = decodeURIComponent(encodedInstance), name = decodeURIComponent(encodedName);
        const service = services.find((item) => item.instance_id === instance && item.service_name === name);
        if (service && service.service_type !== "published") {
          requests.push({ method: request.method, path: url.pathname, instance_id: instance, service_name: name, action: kind });
          if (kind === "start" || kind === "stop") service.status = kind === "stop" ? "stopped" : "running";
          send(response, 200, { ok: true });
          broadcast({ type: "ServiceUpdate", data: service });
          return;
        }
      }
      if (url.pathname.startsWith("/api/") || request.method !== "GET") {
        unexpected.push({ method: request.method, path: url.pathname });
        return send(response, 501, { error: "Unimplemented isolated fixture request; no request is forwarded." });
      }
      const pathname = decodeURIComponent(url.pathname);
      const file = resolve(root, `.${pathname === "/" ? "/index.html" : pathname}`);
      if (!file.startsWith(`${resolve(root)}${sep}`)) return send(response, 403, { error: "Outside fixture build" });
      const bytes = await readFile(file);
      response.writeHead(200, { "Content-Type": mime[extname(file)] ?? "application/octet-stream", "Cache-Control": "no-store" });
      response.end(bytes);
    } catch (error) {
      send(response, error.code === "ENOENT" ? 404 : 500, { error: String(error) });
    }
  });
  await new Promise((accept, reject) => { server.once("error", reject); server.listen(port, "127.0.0.1", accept); });
  return { server, url: `http://127.0.0.1:${server.address().port}`, close: async () => {
    for (const response of streams) response.end();
    await new Promise((accept, reject) => server.close((error) => error ? reject(error) : accept()));
  } };
}

if (process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  const fixture = await startFixtureServer({ port: Number(process.env.SERVICE_CARD_FIXTURE_PORT ?? 47831) });
  console.log(`Isolated dashboard fixture: ${fixture.url}`);
  console.log("All lifecycle actions are simulated. Destinations use reserved .invalid names and cannot reach live projects.");
  for (const signal of ["SIGINT", "SIGTERM"]) process.once(signal, async () => { await fixture.close(); process.exit(0); });
}
