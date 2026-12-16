import { describe, expect, it } from 'vitest';
import type { ProjectListEntry } from './api';
import type { ServiceStatus } from './types';
import {
	buildRackEntries,
	checkoutIdentity,
	checkoutLabel,
	currentSection,
	everydayRackEntries,
	groupRackCheckouts,
	type ProjectGroup,
	type ServiceProject
} from './rack-projects';

const project = (path: string, name = 'shop'): ServiceProject => ({ name, path, services: [] });
const attached = (
	path: string,
	section: ProjectListEntry['section'] = 'Active'
): ProjectListEntry => ({
	project_name: 'shop',
	project_path: path,
	section,
	is_running: true
});

describe('everyday project conditions', () => {
	function group(
		state: NonNullable<ProjectListEntry['availability']>['state'],
		always_on = false,
		desired = true
	): ProjectGroup {
		const entry = attached(`/work/${state}`);
		entry.availability = {
			state,
			always_on,
			desired,
			paused: state === 'paused',
			reasons: [],
			demands: []
		};
		return {
			kind: 'project',
			key: entry.project_path,
			name: state,
			path: entry.project_path,
			entry,
			services: [],
			section: entry.section,
			checkoutLabel: null
		};
	}
	it('separates current condition from policy and missing-checkout housekeeping', () => {
		expect(currentSection(group('ready', true))).toBe('Running');
		expect(currentSection(group('verifying', true))).toBe('Running');
		const failedVerification = group('verifying', false, false);
		failedVerification.entry!.availability!.last_error = 'checkout is missing';
		expect(currentSection(failedVerification)).toBe('Attention');
		expect(currentSection(group('failed', true))).toBe('Attention');
		expect(currentSection(group('paused', true))).toBe('Stopped');
		expect(currentSection(group('missing', true))).toBe('Missing');
		expect(currentSection(group('cooling_down', false, false))).toBe('Running');
		expect(currentSection(group('degraded', false, false))).toBe('Running');
	});
	it('keeps failures visible and makes collapsed missing checkouts searchable', () => {
		const entries = [group('ready'), group('missing'), group('failed')];
		const result = everydayRackEntries(entries, ['Missing']);
		expect(result.filter((item) => item.kind === 'section').map((item) => item.section)).toEqual([
			'Attention',
			'Running',
			'Missing'
		]);
		expect(result.filter((item) => item.kind === 'project').map((item) => item.name)).toEqual([
			'failed',
			'ready'
		]);
		expect(
			everydayRackEntries(entries, ['Missing'], 'missing').filter((item) => item.kind === 'project')
		).toHaveLength(1);
	});
	it('recognizes the daemon’s health spelling independently of process state', () => {
		const project = group('ready');
		project.services = [{ status: 'running', health_status: 'Unhealthy' } as ServiceStatus];
		expect(currentSection(project)).toBe('Attention');
	});
});

describe('checkout labels', () => {
	it('uses the shortest distinguishing suffix for repeated checkout basenames', () => {
		const paths = ['/work/feature-a/shop', '/work/feature-b/shop', '/work/other'];
		expect(checkoutLabel(paths[0], paths)).toBe('feature-a/shop');
		expect(checkoutLabel(paths[1], paths)).toBe('feature-b/shop');
		expect(checkoutLabel(paths[2], paths)).toBe('other');
	});

	it('handles repeated parent basenames and trailing separators', () => {
		const paths = ['/first/checkouts/shop/', '/second/checkouts/shop/'];
		expect(checkoutLabel(paths[0], paths)).toBe('first/checkouts/shop');
		expect(checkoutLabel(paths[1], paths)).toBe('second/checkouts/shop');
	});
});

