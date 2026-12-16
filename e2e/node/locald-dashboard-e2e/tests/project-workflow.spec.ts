import { readFile } from "node:fs/promises";
import { test, expect, type Locator, type Page } from "@playwright/test";

// The everyday workflow in the isolated fixture: choose a project or one of its
// services, read only that checkout's output, open the app, watch several
// services side by side and come back, and understand a failure. Sidebar row
// details (menus, addresses, geometry) live in service-cards.spec.ts.
//
// Fixture checkouts (scripts/service-card-fixture.mjs): two named "shop", one
// "plan" whose app lives below its origin, and a failed "reader".
const checkout = (index: number, path: string) => ({
  path,
  service: (name: string) => `00000000-0000-0000-0000-00000000000${index + 1}/${name}`,
});
const shopA = checkout(0, "/fixture/feature-a/shop");
const shopB = checkout(1, "/fixture/feature-b/shop");
const plan = checkout(2, "/fixture/plan");
const reader = checkout(3, "/fixture/reader");
const serviceRows = 11;
type Checkout = typeof shopA;

const params = (page: Page) => new URL(page.url()).searchParams;
const sidebarProject = (page: Page, { path }: Checkout) => page.locator(`.rack-group-header[data-project-path="${path}"] .group-title`);
const sidebarRow = (page: Page, identity: string) => page.locator(`[data-testid="service-row"][data-service-key="${identity}"]`);
const sidebarService = (page: Page, identity: string) => sidebarRow(page, identity).locator(".service-select");
const pane = (page: Page) => page.locator(".project-view");
const paneRow = (page: Page, name: string) => pane(page).locator(".service-row").filter({ has: page.getByText(name, { exact: true }) });
const expandLogs = (page: Page) => pane(page).getByRole("button", { name: "Expand logs", exact: true });
const logs = (page: Page) => page.getByRole("region", { name: /^Logs for / });
const logToolbar = (page: Page) => logs(page).locator(".log-toolbar");
const showAllServices = (page: Page) => logs(page).getByRole("button", { name: "Show all services", exact: true });
const monitoring = (page: Page) => page.getByTestId("deck");
const card = (page: Page, name: string) => monitoring(page).getByRole("region", { name, exact: true });
const addToMonitoring = (page: Page) => page.getByRole("combobox", { name: "Add a service to monitoring" });
const backFromMonitoring = (page: Page) => page.locator("#monitoring-return");

/** Every terminal in the monitoring view has been created and has stopped guarding focus. */
async function terminalsReady(page: Page, count: number) {
  await expect(monitoring(page).locator(".terminal-card")).toHaveCount(count);
  await expect.poll(() => monitoring(page).locator(".terminal-container").evaluateAll(
    (containers) => containers.filter((container) => container.querySelector("canvas") && !(container as HTMLElement).inert).length,
  )).toBe(count);
}

type LogRecord = { instance_id: string; service_name: string; message: string; timestamp: number; stream: string };
async function sentRecords(page: Page, identity: string): Promise<LogRecord[]> {
  const records: LogRecord[] = await (await page.request.get("/__fixture/logs")).json();
  return records.filter((record) => `${record.instance_id}/${record.service_name}` === identity);
}
async function emit(page: Page, identity: string, message: string, metadata: { timestamp?: number; stream?: string } = {}) {
  const [instance, service] = [identity.slice(0, 36), identity.slice(37)];
  const response = await page.request.post(`/__fixture/log?instance=${instance}&service=${encodeURIComponent(service)}`, { data: { message, ...metadata } });
  expect(response.ok()).toBe(true);
}
async function lifecycleRequests(page: Page) {
  return (await (await page.request.get("/__fixture/requests")).json()).requests;
}
const logOptions = (page: Page) => logs(page).getByRole("button", { name: "Log options", exact: true });
const rawToggle = (page: Page) => logs(page).getByRole("checkbox", { name: "Raw output", exact: true });
async function setRaw(page: Page, enabled: boolean) {
  await logOptions(page).click();
  await rawToggle(page).setChecked(enabled);
  await page.keyboard.press("Escape");
}
async function download(page: Page) {
  await logOptions(page).click();
  const started = page.waitForEvent("download");
  await logs(page).getByRole("button", { name: "Download JSON", exact: true }).click();
  const file = await started;
  return { name: file.suggestedFilename(), history: JSON.parse(await readFile(await file.path(), "utf8")) };
}
const overlaps = (a: { x: number; y: number; width: number; height: number }, b: typeof a) =>
  Math.min(a.x + a.width, b.x + b.width) - Math.max(a.x, b.x) > 0.5 && Math.min(a.y + a.height, b.y + b.height) - Math.max(a.y, b.y) > 0.5;
async function expectClear(of: Locator, ...others: Locator[]) {
  const box = (await of.boundingBox())!;
  for (const other of others) expect(overlaps(box, (await other.boundingBox())!)).toBe(false);
}

/** The whole keyboard focus ring must fit within every ancestor that clips it. */
async function expectUnclippedFocus(control: Locator) {
  await expect(control).toBeFocused();
  const clippedBy = await control.evaluate((element) => {
    const style = getComputedStyle(element);
    const outset = parseFloat(style.outlineWidth) + parseFloat(style.outlineOffset);
    const box = element.getBoundingClientRect();
    const clipped: string[] = [];
    for (let parent = element.parentElement; parent; parent = parent.parentElement) {
      const bounds = parent.getBoundingClientRect();
      const parentStyle = getComputedStyle(parent);
      const x = parentStyle.overflowX !== "visible" && (box.left - outset < bounds.left - 0.5 || box.right + outset > bounds.right + 0.5);
      const y = parentStyle.overflowY !== "visible" && (box.top - outset < bounds.top - 0.5 || box.bottom + outset > bounds.bottom + 0.5);
      if (x || y) clipped.push(parent.className || parent.tagName);
    }
    return clipped;
  });
  expect(clippedBy).toEqual([]);
}

test.beforeEach(async ({ page, context, request, baseURL }) => {
  await request.post("/__fixture/reset");
  // Only this fixture's origin reaches the network. Reserved .invalid service
  // destinations are answered here, including the first request of a new tab.
  await context.route("**/*", async (route) => {
    const url = new URL(route.request().url());
    if (url.origin === baseURL || !["http:", "https:"].includes(url.protocol)) {
      await route.continue();
    } else if (url.hostname.endsWith(".locald-fixture.invalid")) {
      await route.fulfill({ status: 200, contentType: "text/html", body: "<!doctype html><title>Isolated fixture destination</title><p>Mock service destination; no live service was contacted.</p>" });
    } else {
      await route.abort("blockedbyclient");
      throw new Error(`Unexpected external request: ${url.origin}${url.pathname}`);
    }
  });
  await page.goto("/");
  await expect(page.locator("body")).toHaveAttribute("data-sse-connected", "true");
  await expect(page.getByTestId("service-row")).toHaveCount(serviceRows);
});

test.afterEach(async ({ request }) => {
  // Anything the fixture does not simulate fails the test; nothing reaches locald.
  const recorded = await (await request.get("/__fixture/requests")).json();
  expect(recorded.unexpected).toEqual([]);
});

