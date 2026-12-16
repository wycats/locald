import type { ProjectListEntry } from './api';
import type { ServiceStatus } from './types';

export type ProjectSection = ProjectListEntry['section'];
export type ServiceProject = { name: string; path: string | null; services: ServiceStatus[] };
export type ProjectGroup = ServiceProject & {
	kind: 'project';
	key: string;
	entry: ProjectListEntry | null;
	section: ProjectSection | null;
	checkoutLabel: string | null;
};
export type RackEntry = { kind: 'section'; section: ProjectSection; count: number } | ProjectGroup;

export type EverydaySection = 'Running' | 'Attention' | 'Stopped' | 'Missing';
export type EverydayRackEntry =
	| { kind: 'section'; section: EverydaySection; count: number }
	| ProjectGroup;

export type CheckoutGroup = {
	kind: 'checkout-group';
	key: string;
	name: string;
	section: EverydaySection;
	checkouts: ProjectGroup[];
};

export type RackDisplayEntry =
	| { kind: 'section'; section: EverydaySection; count: number }
	| ProjectGroup
	| CheckoutGroup;

/**
 * Group same-named checkouts under one project heading within each section so
 * long project names and worktree qualifiers never compete for one row's width.
 */
export function groupRackCheckouts(entries: EverydayRackEntry[]): RackDisplayEntry[] {
	const result: RackDisplayEntry[] = [];
	let currentSectionKind: EverydaySection = 'Running';

	for (const entry of entries) {
		if (entry.kind === 'section') {
			currentSectionKind = entry.section;
			result.push(entry);
			continue;
		}
		if (entry.checkoutLabel === null) {
			result.push(entry);
			continue;
		}
		const prev = result[result.length - 1];
		if (
			prev &&
			prev.kind === 'checkout-group' &&
			prev.section === currentSectionKind &&
			prev.name === entry.name
		) {
			prev.checkouts.push(entry);
		} else {
			result.push({
				kind: 'checkout-group',
				key: `${currentSectionKind}:${entry.name}`,
				name: entry.name,
				section: currentSectionKind,
				checkouts: [entry]
			});
		}
	}

	return result;
}

/** Current condition determines placement; Always On remains a separate policy. */
export function currentSection(project: ProjectGroup): EverydaySection {
	const availability = project.entry?.availability;
	const state = availability?.state;
	if (state === 'missing') return 'Missing';
	if (
		state === 'failed' ||
		(state === 'degraded' && availability?.desired) ||
		(state === 'verifying' && Boolean(availability?.last_error))
	)
		return 'Attention';
	if (state === 'paused' || state === 'stopped') return 'Stopped';
	if (
		project.services.some(
			(service) =>
				service.health_status?.toLowerCase() === 'unhealthy' ||
				(service.publication &&
					['endpoint_unhealthy', 'instance_missing', 'waiting_for_publisher'].includes(
						service.publication.state
					))
		)
	)
		return 'Attention';
	if (state && ['ready', 'verifying', 'starting', 'cooling_down', 'degraded'].includes(state))
		return 'Running';
	if (
		project.services.some(
			(service) =>
				service.status === 'running' ||
				service.status === 'building' ||
				service.publication?.state === 'ready'
		)
	)
		return 'Running';
	if (!state && project.entry?.is_running) return 'Running';
	return 'Stopped';
}

export function everydayRackEntries(
	entries: RackEntry[],
	collapsed: EverydaySection[],
	query = ''
): EverydayRackEntry[] {
	const search = query.trim().toLowerCase();
	const projects = entries
		.filter((entry): entry is ProjectGroup => entry.kind === 'project')
		.filter(
			(project) =>
				!search ||
				`${project.name} ${project.path ?? ''} ${project.services.map((s) => s.name).join(' ')}`
					.toLowerCase()
					.includes(search)
		);
	return (['Attention', 'Running', 'Stopped', 'Missing'] as const).flatMap(
		(section): EverydayRackEntry[] => {
			const matches = projects
				.filter((project) => currentSection(project) === section)
				.sort((a, b) => a.name.localeCompare(b.name) || a.key.localeCompare(b.key));
			return matches.length
				? [
						{ kind: 'section', section, count: matches.length },
						...(!search && collapsed.includes(section) ? [] : matches)
					]
				: [];
		}
	);
}