describe('rack project identity', () => {
	it('preserves unlisted same-named worktrees with their actual paths', () => {
		const first = project('/work/feature-a/shop');
		const second = project('/work/feature-b/shop');
		const entries = buildRackEntries([attached(first.path!)], [], [], [first, second], []);
		expect(entries.filter((entry) => entry.kind === 'project')).toEqual([
			{
				...first,
				kind: 'project',
				key: first.path,
				entry: attached(first.path!),
				section: 'Active',
				checkoutLabel: 'feature-a/shop'
			},
			{
				...second,
				kind: 'project',
				key: second.path,
				entry: null,
				section: null,
				checkoutLabel: 'feature-b/shop'
			}
		]);
	});

	it('collapsing a section claims only its actual checkout', () => {
		const first = project('/work/feature-a/shop');
		const second = project('/work/feature-b/shop');
		const entries = buildRackEntries([attached(first.path!)], [], [], [first, second], ['Active']);
		expect(entries.filter((entry) => entry.kind === 'project').map((entry) => entry.key)).toEqual([
			second.path
		]);
	});

	it('disambiguates names across sections even while a section is collapsed', () => {
		const entries = buildRackEntries(
			[attached('/work/a/shop')],
			[],
			[attached('/work/b/shop', 'Recent')],
			[],
			['Recent']
		);
		expect(entries.find((entry) => entry.kind === 'project')).toMatchObject({
			checkoutLabel: 'a/shop'
		});
	});

	it('keeps pathless instances independent and avoids ambiguous legacy attachment', () => {
		const first = {
			name: 'shop',
			path: null,
			services: [{ instance_id: 'first' } as ServiceStatus]
		};
		const second = {
			name: 'shop',
			path: null,
			services: [{ instance_id: 'second' } as ServiceStatus]
		};
		const entries = buildRackEntries([attached('/work/a/shop')], [], [], [first, second], []);
		expect(entries.filter((entry) => entry.kind === 'project').map((entry) => entry.key)).toEqual([
			'/work/a/shop',
			'first',
			'second'
		]);
	});

	it('omits the checkout qualifier when a project name already identifies one path', () => {
		const entries = buildRackEntries([attached('/work/shop')], [], [], [project('/work/shop')], []);
		expect(entries.find((entry) => entry.kind === 'project')).toMatchObject({
			checkoutLabel: null
		});
	});

	it('names a checkout outside the sidebar by the sidebar’s rule', () => {
		const listed = [attached('/work/a/shop'), attached('/work/b/shop')];
		expect(checkoutIdentity('/work/a/shop', listed, [])).toEqual({
			path: '/work/a/shop',
			name: 'shop',
			checkoutLabel: 'a/shop'
		});
		expect(checkoutIdentity('/work/a/shop', [listed[0]], []).checkoutLabel).toBeNull();
		// A checkout known only from its services, or only from the URL, is still named.
		expect(
			checkoutIdentity('/work/c/shop', listed, [project('/work/c/shop', 'shop')])
		).toMatchObject({ name: 'shop', checkoutLabel: 'c/shop' });
		expect(checkoutIdentity('/work/unknown/site', listed, [])).toMatchObject({
			name: 'site',
			checkoutLabel: null
		});
	});

	it('groups same-named checkouts under one heading per section while leaving unique projects flat', () => {
		const raw = buildRackEntries(
			[
				attached('/work/vscode-vercel', 'Active'),
				attached('/work/vscode-vercel.worktrees/demo-inplace-edit', 'Active'),
				{ project_name: 'board', project_path: '/work/board', section: 'Active', is_running: true }
			],
			[],
			[],
			[],
			[]
		);
		const grouped = groupRackCheckouts(everydayRackEntries(raw, []));
		expect(grouped).toMatchObject([
			{ kind: 'section', section: 'Running', count: 3 },
			{ kind: 'project', name: 'board', checkoutLabel: null },
			{
				kind: 'checkout-group',
				name: 'shop',
				section: 'Running',
				checkouts: [
					{ path: '/work/vscode-vercel', checkoutLabel: 'vscode-vercel' },
					{
						path: '/work/vscode-vercel.worktrees/demo-inplace-edit',
						checkoutLabel: 'demo-inplace-edit'
					}
				]
			}
		]);
	});
});