test.describe("choosing a service", () => {
  for (const width of [1280, 800]) test(`one icon conveys service health without changing selection at ${width}px`, async ({ page }) => {
    await page.setViewportSize({ width, height: 1000 });
    const web = sidebarService(page, shopA.service("web:preview"));
    const api = sidebarService(page, shopA.service("api"));
    const docs = sidebarService(page, shopA.service("docs"));
    const failed = sidebarProject(page, reader);
    const app = sidebarService(page, shopB.service("workbench"));
    await expect(page.locator(".service-dot")).toHaveCount(0);
    await expect(web.locator("svg.lucide-terminal")).toBeVisible();
    await expect(web.locator("svg")).toHaveCount(1);
    const green = "rgb(125, 203, 163)";
    const red = "rgb(233, 167, 158)";
    await expect(web.locator("svg")).toHaveCSS("color", green);
    await expect(api.locator("svg.lucide-terminal")).toBeVisible();
    await expect(api.locator(".service-state")).toHaveText("Stopped");
    await expect(api.locator("svg")).toHaveCSS("color", "rgb(133, 133, 143)");
    await expect(docs.locator("svg")).toHaveCSS("color", "rgb(217, 187, 118)");
    await expect(docs.locator(".service-state")).toHaveText("Building");
    await expect(failed.locator("svg.lucide-circle-alert")).toBeVisible();
    await expect(failed.locator("svg.lucide-circle-alert")).toHaveCSS("color", red);
    await expect(failed.locator(".service-state")).toHaveText("Failed");
    await expect(app.locator("svg.lucide-app-window")).toBeVisible();
    await expect(app.locator("svg")).toHaveCount(1);
    const labels = await Promise.all([web, api, docs, app].map(control => control.locator(".service-label").boundingBox()));
    expect(new Set(labels.map(box => box!.x)).size).toBe(1);
    await web.locator("svg").click();
    await expect(web).toHaveAttribute("aria-current", "true");
    await expect(web.locator("svg")).toHaveCSS("color", green);
    await expect(web).toBeFocused();
    const update = async (status: string, health_status: string) => {
      const identity = shopA.service("web:preview");
      const response = await page.request.post(`/__fixture/condition?instance=${identity.slice(0, 36)}&service=${encodeURIComponent(identity.slice(37))}`, { data: { status, health_status } });
      expect(response.ok()).toBe(true);
    };
    await update("running", "unhealthy");
    await expect(web.locator("svg.lucide-circle-alert")).toBeVisible();
    await expect(web.locator("svg")).toHaveCSS("color", red);
    await expect(web.locator(".service-state")).toHaveText("Unhealthy");
    await expect(web).toHaveAttribute("aria-current", "true");
    await expect(web).toBeFocused();
    await update("stopped", "unknown");
    await expect(web.locator("svg.lucide-terminal")).toBeVisible();
    await expect(web.locator(".service-state")).toHaveText("Stopped");
    await expect(web.locator("svg")).toHaveCSS("color", "rgb(133, 133, 143)");
    await expect(web).toBeFocused();
    await expect(logToolbar(page)).toContainText("web:preview");
    // A later recovery must not pull focus back from the log controls.
    await logOptions(page).focus();
    await update("running", "healthy");
    await expect(web.locator("svg")).toHaveCSS("color", green);
    await expect(logOptions(page)).toBeFocused();
    expect(await lifecycleRequests(page)).toEqual([]);
  });

  test("the sidebar log glyph and service name are one selection action", async ({ page }) => {
    const selectedRow = page.locator('.rack [data-rack-nav][aria-current]');
    const marker = (control: Locator) => control.evaluate((element) => {
      const style = getComputedStyle(element, "::before");
      return {
        content: style.content,
        x: element.getBoundingClientRect().x + parseFloat(style.left),
        width: style.width,
        height: style.height,
        radius: style.borderRadius,
      };
    });
    await sidebarProject(page, shopA).click();
    await expect(selectedRow).toHaveCount(1);
    const projectMarker = await marker(sidebarProject(page, shopA));
    expect(projectMarker).toMatchObject({ content: '\"\"', width: "2px", height: "16px", radius: "0px" });
    const row = sidebarRow(page, shopA.service("api"));
    const choose = sidebarService(page, shopA.service("api"));
    await expect(choose.locator("svg")).toBeVisible();
    await expect(row.getByRole("checkbox")).toHaveCount(0);
    await choose.locator("svg").click();
    await expect(choose).toHaveAttribute("aria-current", "true");
    await expect(selectedRow).toHaveCount(1);
    await expect(sidebarProject(page, shopA)).not.toHaveAttribute("aria-current");
    const serviceMarker = await marker(choose);
    expect(serviceMarker).toEqual(projectMarker);
    // Hovering or selecting changes type and the gutter mark, never a row box.
    await expect(row).toHaveCSS("background-color", "rgba(0, 0, 0, 0)");
    await expect(row).toHaveCSS("box-shadow", "none");
    await expect(sidebarProject(page, shopA).locator("..").locator("..")).toHaveCSS("background-color", "rgba(0, 0, 0, 0)");
    await expect(logToolbar(page)).toContainText("api");
    expect(params(page).get("service")).toBe(shopA.service("api"));
    const selectedAddress = page.url();
    await choose.getByText("api", { exact: true }).click();
    expect(page.url()).toBe(selectedAddress);
    await expect(monitoring(page)).toHaveCount(0);
    expect(await lifecycleRequests(page)).toEqual([]);
  });

  for (const width of [1280, 800]) test(`scope, Show all, Expand and options remain distinct at ${width}px`, async ({ page }) => {
    await page.setViewportSize({ width, height: 1000 });
    await sidebarService(page, shopA.service("web:preview")).click();
    await expect(logToolbar(page)).toContainText("web:preview");
    await expect(showAllServices(page)).toBeVisible();
    await expect(expandLogs(page)).toBeVisible();
    await expectClear(showAllServices(page), expandLogs(page), logOptions(page));
    await expectClear(expandLogs(page), logOptions(page));
    await setRaw(page, true);
    await expectUnclippedFocus(logOptions(page));
    const rawIndicator = logs(page).getByRole("button", { name: "Raw output on. Return to readable logs", exact: true });
    await expectClear(showAllServices(page), expandLogs(page), rawIndicator, logOptions(page));
    await expectClear(expandLogs(page), rawIndicator, logOptions(page));
    expect(await page.evaluate(() => document.documentElement.scrollWidth > window.innerWidth)).toBe(false);
    await showAllServices(page).press("Space");
    await expect(logToolbar(page)).toContainText("All services");
    expect(await logToolbar(page).evaluate((element) => element.contains(document.activeElement))).toBe(true);
    await expectUnclippedFocus(expandLogs(page));
    await expect(rawIndicator).toBeVisible();
    expect(await lifecycleRequests(page)).toEqual([]);
  });

  test("keeps its checkout on screen and shows only that service's output", async ({ page }) => {
    await sidebarService(page, shopA.service("web:preview")).click();
    await expect(pane(page).getByRole("heading", { name: "shop", exact: true })).toBeVisible();
    await expect(pane(page).getByText(shopA.path, { exact: true })).toBeVisible();
    await expect(pane(page).getByText("Ready", { exact: true })).toBeVisible();
    await expect(monitoring(page)).toHaveCount(0);
    await expect(page).toHaveTitle("shop (feature-a/shop) · Locald");
    expect(params(page).get("project")).toBe(shopA.path);
    expect(params(page).get("service")).toBe(shopA.service("web:preview"));
    expect(params(page).get("monitor")).toBeNull();
    await expect(logs(page)).toContainText("Isolated fixture: shop:web:preview in /fixture/feature-a/shop");
    await expect(logs(page)).not.toContainText("shop:api");
    await expect(logs(page)).not.toContainText("/fixture/feature-b/shop");
    // The sidebar makes the choice; the log heading names its result.
    await expect(sidebarService(page, shopA.service("web:preview"))).toHaveAttribute("aria-current", "true");
    await expect(logToolbar(page)).toContainText("web:preview");
    await expect(logs(page).getByRole("combobox")).toHaveCount(0);
    await expect(pane(page).getByRole("button", { name: /^Monitor / })).toHaveCount(0);
    await sidebarService(page, shopA.service("api")).click();
    await expect(sidebarService(page, shopA.service("api"))).toHaveAttribute("aria-current", "true");
    await expect(logToolbar(page)).toContainText("api");
    await expect(sidebarService(page, shopA.service("web:preview"))).not.toHaveAttribute("aria-current");
    await expect(logs(page)).toContainText("Isolated fixture: shop:api in /fixture/feature-a/shop");
    await expect(logs(page)).not.toContainText("shop:web:preview");
    // All services means all of this checkout's services, and no other checkout's.
    await showAllServices(page).press("Enter");
    await expect.poll(() => params(page).get("service")).toBeNull();
    await expect(logToolbar(page)).toContainText("All services");
    await expect(showAllServices(page)).toHaveCount(0);
    // The button disappears, but keyboard position remains in the log controls.
    expect(await logToolbar(page).evaluate((element) => element.contains(document.activeElement))).toBe(true);
    for (const name of ["web:preview", "api", "docs", "worker", "database"]) {
      await expect(logs(page)).toContainText(`Isolated fixture: shop:${name} in /fixture/feature-a/shop`);
    }
    await expect(logs(page)).not.toContainText("/fixture/feature-b/shop");
    await expect(page.locator(".rack-list .service-select[aria-current]")).toHaveCount(0);
    await expect(sidebarProject(page, shopA)).toHaveAttribute("aria-current", "page");
    expect(await lifecycleRequests(page)).toEqual([]);
  });

  test("two checkouts with the same name keep separate output as new lines arrive", async ({ page }) => {
    await sidebarService(page, shopA.service("web:preview")).click();
    await emit(page, shopB.service("web:preview"), "new line from feature-b\r");
    await emit(page, shopA.service("web:preview"), "new line from feature-a\r");
    await expect(logs(page)).toContainText("new line from feature-a");
    await expect(logs(page)).not.toContainText("new line from feature-b");
    await sidebarService(page, shopB.service("web:preview")).click();
    await expect(pane(page).getByText(shopB.path, { exact: true })).toBeVisible();
    await expect(page).toHaveTitle("shop (feature-b/shop) · Locald");
    await expect(logs(page)).toContainText("Isolated fixture: shop:web:preview in /fixture/feature-b/shop");
    await expect(logs(page)).toContainText("new line from feature-b");
    await expect(logs(page)).not.toContainText("feature-a");
    // The project heading alone shows the same checkout's output, still without its namesake's.
    await sidebarProject(page, shopA).click();
    await expect.poll(() => params(page).get("service")).toBeNull();
    await expect(logs(page)).toContainText("new line from feature-a");
    await expect(logs(page)).not.toContainText("feature-b");
  });

  test("a selected service that stops being reported stays empty instead of showing other services", async ({ page }) => {
    await sidebarService(page, shopA.service("api")).click();
    await expect(logs(page)).toContainText("Isolated fixture: shop:api");
    const removed = await page.request.post(`/__fixture/remove-service?instance=${shopA.service("api").slice(0, 36)}&service=api`);
    expect(removed.ok()).toBe(true);
    const unavailable = async () => {
      await expect(sidebarRow(page, shopA.service("api"))).toHaveCount(0);
      await expect(logs(page)).toContainText("The selected service is not currently reported.");
      await expect(logs(page).locator(".log-line")).toHaveCount(0);
      await expect(logs(page)).not.toContainText("Isolated fixture");
      await expect(logToolbar(page)).toContainText("Selected service unavailable");
      expect(await expandLogs(page).count() === 0 || !(await expandLogs(page).isEnabled())).toBe(true);
      expect(params(page).get("service")).toBe(shopA.service("api"));
      await expect(pane(page).getByText(shopA.path, { exact: true })).toBeVisible();
    };
    await unavailable();
    // The scope is part of the address, so it survives a reload unchanged.
    await page.reload();
    await expect(page.getByTestId("service-row")).toHaveCount(serviceRows - 1);
    await unavailable();
    // Widening the scope is the reader's decision.
    await showAllServices(page).click();
    await expect(logs(page)).toContainText("Isolated fixture: shop:web:preview in /fixture/feature-a/shop");
    await expect(logToolbar(page)).not.toContainText("Selected service unavailable");
  });

  test("an app-managed service leads to its project and says where its output lives", async ({ page }) => {
    await sidebarService(page, shopB.service("storybook")).click();
    await expect(pane(page).getByText(shopB.path, { exact: true })).toBeVisible();
    await expect(pane(page)).toContainText("Logs are managed by the application running this service.");
    await expect(pane(page)).not.toContainText("Isolated fixture");
    await expect(expandLogs(page)).toHaveCount(0);
    await expect(paneRow(page, "storybook")).toContainText("App-managed");
    await expect(paneRow(page, "storybook").getByRole("button", { name: /^(Monitor|Start|Stop|Restart|Reset) / })).toHaveCount(0);
    await pane(page).getByRole("button", { name: "View all managed logs" }).click();
    await expect(logs(page)).toContainText("Isolated fixture: shop:web:preview in /fixture/feature-b/shop");
    await expect(logs(page)).not.toContainText("feature-a");
  });

  test("All project logs leaves the project", async ({ page }) => {
    await sidebarProject(page, plan).click();
    await expect(page).toHaveTitle("plan · Locald");
    await page.getByRole("button", { name: "All project logs", exact: true }).click();
    await expect(page.getByTestId("stream")).toBeVisible();
    await expect(pane(page)).toHaveCount(0);
    await expect(page).toHaveTitle("Locald");
    expect(page.url()).not.toContain("project=");
  });
});

