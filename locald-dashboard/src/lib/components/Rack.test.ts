import { beforeEach, describe, expect, it, vi } from 'vitest';
import { render } from 'svelte/server';
import type { ProjectListEntry } from '$lib/api';
import { projectList } from '$lib/stores/projects';
import { services } from '$lib/stores/services';
import { serviceIdentity, type PublicationState, type ServiceStatus } from '$lib/types';
import Rack from './Rack.svelte';

vi.mock('lucide-svelte', async () => (await import('./icon-stub')).iconStub());

const path = '/work/shop';
const service = (name: string, extra: Partial<ServiceStatus> = {}): ServiceStatus => ({
	name: `shop:${name}`,
	instance_id: '00000000-0000-0000-0000-000000000001',
	service_name: name,
	service_type: 'exec',
	pid: 1,
	port: 4000,
	status: 'running',
	url: `https://${name}.shop.localhost`,
	connection_url: null,
	domain: null,
	health_status: 'Healthy',
	health_source: 'Tcp',
	path,
	workspace: null,
	constellation: null,
	warnings: [],
	...extra
});
const web = service('web');
const api = service('api');
const docs = service('docs', { service_type: 'published', status: 'externally_managed' });
const attached: ProjectListEntry = {
	project_name: 'shop',
	project_path: path,
	section: 'Active',
	is_running: true
};

/** The opening tag of the sidebar row with this kind and key. */
function row(html: string, kind: string, key: string): string {
	const tag = [...html.matchAll(/<button\b[^>]*>/g)]
		.map((match) => match[0])
		.find(
			(tag) => tag.includes(`data-rack-nav="${kind}"`) && tag.includes(`data-rack-key="${key}"`)
		);
	if (!tag) throw new Error(`no ${kind} row for ${key}`);
	return tag;
}

/** Everything inside the sidebar row's button: what one press of it acts on. */
function rowContent(html: string, kind: string, key: string): string {
	const start = html.indexOf(row(html, kind, key));
	return html.slice(start, html.indexOf('</button>', start));
}

/** What a service's button shows: its marks' opening tags and its status words. */
function serviceRow(html: string, target: ServiceStatus) {
	const content = rowContent(html, 'service', serviceIdentity(target));
	const status = content.match(/<span class="service-state([^"]*)"[^>]*>([^<]*)</);
	if (!status) throw new Error(`no status for ${target.name}`);
	return {
		marks: content.match(/<span class="service-mark[^>]*>/g) ?? [],
		status: status[2],
		statusHidden: status[1].includes('visually-hidden')
	};
}
const mark = (shape: string, condition: string) =>
	expect.stringContaining(`data-mark="${shape}" data-condition="${condition}"`);

