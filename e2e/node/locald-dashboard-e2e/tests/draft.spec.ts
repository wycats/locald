import { test, expect } from '@playwright/test';

const path = '/fixture/plan';
const configuration = '[project]\nname = "plan"\n\n[services.web]\ncommand = \'pnpm dev --port "$PORT"\'\n';
test.beforeEach(async ({ page, request, context, baseURL }) => {
  await request.post('/__fixture/reset');
  await request.post('/__fixture/draft', { data: { path, draft: { configuration, terminal: null } } });
  await request.post('/__fixture/availability', { data: { path, availability: { desired: true, state: 'ready', always_on: true, paused: false, reasons: [], demands: [] } } });
  await context.route('**/*', route => new URL(route.request().url()).origin === baseURL ? route.continue() : route.abort());
  await page.goto('/?project=' + encodeURIComponent(path));
  await expect(page.getByRole('region', { name: 'Local draft' })).toBeVisible();
});

test('save reviews the exact file without a lifecycle action', async ({ page, request }) => {
  const before = await (await request.get('/api/state')).json();
  const projectsBefore = await (await request.get('/api/projects')).json();
  await page.getByRole('button', { name: 'Save to project', exact: true }).click();
  await expect(page.getByLabel('Configuration to save')).toHaveText(configuration);
  await page.getByRole('button', { name: 'Save locald.toml', exact: true }).click();
  await expect(page.getByRole('region', { name: 'Local draft' })).toHaveCount(0);
  expect(await (await request.get('/api/state')).json()).toEqual(before);
  const after = await (await request.get('/api/projects')).json();
  expect(after.find((item: any) => item.project_path === path).availability).toEqual(projectsBefore.find((item: any) => item.project_path === path).availability);
  const { requests } = await (await request.get('/__fixture/requests')).json();
  expect(requests.map((item: any) => item.path)).toEqual(['/api/projects/save-draft']);
  expect(requests[0].body).toEqual({ path, configuration });
});

test('cancel preserves the draft and discard requires confirmation', async ({ page, request }) => {
  await page.getByRole('button', { name: 'Discard…', exact: true }).click();
  await expect(page.getByRole('heading', { name: 'Discard this draft?' })).toBeVisible();
  await page.getByRole('button', { name: 'Cancel', exact: true }).click();
  expect((await (await request.get('/__fixture/requests')).json()).requests).toEqual([]);
  await page.getByRole('button', { name: 'Discard…', exact: true }).click();
  await page.getByRole('button', { name: 'Stop and discard', exact: true }).click();
  await expect(page.getByRole('region', { name: 'Local draft' })).toHaveCount(0);
  const after = await (await request.get('/api/projects')).json();
  expect(after).toHaveLength(3);
  expect(after.some((item: any) => item.project_path === path)).toBe(false);
});

test('a rejected save keeps the review and explains the conflict', async ({ page }) => {
  await page.route('**/api/projects/save-draft', route => route.fulfill({ status: 409, body: 'locald.toml already exists; nothing was overwritten' }));
  await page.getByRole('button', { name: 'Save to project', exact: true }).click();
  await page.getByRole('button', { name: 'Save locald.toml', exact: true }).click();
  await expect(page.getByRole('alert')).toContainText('nothing was overwritten');
  await expect(page.getByLabel('Configuration to save')).toHaveText(configuration);
});

test('saving a paused draft does not request Resume', async ({ page, request }) => {
  const paused = { desired: false, state: 'paused', always_on: true, paused: true, reasons: [], demands: [] };
  await request.post('/__fixture/availability', { data: { path, availability: paused } });
  await page.reload();
  await page.getByRole('button', { name: 'Save to project', exact: true }).click();
  await page.getByRole('button', { name: 'Save locald.toml', exact: true }).click();
  await expect(page.getByRole('region', { name: 'Local draft' })).toHaveCount(0);
  const projects = await (await request.get('/api/projects')).json();
  expect(projects.find((item: any) => item.project_path === path).availability).toEqual(paused);
});

test('a finite command is Finished and offers explicit Resume', async ({ page, request }) => {
  await request.post('/__fixture/draft', { data: { path, draft: { configuration, terminal: 'Finished. This command exited successfully. Resume explicitly to run it again.' } } });
  await request.post('/__fixture/availability', { data: { path, availability: { desired: true, state: 'stopped', always_on: true, paused: false, reasons: [], demands: [] } } });
  await page.reload();
  await expect(page.locator('.project-summary .status')).toHaveText('Finished');
  await expect(page.locator('.project-actions').getByRole('button', { name: 'Resume', exact: true })).toBeVisible();
  expect((await (await request.get('/__fixture/requests')).json()).requests).toEqual([]);
});
