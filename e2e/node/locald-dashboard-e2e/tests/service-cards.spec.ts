import { test, expect, type Locator, type Page } from "@playwright/test";

// Sidebar service rows in the isolated fixture: where they lead, what their
// menus offer, and how the list is organized. The everyday project workflow
// (log scope, monitoring, failure guidance) lives in project-workflow.spec.ts.
// Checkouts 0 and 1 are both named "shop"; see scripts/service-card-fixture.mjs.
const ids = [1, 2, 3, 4].map((n) => `00000000-0000-0000-0000-00000000000${n}`);
const checkouts = ["/fixture/feature-a/shop", "/fixture/feature-b/shop"];
const serviceRows = 11;
const longDestination = "https://a-deliberately-long-web-service-hostname.feature-a.locald-fixture.invalid";
const row = (page: Page, index: number, name: string) => page.locator(
  `[data-testid="service-row"][data-service-key="${ids[index]}/${name}"]`,
);
// A sidebar service row navigates to its checkout; it is not a monitoring toggle.
const select = (item: Locator) => item.locator(".service-select");
const header = (page: Page, index: number) => page.locator(`.rack-group-header[data-project-path="${checkouts[index]}"]`);
const heading = (page: Page, index: number) => header(page, index).locator(".group-title");
const section = (page: Page, name: string) => page.locator(".rack-section-header").filter({ hasText: name });
// The project pane's own row for a service, with its own options menu.
const paneRow = (page: Page, name: string) => page.locator(".project-view .service-row").filter({ has: page.getByText(name, { exact: true }) });
const addressButton = (item: Locator, name: string) => item.getByRole("button", { name: `Service options for shop:${name}`, exact: true });
const addressDialog = (item: Locator, name: string) => item.getByRole("dialog", { name: `Service options for shop:${name}`, exact: true });

test.beforeEach(async ({ page, context, request, baseURL }) => {
  await request.post("/__fixture/reset");
  // Context routing also catches the first request of target=_blank popups.
  // Only this owned fixture origin reaches the network.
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
  const recorded = await (await request.get("/__fixture/requests")).json();
  expect(recorded.unexpected).toEqual([]);
});

for (const action of ["start", "stop", "restart"] as const) {
  test(`the command palette sends the exact configured service for ${action}`, async ({ page }) => {
    // A colon is part of this service's configured name, not a project separator.
    if (action === "start") {
      await page.request.post(`/__fixture/condition?instance=${ids[0]}&service=web%3Apreview`, {
        data: { status: "stopped", health_status: "unknown" },
      });
      await expect(row(page, 0, "web:preview").locator(".service-state")).toHaveText("Stopped");
    }
    const submitted: string[] = [];
    await page.route(`**/api/instances/*/services/*/${action}`, async route => {
      submitted.push(new URL(route.request().url()).pathname);
      await route.fulfill({ status: 200, json: {} });
    });
    await page.keyboard.press("ControlOrMeta+k");
    const verb = action[0].toUpperCase() + action.slice(1);
    await page.getByPlaceholder("Type a command...").fill(`${verb} shop:web:preview`);
    await page.locator(".palette").getByRole("button", { name: `${verb} shop:web:preview`, exact: true }).first().click();
    await expect.poll(() => submitted).toEqual([`/api/instances/${ids[0]}/services/web%3Apreview/${action}`]);
    await expect(page.locator(".palette")).toHaveCount(0);
  });
}

async function geometry(item: Locator) {
  return item.evaluate((element) => {
    const bounds = (node: Element) => {
      const { x, y, width, height } = node.getBoundingClientRect();
      return { x, y, width, height };
    };
    return {
      row: bounds(element),
      select: bounds(element.querySelector(".service-select")!),
      destination: bounds(element.querySelector(".service-url")!),
      address: bounds(element.querySelector('button[aria-label^="Service options for "]')!),
    };
  });
}

