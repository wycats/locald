import type { DemandKind, ProjectAvailabilityStatus, SystemTimestamp } from '$lib/api';

function timestampMillis(timestamp: SystemTimestamp): number {
	return timestamp.secs_since_epoch * 1_000 + timestamp.nanos_since_epoch / 1_000_000;
}

export function projectVerificationPending(
	availability: ProjectAvailabilityStatus | null | undefined
): boolean {
	return (
		availability?.reasons.some((reason) => reason.code === 'project_verification_pending') ?? false
	);
}

export function availabilityLabel(
	availability: ProjectAvailabilityStatus | null | undefined
): string {
	if (!availability) return 'Unknown';
	if (projectVerificationPending(availability))
		return availability.last_error ? 'Needs attention' : 'Checking';
	return availability.state
		.split('_')
		.map((part) => part[0].toUpperCase() + part.slice(1))
		.join(' ');
}

export function availabilityMessage(
	availability: ProjectAvailabilityStatus | null | undefined
): string {
	if (!availability) return 'Availability has not been reported by the daemon.';
	if (availability.last_error) return availability.last_error;
	if (availability.reasons.length > 0) return availability.reasons[0].message;
	if (availability.paused) return 'Paused until new meaningful activity resumes the project.';
	if (availability.desired) return 'locald is keeping this project available.';
	return 'locald is not currently keeping this project running.';
}

export function projectCanPause(
	availability: ProjectAvailabilityStatus | null | undefined
): boolean {
	// Pause is durable intent, and can be recorded before startup checks finish.
	if (projectVerificationPending(availability)) return true;
	return (
		availability?.desired === true &&
		!availability.paused &&
		(availability.state === 'ready' || availability.state === 'starting')
	);
}

export function projectCanResume(
	availability: ProjectAvailabilityStatus | null | undefined
): boolean {
	if (projectVerificationPending(availability)) return false;
	switch (availability?.state) {
		case 'paused':
		case 'stopped':
		case 'failed':
		case 'degraded':
		case 'cooling_down':
			return true;
		default:
			return false;
	}
}

export function formatTransition(
	timestamp: ProjectAvailabilityStatus['next_transition_at'] | null,
	now = Date.now()
): string | null {
	if (!timestamp) return null;
	const remainingMilliseconds = Math.max(0, timestampMillis(timestamp) - now);
	if (remainingMilliseconds < 60_000) {
		return `in ${Math.ceil(remainingMilliseconds / 1_000)}s`;
	}
	if (remainingMilliseconds < 3_600_000) {
		return `in ${Math.ceil(remainingMilliseconds / 60_000)}m`;
	}
	return `in ${Math.ceil(remainingMilliseconds / 3_600_000)}h`;
}

export function transitionLabel(
	availability: ProjectAvailabilityStatus | null | undefined
): 'Next retry' | 'Next transition' {
	if (!availability?.desired || !availability.last_error) return 'Next transition';
	if (availability.always_on || availability.paused || availability.demands.length === 0) {
		return 'Next retry';
	}
	const expiries = availability.demands.map((demand) => demand.expires_at);
	if (expiries.some((expiry) => expiry === undefined)) return 'Next retry';
	const finalExpiry = Math.max(...expiries.map((expiry) => timestampMillis(expiry!)));
	const deadline = availability.next_transition_at;
	const deadlineMillis = deadline ? timestampMillis(deadline) : null;
	return deadlineMillis === finalExpiry ? 'Next transition' : 'Next retry';
}

/** The one setting that decides whether locald may stop a project's servers by itself. */
export const KEEP_AVAILABLE_LABEL = 'Keep this project available';
/** The same setting where there is room for only a few words beside its state. */
export const KEEP_AVAILABLE_SUMMARY = 'Keep available';
export const KEEP_AVAILABLE_DESCRIPTION =
	'Keep its servers running even when your editor and browser are closed. You can still stop them with Pause.';

export interface KeepAvailable {
	/** The stored choice. `null` when it is not known, which is never presented as Off. */
	enabled: boolean | null;
	/** Whether the choice can be changed from the dashboard right now. */
	changeable: boolean;
	/** What the choice means for this project's servers right now. */
	outlook: string;
}

/** The moment a status is read, which decides whether a reported time can still be offered. */
export interface StatusReading {
	now: number;
	/** False while the dashboard shows its last known status. */
	current: boolean;
	/** Words an instant as a local clock time. */
	clock?: (millis: number) => string;
}

export function keepAvailable(
	availability: ProjectAvailabilityStatus | null | undefined,
	reading: StatusReading
): KeepAvailable {
	if (!availability) {
		return {
			enabled: null,
			changeable: false,
			outlook: 'locald has not reported this setting for this project.'
		};
	}
	if (projectVerificationPending(availability)) {
		return {
			enabled: null,
			changeable: false,
			outlook:
				'The saved setting is kept. locald must finish checking this project before it can report or change the setting here.'
		};
	}
	if (availability.state === 'missing') {
		return {
			enabled: null,
			changeable: false,
			outlook:
				'This checkout is missing, so this setting cannot be changed here. It is kept for when the checkout is restored.'
		};
	}
	const enabled = availability.always_on;
	if (!reading.current) {
		return {
			enabled,
			changeable: false,
			outlook: 'Showing the last saved choice. Reconnect to locald to change it.'
		};
	}
	if (availability.paused) {
		// Turning the setting on counts as new activity, which would end the pause.
		return {
			enabled,
			changeable: false,
			outlook: `This project is paused${
				enabled ? ', even though this setting is on' : ''
			}. Resume it to change this setting.`
		};
	}
	return {
		enabled,
		changeable: true,
		outlook: enabled ? keptOutlook(availability) : automaticStopOutlook(availability, reading)
	};
}