test.describe("keyboard", () => {
  test("Enter and Space choose the focused row and leave focus on it", async ({ page }) => {
    const first = sidebarService(page, shopA.service("web:preview"));
    await first.focus();
    await first.press("Enter");
    await expect(first).toHaveAttribute("aria-current", "true");
    await expect(first).toBeFocused();
    await expect.poll(() => params(page).get("service")).toBe(shopA.service("web:preview"));
    // The same-named service in the other checkout is a different choice.
    const namesake = sidebarService(page, shopB.service("web:preview"));
    await expect(namesake).not.toHaveAttribute("aria-current");
    await namesake.focus();
    await namesake.press("Space");
    await expect(namesake).toHaveAttribute("aria-current", "true");
    await expect(namesake).toBeFocused();
    await expect(first).not.toHaveAttribute("aria-current");
    await expect.poll(() => params(page).get("project")).toBe(shopB.path);
    expect(await lifecycleRequests(page)).toEqual([]);
  });

  test("j, k and the arrows walk projects and services, and focus never looks like a selection", async ({ page }) => {
    const selected = sidebarService(page, shopA.service("web:preview"));
    await selected.click();
    await page.locator("body").click({ position: { x: 700, y: 12 } });
    // With nothing focused, j enters the list at the current place.
    await page.keyboard.press("j");
    await expect(selected).toBeFocused();
    await page.keyboard.press("k");
    await expect(sidebarProject(page, shopA)).toBeFocused();
    await page.keyboard.press("ArrowDown");
    await page.keyboard.press("j");
    const focused = sidebarService(page, shopA.service("api"));
    await expect(focused).toBeFocused();
    expect(await focused.evaluate((element) => element.matches(":focus-visible"))).toBe(true);
    await expect(focused).not.toHaveCSS("outline-style", "none");
    // Selection has not moved, and the rows focus passed over carry no fill.
    await expect(selected).toHaveAttribute("aria-current", "true");
    await expect(focused).not.toHaveAttribute("aria-current");
    expect(params(page).get("service")).toBe(shopA.service("web:preview"));
    const selectedFill = await sidebarRow(page, shopA.service("web:preview")).evaluate((row) => getComputedStyle(row).backgroundColor);
    const focusedFill = await sidebarRow(page, shopA.service("api")).evaluate((row) => getComputedStyle(row).backgroundColor);
    const ordinaryFill = await sidebarRow(page, shopA.service("docs")).evaluate((row) => getComputedStyle(row).backgroundColor);
    expect(selectedFill).toBe(ordinaryFill);
    expect(focusedFill).toBe(ordinaryFill);
    await expect(sidebarProject(page, shopA)).not.toHaveAttribute("aria-current");
    await expect(page.locator('.rack [data-rack-nav][aria-current]')).toHaveCount(1);
    // The top of the list is a stop, not a wrap.
    for (let step = 0; step < 30; step += 1) await page.keyboard.press("ArrowUp");
    await expect(page.getByRole("button", { name: "All project logs", exact: true })).toBeFocused();
  });

  test("navigation keys leave typing, menus and form controls alone", async ({ page }) => {
    await sidebarProject(page, shopA).click();
    const search = page.getByRole("textbox", { name: "Find a project" });
    await search.focus();
    await page.keyboard.type("jk");
    await expect(search).toHaveValue("jk");
    await expect(search).toBeFocused();
    await search.fill("");
    // The log controls and options popover keep their own keys.
    await expandLogs(page).focus();
    await page.keyboard.press("j");
    await page.keyboard.press("k");
    await expect(expandLogs(page)).toBeFocused();
    await logOptions(page).press("Enter");
    await expect(rawToggle(page)).toBeFocused();
    await page.keyboard.press("j");
    await page.keyboard.press("k");
    await expect(rawToggle(page)).toBeFocused();
    await rawToggle(page).press("Space");
    await expect(rawToggle(page)).toBeChecked();
    await page.keyboard.press("Escape");
    await expect(logOptions(page)).toBeFocused();
    // Inside a service menu the keys stay in the menu.
    const row = sidebarRow(page, shopA.service("web:preview"));
    await row.getByRole("button", { name: "Service options for shop:web:preview" }).press("Enter");
    const menu = row.getByRole("dialog");
    await expect(menu).toBeVisible();
    await page.keyboard.press("j");
    await page.keyboard.press("ArrowDown");
    await expect(menu).toBeVisible();
    expect(await menu.evaluate((element) => element.contains(document.activeElement))).toBe(true);
    await page.keyboard.press("Escape");
    // From the search field, the down arrow moves on to the results.
    await search.fill("plan");
    await search.press("ArrowDown");
    await expect(sidebarProject(page, plan)).toBeFocused();
    expect(params(page).get("project")).toBe(shopA.path);
  });
});