function projectName(entry: ProjectListEntry): string {
	return entry.project_name || pathBasename(entry.project_path);
}

function pathBasename(path: string): string {
	return path.split('/').filter(Boolean).pop() || '/';
}

function serviceProjectKey(project: ServiceProject): string {
	return project.path ?? project.services[0]?.instance_id ?? project.name;
}

/** Shortest path suffix that identifies this checkout among same-named projects. */
export function checkoutLabel(path: string, peerPaths: string[]): string {
	const parts = path.split('/').filter(Boolean);
	const peers = peerPaths.filter((peer) => peer !== path);
	for (let length = 1; length <= parts.length; length += 1) {
		const suffix = parts.slice(-length).join('/');
		if (
			peers.every((peer) => peer.split('/').filter(Boolean).slice(-length).join('/') !== suffix)
		) {
			return suffix;
		}
	}
	return path;
}

type CheckoutPeer = { name: string; path: string | null };

function checkoutPeers(
	entries: ProjectListEntry[],
	serviceProjects: ServiceProject[]
): CheckoutPeer[] {
	return [
		...entries.map((entry) => ({ name: projectName(entry), path: entry.project_path })),
		...serviceProjects
	];
}

/** The qualifier a project name needs; null while the name identifies one checkout. */
function checkoutQualifier(
	name: string,
	path: string | null,
	peers: CheckoutPeer[]
): string | null {
	if (!path) return null;
	const paths = [
		...new Set(peers.filter((peer) => peer.name === name && peer.path).map((peer) => peer.path!))
	];
	return paths.length > 1 ? checkoutLabel(path, paths) : null;
}

export type CheckoutIdentity = { path: string; name: string; checkoutLabel: string | null };

/**
 * How a checkout is named wherever it appears outside the sidebar list, using
 * the sidebar's rule: project name, qualified only when another checkout shares it.
 */
export function checkoutIdentity(
	path: string,
	entries: ProjectListEntry[],
	serviceProjects: ServiceProject[]
): CheckoutIdentity {
	const entry = entries.find((candidate) => candidate.project_path === path);
	const name = entry
		? projectName(entry)
		: (serviceProjects.find((project) => project.path === path)?.name ?? pathBasename(path));
	const peers = [...checkoutPeers(entries, serviceProjects), { name, path }];
	return { path, name, checkoutLabel: checkoutQualifier(name, path, peers) };
}

export function buildRackEntries(
	active: ProjectListEntry[],
	alwaysOn: ProjectListEntry[],
	recent: ProjectListEntry[],
	serviceProjects: ServiceProject[],
	collapsed: ProjectSection[]
): RackEntry[] {
	const entries: RackEntry[] = [];
	const claimed = new Set<ServiceProject>();
	const attachments = [...active, ...alwaysOn, ...recent];
	const peers = checkoutPeers(attachments, serviceProjects);
	const labelFor = (name: string, path: string | null) => checkoutQualifier(name, path, peers);

	function addSection(section: ProjectSection, list: ProjectListEntry[]) {
		if (list.length === 0) return;
		entries.push({ kind: 'section', section, count: list.length });
		for (const entry of list) {
			const name = projectName(entry);
			const exact = serviceProjects.find((project) => project.path === entry.project_path);
			// A legacy response without paths can only attach when its name is unambiguous.
			const legacy = serviceProjects.filter(
				(project) => project.path === null && project.name === name
			);
			const group =
				exact ??
				(legacy.length === 1 &&
				attachments.filter((other) => projectName(other) === name).length === 1
					? legacy[0]
					: undefined);
			if (group) claimed.add(group);
			if (collapsed.includes(section)) continue;
			entries.push({
				kind: 'project',
				key: entry.project_path,
				name,
				path: entry.project_path,
				entry,
				services: group?.services ?? [],
				section,
				checkoutLabel: labelFor(name, entry.project_path)
			});
		}
	}
	addSection('Active', active);
	addSection('AlwaysOn', alwaysOn);
	addSection('Recent', recent);
	for (const project of serviceProjects) {
		if (claimed.has(project)) continue;
		entries.push({
			...project,
			kind: 'project',
			key: serviceProjectKey(project),
			entry: null,
			section: null,
			checkoutLabel: labelFor(project.name, project.path)
		});
	}
	return entries;
}