function assertSeparate(a: { x: number; y: number; width: number; height: number }, b: typeof a) {
  const overlapsX = Math.min(a.x + a.width, b.x + b.width) - Math.max(a.x, b.x);
  const overlapsY = Math.min(a.y + a.height, b.y + b.height) - Math.max(a.y, b.y);
  expect(overlapsX <= 0.5 || overlapsY <= 0.5).toBe(true);
}

for (const viewport of [{ width: 945, height: 963 }, { width: 1440, height: 1000 }, { width: 640, height: 963 }, { width: 390, height: 844 }]) {
  test(`persistent destinations and controls have independent geometry at ${viewport.width}px`, async ({ page }, testInfo) => {
    await page.setViewportSize(viewport);
    const item = row(page, 0, "web:preview");
    await item.scrollIntoViewIfNeeded();
    const initial = await geometry(item);
    assertSeparate(initial.select, initial.destination);
    assertSeparate(initial.destination, initial.address);
    assertSeparate(initial.select, initial.address);
    for (const bounds of [initial.select, initial.destination, initial.address ]) {
      expect(bounds.width).toBeGreaterThan(0);
      expect(bounds.x).toBeGreaterThanOrEqual(initial.row.x);
      expect(bounds.x + bounds.width).toBeLessThanOrEqual(initial.row.x + initial.row.width + 0.5);
    }
    await item.hover();
    expect(await geometry(item)).toEqual(initial);
    await item.getByRole("link").focus();
    expect(await geometry(item)).toEqual(initial);
    await expect(item.getByRole("link")).toHaveAttribute("href", longDestination);
    await expect(item.getByRole("link")).toHaveAccessibleName(`Open ${longDestination}`);
    await expect(item.getByRole("link")).toHaveText("Open");
    expect(await item.innerText()).not.toContain("locald-fixture.invalid");
    const icon = await item.getByRole("link").locator("svg").boundingBox();
    expect(icon?.width).toBeGreaterThan(0);
    expect(icon!.x + icon!.width).toBeLessThanOrEqual(initial.destination.x + initial.destination.width + 0.5);
    const overflow = await page.evaluate(() => document.documentElement.scrollWidth > window.innerWidth);
    expect(overflow).toBe(false);
    await page.screenshot({ path: testInfo.outputPath(`service-cards-${viewport.width}.png`), fullPage: true });
  });
}

for (const width of [1027, 390]) {
  test(`project hierarchy keeps services closer to their parent than to the next project at ${width}px`, async ({ page }) => {
    await page.setViewportSize({ width, height: 1203 });
    // Single-service "plan" compacts to one row; multi-service "shop" expands under
    // its grouped project heading with its services indented inside its checkout.
    const singletonRow = page.locator('.rack-group-header.singleton-row[data-project-path="/fixture/plan"]');
    await expect(singletonRow).toBeVisible();
    await expect(singletonRow).toHaveAttribute("data-service-key", `${ids[2]}/whiteboard`);
    const shopGroup = page.locator('.rack-checkout-group[aria-label="shop"]', { has: header(page, 0) });
    const groupHeading = shopGroup.locator(".rack-checkout-group-heading");
    await expect(groupHeading).toBeVisible();
    const parent = await header(page, 0).boundingBox();
    const service = await row(page, 0, "web:preview").boundingBox();
    const title = await heading(page, 0).boundingBox();
    const serviceName = await row(page, 0, "web:preview").locator(".service-name").boundingBox();
    const groupBox = await groupHeading.boundingBox();
    const planBox = await singletonRow.boundingBox();
    expect(title!.x).toBeGreaterThan(groupBox!.x);
    expect(serviceName!.x).toBeGreaterThan(title!.x);
    const withinProjectGap = service!.y - (parent!.y + parent!.height);
    const betweenProjectsGap = groupBox!.y - (planBox!.y + planBox!.height);
    expect(withinProjectGap).toBeGreaterThanOrEqual(0);
    expect(betweenProjectsGap).toBeGreaterThan(withinProjectGap);
    await expect(heading(page, 0)).toHaveCSS("text-transform", "none");
    await expect(header(page, 0).getByTestId("checkout-label")).toHaveText("feature-a/shop");
  });
}

