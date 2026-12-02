import type { ProjectListEntry } from './api';
import { resolveServiceSelector, type ServiceStatus } from './types';

/** The monitoring identity of the daemon control center. */
export const DAEMON_MONITOR = 'locald';

/**
 * Where the dashboard is, as written in the URL.
 *
 * Selecting in the sidebar chooses a checkout and, optionally, one of its
 * services. Monitoring is a separate view opened on top of that place: it
 * covers the checkout while `monitor` is non-empty and leaves `project` and
 * `service` untouched, so leaving it returns to the same checkout and scope.
 */
export interface DashboardLocation {
	/** Selected checkout path. */
	project: string | null;
	/**
	 * Exact identity of the service selected inside the checkout. A managed
	 * service scopes the checkout's logs; an app-managed one shows where its
	 * output lives. It is not checked against reported services: a scope
	 * outlives a reconnect, and a stale one stays stale instead of widening to
	 * every service.
	 */
	service: string | null;
	/** Identities shown in the monitoring view. */
	monitor: string[];
}

export function readLocation(
	params: URLSearchParams,
	projects: ProjectListEntry[],
	services: ServiceStatus[]
): DashboardLocation {
	const project = resolveProject(params.get('project'), projects);
	const selectors = params.get('monitor')?.split(',').filter(Boolean) ?? [];
	return {
		project,
		service: project ? params.get('service') || null : null,
		monitor: [...new Set(selectors.map((selector) => resolveServiceSelector(selector, services)))]
	};
}

function resolveProject(selector: string | null, projects: ProjectListEntry[]): string | null {
	if (!selector) return null;
	// A checkout path keeps its scope before data arrives and during a
	// disconnect. Legacy project names resolve only when unambiguous.
	if (selector.startsWith('/')) return selector;
	const matches = projects.filter((project) => project.project_name === selector);
	return matches.length === 1 ? matches[0].project_path : null;
}

/** Sidebar selection of a checkout, or of all project logs. Leaves monitoring. */
export function projectSearch(path: string | null): string {
	return search(path ? new URLSearchParams({ project: path }) : new URLSearchParams());
}

/** Sidebar selection of one service inside its checkout. Leaves monitoring. */
export function serviceSearch(path: string, identity: string): string {
	return search(new URLSearchParams({ project: path, service: identity }));
}

/** Opens, changes or leaves monitoring without moving the selection beneath it. */
export function monitoringSearch(current: URLSearchParams, monitor: string[]): string {
	const params = new URLSearchParams(current);
	if (monitor.length) params.set('monitor', monitor.join(','));
	else params.delete('monitor');
	return search(params);
}

export function toggledMonitor(monitor: string[], identity: string): string[] {
	return monitor.includes(identity)
		? monitor.filter((candidate) => candidate !== identity)
		: [...monitor, identity];
}

function search(params: URLSearchParams): string {
	const query = params.toString();
	return query ? `?${query}` : '';
}

/** A control that can receive focus when the one that was used leaves the page. */
export type FocusTarget =
	/** The Expand button of the selected checkout's Logs section. */
	| { kind: 'expand-logs' }
	| { kind: 'daemon-toggle' }
	| { kind: 'rack-service'; identity: string }
	| { kind: 'rack-project'; path: string }
	| { kind: 'all-logs' };

/**
 * The sidebar control that opens monitoring for an identity. A checkout's
 * services are expanded from its Logs section instead; the sidebar opens
 * monitoring only for the daemon and for a service reported without a checkout.
 */
export function rackMonitorControl(identity: string): FocusTarget {
	return identity === DAEMON_MONITOR
		? { kind: 'daemon-toggle' }
		: { kind: 'rack-service', identity };
}

/**
 * Where focus rests in a place, most specific first: the log controls of its
 * checkout, then its selection in the sidebar. Used when a control leaves with
 * the scope it cleared. The Expand button is skipped while it has nothing to
 * expand, and a selected service may no longer be listed.
 */
export function placeFocusOrder(location: DashboardLocation): FocusTarget[] {
	return [
		...(location.project ? [{ kind: 'expand-logs' } satisfies FocusTarget] : []),
		...(location.service
			? [{ kind: 'rack-service', identity: location.service } satisfies FocusTarget]
			: []),
		...(location.project
			? [{ kind: 'rack-project', path: location.project } satisfies FocusTarget]
			: []),
		{ kind: 'all-logs' }
	];
}

/**
 * Where focus goes after monitoring closes: the control that opened it, then
 * the place beneath. A saved monitoring address has no opener, so the daemon
 * toggle stands in while the daemon is monitored, and otherwise the Expand
 * button of the checkout the address names.
 */
export function returnFocusOrder(
	opener: FocusTarget | null,
	location: DashboardLocation
): FocusTarget[] {
	const order: FocusTarget[] = [
		...(opener ? [opener] : []),
		...(location.monitor.includes(DAEMON_MONITOR)
			? [{ kind: 'daemon-toggle' } satisfies FocusTarget]
			: []),
		...placeFocusOrder(location)
	];
	const seen = new Set<string>();
	return order.filter((target) => {
		const key = JSON.stringify(target);
		return !seen.has(key) && seen.add(key);
	});
}

export const EXPAND_LOGS_ID = 'expand-project-logs';
export const MONITORING_VIEW_ID = 'monitoring-view';
export const MONITORING_RETURN_ID = 'monitoring-return';

/**
 * Sidebar rows carry `data-rack-nav` with their kind and `data-rack-key` with
 * the checkout path or service identity. Keys are compared as values because
 * paths and identities are not valid selector or id text.
 */
export type RackRowKind = 'all-logs' | 'section' | 'project' | 'service';

export function rackRows(root: ParentNode): HTMLElement[] {
	return [...root.querySelectorAll<HTMLElement>('[data-rack-nav]:not(:disabled)')];
}

function rackRow(kind: RackRowKind, key?: string): HTMLElement | null {
	return (
		rackRows(document).find(
			(row) => row.dataset.rackNav === kind && (key === undefined || row.dataset.rackKey === key)
		) ?? null
	);
}

export function findFocusTarget(target: FocusTarget): HTMLElement | null {
	switch (target.kind) {
		case 'expand-logs':
			return document.getElementById(EXPAND_LOGS_ID);
		case 'daemon-toggle':
			return document.querySelector<HTMLElement>('[data-daemon-toggle]');
		case 'rack-service':
			return rackRow('service', target.identity);
		case 'rack-project':
			return rackRow('project', target.path);
		case 'all-logs':
			return rackRow('all-logs');
	}
}

export function focusFirst(targets: FocusTarget[]): void {
	for (const target of targets) {
		const element = findFocusTarget(target);
		if (element && !element.matches(':disabled')) {
			element.focus();
			return;
		}
	}
}

/** True while focus rests on a control that is on screen and outside `leaving`. */
export function focusRemains(leaving?: HTMLElement | null): boolean {
	const active = document.activeElement;
	return (
		active instanceof HTMLElement &&
		active !== document.body &&
		active.isConnected &&
		!leaving?.contains(active)
	);
}