test.describe("monitoring", () => {
  test("Expand carries all current project sources into monitoring and Back restores all logs", async ({ page }) => {
    await sidebarProject(page, shopA).click();
    const names = ["web:preview", "api", "docs", "worker", "database"];
    await expect(logToolbar(page)).toContainText("All services");
    await expandLogs(page).press("Enter");
    await terminalsReady(page, names.length);
    expect(params(page).get("monitor")?.split(",").sort()).toEqual(names.map(shopA.service).sort());
    expect(params(page).get("service")).toBeNull();
    for (const name of names) await expect(card(page, `shop:${name} · feature-a/shop`)).toBeVisible();
    await addToMonitoring(page).selectOption(shopB.service("web:preview"));
    await terminalsReady(page, names.length + 1);
    await backFromMonitoring(page).press("Enter");
    await expect(expandLogs(page)).toBeFocused();
    await expect(logToolbar(page)).toContainText("All services");
    await expect(showAllServices(page)).toHaveCount(0);
    expect(params(page).get("service")).toBeNull();
    for (const name of names) await expect(logs(page)).toContainText(`Isolated fixture: shop:${name} in ${shopA.path}`);
    await expect(logs(page)).not.toContainText(shopB.path);
    expect(await lifecycleRequests(page)).toEqual([]);
  });

  test("project expansion excludes app-managed services whose logs belong elsewhere", async ({ page }) => {
    await sidebarProject(page, shopB).click();
    await expandLogs(page).click();
    await terminalsReady(page, 1);
    expect(params(page).get("monitor")).toBe(shopB.service("web:preview"));
    await expect(card(page, "shop:storybook · feature-b/shop")).toHaveCount(0);
    await backFromMonitoring(page).click();
    await expect(expandLogs(page)).toBeFocused();
    expect(params(page).get("service")).toBeNull();
    expect(await lifecycleRequests(page)).toEqual([]);
  });

  for (const [project, service] of [[shopA, "api"], [plan, "whiteboard"]] as const) test(`a disappearing ${service} returns to its unavailable scope without widening`, async ({ page }) => {
    const identity = project.service(service);
    if (project === plan) {
      // Single-service checkouts compact onto one row; load the explicit service URL
      // so the disappearing-scope invariant is still exercised for singletons too.
      await page.goto(`/?project=${encodeURIComponent(project.path)}&service=${encodeURIComponent(identity)}`);
    } else {
      await sidebarService(page, identity).click();
    }
    await expandLogs(page).click();
    await terminalsReady(page, 1);
    const removed = await page.request.post(`/__fixture/remove-service?instance=${identity.slice(0, 36)}&service=${service}`);
    expect(removed.ok()).toBe(true);
    await expect(sidebarRow(page, identity)).toHaveCount(0);
    await backFromMonitoring(page).press("Enter");
    await expect(logToolbar(page)).toContainText("Selected service unavailable");
    await expect(logs(page)).not.toContainText("Isolated fixture");
    expect(params(page).get("service")).toBe(identity);
    expect(await expandLogs(page).count() === 0 || !(await expandLogs(page).isEnabled())).toBe(true);
    await expect(sidebarProject(page, project)).toBeFocused();
    expect(await lifecycleRequests(page)).toEqual([]);
  });

  test("is opened deliberately, gains and loses services, and Back restores the selection and the focus", async ({ page }) => {
    await sidebarService(page, shopA.service("web:preview")).click();
    const opener = expandLogs(page);
    await opener.focus();
    await opener.press("Enter");
    await terminalsReady(page, 1);
    // Focus lands on the way back and is still there once the terminal exists.
    await expect(backFromMonitoring(page)).toBeFocused();
    await expect(backFromMonitoring(page)).toHaveText(/Back to shop\s+feature-a\/shop/);
    await expect(page).toHaveTitle("shop (feature-a/shop) · Monitoring · Locald");
    await expect(card(page, "shop:web:preview · feature-a/shop")).toBeVisible();
    // The sidebar still shows where the reader was, and shows nothing as "on".
    await expect(sidebarService(page, shopA.service("web:preview"))).toHaveAttribute("aria-current", "true");
    await expect(page.locator(".rack-list [aria-pressed]")).toHaveCount(0);
    expect(params(page).get("project")).toBe(shopA.path);
    expect(params(page).get("service")).toBe(shopA.service("web:preview"));

    // Add a second service from this checkout, then the namesake from the other.
    await addToMonitoring(page).focus();
    await addToMonitoring(page).selectOption(shopA.service("api"));
    await terminalsReady(page, 2);
    await expect(addToMonitoring(page)).toBeFocused();
    await addToMonitoring(page).selectOption(shopB.service("web:preview"));
    await terminalsReady(page, 3);
    await expect(addToMonitoring(page)).toBeFocused();
    await expect(card(page, "shop:web:preview · feature-b/shop")).toBeVisible();
    expect(params(page).get("monitor")).toBe([shopA.service("web:preview"), shopA.service("api"), shopB.service("web:preview")].join(","));
    await expect(addToMonitoring(page).locator(`option[value="${shopA.service("api")}"]`)).toHaveCount(0);

    // Removing a card keeps focus in the view, on its neighbour.
    const stopApi = page.getByRole("button", { name: "Stop monitoring shop:api · feature-a/shop", exact: true });
    await stopApi.focus();
    await stopApi.press("Enter");
    await terminalsReady(page, 2);
    await expect(card(page, "shop:api · feature-a/shop")).toHaveCount(0);
    await expect(page.getByRole("button", { name: "Stop monitoring shop:web:preview · feature-b/shop", exact: true })).toBeFocused();
    await expect(addToMonitoring(page).locator(`option[value="${shopA.service("api")}"]`)).toHaveCount(1);

    // Back returns to the same checkout, the same log scope and the control that opened monitoring.
    await backFromMonitoring(page).focus();
    await backFromMonitoring(page).press("Enter");
    await expect(monitoring(page)).toHaveCount(0);
    await expect(pane(page).getByText(shopA.path, { exact: true })).toBeVisible();
    await expect(opener).toBeFocused();
    expect(params(page).get("monitor")).toBeNull();
    expect(params(page).get("service")).toBe(shopA.service("web:preview"));
    await expect(logToolbar(page)).toContainText("web:preview");
    await expect(logs(page)).not.toContainText("shop:api");
    // Tearing the terminals down does not take focus afterwards either.
    await page.waitForTimeout(300);
    await expect(opener).toBeFocused();
    // Monitoring starts and stops nothing.
    expect(await lifecycleRequests(page)).toEqual([]);
  });

  test("closing the only card returns to the project and its Expand button", async ({ page }) => {
    await sidebarProject(page, plan).click();
    await expect(logToolbar(page)).toContainText("whiteboard");
    await expandLogs(page).click();
    await terminalsReady(page, 1);
    await expect(backFromMonitoring(page)).toHaveText("Back to plan");
    await page.getByRole("button", { name: "Stop monitoring plan:whiteboard", exact: true }).click();
    await expect(monitoring(page)).toHaveCount(0);
    await expect(pane(page).getByRole("heading", { name: "plan", exact: true })).toBeVisible();
    await expect(expandLogs(page)).toBeFocused();
  });

  test("a sidebar choice leaves monitoring for that place", async ({ page }) => {
    await sidebarProject(page, plan).click();
    await expandLogs(page).click();
    await terminalsReady(page, 1);
    await sidebarService(page, shopA.service("docs")).click();
    await expect(monitoring(page)).toHaveCount(0);
    await expect(pane(page).getByText(shopA.path, { exact: true })).toBeVisible();
    expect(params(page).get("monitor")).toBeNull();
    expect(params(page).get("service")).toBe(shopA.service("docs"));
  });

  for (const [description, query, cards] of [
    ["an exact service identity", `monitor=${encodeURIComponent(shopB.service("web:preview"))}`, ["shop:web:preview · feature-b/shop"]],
    ["a legacy service name that identifies one service", "monitor=shop:api", ["shop:api · feature-a/shop"]],
    ["several services", `monitor=${encodeURIComponent(shopA.service("worker"))},${encodeURIComponent(plan.service("whiteboard"))}`, ["shop:worker · feature-a/shop", "plan:whiteboard"]],
  ] as const) {
    test(`a saved monitoring address with ${description} still opens, and leaves for all project logs`, async ({ page }) => {
      await page.goto(`/?${query}`);
      await terminalsReady(page, cards.length);
      for (const name of cards) await expect(card(page, name)).toBeVisible();
      await expect(backFromMonitoring(page)).toHaveText("All project logs");
      await backFromMonitoring(page).click();
      await expect(monitoring(page)).toHaveCount(0);
      await expect(page.getByTestId("stream")).toBeVisible();
      // No control opened this view, so focus goes to the matching sidebar row.
      await expect(page.locator(".rack").getByRole("button", { name: "All project logs", exact: true })).toBeFocused();
    });
  }

  test("a saved address can combine a project with monitoring, including the daemon", async ({ page }) => {
    await page.goto(`/?project=${encodeURIComponent(plan.path)}&monitor=locald`);
    await expect(page.getByTestId("daemon-control-center")).toBeVisible();
    await expect(backFromMonitoring(page)).toHaveText("Back to plan");
    await expect(sidebarProject(page, plan)).toHaveAttribute("aria-current", "page");
    await backFromMonitoring(page).click();
    await expect(monitoring(page)).toHaveCount(0);
    await expect(pane(page).getByRole("heading", { name: "plan", exact: true })).toBeVisible();
    expect(await lifecycleRequests(page)).toEqual([]);
  });
});