test("same-name checkouts are distinguishable and all lifecycle states retain truthful destinations", async ({ page }) => {
  // Only the two checkouts that share a name need a qualifier.
  await expect(page.getByTestId("checkout-label")).toHaveCount(2);
  for (const [index, label] of ["feature-a/shop", "feature-b/shop"].entries()) {
    await expect(header(page, index).getByTestId("checkout-label")).toHaveText(label);
    await expect(header(page, index).getByTestId("checkout-label")).toHaveAttribute("title", checkouts[index]);
  }
  await expect(page.getByTestId("service-row").getByTestId("checkout-label")).toHaveCount(0);
  for (const name of ["api", "docs"]) {
    await expect(row(page, 0, name).getByRole("link")).toHaveAttribute("href", `https://${name}.feature-a.locald-fixture.invalid`);
  }
  for (const name of ["worker", "database"]) {
    await expect(row(page, 0, name).getByRole("link")).toHaveCount(0);
    await expect(addressButton(row(page, 0, name), name)).toHaveCount(1);
    await addressButton(row(page, 0, name), name).click();
    await expect(addressDialog(row(page, 0, name), name).getByTestId("destination-url")).toHaveCount(0);
    await expect(addressDialog(row(page, 0, name), name).getByRole("button", { name: `Stop shop:${name}`, exact: true })).toBeVisible();
    await page.keyboard.press("Escape");
  }
  await expect(row(page, 1, "web:preview").getByRole("link")).toHaveAttribute("href", "http://web.feature-b.locald-fixture.invalid:54406");
  for (const name of ["workbench", "storybook", "design"]) {
    const item = row(page, 1, name);
    await expect(item.getByRole("link")).toHaveAttribute("href", `https://${name}.published.locald-fixture.invalid`);
    await expect(item.getByRole("button", { name: /^(Inspect|Start|Stop|Restart|Reset|More) / })).toHaveCount(0);
    await expect(item.locator(".publication-guidance")).toBeHidden();
    await addressButton(item, name).click();
    await expect(item.locator(".publication-guidance")).toBeVisible();
    await expect(item.locator(".publication-guidance")).not.toBeEmpty();
    await page.keyboard.press("Escape");
  }
});

test("compact rows prioritize names and keep publication explanations behind disclosure", async ({ page }, testInfo) => {
  const web = row(page, 0, "web:preview");
  const worker = row(page, 0, "worker");
  await expect(worker).not.toContainText("No web address");
  await expect(worker.locator(".status-dot")).toHaveCount(0);
  await expect(web.getByRole("link")).toHaveText("Open");
  for (const item of [web, worker]) {
    expect(await item.innerText()).not.toContain("locald-fixture.invalid");
    expect(await item.innerText()).not.toContain("feature-a/shop");
  }
  const linkStyle = await web.getByRole("link").evaluate((element) => {
    const style = getComputedStyle(element);
    return { background: style.backgroundColor, border: style.borderTopWidth };
  });
  expect(linkStyle).toEqual({ background: "rgba(0, 0, 0, 0)", border: "0px" });
  const publication = row(page, 1, "storybook");
  await expect(publication.locator(".publication-guidance")).toBeHidden();
  await addressButton(publication, "storybook").press("Enter");
  await expect(addressButton(publication, "storybook")).toHaveAttribute("aria-expanded", "true");
  await expect(publication.locator(".publication-guidance")).toContainText("Start the service in that application.");
  await page.screenshot({ path: testInfo.outputPath("publication-expanded.png") });
  await page.keyboard.press("Escape");
  await expect(addressButton(publication, "storybook")).toHaveAttribute("aria-expanded", "false");
  await expect(publication.locator(".publication-guidance")).toBeHidden();
});

