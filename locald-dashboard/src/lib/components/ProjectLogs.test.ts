import { describe, expect, it, vi } from 'vitest';
import { render } from 'svelte/server';
import { projectLogSource, type ManagedLogSource } from '$lib/project-logs';
import { serviceIdentity, type ServiceStatus } from '$lib/types';
import ProjectLogs from './ProjectLogs.svelte';

vi.mock('lucide-svelte', async () => (await import('./icon-stub')).iconStub());

const service = (name: string): ServiceStatus => ({
	name: `shop:${name}`,
	instance_id: '00000000-0000-0000-0000-000000000001',
	service_name: name,
	service_type: 'exec',
	pid: 1,
	port: 4000,
	status: 'running',
	url: null,
	connection_url: null,
	domain: null,
	health_status: 'Healthy',
	health_source: 'tcp',
	path: '/work/shop',
	workspace: null,
	constellation: null,
	warnings: []
});
const web = service('web');
const api = service('api');

const text = (html: string) =>
	html
		.replace(/<!--.*?-->/g, '')
		.replace(/<[^>]+>/g, ' ')
		.replace(/\s+/g, ' ')
		.trim();
function toolbar(services: ServiceStatus[], selected: string | null) {
	const source = projectLogSource(services, selected) as ManagedLogSource;
	const { body } = render(ProjectLogs, { props: { source, projectName: 'shop' } });
	const html = body.slice(body.indexOf('class="log-toolbar'), body.indexOf('class="log-content'));
	return {
		body,
		heading: text(html.match(/<h3[^>]*>(.*?)<\/h3>/s)?.[1] ?? ''),
		buttons: [...html.matchAll(/<button\b[^>]*>(.*?)<\/button>/gs)].map((match) => text(match[1])),
		expand: html.match(/<button\b[^>]*id="expand-project-logs"[^>]*>/)?.[0] ?? ''
	};
}

describe('project log toolbar', () => {
	it('names the scope beside the heading and offers no second way to choose it', () => {
		const all = toolbar([web, api], null);
		expect(all.heading).toBe('Logs · All services');
		expect(all.body).not.toMatch(/<select|role="combobox"/);
		expect(all.buttons).not.toContain('Show all services');
	});

	it('offers to show all services only while one of several is selected', () => {
		const one = toolbar([web, api], serviceIdentity(api));
		expect(one.heading).toBe('Logs · api');
		expect(one.buttons).toContain('Show all services');

		const only = toolbar([web], serviceIdentity(web));
		expect(only.heading).toBe('Logs · web');
		expect(only.buttons).not.toContain('Show all services');
	});

	it('has one Expand action, named for assistive technology and apart from the options', () => {
		const { expand, buttons } = toolbar([web, api], null);
		expect(expand).toContain('aria-label="Expand logs"');
		expect(expand).not.toContain('disabled');
		expect(buttons.filter((label) => label === 'Expand')).toHaveLength(1);
	});

	it('says a selection is unavailable, and has nothing to expand', () => {
		const stale = toolbar([web, api], '00000000-0000-0000-0000-000000000001/worker');
		expect(stale.heading).toBe('Logs · Selected service unavailable');
		expect(stale.buttons).toContain('Show all services');
		expect(stale.expand).toContain('disabled');
		expect(text(stale.body)).toContain('The selected service is not currently reported.');
	});
});