test.describe("opening the app", () => {
  test("lands on the page the service names, not on its origin", async ({ page }) => {
    const destination = "https://plan.locald-fixture.invalid/references/design-polish/active-composition-agenda-v1.html";
    await sidebarProject(page, plan).click();
    const header = pane(page).locator(".heading-row").getByRole("link", { name: "Open whiteboard", exact: true });
    const sidebar = sidebarRow(page, plan.service("whiteboard")).getByRole("link");
    for (const link of [header, sidebar, paneRow(page, "whiteboard").getByRole("link")]) {
      await expect(link).toHaveAttribute("href", destination);
    }
    // The address shown is the one that opens.
    await expect(paneRow(page, "whiteboard")).toContainText("plan.locald-fixture.invalid/references/design-polish/active-composition-agenda-v1.html");
    for (const link of [header, sidebar]) {
      const opened = page.waitForEvent("popup");
      await link.click();
      const tab = await opened;
      await expect(tab).toHaveTitle("Isolated fixture destination");
      expect(tab.url()).toBe(destination);
      await tab.close();
    }
    // Opening the app does not move the dashboard.
    expect(params(page).get("project")).toBe(plan.path);
    await sidebarRow(page, plan.service("whiteboard")).getByRole("button", { name: "Service options for plan:whiteboard" }).click();
    await expect(sidebarRow(page, plan.service("whiteboard")).getByTestId("destination-url")).toHaveText(destination);
    await page.keyboard.press("Escape");
    // A service that names no page still opens its origin.
    const origin = sidebarRow(page, shopB.service("web:preview")).getByRole("link");
    const opened = page.waitForEvent("popup");
    await origin.click();
    const tab = await opened;
    await expect(tab).toHaveTitle("Isolated fixture destination");
    expect(tab.url()).toBe("http://web.feature-b.locald-fixture.invalid:54406/");
    await tab.close();
    expect(await lifecycleRequests(page)).toEqual([]);
  });
});

