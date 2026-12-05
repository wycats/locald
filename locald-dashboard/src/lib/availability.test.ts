import { describe, expect, it } from 'vitest';
import {
	availabilityLabel,
	availabilityMessage,
	formatTransition,
	keepAvailable,
	transitionLabel,
	projectCanPause,
	projectCanResume
} from './availability';
import type { DemandKind, ProjectAvailabilityStatus, SystemTimestamp } from './api';

function status(overrides: Partial<ProjectAvailabilityStatus> = {}): ProjectAvailabilityStatus {
	return {
		desired: true,
		state: 'ready',
		always_on: false,
		paused: false,
		reasons: [],
		demands: [],
		...overrides
	};
}

describe('project availability presentation', () => {
	it('keeps an unverified setting unknown while allowing Pause without offering Resume', () => {
		const pending = status({
			state: 'starting',
			desired: false,
			always_on: false,
			reasons: [{ code: 'project_verification_pending', message: 'Checking the checkout.' }]
		});
		expect(availabilityLabel(pending)).toBe('Checking');
		expect(keepAvailable(pending, { now: 0, current: true })).toMatchObject({
			enabled: null,
			changeable: false
		});
		expect(projectCanPause(pending)).toBe(true);
		expect(projectCanResume(pending)).toBe(false);
		expect(availabilityLabel({ ...pending, last_error: 'Previous ownership is uncertain.' })).toBe(
			'Needs attention'
		);
	});
	it('uses daemon lifecycle state and reasons', () => {
		const availability = status({
			state: 'cooling_down',
			desired: false,
			reasons: [{ code: 'cooldown', message: 'Stopping after the cooldown.' }]
		});
		expect(availabilityLabel(availability)).toBe('Cooling Down');
		expect(availabilityMessage(availability)).toBe('Stopping after the cooldown.');
		expect(projectCanPause(availability)).toBe(false);
	});

	it('makes an error the controlling explanation', () => {
		const availability = status({
			state: 'failed',
			last_error: 'Health check timed out.',
			reasons: [{ code: 'desired_up', message: 'A demand remains live.' }]
		});
		expect(availabilityMessage(availability)).toBe('Health check timed out.');
		expect(projectCanPause(availability)).toBe(false);
	});

	it('offers convergence rather than pause for a degraded desired project', () => {
		expect(projectCanPause(status({ state: 'degraded' }))).toBe(false);
		expect(projectCanPause(status({ state: 'ready' }))).toBe(true);
	});

	it('offers resume only when convergence can make a current project more available', () => {
		for (const state of ['paused', 'stopped', 'failed', 'degraded', 'cooling_down'] as const) {
			expect(projectCanResume(status({ state }))).toBe(true);
		}
		expect(projectCanResume(status({ state: 'starting' }))).toBe(false);
		expect(projectCanResume(status({ state: 'ready' }))).toBe(false);
		expect(projectCanResume(status({ state: 'missing' }))).toBe(false);
		expect(projectCanResume(null)).toBe(false);
		expect(projectCanResume(undefined)).toBe(false);
	});

	it('formats absolute persisted transition timestamps relative to now', () => {
		expect(formatTransition({ secs_since_epoch: 1_000, nanos_since_epoch: 0 }, 940_000)).toBe(
			'in 1m'
		);
		expect(formatTransition({ secs_since_epoch: 1_000, nanos_since_epoch: 0 }, 940_400)).toBe(
			'in 60s'
		);
	});

	it('labels desired-up convergence failures as retries across lifecycle states', () => {
		expect(transitionLabel(status({ state: 'failed', last_error: 'failed' }))).toBe('Next retry');
		expect(transitionLabel(status({ state: 'missing', last_error: 'missing' }))).toBe('Next retry');
		expect(
			transitionLabel(status({ state: 'cooling_down', desired: false, last_error: 'stopping' }))
		).toBe('Next transition');
		expect(transitionLabel(status({ state: 'cooling_down' }))).toBe('Next transition');
		expect(
			transitionLabel(
				status({
					state: 'failed',
					last_error: 'failed',
					demands: [
						{
							kind: 'vs_code_window',
							safe_label: 'VS Code window',
							expires_at: { secs_since_epoch: 1_000, nanos_since_epoch: 0 }
						}
					],
					next_transition_at: { secs_since_epoch: 1_000, nanos_since_epoch: 0 }
				})
			)
		).toBe('Next transition');
	});
});