for (const [state, label, explanation, nextStep] of [
  ["ready", "Ready", "Another application runs this service. It is ready to open at this address.", null],
  ["waiting_for_publisher", "Waiting for app", "Another application starts this service. locald is waiting for it to connect.", "Start the service in that application."],
  ["checking_endpoint", "Checking connection", "The application has connected. locald is checking whether the service can receive requests.", "Wait for locald to finish checking the connection."],
  ["endpoint_unhealthy", "Unavailable", "The application has connected, but the service is failing its health check.", "Check the application and its /api/health endpoint."],
  ["route_paused", "Paused", "The project is paused. locald is keeping this address but is not sending traffic to the service.", "Resume the project to restore access."],
  ["instance_missing", "Worktree missing", "The worktree is missing. locald is keeping this address but is not sending traffic to the service.", "Restore the worktree, or explicitly forget the project if this identity is no longer needed."],
] as const) {
  test(`app-managed ${state} explains readiness without managed controls`, async ({ page, request }) => {
    expect((await request.post(`/__fixture/publication?state=${state}`)).ok()).toBe(true);
    const item = row(page, 1, "storybook");
    await expect(page.getByTestId("service-row")).toHaveCount(serviceRows);
    await expect(item.locator(".publication-state")).toHaveText(label);
    await addressButton(item, "storybook").click();
    await expect(item.locator(".publication-guidance p").first()).toHaveText(explanation);
    await expect(item.locator(".publication-guidance p")).toHaveCount(nextStep ? 2 : 1);
    if (nextStep) await expect(item.locator(".publication-guidance p").nth(1)).toHaveText(nextStep);
    await expect(item.getByRole("link")).toHaveAttribute("href", "https://storybook.published.locald-fixture.invalid");
    await expect(item.getByRole("button", { name: /^(Inspect|Start|Stop|Restart|Reset|More) / })).toHaveCount(0);
    expect((await (await request.get("/__fixture/requests")).json()).requests).toEqual([]);
  });
}

for (const width of [945, 390]) {
  test(`project headings show identity and a short state, never operational detail, at ${width}px`, async ({ page, request }) => {
    await page.setViewportSize({ width, height: 963 });
    const projects = await (await request.get("/api/projects")).json();
    const failed = projects.find((project: { availability: { last_error?: string } }) => project.availability.last_error);
    // Same-named checkouts sit under their project heading and carry their own qualifier row.
    const shopGroup = page.locator('.rack-checkout-group[aria-label="shop"]', { has: header(page, 0) });
    await expect(shopGroup.locator(".rack-checkout-group-heading")).toHaveText(/^\s*shop\s*$/);
    await expect(header(page, 0)).toHaveText(/^\s*feature-a\/shop\s*$/);
    await expect(header(page, 0).getByRole("button")).toHaveCount(1);
    // A failed project says so in one word. Its diagnostic stays out of navigation.
    const failing = page.locator(`.rack-group-header[data-project-path="${failed.project_path}"]`);
    await expect(failing.locator(".group-state")).toHaveText("Failed");
    await expect(page.getByRole("navigation", { name: "Projects" })).not.toContainText("failed readiness");
    await expect(page.getByRole("navigation", { name: "Projects" })).not.toContainText("No such file or directory");
    // Keep-running policy is a mark of its own, independent of the group a project is in.
    await expect(failing.getByLabel("Always On: On")).toBeVisible();
    await expect(header(page, 0).getByLabel("Always On: On")).toHaveCount(0);
  });
}

test("projects are grouped by current condition, and quiet groups start collapsed without hiding their checkouts from search", async ({ page, request }) => {
  const projects = await (await request.get("/api/projects")).json();
  projects[1].availability = { ...projects[1].availability, state: "stopped", desired: false };
  await page.route("**/api/projects", route => route.fulfill({ json: projects }));
  await page.reload();
  await expect(section(page, "Needs attention")).toHaveAttribute("aria-expanded", "true");
  await expect(section(page, "Running")).toHaveAttribute("aria-expanded", "true");
  const stopped = section(page, "Stopped");
  await expect(stopped).toHaveAttribute("aria-expanded", "false");
  await expect(stopped).toContainText("1");
  await expect(row(page, 1, "web:preview")).toHaveCount(0);
  await expect(row(page, 0, "web:preview")).toBeVisible();
  // Search reaches a collapsed checkout by its path.
  const search = page.getByRole("textbox", { name: "Find a project" });
  await search.fill("feature-b");
  await expect(row(page, 1, "web:preview")).toBeVisible();
  await expect(row(page, 0, "web:preview")).toHaveCount(0);
  await search.fill("");
  await expect(row(page, 1, "web:preview")).toHaveCount(0);
  await stopped.click();
  await expect(stopped).toHaveAttribute("aria-expanded", "true");
  await expect(row(page, 1, "web:preview")).toBeVisible();
  await expect(row(page, 0, "web:preview")).toBeVisible();
});