test.describe("captured output", () => {
  test("is easier to read by default, and the original view and the download keep every record exactly", async ({ page }) => {
    const identity = shopA.service("web:preview");
    const sent = await sentRecords(page, identity);
    expect(sent.map((record) => record.message)).toContain("\r");
    await sidebarService(page, identity).click();
    // Readable: colour without control codes, padding folded, literal escapes untouched.
    const readable = await logs(page).locator(".log-content").innerText();
    expect(readable).toContain("warning: fixture build started");
    expect(readable).not.toContain("\x1b");
    expect(readable).toContain(String.raw`literal \n and \x1b[0m stay literal`);
    const fold = logs(page).locator("details").filter({ hasText: "5 blank lines" });
    await expect(fold).toHaveJSProperty("open", false);
    await fold.locator("summary").click();
    await expect(fold.locator(".log-line")).toHaveCount(5);
    // Original: one entry per record, byte for byte.
    await setRaw(page, true);
    await expect(logs(page).locator("details")).toHaveCount(0);
    expect(await logs(page).locator(".log-content pre").evaluateAll((entries) => entries.map((entry) => entry.textContent))).toEqual(sent.map((record) => record.message));
    // Download: the records as the daemon sent them, old and new kept apart.
    const before = await download(page);
    expect(before.name).toBe("shop-logs.json");
    expect(before.history).toEqual({ recent: sent, live: [] });
    const awkward = "\x1b[1A\x1b[2Kprogress 100%\ttrailing spaces  \r";
    await emit(page, identity, awkward);
    await expect(logs(page).locator(".log-content pre").last()).toHaveText(/progress 100%/);
    const after = await download(page);
    expect(after.history.recent).toEqual(sent);
    expect(after.history.live.map((record: LogRecord) => record.message)).toEqual([awkward]);
    // Returning to the readable view changes presentation only.
    await setRaw(page, false);
    await expect(logs(page)).toContainText("progress 100%");
    expect((await download(page)).history).toEqual(after.history);
  });
  test("log options open from the keyboard, dismiss cleanly, and keep Raw mode visible", async ({ page }) => {
    await sidebarService(page, shopA.service("web:preview")).click();
    await logOptions(page).press("Enter");
    await expect(rawToggle(page)).toBeFocused();
    await rawToggle(page).press("Space");
    await expect(rawToggle(page)).toBeChecked();
    await page.keyboard.press("Escape");
    await expect(rawToggle(page)).toBeHidden();
    await expect(logOptions(page)).toBeFocused();
    const rawIndicator = logs(page).getByRole("button", { name: /Raw.*readable/i });
    await expect(rawIndicator).toBeVisible();
    await logOptions(page).click();
    await pane(page).getByRole("heading", { name: "shop", exact: true }).click();
    await expect(rawToggle(page)).toBeHidden();
    await rawIndicator.click();
    await expect(logs(page).locator(".blank-fold")).toBeVisible();
    await expect(rawIndicator).toHaveCount(0);
    // Export is independent of presentation mode.
    const sent = await sentRecords(page, shopA.service("web:preview"));
    expect((await download(page)).history).toEqual({ recent: sent, live: [] });
    expect(await lifecycleRequests(page)).toEqual([]);
  });

  test("repeated failures show their count and time span, with every occurrence one disclosure away", async ({ page }) => {
    await sidebarProject(page, reader).click();
    const repeats = logs(page).locator(".repeat-fold");
    await expect(repeats).toHaveCount(1);
    const fold = repeats.first();
    const summary = fold.locator("summary");
    await expect(fold).toHaveJSProperty("open", false);
    await expect(summary).toContainText("No such file or directory");
    await expect(summary).toContainText("3");
    const timeRange = summary.locator(".repeat-time");
    await expect(timeRange).toBeVisible();
    expect((await timeRange.innerText()).trim()).toMatch(/\d.*[–—].*\d/);
    await summary.press("Enter");
    await expect(fold).toHaveJSProperty("open", true);
    await expect(summary).toBeFocused();
    const occurrences = fold.locator(".fold-body .log-line");
    await expect(occurrences).toHaveCount(3);
    await expect(occurrences).toContainText(["No such file or directory", "No such file or directory", "No such file or directory"]);
    await summary.press("Space");
    await expect(fold).toHaveJSProperty("open", false);
    const sent = await sentRecords(page, reader.service("reader"));
    expect((await download(page)).history).toEqual({ recent: sent, live: [] });
  });

  test("new repetitions update the open group without stealing focus or crossing the recent/live boundary", async ({ page }) => {
    const identity = reader.service("reader");
    const sent = await sentRecords(page, identity);
    const last = sent.at(-1)!;
    await sidebarProject(page, reader).click();
    await emit(page, identity, last.message, { timestamp: last.timestamp + 300, stream: last.stream });
    // One new occurrence is an ordinary live line, not part of the recent fold.
    await expect(logs(page).locator(".repeat-fold")).toHaveCount(1);
    await emit(page, identity, last.message, { timestamp: last.timestamp + 600, stream: last.stream });
    await expect(logs(page).locator(".repeat-fold")).toHaveCount(2);
    const live = logs(page).locator(".repeat-fold").last();
    const summary = live.locator("summary");
    await summary.press("Enter");
    await expect(live).toHaveJSProperty("open", true);
    const previousTime = await summary.locator(".repeat-time").innerText();
    await emit(page, identity, last.message, { timestamp: last.timestamp + 900, stream: last.stream });
    await expect(live.locator(".fold-body .log-line")).toHaveCount(3);
    await expect(summary).toBeFocused();
    await expect(live).toHaveJSProperty("open", true);
    await expect(summary.locator(".repeat-time")).not.toHaveText(previousTime);
    const history = (await download(page)).history;
    expect(history.recent).toEqual(sent);
    expect(history.live).toEqual((await sentRecords(page, identity)).slice(sent.length));
  });

  test("same-looking output stays separate across streams, intervening records, raw codes and services", async ({ page }) => {
    await sidebarProject(page, shopA).click();
    const identity = shopA.service("api");
    const same = "same rendered message\r";
    for (const [service, message, stream] of [
      [identity, same, "stdout"], [identity, same, "stderr"],
      [identity, `\x1b[2K${same}`, "stderr"],
      [shopA.service("worker"), `\x1b[2K${same}`, "stderr"],
      [identity, "interruption\r", "stderr"], [identity, same, "stdout"],
    ]) await emit(page, service, message, { stream });
    await expect(logs(page).locator(".repeat-fold")).toHaveCount(0);
    await expect(logs(page).locator(".log-line").filter({ hasText: "same rendered message" })).toHaveCount(5);
    // Adjacent exact records from one source still fold in this all-services view.
    await emit(page, identity, same, { stream: "stdout" });
    const repeat = logs(page).locator(".repeat-fold");
    await expect(repeat).toHaveCount(1);
    await expect(repeat.locator("summary")).toContainText("api");
    const downloaded = (await download(page)).history;
    expect(downloaded.live).toHaveLength(7);
    expect(downloaded.live.map((record: LogRecord) => record.message)).toContain(`\x1b[2K${same}`);
  });

  test("a repeat spanning midnight names the days instead of suggesting a reversed time range", async ({ page }) => {
    await sidebarService(page, shopA.service("api")).click();
    const start = await page.evaluate(() => new Date(2026, 10, 30, 23, 58).getTime() / 1000);
    await emit(page, shopA.service("api"), "overnight retry\r", { timestamp: start });
    await emit(page, shopA.service("api"), "overnight retry\r", { timestamp: start + 300 });
    await expect(logs(page).locator(".repeat-fold .repeat-time")).toHaveText("Nov 30 23:58–Dec 1 00:03");
  });

  for (const width of [1280, 800]) test(`the 24-line fold shares log typography, alignment and usable expansion at ${width}px`, async ({ page }) => {
    await page.setViewportSize({ width, height: 1000 });
    await sidebarProject(page, plan).click();
    const fold = logs(page).locator(".blank-fold");
    const summary = fold.locator("summary");
    await expect(summary).toHaveText(/24 blank lines/);
    const line = logs(page).locator(".log-line").filter({ hasText: "VITE ready" });
    const family = await line.evaluate((element) => getComputedStyle(element).fontFamily);
    await expect(summary).toHaveCSS("font-family", family);
    expect(family).toMatch(/mono/i);
    const labelX = (await summary.locator(".blank-label").boundingBox())!.x;
    expect(Math.abs(labelX - (await line.locator(".log-text").boundingBox())!.x)).toBeLessThan(1);
    expect((await summary.boundingBox())!.height).toBeGreaterThanOrEqual(28);
    await expect(summary.locator("svg")).toHaveCount(1);
    await summary.press("Space");
    await expect(fold).toHaveJSProperty("open", true);
    await expect(fold.locator(".log-line")).toHaveCount(24);
    await expect(summary).toBeFocused();
    await summary.press("Enter");
    await expect(fold).toHaveJSProperty("open", false);
    expect(await page.evaluate(() => document.documentElement.scrollWidth > window.innerWidth)).toBe(false);
    const box = (await logs(page).boundingBox())!;
    expect(box.x + box.width).toBeLessThanOrEqual(width);
  });

});

