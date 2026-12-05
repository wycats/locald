import { beforeEach, describe, expect, it, vi } from 'vitest';
import { render } from 'svelte/server';
import type { ProjectAvailabilityStatus, ProjectListEntry } from '$lib/api';
import { projectList } from '$lib/stores/projects';
import { services } from '$lib/stores/services';
import { serviceIdentity, type ServiceStatus } from '$lib/types';
import ProjectView from './ProjectView.svelte';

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
	health_source: 'tcp',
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
	attachments: [],
	is_running: true
};

const text = (html: string) =>
	html
		.replace(/<!--.*?-->/g, '')
		.replace(/<[^>]+>/g, ' ')
		.replace(/\s+/g, ' ');
const view = (selectedService: string | null = null) =>
	render(ProjectView, { props: { projectPath: path, selectedService } }).body;
const expandButtons = (html: string) => html.match(/id="expand-project-logs"/g) ?? [];
const serviceRows = (html: string) =>
	html.slice(html.indexOf('class="service-list'), html.indexOf('</section>'));

describe('project log source', () => {
	beforeEach(() => {
		services.set([web, api, docs]);
		projectList.set([attached]);
	});

	it('expands from the Logs section alone: service rows carry no monitoring control', () => {
		const html = view();
		expect(serviceRows(html)).toContain('App-managed');
		expect(serviceRows(html)).not.toMatch(/Monitor|expand-project-logs/);
		expect(expandButtons(html)).toHaveLength(1);
		expect(text(html)).toContain('Logs · All services');
	});

	it('shows the selected service as the scope of the same single Logs section', () => {
		const html = view(serviceIdentity(api));
		expect(text(html)).toContain('Logs · api');
		expect(text(html)).toContain('Show all services');
		expect(expandButtons(html)).toHaveLength(1);
	});

	it('says where an app-managed service keeps its output, and offers nothing to expand', () => {
		const html = view(serviceIdentity(docs));
		expect(text(html)).toContain('Logs are managed by the application running this service.');
		expect(text(html)).toContain('View all managed logs');
		expect(expandButtons(html)).toHaveLength(0);
		expect(html).not.toContain('class="log-toolbar');
	});

	it('offers no managed logs to a checkout that has only app-managed services', () => {
		services.set([docs]);
		const html = view(serviceIdentity(docs));
		expect(text(html)).toContain('Logs are managed by the application running this service.');
		expect(text(html)).not.toContain('View all managed logs');
		expect(expandButtons(view())).toHaveLength(0);
	});
});

describe('project service rows', () => {
	beforeEach(() => projectList.set([attached]));

	/** Each row's indicator condition and the status words beside its name. */
	const rows = (html: string) =>
		[
			...serviceRows(html).matchAll(
				/data-condition="(\w+)"><\/span>\s*<strong[^>]*>([^<]*)<\/strong>\s*<span class="service-status([^"]*)">([^<]*)</g
			)
		].map(([, condition, name, classes, status]) => ({
			name,
			condition,
			status,
			statusHidden: classes.includes('visually-hidden')
		}));

	it('describes each service from its own report, in the words the sidebar uses', () => {
		services.set([
			web,
			service('failed', { status: 'stopped', pid: null, health_status: 'Unhealthy' }),
			service('stopped', { status: 'stopped', pid: null, health_status: 'Unknown' }),
			service('starting', { health_status: 'Starting' }),
			docs
		]);
		expect(rows(view())).toEqual([
			{ name: 'web', condition: 'ready', status: 'Running', statusHidden: true },
			{ name: 'failed', condition: 'problem', status: 'Failed', statusHidden: false },
			{ name: 'stopped', condition: 'idle', status: 'Stopped', statusHidden: false },
			{ name: 'starting', condition: 'starting', status: 'Starting', statusHidden: false },
			{ name: 'docs', condition: 'idle', status: 'Status unknown', statusHidden: false }
		]);
	});
});

describe('project verification', () => {
	it('explains the pending check without claiming the setting is Off or asking for a new start', () => {
		services.set([]);
		projectList.set([
			{
				...attached,
				is_running: false,
				availability: {
					desired: false,
					state: 'starting',
					always_on: false,
					paused: false,
					demands: [],
					reasons: [
						{
							code: 'project_verification_pending',
							message: 'Checking the checkout and previous processes.'
						}
					]
				}
			}
		]);
		const html = view();
		expect(text(html)).toContain('Checking this project');
		expect(text(html)).toContain('Checking the checkout and previous processes.');
		expect(text(html)).toContain('Pause');
		expect(text(html)).not.toContain('Keep available Off');
		expect(text(html)).not.toContain('locald up');
		expect(text(html)).not.toContain('Resume project');
	});
});

describe('project header', () => {
	const availability = (
		overrides: Partial<ProjectAvailabilityStatus>
	): ProjectAvailabilityStatus => ({
		desired: true,
		state: 'ready',
		always_on: false,
		paused: false,
		reasons: [],
		demands: [],
		...overrides
	});
	/** The header's facts: each label with the value beside it. */
	const facts = (html: string) =>
		Object.fromEntries(
			[
				...html.matchAll(
					/class="fact-label[^>]*>([^<]*)<\/span>\s*<(?:span|strong)[^>]*>(?:<i[^>]*><\/i>)?([^<]*)</g
				)
			].map(([, label, value]) => [label, value])
		);
	const header = (shown?: ProjectAvailabilityStatus) => {
		services.set([web]);
		projectList.set([{ ...attached, availability: shown }]);
		const html = view();
		return html.slice(
			html.indexOf('class="project-summary'),
			html.indexOf('class="project-content')
		);
	};

	it('states the setting beside the status, in the setting’s own words', () => {
		expect(facts(header(availability({ always_on: true })))).toEqual({
			Status: 'Ready',
			'Keep available': 'On'
		});
		expect(facts(header(availability({ always_on: false })))).toEqual({
			Status: 'Ready',
			'Keep available': 'Off'
		});
		expect(
			facts(header(availability({ state: 'failed', always_on: true, last_error: 'Port in use.' })))
		).toEqual({ Status: 'Failed', 'Keep available': 'On' });
	});

	it('states no setting when the choice is not known', () => {
		expect(facts(header(undefined))).toEqual({ Status: 'Unknown' });
		expect(facts(header(availability({ state: 'missing', desired: false })))).toEqual({
			Status: 'Missing'
		});
	});

	it('uses none of the earlier policy terms', () => {
		for (const shown of [
			availability({
				always_on: true,
				reasons: [{ code: 'always_on', message: 'Always On policy is enabled.' }]
			}),
			availability({ state: 'missing', desired: false }),
			availability({ always_on: false })
		]) {
			services.set([web]);
			projectList.set([{ ...attached, availability: shown }]);
			expect(text(view())).not.toMatch(/Always On|Automatic|Keep running|policy|Activity/);
		}
	});
});