test("unlisted worktree headings collapse their exact group until project attachment arrives", async ({ page, request }) => {
  const projects = await (await request.get("/api/projects")).json();
  let attached = false;
  await page.route("**/api/projects", route => route.fulfill({ json: attached ? projects : projects.filter((_: unknown, index: number) => index !== 1) }));
  await page.reload();
  const title = heading(page, 1);
  await expect(title).toHaveAttribute("aria-expanded", "true");
  await title.click();
  await expect(title).toHaveAttribute("aria-expanded", "false");
  await expect(row(page, 1, "web:preview")).toHaveCount(0);
  await expect(row(page, 0, "web:preview")).toBeVisible();
  expect(new URL(page.url()).searchParams.get("project")).toBeNull();
  await title.press("Enter");
  await expect(row(page, 1, "web:preview")).toBeVisible();
  await title.press("Space");
  await expect(row(page, 1, "web:preview")).toHaveCount(0);
  attached = true;
  await page.evaluate(() => window.dispatchEvent(new Event("focus")));
  // Once the project is known, its heading selects it and no longer folds it.
  await expect(title).not.toHaveAttribute("aria-expanded");
  await expect(title).not.toHaveAttribute("aria-current");
  await expect(row(page, 1, "web:preview")).toBeVisible();
  await title.click();
  await expect(title).toHaveAttribute("aria-current", "page");
  await expect.poll(() => new URL(page.url()).searchParams.get("project")).toBe(checkouts[1]);
});

for (const source of ["sidebar", "project"] as const) {
  for (const status of [200, 500]) {
    test(`pending ${source} restart locks that service's controls in both menus until HTTP ${status}`, async ({ page }) => {
      await heading(page, 0).click();
      const item = row(page, 0, "web:preview");
      const pane = paneRow(page, "web:preview");
      const restart = (surface: Locator) => surface.getByRole("button", { name: "Restart shop:web:preview", exact: true });
      const stop = (surface: Locator) => surface.getByRole("button", { name: "Stop shop:web:preview", exact: true });
      const [origin, mirror] = source === "sidebar" ? [item, pane] : [pane, item];
      const submitted: string[] = [];
      let release!: () => void;
      const held = new Promise<void>(resolve => { release = resolve; });
      await page.route("**/api/instances/*/services/*/*", async route => {
        submitted.push(new URL(route.request().url()).pathname);
        await held;
        await route.fulfill({ status, json: status === 200 ? {} : { error: "Fixture restart failed" } });
      });
      try {
        await addressButton(origin, "web:preview").click();
        await restart(origin).click();
        await expect.poll(() => submitted).toEqual([`/api/instances/${ids[0]}/services/web%3Apreview/restart`]);
        await expect(restart(origin)).toBeDisabled();
        await expect(stop(origin)).toBeDisabled();
        // The other surface's menu for the same service is locked too.
        await addressButton(mirror, "web:preview").click();
        await expect(restart(mirror)).toBeVisible();
        await expect(restart(mirror)).toBeDisabled();
        await expect(stop(mirror)).toBeDisabled();
        await page.keyboard.press("Escape");
        // The same-named service in the other checkout is unaffected.
        const other = row(page, 1, "web:preview");
        await addressButton(other, "web:preview").click();
        await expect(restart(other)).toBeEnabled();
        await page.keyboard.press("Escape");
        expect(submitted).toHaveLength(1);
      } finally {
        release();
      }
      await addressButton(mirror, "web:preview").click();
      await expect(restart(mirror)).toBeEnabled();
      await page.keyboard.press("Escape");
      await addressButton(origin, "web:preview").click();
      await expect(restart(origin)).toBeEnabled();
      expect(new URL(page.url()).searchParams.get("project")).toBe(checkouts[0]);
    });
  }
}