test.describe("a failed project", () => {
  const genericError = "Fixture startup failed: dependency `api` exited with status 1 before readiness.";
  async function failShopA(page: Page) {
    const projects = await (await page.request.get("/api/projects")).json();
    projects[0].availability = { ...projects[0].availability, state: "failed", last_error: genericError,
      reasons: [{ code: "convergence_failed", message: "locald could not bring this project to its desired state." }] };
    await page.route("**/api/projects", (route) => route.fulfill({ json: projects }));
    await page.reload();
    await expect(page.getByTestId("service-row")).toHaveCount(serviceRows);
  }
  const failureDetails = (page: Page) => pane(page).locator(".attention-notice details");
  const detailsToggle = (page: Page) => pane(page).getByRole("button", { name: "Details", exact: true });

  for (const width of [1280, 800]) test(`explains itself in the page, and its details expand without covering services or logs at ${width}px`, async ({ page }) => {
    await page.setViewportSize({ width, height: 1000 });
    await failShopA(page);
    await sidebarProject(page, shopA).click();
    await expect(pane(page).locator(".status")).toContainText("Failed");
    await expect(pane(page)).toContainText("2 services are not ready.");
    // The diagnostic is one disclosure away, complete and unedited.
    await expect(failureDetails(page)).toHaveJSProperty("open", false);
    await expect(pane(page).getByText(genericError)).toBeHidden();
    await failureDetails(page).locator("summary").click();
    await expect(pane(page).getByText(genericError, { exact: true })).toBeVisible();
    await detailsToggle(page).click();
    await expect(detailsToggle(page)).toHaveAttribute("aria-expanded", "true");
    const activity = pane(page).locator("#project-details");
    await expect(activity).toContainText("Always On");
    // Both disclosures take their own space in the page.
    const services = pane(page).getByRole("region", { name: "Project services" });
    await expectClear(failureDetails(page), services, logs(page), activity);
    await expectClear(activity, services, logs(page));
    expect(await page.evaluate(() => document.documentElement.scrollWidth > window.innerWidth)).toBe(false);
    // So everything beneath them still responds to the pointer.
    await setRaw(page, true);
    await sidebarService(page, shopA.service("api")).click();
    await expect(sidebarService(page, shopA.service("api"))).toHaveAttribute("aria-current", "true");
    await paneRow(page, "web:preview").getByRole("button", { name: "Service options for shop:web:preview" }).click();
    await expect(paneRow(page, "web:preview").getByRole("dialog")).toBeVisible();
    await page.keyboard.press("Escape");
    // This failure names no missing program, so it offers no repair for one.
    await expect(pane(page).locator(".failure-headline")).not.toContainText("was not found");
    await expect(pane(page).locator(".failure-step")).toHaveCount(0);
    await expect(pane(page).getByRole("button", { name: "Resume project", exact: true })).toBeVisible();
    expect(await lifecycleRequests(page)).toEqual([]);
  });

  test("starts with its details closed every time the checkout changes", async ({ page }) => {
    await failShopA(page);
    await sidebarProject(page, shopA).click();
    await failureDetails(page).locator("summary").click();
    await detailsToggle(page).click();
    await expect(failureDetails(page)).toHaveJSProperty("open", true);
    // Another failed checkout does not inherit the open state.
    await sidebarProject(page, reader).click();
    await expect(pane(page).getByText(reader.path, { exact: true })).toBeVisible();
    await expect(failureDetails(page)).toHaveJSProperty("open", false);
    await expect(detailsToggle(page)).toHaveAttribute("aria-expanded", "false");
    await expect(pane(page).locator("#project-details")).toHaveCount(0);
    await expect(pane(page)).not.toContainText(genericError);
    // Nor does coming back restore it.
    await sidebarService(page, shopA.service("docs")).click();
    await expect(pane(page).getByText(shopA.path, { exact: true })).toBeVisible();
    await expect(failureDetails(page)).toHaveJSProperty("open", false);
    await expect(detailsToggle(page)).toHaveAttribute("aria-expanded", "false");
    await expect(pane(page).getByText(genericError)).toBeHidden();
  });

  test("whose command names a missing program says what to repair, and keeps Resume available without leading with it", async ({ page }) => {
    const program = "/opt/homebrew/Cellar/node/25.8.2/bin/node";
    const shellLine = `sh: ${program}: No such file or directory`;
    const sent = await sentRecords(page, reader.service("reader"));
    expect(sent.filter((record) => record.message === `${shellLine}\r`)).toHaveLength(3);

    // What a primary action looks like on this page, for comparison below.
    await sidebarProject(page, plan).click();
    const primaryFill = await pane(page).locator(".heading-row").getByRole("link", { name: "Open whiteboard", exact: true }).evaluate((element) => getComputedStyle(element).backgroundColor);

    await sidebarProject(page, reader).click();
    await expect(pane(page).locator(".status")).toContainText("Failed");
    const notice = pane(page).locator(".attention-notice");
    await expect(notice).toContainText(/reader.*Node.*not found/i);
    await expect(notice.getByText(program, { exact: true })).toBeHidden();
    await expect(notice).toContainText("locald.toml");
    await expect(notice).toContainText(/Retrying in \d+m/);
    // Resume is still there for after the repair, as an ordinary control.
    await expect(pane(page).getByRole("button", { name: "Resume project", exact: true })).toHaveCount(0);
    const resume = pane(page).getByRole("button", { name: "Resume", exact: true });
    await expect(resume).toBeEnabled();
    await expect(resume).toHaveAttribute("title", "Retry starting with the current command");
    await expect(resume).not.toHaveCSS("background-color", primaryFill);
    // A stopped app is not offered as the page's headline destination either.
    await expect(pane(page).getByRole("link", { name: "Open reader", exact: true })).toHaveCount(1);
    await expect(pane(page).locator(".heading-row").getByRole("link")).toHaveCount(0);
    // The complete readiness error is still one disclosure away.
    await failureDetails(page).locator("summary").click();
    await expect(pane(page).getByText(/failed readiness: runtime stopped before satisfying TCP probe/)).toBeVisible();
    await expect(notice.getByText(program, { exact: true })).toBeVisible();
    await expectClear(failureDetails(page), pane(page).getByRole("region", { name: "Project services" }), logs(page));

    // The evidence is the service's own output, shown and kept as it was written.
    await expect(logs(page).locator(".repeat-fold summary")).toContainText(shellLine);
    await setRaw(page, true);
    expect(await logs(page).locator(".log-content pre").evaluateAll((entries) => entries.map((entry) => entry.textContent))).toEqual(sent.map((record) => record.message));
    expect((await download(page)).history).toEqual({ recent: sent, live: [] });
    // Reading the guidance asked locald to do nothing.
    expect(await lifecycleRequests(page)).toEqual([]);
  });

  test("repair guidance follows the service's latest output", async ({ page }) => {
    await sidebarProject(page, reader).click();
    const notice = pane(page).locator(".attention-notice");
    await expect(notice).toContainText(/Node.*not found/);
    // A later, different result means the earlier shell message no longer explains the failure.
    await emit(page, reader.service("reader"), "Error: listen EADDRINUSE: address already in use :::3000\r");
    await expect(notice).not.toContainText(/Node.*not found/);
    await expect(notice).toContainText("reader is not ready.");
    await expect(pane(page).getByRole("button", { name: "Resume project", exact: true })).toBeVisible();
    // The earlier lines are still in the output.
    await expect(logs(page).locator(".repeat-fold summary")).toContainText("No such file or directory");
    expect(await lifecycleRequests(page)).toEqual([]);
  });

  test("the same shell message in a project that has not failed is only output", async ({ page }) => {
    // feature-a's api service is stopped, but its project is Ready.
    await emit(page, shopA.service("api"), "sh: /usr/local/bin/missing-tool: No such file or directory\r");
    await sidebarService(page, shopA.service("api")).click();
    await expect(logs(page)).toContainText("sh: /usr/local/bin/missing-tool: No such file or directory");
    await expect(pane(page).locator(".attention-notice")).toHaveCount(0);
    await expect(pane(page).getByText("Ready", { exact: true })).toBeVisible();
  });
});