function keptOutlook(availability: ProjectAvailabilityStatus): string {
	switch (availability.state) {
		case 'failed':
		case 'degraded':
			return 'Its servers are not all ready right now. locald will not stop them automatically, but this setting cannot repair a server that fails to start.';
		case 'starting':
			return 'locald is starting its servers, and will not stop them automatically.';
		default:
			return 'locald will not stop its servers automatically.';
	}
}

const MAY_STOP =
	'locald may stop its servers when no editor, command or agent is keeping the project running.';

function automaticStopOutlook(
	availability: ProjectAvailabilityStatus,
	reading: StatusReading
): string {
	switch (availability.state) {
		case 'ready':
			return sentences(demandSources(availability), stopTiming(availability, reading));
		case 'starting':
			return sentences(
				demandSources(availability),
				'locald is starting its servers, and may stop them when no editor, command or agent is keeping the project running.'
			);
		case 'cooling_down': {
			const time = upcomingClockTime(availability.next_transition_at, reading);
			return `No editor, command or agent is keeping this project running. locald may stop its servers ${
				time ? `after ${time}` : 'soon'
			}.`;
		}
		case 'failed':
			return 'Its servers are not all ready right now. locald may stop them when no editor, command or agent is keeping the project running.';
		case 'degraded':
			return availability.desired
				? 'Its servers are not all ready right now. locald may stop them when no editor, command or agent is keeping the project running.'
				: 'No editor, command or agent is keeping this project running, so locald is stopping its servers.';
		default:
			return 'Its servers are stopped. Once they are running again, locald may stop them when no editor, command or agent is keeping the project running.';
	}
}

/** How each kind of demand reads, given the words that name the project in that clause. */
const DEMAND_SOURCES: Record<DemandKind, (project: string) => string> = {
	stopped_page_resume: (project) => `${project} was started with Resume`,
	manual_cli: (project) => `${project} was started from a terminal command`,
	vs_code_window: (project) => `VS Code recently reported ${project} open`,
	agent_conversation: (project) => `an agent requested that ${project} stay available`,
	legacy_process_attachment: (project) =>
		`a connected tool requested that ${project} stay available`
};

/** Why the project is running, from the kinds of demand the daemon reports. */
function demandSources(availability: ProjectAvailabilityStatus): string | null {
	const kinds = [...new Set(availability.demands.map((demand) => demand.kind))];
	if (kinds.length === 0) return null;
	const clauses = kinds.map((kind, index) => {
		// A newer daemon may report a kind this dashboard does not know.
		const source =
			(DEMAND_SOURCES as Partial<Record<string, (project: string) => string>>)[kind] ??
			((project) => `another tool requested that ${project} stay available`);
		return source(index === 0 ? 'this project' : 'it');
	});
	const last = clauses.pop()!;
	const sentence = clauses.length ? `${clauses.join(', ')} and ${last}` : last;
	return `${sentence[0].toUpperCase()}${sentence.slice(1)}.`;
}

/**
 * When a ready project may stop. A lone demand is the only case with a
 * meaningful time: editors and tools keep renewing theirs, and with several
 * demands the project outlives whichever expires first.
 */
function stopTiming(availability: ProjectAvailabilityStatus, reading: StatusReading): string {
	if (!reading.current || availability.demands.length !== 1) return MAY_STOP;
	const [demand] = availability.demands;
	switch (demand.kind) {
		case 'vs_code_window':
			return 'locald may stop its servers a few minutes after the VS Code window closes.';
		case 'legacy_process_attachment':
			return 'locald may stop its servers a few minutes after that tool disconnects.';
		case 'stopped_page_resume':
		case 'manual_cli':
		case 'agent_conversation': {
			const time = upcomingClockTime(demand.expires_at, reading);
			if (!time) return MAY_STOP;
			return `locald may stop its servers shortly after ${time}, unless an editor, command or agent requests more time.`;
		}
		default:
			return MAY_STOP;
	}
}

const DAY_MILLIS = 86_400_000;

/** A reported time worth naming: still ahead, and soon enough that a clock time identifies it. */
function upcomingClockTime(
	timestamp: SystemTimestamp | undefined,
	reading: StatusReading
): string | null {
	if (!timestamp || !reading.current) return null;
	const millis = timestampMillis(timestamp);
	if (!(millis > reading.now) || millis - reading.now > DAY_MILLIS) return null;
	return (reading.clock ?? localClockTime)(millis);
}

function localClockTime(millis: number): string {
	return new Intl.DateTimeFormat(undefined, { hour: 'numeric', minute: '2-digit' }).format(millis);
}

function sentences(...parts: Array<string | null>): string {
	return parts.filter((part) => part !== null).join(' ');
}