test("a bookmarked project in a collapsed group reveals its selected checkout", async ({ page, request }) => {
  const projects = await (await request.get("/api/projects")).json();
  projects[1].availability = { ...projects[1].availability, state: "stopped", desired: false };
  await page.route("**/api/projects", route => route.fulfill({ json: projects }));
  await page.goto(`/?project=${encodeURIComponent(checkouts[1])}`);
  await expect(section(page, "Stopped")).toHaveAttribute("aria-expanded", "true");
  await expect(heading(page, 1)).toHaveAttribute("aria-current", "page");
  await expect(header(page, 1).getByTestId("checkout-label")).toHaveText("feature-b/shop");
  await expect(row(page, 1, "web:preview")).toBeVisible();
});

test("a selected running project stays visible when a refresh moves it into a collapsed group", async ({ page, request }) => {
  const projects = await (await request.get("/api/projects")).json();
  await page.route("**/api/projects", route => route.fulfill({ json: projects }));
  await heading(page, 0).click();
  await expect(heading(page, 0)).toHaveAttribute("aria-current", "page");
  await expect(section(page, "Stopped")).toHaveCount(0);
  projects[0].availability = { ...projects[0].availability, state: "paused", desired: false, paused: true };
  await page.evaluate(() => window.dispatchEvent(new Event("focus")));
  const stopped = section(page, "Stopped");
  await expect(stopped).toHaveAttribute("aria-expanded", "true");
  await expect(heading(page, 0)).toHaveAttribute("aria-current", "page");
  await expect(header(page, 0).getByTestId("checkout-label")).toHaveText("feature-a/shop");
  await expect(row(page, 0, "web:preview")).toBeVisible();
});

test("a group that holds the selection can still be collapsed by hand", async ({ page }) => {
  await heading(page, 0).click();
  await expect(heading(page, 0)).toHaveAttribute("aria-current", "page");
  const running = section(page, "Running");
  await expect(running).toHaveAttribute("aria-expanded", "true");
  await running.click();
  await expect(running).toHaveAttribute("aria-expanded", "false");
  await expect(row(page, 0, "web:preview")).toHaveCount(0);
  // The project pane is unaffected, and the group opens again on request.
  await expect(page.locator(".project-view").getByText(checkouts[0], { exact: true })).toBeVisible();
  await running.click();
  await expect(running).toHaveAttribute("aria-expanded", "true");
  await expect(heading(page, 0)).toHaveAttribute("aria-current", "page");
});

test("Tab reaches the persistent link and native link activation leaves selection unchanged", async ({ page, request }) => {
  const item = row(page, 0, "web:preview");
  const button = select(item);
  await button.click();
  await expect(button).toHaveAttribute("aria-current", "true");
  const selection = page.url();
  await button.focus();
  await page.keyboard.press("Tab");
  const link = item.getByRole("link");
  await expect(link).toBeFocused();
  expect(await link.evaluate((element) => element.matches(":focus-visible"))).toBe(true);
  const focusStyle = await link.evaluate((element) => ({ outline: getComputedStyle(element).outlineStyle, width: getComputedStyle(element).outlineWidth, shadow: getComputedStyle(element).boxShadow }));
  expect((focusStyle.outline !== "none" && focusStyle.width !== "0px") || focusStyle.shadow !== "none").toBe(true);
  await link.press("Space");
  expect(page.url()).toBe(selection);
  for (const activate of [() => link.press("Enter"), () => link.click()]) {
    const popupPromise = page.waitForEvent("popup");
    await activate();
    const popup = await popupPromise;
    await expect(popup).toHaveTitle("Isolated fixture destination");
    expect(popup.url()).toBe(`${longDestination}/`);
    await popup.close();
    expect(page.url()).toBe(selection);
    await expect(button).toHaveAttribute("aria-current", "true");
  }
  expect((await (await request.get("/__fixture/requests")).json()).requests).toEqual([]);
});

