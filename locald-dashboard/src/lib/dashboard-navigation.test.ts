import { afterEach, describe, expect, it, vi } from 'vitest';
import type { ProjectListEntry } from './api';
import type { ServiceStatus } from './types';
import {
	EXPAND_LOGS_ID,
	focusFirst,
	monitoringSearch,
	placeFocusOrder,
	projectSearch,
	rackMonitorControl,
	readLocation,
	returnFocusOrder,
	serviceSearch,
	toggledMonitor
} from './dashboard-navigation';

const checkout = '/work/feature a/shop';
const web = '00000000-0000-0000-0000-000000000001/web:preview';
const api = '00000000-0000-0000-0000-000000000001/api';

const attached = (path: string, name = 'shop'): ProjectListEntry => ({
	project_name: name,
	project_path: path,
	section: 'Active',
	attachments: [],
	is_running: true
});
const read = (search: string, projects: ProjectListEntry[] = [], services: ServiceStatus[] = []) =>
	readLocation(new URLSearchParams(search), projects, services);

describe('dashboard location', () => {
	it('selecting a service stays in its checkout and scopes to that exact service', () => {
		expect(read(serviceSearch(checkout, web))).toEqual({
			project: checkout,
			service: web,
			monitor: []
		});
	});

	it('keeps a checkout and its scope before any data has arrived', () => {
		// Reconnects empty the reported lists; the scope must not widen meanwhile.
		expect(read(serviceSearch(checkout, web), [], [])).toMatchObject({
			project: checkout,
			service: web
		});
	});

	it('monitoring covers the selection and leaving it restores the same place', () => {
		const selected = new URLSearchParams(serviceSearch(checkout, web));
		const monitoring = monitoringSearch(selected, toggledMonitor([], web));
		expect(read(monitoring)).toEqual({ project: checkout, service: web, monitor: [web] });

		const both = toggledMonitor([web], api);
		expect(read(monitoringSearch(new URLSearchParams(monitoring), both)).monitor).toEqual([
			web,
			api
		]);
		expect(monitoringSearch(new URLSearchParams(monitoring), toggledMonitor([web], web))).toBe(
			serviceSearch(checkout, web)
		);
	});

	it('sidebar selection leaves monitoring', () => {
		expect(read(serviceSearch(checkout, api)).monitor).toEqual([]);
		expect(read(projectSearch(checkout))).toEqual({
			project: checkout,
			service: null,
			monitor: []
		});
		expect(projectSearch(null)).toBe('');
	});

	it('expanding several sources and adding another checkout keeps the selection beneath', () => {
		const other = '00000000-0000-0000-0000-000000000002/web';
		for (const selected of [projectSearch(checkout), serviceSearch(checkout, web)]) {
			const beneath = read(selected);
			const expanded = monitoringSearch(new URLSearchParams(selected), [web, api]);
			expect(read(expanded)).toEqual({ ...beneath, monitor: [web, api] });
			const widened = monitoringSearch(
				new URLSearchParams(expanded),
				toggledMonitor([web, api], other)
			);
			expect(read(widened)).toEqual({ ...beneath, monitor: [web, api, other] });
			// Back clears monitoring and nothing else.
			expect(monitoringSearch(new URLSearchParams(widened), [])).toBe(selected);
		}
	});

	it('ignores a service scope that has no checkout to belong to', () => {
		expect(read(`?service=${encodeURIComponent(web)}`).service).toBeNull();
		const ambiguous = [attached('/a/shop'), attached('/b/shop')];
		expect(read(`?project=shop&service=${encodeURIComponent(web)}`, ambiguous)).toMatchObject({
			project: null,
			service: null
		});
		expect(read('?project=shop', [attached('/a/shop')]).project).toBe('/a/shop');
	});

	it('still reads monitoring URLs that have no checkout', () => {
		expect(read(`?monitor=${encodeURIComponent(web)},locald`)).toEqual({
			project: null,
			service: null,
			monitor: [web, 'locald']
		});
	});
});