describe('sidebar rows', () => {
	beforeEach(() => {
		services.set([web, api, docs]);
		projectList.set([attached]);
	});

	it('marks only the selected row as current, with the checkout retained as context', () => {
		const { body } = render(Rack, {
			props: { selectedProject: path, selectedService: serviceIdentity(web) }
		});
		expect(row(body, 'project', path)).not.toContain('aria-current');
		expect(row(body, 'service', serviceIdentity(web))).toContain('aria-current="true"');
		expect(row(body, 'service', serviceIdentity(api))).not.toContain('aria-current');
		expect(body.match(/aria-current=/g)).toHaveLength(1);
		const project = render(Rack, { props: { selectedProject: path } }).body;
		expect(row(project, 'project', path)).toContain('aria-current="page"');
		expect(row(project, 'service', serviceIdentity(web))).not.toContain('aria-current');
		expect(project.match(/aria-current=/g)).toHaveLength(1);
	});

	it('shows monitoring nowhere in the list: rows navigate, they are not toggles', () => {
		const selected = { selectedProject: path, selectedService: serviceIdentity(web) };
		const monitoring = render(Rack, {
			props: { ...selected, monitored: [serviceIdentity(api), 'locald'] }
		}).body;
		const list = (html: string) =>
			html.slice(html.indexOf('class="rack-list'), html.indexOf('class="rack-footer'));
		expect(list(monitoring)).toBe(list(render(Rack, { props: selected }).body));
		expect(list(monitoring)).not.toContain('aria-pressed');
	});

	it('gives a managed service one mark, inside the one button that shows its logs', () => {
		const { body } = render(Rack, { props: { selectedProject: path } });
		for (const managed of [web, api]) {
			expect(serviceRow(body, managed).marks).toEqual([mark('logs', 'ready')]);
			expect(row(body, 'service', serviceIdentity(managed))).toContain(
				`title="Show logs for ${managed.service_name}"`
			);
		}
		// The mark is decoration on that button: the list gains no second control for logs.
		const list = body.slice(body.indexOf('class="rack-list'), body.indexOf('class="rack-footer'));
		expect(list.match(/data-rack-nav="service"/g)).toHaveLength(3);
		expect(list.match(/class="service-mark/g)).toHaveLength(3);
		expect(list).not.toMatch(/type="checkbox"|role="(checkbox|switch)"|aria-pressed|aria-checked/);
	});

	it('marks each service from its own report, whatever its project or siblings report', () => {
		const failed = service('failed', { status: 'stopped', pid: null, health_status: 'Unhealthy' });
		const stopped = service('stopped', { status: 'stopped', pid: null, health_status: 'Unknown' });
		const unhealthy = service('unhealthy', { health_status: 'Unhealthy' });
		const starting = service('starting', { health_status: 'Starting' });
		const building = service('building', { status: 'building', health_status: 'Starting' });
		services.set([web, failed, stopped, unhealthy, starting, building]);
		projectList.set([
			{
				...attached,
				availability: {
					desired: true,
					state: 'failed',
					always_on: false,
					paused: false,
					reasons: [],
					demands: []
				}
			}
		]);
		const { body } = render(Rack, { props: { selectedProject: path } });
		const shown = (target: ServiceStatus) => serviceRow(body, target);
		// A problem has its own shape and stays in words. Only a healthy row hides its
		// status from sight, keeping it for assistive technology.
		expect(shown(failed)).toEqual({
			marks: [mark('problem', 'problem')],
			status: 'Failed',
			statusHidden: false
		});
		expect(shown(unhealthy)).toMatchObject({
			marks: [mark('problem', 'problem')],
			status: 'Unhealthy'
		});
		expect(shown(stopped)).toEqual({
			marks: [mark('logs', 'idle')],
			status: 'Stopped',
			statusHidden: false
		});
		expect(shown(starting)).toEqual({
			marks: [mark('logs', 'starting')],
			status: 'Starting',
			statusHidden: false
		});
		expect(shown(building)).toMatchObject({
			marks: [mark('logs', 'starting')],
			status: 'Building'
		});
		expect(shown(web)).toEqual({
			marks: [mark('logs', 'ready')],
			status: 'Running',
			statusHidden: true
		});
	});

	it('keeps the mark the same whether or not its row is selected', () => {
		const stopped = service('stopped', { status: 'stopped', pid: null, health_status: 'Unknown' });
		services.set([web, stopped]);
		const selected = (target: ServiceStatus) =>
			render(Rack, { props: { selectedProject: path, selectedService: serviceIdentity(target) } })
				.body;
		const unselected = render(Rack, { props: { selectedProject: path } }).body;
		for (const target of [web, stopped]) {
			expect(serviceRow(selected(target), target)).toEqual(serviceRow(unselected, target));
		}
	});

	it('gives published services their own mark and a row that leads to their project', () => {
		const { body } = render(Rack, { props: { selectedProject: path } });
		const published = row(body, 'service', serviceIdentity(docs));
		expect(published).not.toContain('disabled');
		expect(published).not.toContain('aria-current');
		expect(published).not.toContain('Show logs');
		expect(published).toContain('title="App-managed service"');
		expect(serviceRow(body, docs).marks).toEqual([mark('app', 'idle')]);
	});

	it('marks an app-managed service from its publication, keeping its status in words', () => {
		const publication = (state: PublicationState) =>
			service(state, {
				service_type: 'published',
				status: 'externally_managed',
				publication: { state, origin: `https://${state}.shop.localhost`, explanation: '' }
			});
		const ready = publication('ready');
		const checking = publication('checking_endpoint');
		const unavailable = publication('endpoint_unhealthy');
		const waiting = publication('waiting_for_publisher');
		services.set([web, ready, checking, unavailable, waiting]);
		const { body } = render(Rack, { props: { selectedProject: path } });
		const shown = (target: ServiceStatus) => serviceRow(body, target);
		expect(shown(ready)).toEqual({
			marks: [mark('app', 'ready')],
			status: 'Ready',
			statusHidden: false
		});
		expect(shown(checking)).toMatchObject({
			marks: [mark('app', 'starting')],
			status: 'Checking connection'
		});
		expect(shown(waiting)).toMatchObject({
			marks: [mark('app', 'idle')],
			status: 'Waiting for app'
		});
		// The problem shape claims no managed logs: the row still says who runs the service.
		expect(shown(unavailable)).toMatchObject({
			marks: [mark('problem', 'problem')],
			status: 'Unavailable'
		});
		expect(row(body, 'service', serviceIdentity(unavailable))).toContain(
			'title="App-managed service"'
		);
	});

	it('keeps a service without a checkout as a row that opens monitoring', () => {
		const standalone = service('standalone', { path: null, instance_id: null });
		const external = service('external', {
			path: null,
			instance_id: null,
			service_type: 'published',
			status: 'externally_managed'
		});
		services.set([web, standalone, external]);
		const { body } = render(Rack, { props: { selectedProject: path } });
		const managed = row(body, 'service', serviceIdentity(standalone));
		expect(managed).toContain('title="Monitor shop:standalone"');
		expect(managed).not.toContain('disabled');
		expect(serviceRow(body, standalone).marks).toEqual([mark('logs', 'ready')]);
		// Nothing can show an app-managed service that has no project page.
		expect(row(body, 'service', serviceIdentity(external))).toContain('disabled');
		expect(serviceRow(body, external).marks).toEqual([mark('app', 'idle')]);
	});

	it('pins a project with Always On enabled, naming the setting as its page does', () => {
		const kept = (always_on: boolean) => {
			projectList.set([
				{
					...attached,
					availability: {
						desired: true,
						state: 'ready',
						always_on,
						paused: false,
						reasons: [{ code: 'always_on', message: 'Always On policy is enabled.' }],
						demands: []
					}
				}
			]);
			return rowContent(render(Rack, { props: { selectedProject: path } }).body, 'project', path);
		};
		expect(kept(true)).toContain('aria-label="Always On: On"');
		expect(kept(true)).toContain('title="Always On: On"');
		expect(kept(true)).not.toMatch(/Keep available|Keep running|Pinned/);
		expect(kept(false)).not.toContain('Always On');
	});

	it('hides redundant Running badge on healthy Ready projects and styles failed verification as an issue', () => {
		services.set([web]);
		projectList.set([
			{
				...attached,
				project_path: '/work/healthy',
				project_name: 'healthy',
				availability: {
					desired: true,
					state: 'ready',
					always_on: false,
					paused: false,
					reasons: [],
					demands: []
				}
			},
			{
				...attached,
				project_path: '/work/broken',
				project_name: 'broken',
				availability: {
					desired: false,
					state: 'verifying',
					always_on: false,
					paused: false,
					reasons: [],
					demands: [],
					last_error: 'checkout identity mismatch'
				}
			}
		]);
		const { body } = render(Rack, { props: { selectedProject: null } });
		expect(rowContent(body, 'project', '/work/healthy')).not.toContain('group-state');
		expect(rowContent(body, 'project', '/work/broken')).toMatch(/class="group-state[^"]*failed"/);
	});

	it('groups same-named checkouts under one project heading without inline double truncation', () => {
		const mainPath = '/work/vscode-vercel';
		const wtPath = '/work/vscode-vercel.worktrees/demo-inplace-edit';
		const mainWeb = service('web', {
			name: 'vscode-vercel-studio:web',
			instance_id: '00000000-0000-0000-0000-000000000010',
			path: mainPath
		});
		const wtWeb = service('web', {
			name: 'vscode-vercel-studio:web',
			instance_id: '00000000-0000-0000-0000-000000000011',
			path: wtPath
		});
		services.set([mainWeb, wtWeb]);
		projectList.set([
			{
				project_name: 'vscode-vercel-studio',
				project_path: mainPath,
				section: 'Active',
				is_running: true
			},
			{
				project_name: 'vscode-vercel-studio',
				project_path: wtPath,
				section: 'Active',
				is_running: true
			}
		]);

		const { body } = render(Rack, { props: { selectedProject: wtPath } });
		expect(body.match(/class="rack-checkout-group-heading/g)).toHaveLength(1);
		expect(body).toContain('aria-label="vscode-vercel-studio"');
		expect(rowContent(body, 'project', mainPath)).toContain('vscode-vercel');
		expect(rowContent(body, 'project', mainPath)).not.toContain('vscode-vercel-studio');
		expect(rowContent(body, 'project', mainPath)).toContain(`title="${mainPath}"`);
		expect(rowContent(body, 'project', wtPath)).toContain('demo-inplace-edit');
		expect(rowContent(body, 'project', wtPath)).not.toContain('vscode-vercel-studio');
		expect(rowContent(body, 'project', wtPath)).toContain(`title="${wtPath}"`);
		expect(row(body, 'project', wtPath)).toContain('aria-current="page"');
		expect(row(body, 'project', mainPath)).not.toContain('aria-current');
	});

	it('retains service status wording in compacted single-service rows', () => {
		const waiting = service('storybook', {
			service_type: 'published',
			status: 'externally_managed',
			publication: {
				state: 'waiting_for_publisher',
				origin: 'https://storybook.shop.localhost',
				explanation: ''
			}
		});
		services.set([waiting]);
		projectList.set([attached]);

		const waitingHtml = render(Rack, { props: { selectedProject: null } }).body;
		const waitingButton = rowContent(waitingHtml, 'project', path);
		expect(waitingButton).toContain('Waiting for app');
		expect(waitingButton).toMatch(/<span class="service-state [^"]*publication-state[^"]*"/);
		expect(waitingButton).not.toMatch(/service-state[^"]*visually-hidden/);

		const healthy = service('web');
		services.set([healthy]);
		const healthyHtml = render(Rack, { props: { selectedProject: null } }).body;
		const healthyButton = rowContent(healthyHtml, 'project', path);
		expect(healthyButton).toMatch(/<span class="service-state[^"]*visually-hidden[^"]*">Running</);
	});
});