test("address popover is keyboard accessible and Escape and close restore trigger focus", async ({ page, request }) => {
  const item = row(page, 0, "web:preview");
  const trigger = addressButton(item, "web:preview");
  const dialog = addressDialog(item, "web:preview");
  const selection = page.url();
  await item.getByRole("link").focus();
  await page.keyboard.press("Tab");
  await expect(trigger).toBeFocused();
  for (const key of ["Enter", "Space"]) {
    await trigger.press(key);
    await expect(dialog).toBeVisible();
    await expect(dialog.getByTestId("destination-url")).toHaveText(longDestination);
    await expect(dialog.getByRole("button", { name: "Copy URL", exact: true })).toBeFocused();
    await page.keyboard.press("Escape");
    await expect(dialog).toBeHidden();
    await expect(trigger).toBeFocused();
    expect(page.url()).toBe(selection);
  }
  await trigger.click();
  await dialog.getByRole("button", { name: "Close service options", exact: true }).click();
  await expect(dialog).toBeHidden();
  await expect(trigger).toBeFocused();
  expect(page.url()).toBe(selection);
  expect((await (await request.get("/__fixture/requests")).json()).requests).toEqual([]);
});

test("address popover light dismiss preserves independent pointer actions and non-navigation focus", async ({ page, request }) => {
  // The menu opens below its row, so the outside targets are rows above it.
  const item = row(page, 0, "database");
  const dialog = addressDialog(item, "database");
  const trigger = addressButton(item, "database");
  const otherRow = row(page, 1, "web:preview");
  const selection = page.url();
  // More opens local UI without goto(), so this directly proves that light
  // dismissal preserves the newly focused outside control.
  const more = addressButton(otherRow, "web:preview");
  await trigger.click();
  await expect(dialog).toBeVisible();
  await more.click();
  await expect(dialog).toBeHidden();
  await expect(addressDialog(otherRow, "web:preview").getByRole("button", {name:"Copy URL",exact:true})).toBeFocused();
  await expect(more).toHaveAttribute("aria-expanded", "true");
  expect(page.url()).toBe(selection);

  await trigger.click();
  await expect(dialog).toBeVisible();
  const otherSelect = select(otherRow);
  await otherSelect.click();
  await expect(dialog).toBeHidden();
  await expect(otherSelect).toHaveAttribute("aria-current", "true");
  await expect(select(item)).not.toHaveAttribute("aria-current");
  await expect.poll(() => new URL(page.url()).searchParams.get("service")).toBe(`${ids[1]}/web:preview`);
  // +page.svelte navigates with keepFocus, so focus stays on the sidebar row
  // that was used. The popover must not restore its own address trigger over it.
  await expect(otherSelect).toBeFocused();
  await expect(trigger).not.toBeFocused();
  expect((await (await request.get("/__fixture/requests")).json()).requests).toEqual([]);
});

for (const fail of [false, true]) {
  test(`copying full address reports ${fail ? "failure with manual recovery" : "success"} without changing selection`, async ({ page, request }) => {
    // This stub belongs only to the isolated Playwright page. It never calls the
    // system clipboard, including in the success case.
    await page.evaluate((fail) => {
      const state = window as unknown as { fixtureCopiedUrls: string[] };
      state.fixtureCopiedUrls = [];
      Object.defineProperty(navigator, "clipboard", { configurable: true, value: {
        writeText: async (value: string) => {
          state.fixtureCopiedUrls.push(value);
          if (fail) throw new DOMException("Fixture clipboard denied", "NotAllowedError");
        },
      } });
    }, fail);
    const item = row(page, 0, "web:preview");
    const selection = page.url();
    await addressButton(item, "web:preview").click();
    const dialog = addressDialog(item, "web:preview");
    await expect(dialog.getByTestId("destination-url")).toHaveText(longDestination);
    await dialog.getByRole("button", { name: "Copy URL", exact: true }).click();
    await expect(dialog.getByRole("status")).toHaveText(fail
      ? "Could not copy URL. Select the address and copy it manually."
      : "Copied URL");
    expect(await page.evaluate(() => (window as unknown as { fixtureCopiedUrls: string[] }).fixtureCopiedUrls)).toEqual([longDestination]);
    await expect(dialog).toBeVisible();
    expect(page.url()).toBe(selection);
    expect((await (await request.get("/__fixture/requests")).json()).requests).toEqual([]);
  });
}

