import { beforeEach, describe, expect, it, vi } from 'vitest';
import { render } from 'svelte/server';
import { projectList } from '$lib/stores/projects';
import { services } from '$lib/stores/services';
import { serviceIdentity, type ServiceStatus } from '$lib/types';
import Deck from './Deck.svelte';

vi.mock('lucide-svelte', async () => (await import('./icon-stub')).iconStub());

const service = (
	path: string,
	name: string,
	extra: Partial<ServiceStatus> = {}
): ServiceStatus => ({
	name: `shop:${name}`,
	instance_id: path,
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
	path,
	workspace: null,
	constellation: null,
	warnings: [],
	...extra
});
const web = service('/work/a/shop', 'web');
const api = service('/work/a/shop', 'api');
const docs = service('/work/a/shop', 'docs', {
	service_type: 'published',
	status: 'externally_managed'
});
const otherWeb = service('/work/b/shop', 'web');
const handlers = { onToggleMonitor: vi.fn(), onReturn: vi.fn() };

const text = (html: string) => html.replace(/<!--.*?-->/g, '').replace(/\s+/g, ' ');
/** The visible label of the control that leaves monitoring. */
const returnLabel = (html: string) =>
	(text(html).match(/id="monitoring-return"[^>]*>(.*?)<\/button>/)?.[1] ?? '')
		.replace(/<[^>]+>/g, ' ')
		.replace(/\s+/g, ' ')
		.trim();

describe('monitoring view', () => {
	beforeEach(() => {
		services.set([web, api, docs, otherWeb]);
		projectList.set([]);
	});

	it('names the checkout it returns to, qualified when the name is shared', () => {
		const { body } = render(Deck, {
			props: {
				...handlers,
				monitored: [serviceIdentity(web)],
				returnTo: { path: '/work/a/shop', name: 'shop', checkoutLabel: 'a/shop' }
			}
		});
		expect(returnLabel(body)).toBe('Back to shop a/shop');
		expect(text(body)).toContain('aria-label="Stop monitoring shop:web · a/shop"');
	});

	it('returns to all project logs when monitoring was opened without a checkout', () => {
		const { body } = render(Deck, {
			props: { ...handlers, monitored: ['locald'], returnTo: null }
		});
		expect(returnLabel(body)).toBe('All project logs');
	});

	it('offers to add the managed services that are not monitored yet', () => {
		const { body } = render(Deck, {
			props: {
				...handlers,
				monitored: [serviceIdentity(web)],
				returnTo: { path: '/work/b/shop', name: 'shop', checkoutLabel: 'b/shop' }
			}
		});
		const options = [...body.matchAll(/<option value="([^"]+)"/g)].map((match) => match[1]);
		// The checkout monitoring was opened from is offered first.
		expect(options).toEqual([serviceIdentity(otherWeb), serviceIdentity(api)]);
		expect(text(body)).toMatch(
			/<optgroup label="shop · b\/shop">.*<optgroup label="shop · a\/shop">/
		);
	});

	it('keeps an app-managed service without publication metadata out of the terminal', () => {
		const { body } = render(Deck, {
			props: { ...handlers, monitored: [serviceIdentity(docs)], returnTo: null }
		});
		expect(text(body)).toContain('Started by another application');
		expect(text(body)).toContain('Status unknown');
		expect(text(body)).toContain('The application has not reported its status.');
		expect(body).not.toContain('terminal-container');
	});
});