describe('focus after leaving monitoring', () => {
	const expand = { kind: 'expand-logs' } as const;

	it('returns to the Expand button that opened it, then to the selection', () => {
		expect(
			returnFocusOrder(expand, { project: checkout, service: web, monitor: [api, web] })
		).toEqual([
			expand,
			{ kind: 'rack-service', identity: web },
			{ kind: 'rack-project', path: checkout },
			{ kind: 'all-logs' }
		]);
	});

	it('has one opener for a checkout, whichever services were added or removed since', () => {
		const other = '00000000-0000-0000-0000-000000000002/web';
		const order = (monitor: string[]) =>
			returnFocusOrder(expand, { project: checkout, service: null, monitor });
		expect(order([other])).toEqual(order([web, api]));
		expect(order([other])).toEqual([
			expand,
			{ kind: 'rack-project', path: checkout },
			{ kind: 'all-logs' }
		]);
	});

	it('returns to the sidebar control that opened the daemon or a service without a checkout', () => {
		const pathless = 'standalone';
		expect(rackMonitorControl('locald')).toEqual({ kind: 'daemon-toggle' });
		expect(rackMonitorControl(pathless)).toEqual({ kind: 'rack-service', identity: pathless });
		expect(
			returnFocusOrder(rackMonitorControl(pathless), {
				project: null,
				service: null,
				monitor: [pathless]
			})
		).toEqual([{ kind: 'rack-service', identity: pathless }, { kind: 'all-logs' }]);
		expect(
			returnFocusOrder(rackMonitorControl('locald'), {
				project: checkout,
				service: null,
				monitor: ['locald']
			})
		).toEqual([
			{ kind: 'daemon-toggle' },
			expand,
			{ kind: 'rack-project', path: checkout },
			{ kind: 'all-logs' }
		]);
	});

	it('falls back for saved monitoring addresses, which have no opener', () => {
		expect(returnFocusOrder(null, { project: null, service: null, monitor: [web] })).toEqual([
			{ kind: 'all-logs' }
		]);
		expect(returnFocusOrder(null, { project: checkout, service: web, monitor: [web] })).toEqual([
			expand,
			{ kind: 'rack-service', identity: web },
			{ kind: 'rack-project', path: checkout },
			{ kind: 'all-logs' }
		]);
		expect(returnFocusOrder(null, { project: null, service: null, monitor: ['locald'] })).toEqual([
			{ kind: 'daemon-toggle' },
			{ kind: 'all-logs' }
		]);
	});
});

describe('focus when a control leaves with the scope it cleared', () => {
	it('stays with the log controls, then with the selection in the sidebar', () => {
		expect(placeFocusOrder({ project: checkout, service: null, monitor: [] })).toEqual([
			{ kind: 'expand-logs' },
			{ kind: 'rack-project', path: checkout },
			{ kind: 'all-logs' }
		]);
		expect(placeFocusOrder({ project: null, service: null, monitor: [] })).toEqual([
			{ kind: 'all-logs' }
		]);
	});
});

describe('placing focus on the page', () => {
	afterEach(() => vi.unstubAllGlobals());

	/** A page holding an Expand button in the given state and these sidebar rows. */
	function pageWith(
		expand: 'enabled' | 'disabled' | 'absent',
		rows: [kind: string, key?: string][]
	) {
		const focused: string[] = [];
		const control = (name: string, disabled = false, dataset = {}) => ({
			dataset,
			matches: (selector: string) => selector === ':disabled' && disabled,
			focus: () => focused.push(name)
		});
		vi.stubGlobal('document', {
			getElementById: (id: string) =>
				id === EXPAND_LOGS_ID && expand !== 'absent'
					? control('expand', expand === 'disabled')
					: null,
			querySelector: () => null,
			querySelectorAll: () =>
				rows.map(([kind, key]) => control(key ?? kind, false, { rackNav: kind, rackKey: key }))
		});
		return focused;
	}
	const place = { project: checkout, service: web, monitor: [web] };
	const expand = { kind: 'expand-logs' } as const;

	it('returns to the Expand button while it can still expand the selection', () => {
		const focused = pageWith('enabled', [['service', web], ['project', checkout], ['all-logs']]);
		focusFirst(returnFocusOrder(expand, place));
		expect(focused).toEqual(['expand']);
	});

	it('passes over an Expand button with nothing to expand, for the selection in the sidebar', () => {
		// The selected service stopped being reported while it was monitored.
		const focused = pageWith('disabled', [['project', checkout], ['all-logs']]);
		focusFirst(returnFocusOrder(expand, place));
		expect(focused).toEqual([checkout]);
	});

	it('finds the selected row when the checkout has no Logs section to return to', () => {
		const focused = pageWith('absent', [['service', web], ['project', checkout], ['all-logs']]);
		focusFirst(returnFocusOrder(expand, place));
		expect(focused).toEqual([web]);
	});
});