test.describe("keeping a project available", () => {
  const setting = (page: Page) => pane(page).getByRole("switch", { name: "Always On", exact: true });
  const details = (page: Page) => pane(page).locator("#project-details");
  async function show(page: Page, availability: Record<string, unknown> | null) {
    const response = await page.request.post("/__fixture/availability", { data: { path: plan.path, availability } });
    expect(response.ok()).toBe(true);
    await page.goto(`/?project=${encodeURIComponent(plan.path)}`);
    await pane(page).getByRole("button", { name: "Details", exact: true }).click();
  }
  const ready = (overrides: Record<string, unknown> = {}) => ({
    desired: true, state: "ready", always_on: true, paused: false,
    reasons: [{ code: "always_on", message: "Always On policy is enabled." }], demands: [], ...overrides,
  });

  for (const width of [1279, 800]) test(`one setting explains the choice without the Activity column at ${width}px`, async ({ page }) => {
    await page.setViewportSize({ width, height: 1186 });
    await show(page, ready());
    await expect(setting(page)).toHaveAttribute("aria-checked", "true");
    await expect(details(page).getByText("Activity", { exact: true })).toHaveCount(0);
    await expect(details(page)).not.toContainText("Always On policy is enabled.");
    await expect(details(page)).toContainText("Pause");
    await expectClear(details(page), logs(page), pane(page).getByRole("region", { name: "Project services" }));
    await setting(page).focus();
    await expectUnclippedFocus(setting(page));
    expect(await page.evaluate(() => document.documentElement.scrollWidth > window.innerWidth)).toBe(false);
    expect(await lifecycleRequests(page)).toEqual([]);
  });

  test("keyboard changes persist for the selected checkout without a lifecycle call", async ({ page }) => {
    await show(page, ready());
    const before = await (await page.request.get("/api/state")).json();
    await setting(page).focus();
    await page.keyboard.press("Space");
    await expect(setting(page)).toHaveAttribute("aria-checked", "false");
    await expect(setting(page)).toBeFocused();
    expect(await lifecycleRequests(page)).toEqual([
      { method: "POST", path: "/api/projects/always-on", body: { path: plan.path, enabled: false } },
    ]);
    expect(await (await page.request.get("/api/state")).json()).toEqual(before);
    await page.reload();
    await pane(page).getByRole("button", { name: "Details", exact: true }).click();
    await expect(setting(page)).toHaveAttribute("aria-checked", "false");
    await setting(page).press("Enter");
    await expect(setting(page)).toHaveAttribute("aria-checked", "true");
    expect((await lifecycleRequests(page)).at(-1)).toEqual(
      { method: "POST", path: "/api/projects/always-on", body: { path: plan.path, enabled: true } },
    );
  });

  test("a pending or rejected update does not misreport the stored setting", async ({ page }) => {
    await show(page, ready());
    let release!: () => void;
    const pending = new Promise<void>(resolve => { release = resolve; });
    let calls = 0;
    await page.route("**/api/projects/always-on", async route => {
      calls++;
      await pending;
      await route.fulfill({ status: 503, body: "Fixture setting update rejected" });
    });
    await setting(page).press("Space");
    await expect(setting(page)).toBeDisabled();
    await expect(setting(page)).toBeFocused();
    await expect(setting(page)).toHaveAttribute("aria-checked", "true");
    release();
    await expect(page.getByText("Fixture setting update rejected", { exact: true })).toBeVisible();
    await expect(setting(page)).toBeEnabled();
    await expect(setting(page)).toBeFocused();
    await expect(setting(page)).toHaveAttribute("aria-checked", "true");
    expect(calls).toBe(1);
    expect(await lifecycleRequests(page)).toEqual([]);
  });

  for (const enabled of [true, false]) test(`a paused project's stored ${enabled ? "On" : "Off"} setting is read-only`, async ({ page }) => {
    await show(page, ready({ desired: false, state: "paused", paused: true, always_on: enabled }));
    await expect(setting(page)).toBeDisabled();
    await expect(setting(page)).toHaveAttribute("aria-checked", String(enabled));
    await expect(pane(page).locator(".status")).toHaveText("Paused");
    await expect(details(page)).toContainText(/paused/i);
    await setting(page).press("Space");
    await setting(page).press("Enter");
    const projects = await (await page.request.get("/api/projects")).json();
    expect(projects.find((item: { project_path: string }) => item.project_path === plan.path).availability.paused).toBe(true);
    expect(await lifecycleRequests(page)).toEqual([]);
  });

  test("unknown availability cannot be changed as if it were Off", async ({ page }) => {
    await show(page, null);
    await expect(setting(page)).toHaveCount(0);
    await expect(pane(page).locator(".setting-fact")).toHaveCount(0);
    await expect(details(page)).toContainText("locald has not reported this setting for this project.");
    await expect(details(page)).not.toContainText("Always On policy is enabled.");
    expect(await lifecycleRequests(page)).toEqual([]);
  });

  test("disconnected data preserves the saved choice without allowing a change", async ({ page }) => {
    await page.route("**/api/events", route => route.abort("connectionfailed"));
    await show(page, ready());
    await expect(pane(page).locator(".stale-status")).toBeVisible();
    await expect(setting(page)).toHaveAttribute("aria-checked", "true");
    await expect(setting(page)).toBeDisabled();
    await setting(page).focus();
    await page.keyboard.press("Space");
    expect(await lifecycleRequests(page)).toEqual([]);
  });

  test("when Off, a reported Resume deadline is explained without implying browser renewal", async ({ page }) => {
    const expires = { secs_since_epoch: Math.floor(Date.now() / 1000) + 3600, nanos_since_epoch: 0 };
    await show(page, ready({ always_on: false, reasons: [],
      demands: [{ kind: "stopped_page_resume", safe_label: "Explicit resume", expires_at: expires }],
      next_transition_at: expires,
    }));
    await expect(setting(page)).toHaveAttribute("aria-checked", "false");
    await expect(details(page)).toContainText(/Resume/);
    await expect(details(page)).toContainText(/\d{1,2}:\d{2}/);
    await expect(details(page)).toContainText(/browser/i);
    await expect(details(page)).not.toContainText(/demand|activity expires|policy is enabled/i);
    expect(await lifecycleRequests(page)).toEqual([]);
  });

  test("app-managed services explain who starts and stops their servers", async ({ page }) => {
    await page.goto(`/?project=${encodeURIComponent(shopB.path)}`);
    await pane(page).getByRole("button", { name: "Details", exact: true }).click();
    await expect(details(page)).toContainText("Their own application starts and stops their servers.");
    await expect(setting(page)).toHaveAttribute("aria-describedby", /keep-available-ownership/);
    expect(await lifecycleRequests(page)).toEqual([]);
  });

  test("a failed project's retry deadline is not presented as a stop time", async ({ page }) => {
    const expiry = { secs_since_epoch: Math.floor(Date.now() / 1000) + 3600, nanos_since_epoch: 0 };
    const retry = { secs_since_epoch: Math.floor(Date.now() / 1000) + 120, nanos_since_epoch: 0 };
    await show(page, ready({ state: "failed", always_on: false, reasons: [],
      last_error: "Fixture startup failed", next_transition_at: retry,
      demands: [{ kind: "stopped_page_resume", safe_label: "Explicit resume", expires_at: expiry }],
    }));
    await expect(pane(page).locator(".failure-retry")).toContainText("Retrying");
    await expect(details(page)).not.toContainText(/stopp?(?:ing)?\s+(?:at|around|after|in)\s+\d/i);
    expect(await lifecycleRequests(page)).toEqual([]);
  });
});