describe('keeping a project available', () => {
	const NOW = Date.UTC(2026, 11, 1, 17, 0, 0);
	const at = (minutesFromNow: number): SystemTimestamp => ({
		secs_since_epoch: NOW / 1_000 + minutesFromNow * 60,
		nanos_since_epoch: 0
	});
	const clock = (millis: number) =>
		new Intl.DateTimeFormat('en-US', {
			hour: 'numeric',
			minute: '2-digit',
			timeZone: 'UTC'
		}).format(millis);
	const live = { now: NOW, current: true, clock };
	const demand = (kind: DemandKind, expires_at?: SystemTimestamp) => ({
		kind,
		safe_label: `${kind} demand`,
		expires_at
	});
	const off = (overrides: Partial<ProjectAvailabilityStatus> = {}) =>
		keepAvailable(status({ always_on: false, ...overrides }), live);
	const on = (overrides: Partial<ProjectAvailabilityStatus> = {}) =>
		keepAvailable(status({ always_on: true, ...overrides }), live);
	/** A stop time is only ever worded as a clock time. */
	const CLOCK_TIME = /\d{1,2}:\d{2}/;

	it('never presents an unreported or unreachable choice as Off', () => {
		expect(keepAvailable(undefined, live)).toMatchObject({ enabled: null, changeable: false });
		expect(keepAvailable(null, live)).toMatchObject({ enabled: null, changeable: false });
		const missing = off({ state: 'missing', desired: false });
		expect(missing).toMatchObject({ enabled: null, changeable: false });
		expect(missing.outlook).toContain('checkout is missing');
	});

	it('says On means locald will not stop the servers, without promising they are healthy', () => {
		expect(on()).toEqual({
			enabled: true,
			changeable: true,
			outlook: 'locald will not stop its servers automatically.'
		});
		expect(on({ state: 'starting' }).outlook).toBe(
			'locald is starting its servers, and will not stop them automatically.'
		);
		for (const state of ['failed', 'degraded'] as const) {
			const { outlook, changeable } = on({ state, last_error: 'Health check timed out.' });
			expect(changeable).toBe(true);
			expect(outlook).toContain('not all ready right now');
			expect(outlook).toContain('cannot repair a server that fails to start');
			expect(outlook).not.toContain('Health check timed out.');
		}
	});

	it('keeps a paused project paused whatever the setting says, and leaves the choice to Resume', () => {
		const pausedOn = on({ state: 'paused', desired: false, paused: true });
		expect(pausedOn).toMatchObject({ enabled: true, changeable: false });
		expect(pausedOn.outlook).toBe(
			'This project is paused, even though this setting is on. Resume it to change this setting.'
		);
		const pausedOff = off({
			state: 'paused',
			desired: false,
			paused: true,
			demands: [demand('stopped_page_resume', at(60))],
			next_transition_at: at(60)
		});
		expect(pausedOff).toMatchObject({ enabled: false, changeable: false });
		expect(pausedOff.outlook).toBe('This project is paused. Resume it to change this setting.');
	});

	it('gives a lone Resume or terminal start the time it may stop, and what would prevent that', () => {
		expect(
			off({ demands: [demand('stopped_page_resume', at(90))], next_transition_at: at(90) }).outlook
		).toBe(
			'This project was started with Resume. locald may stop its servers shortly after 6:30 PM, unless an editor, command or agent requests more time.'
		);
		expect(off({ demands: [demand('manual_cli', at(240))] }).outlook).toBe(
			'This project was started from a terminal command. locald may stop its servers shortly after 9:00 PM, unless an editor, command or agent requests more time.'
		);
		expect(off({ demands: [demand('agent_conversation', at(45))] }).outlook).toBe(
			'An agent requested that this project stay available. locald may stop its servers shortly after 5:45 PM, unless an editor, command or agent requests more time.'
		);
	});

	it('gives an editor or connected tool no clock time, because it keeps renewing', () => {
		const vscode = off({ demands: [demand('vs_code_window', at(2))], next_transition_at: at(2) });
		expect(vscode.outlook).toBe(
			'VS Code recently reported this project open. locald may stop its servers a few minutes after the VS Code window closes.'
		);
		const tool = off({ demands: [demand('legacy_process_attachment', at(2))] });
		expect(tool.outlook).toBe(
			'A connected tool requested that this project stay available. locald may stop its servers a few minutes after that tool disconnects.'
		);
	});

	it('offers no stop time it cannot stand behind', () => {
		const resume = demand('stopped_page_resume', at(90));
		const unsupported: Array<[string, ReturnType<typeof keepAvailable>]> = [
			['several demands', off({ demands: [resume, demand('manual_cli', at(120))] })],
			['two of one kind', off({ demands: [resume, resume], next_transition_at: at(90) })],
			['no reported expiry', off({ demands: [demand('stopped_page_resume')] })],
			['an expiry already past', off({ demands: [demand('stopped_page_resume', at(-1))] })],
			['an expiry days away', off({ demands: [demand('manual_cli', at(60 * 48))] })],
			['starting', off({ state: 'starting', demands: [resume], next_transition_at: at(90) })],
			['failed', off({ state: 'failed', last_error: 'x', demands: [resume] })],
			['failed, retrying', off({ state: 'failed', last_error: 'x', next_transition_at: at(2) })],
			['degraded', off({ state: 'degraded', demands: [resume], next_transition_at: at(90) })],
			['stopped', off({ state: 'stopped', desired: false, next_transition_at: at(5) })],
			[
				'last known status',
				keepAvailable(status({ always_on: false, demands: [resume], next_transition_at: at(90) }), {
					...live,
					current: false
				})
			],
			[
				'last known cooldown',
				keepAvailable(
					status({
						always_on: false,
						state: 'cooling_down',
						desired: false,
						next_transition_at: at(2)
					}),
					{ ...live, current: false }
				)
			]
		];
		for (const [situation, { outlook }] of unsupported) {
			expect(outlook, situation).not.toMatch(CLOCK_TIME);
			expect(outlook, situation).toMatch(/\.$/);
		}
	});

	it('names every reported source once when several keep the project running', () => {
		expect(
			off({
				demands: [
					demand('stopped_page_resume', at(90)),
					demand('vs_code_window', at(2)),
					demand('vs_code_window', at(2)),
					demand('agent_conversation', at(45))
				]
			}).outlook
		).toBe(
			'This project was started with Resume, VS Code recently reported it open and an agent requested that it stay available. locald may stop its servers when no editor, command or agent is keeping the project running.'
		);
		expect(
			off({ demands: [demand('agent_conversation'), demand('manual_cli', at(240))] }).outlook
		).toBe(
			'An agent requested that this project stay available and it was started from a terminal command. locald may stop its servers when no editor, command or agent is keeping the project running.'
		);
	});

	it('describes a kind it does not recognize without inventing a source or a time', () => {
		const unknown = demand('future_kind' as DemandKind, at(30));
		expect(off({ demands: [unknown] }).outlook).toBe(
			'Another tool requested that this project stay available. locald may stop its servers when no editor, command or agent is keeping the project running.'
		);
	});

	it('describes an absence of requests without claiming that nobody is using the project', () => {
		expect(off({ state: 'cooling_down', desired: false, next_transition_at: at(2) }).outlook).toBe(
			'No editor, command or agent is keeping this project running. locald may stop its servers after 5:02 PM.'
		);
		expect(off({ state: 'cooling_down', desired: false, next_transition_at: at(-1) }).outlook).toBe(
			'No editor, command or agent is keeping this project running. locald may stop its servers soon.'
		);
		expect(off({ state: 'degraded', desired: false }).outlook).toBe(
			'No editor, command or agent is keeping this project running, so locald is stopping its servers.'
		);
		expect(off({ state: 'stopped', desired: false }).outlook).toBe(
			'Its servers are stopped. Once they are running again, locald may stop them when no editor, command or agent is keeping the project running.'
		);
	});

	it('describes sources from their kind, never from daemon wording, and never credits the browser', () => {
		const cases = [
			off({
				reasons: [{ code: 'demand_manual_cli', message: 'Manual CLI demand is active.' }],
				demands: [demand('manual_cli', at(240))]
			}),
			off({
				state: 'cooling_down',
				desired: false,
				reasons: [
					{ code: 'cooling_down', message: 'The last demand ended; locald is preserving it.' }
				]
			}),
			on({ reasons: [{ code: 'always_on', message: 'Always On policy is enabled.' }] }),
			on({ state: 'paused', paused: true, desired: false }),
			keepAvailable(undefined, live)
		];
		for (const { outlook } of cases) {
			expect(outlook).not.toMatch(/demand|policy|always on|activity|renew|browser/i);
		}
	});

	it('keeps disconnected choices read-only even if the saved value is known', () => {
		for (const enabled of [true, false]) {
			expect(
				keepAvailable(status({ always_on: enabled }), { ...live, current: false })
			).toMatchObject({ enabled, changeable: false });
		}
	});

	it('reads the local clock when no other is given', () => {
		const { outlook } = keepAvailable(
			status({ always_on: false, demands: [demand('stopped_page_resume', at(90))] }),
			{ now: NOW, current: true }
		);
		expect(outlook).toMatch(/shortly after \S*\d/);
	});
});