for (const width of [390, 640]) {
  test(`full address popover stays inside the ${width}px viewport`, async ({ page }, testInfo) => {
    await page.setViewportSize({ width, height: 844 });
    const item = row(page, 0, "web:preview");
    await addressButton(item, "web:preview").click();
    const dialog = addressDialog(item, "web:preview");
    await expect(dialog).toBeVisible();
    const bounds = await dialog.boundingBox();
    expect(bounds!.x).toBeGreaterThanOrEqual(0);
    expect(bounds!.y).toBeGreaterThanOrEqual(0);
    expect(bounds!.x + bounds!.width).toBeLessThanOrEqual(width);
    expect(bounds!.y + bounds!.height).toBeLessThanOrEqual(844);
    const address = dialog.getByTestId("destination-url");
    await expect(address).toHaveText(longDestination);
    expect(await address.evaluate((element) => element.scrollWidth <= element.clientWidth + 1)).toBe(true);
    const copyBounds = await dialog.getByRole("button", { name: "Copy URL", exact: true }).boundingBox();
    expect(copyBounds!.x).toBeGreaterThanOrEqual(bounds!.x);
    expect(copyBounds!.x + copyBounds!.width).toBeLessThanOrEqual(bounds!.x + bounds!.width);
    await page.screenshot({ path: testInfo.outputPath(`address-popover-${width}.png`), fullPage: true });
  });
}

for (const key of ["Enter", "Space"] as const) {
  test(`Restart ${key} submits one instance-scoped request and preserves selection`, async ({ page, request }) => {
    const item = row(page, 1, "web:preview");
    const selection = page.url();
    await addressButton(item, "web:preview").click();
    const action = item.getByRole("button", { name: "Restart shop:web:preview", exact: true });
    const response = page.waitForResponse((response) => response.request().method() === "POST");
    await action.focus();
    await action.press(key);
    expect((await response).ok()).toBe(true);
    await expect(action).toBeEnabled();
    const records = (await (await request.get("/__fixture/requests")).json()).requests;
    expect(records).toEqual([{ method: "POST", path: `/api/instances/${ids[1]}/services/web%3Apreview/restart`, instance_id: ids[1], service_name: "web:preview", action: "restart" }]);
    expect(page.url()).toBe(selection);
    await expect(select(item)).not.toHaveAttribute("aria-current");
  });
}

test("Start and More/Stop pointer actions target only the chosen instance", async ({ page, request }) => {
  const stopped = row(page, 0, "api");
  await addressButton(stopped, "api").click();
  await stopped.getByRole("button", { name: "Start shop:api", exact: true }).click();
  await expect.poll(async () => (await (await request.get("/__fixture/requests")).json()).requests.length).toBe(1);
  // Finish this menu interaction before targeting a row that may sit behind
  // the native top-layer popover at denser sidebar spacing.
  await addressDialog(stopped, "api").getByRole("button", { name: "Close service options", exact: true }).click();
  await expect(addressDialog(stopped, "api")).toBeHidden();
  const running = row(page, 1, "web:preview");
  await addressButton(running, "web:preview").click();
  await running.getByRole("button", { name: "Stop shop:web:preview", exact: true }).click();
  await expect.poll(async () => (await (await request.get("/__fixture/requests")).json()).requests.length).toBe(2);
  const records = (await (await request.get("/__fixture/requests")).json()).requests;
  expect(records.map(({ instance_id, service_name, action }: { instance_id: string; service_name: string; action: string }) => ({ instance_id, service_name, action }))).toEqual([
    { instance_id: ids[0], service_name: "api", action: "start" },
    { instance_id: ids[1], service_name: "web:preview", action: "stop" },
  ]);
  expect(new URL(page.url()).searchParams.get("monitor")).toBeNull();
});
