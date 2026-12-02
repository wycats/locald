import { logIdentity, serviceIdentity, type LogEntry, type ServiceStatus } from './types';
import type { LogHistory } from './stores/logs';
import { isPublishedService, managedServices, serviceDisplayName } from './service-presentation';

/**
 * Whose output a checkout's Logs section shows. The sidebar makes the choice,
 * of the checkout or of one of its services, and this is its result: the
 * section names it, shows it and expands it into monitoring, and offers no
 * other way to choose.
 */
export type LogSource = {
	/** The managed services shown: every one of them, or the selected one. */
	services: ServiceStatus[];
	/** True when the checkout has managed output that this selection leaves out. */
	narrowed: boolean;
} & (
	| { kind: 'all' }
	| { kind: 'service' }
	/** An application runs the selected service and keeps its output. */
	| { kind: 'app-managed'; service: ServiceStatus }
	/** The selected service is not reported. It shows nothing, never every service. */
	| { kind: 'unavailable' }
);

/** A source the Logs section can show; app-managed output is not locald's to show. */
export type ManagedLogSource = Exclude<LogSource, { kind: 'app-managed' }>;

export function projectLogSource(services: ServiceStatus[], selected: string | null): LogSource {
	const managed = managedServices(services);
	if (selected === null) return { kind: 'all', services: managed, narrowed: false };
	const service = services.find((candidate) => serviceIdentity(candidate) === selected);
	if (!service) return { kind: 'unavailable', services: [], narrowed: managed.length > 0 };
	return isPublishedService(service)
		? { kind: 'app-managed', service, services: [], narrowed: managed.length > 0 }
		: { kind: 'service', services: [service], narrowed: managed.length > 1 };
}

/** The scope named beside the Logs heading. A lone service is named, not called "all". */
export function logSourceLabel(source: ManagedLogSource, projectName: string): string {
	if (source.kind === 'unavailable') return 'Selected service unavailable';
	return source.services.length === 1
		? serviceDisplayName(source.services[0], projectName)
		: 'All services';
}

/** An empty project selection is empty, never the all-project stream. */
export function selectProjectLogs(
	histories: Record<string, LogHistory>,
	identities: string[]
): LogHistory {
	const selected = [...new Set(identities)].map((identity) => histories[identity]);
	const ordered = (part: keyof LogHistory) =>
		selected.flatMap((history) => history?.[part] ?? []).sort((a, b) => a.timestamp - b.timestamp);
	return { recent: ordered('recent'), live: ordered('live') };
}

/** One displayed line of a record. `line` is its position within that record. */
export type LogLineFragment = { key: string; entry: LogEntry; line: number; text: string };

/**
 * The readable view of one section of captured output. Folds are presentation
 * only: every record stays in `entries` or `lines`, in order and untouched.
 */
export type ReadableLogBlock =
	| ({ kind: 'line' } & LogLineFragment)
	/** Three or more consecutive visually blank lines. */
	| { kind: 'blank'; key: string; lines: LogLineFragment[] }
	/** Two or more consecutive records that differ only in when they were captured. */
	| { kind: 'repeat'; key: string; entries: LogEntry[]; lines: LogLineFragment[] };

// Records retain object identity as the bounded store evicts older output.
// Row and fold state must follow a record, never its changing array index.
const recordKeys = new WeakMap<LogEntry, number>();
let nextRecordKey = 0;
function recordKey(entry: LogEntry): number {
	let key = recordKeys.get(entry);
	if (key === undefined) recordKeys.set(entry, (key = nextRecordKey++));
	return key;
}

// eslint-disable-next-line no-control-regex
const COLOR = /\x1b\[[\d;]*m/g;
// eslint-disable-next-line no-control-regex
const CURSOR_OR_ERASE = /\x1b\[[\d;]*[A-HJKSTf]/g;

function isBlank(text: string): boolean {
	return text.replace(COLOR, '').trim() === '';
}

/** A record's lines as the readable view shows them. The record is not changed. */
export function recordLines(entry: LogEntry): LogLineFragment[] {
	// Cursor and erase controls would corrupt a scrolling view; colors are kept.
	const text = entry.message.replace(CURSOR_OR_ERASE, '');
	let colors = '';
	return text.split(/\r?\n/).map((line, index) => {
		const fragment = {
			key: `${recordKey(entry)}:${index}`,
			entry,
			line: index,
			text: colors + line
		};
		// Carry color across lines in this record, without interpreting literal \\n.
		colors += (line.match(COLOR) ?? []).join('');
		return fragment;
	});
}

/**
 * True when two records are the same output captured at different times.
 * Records that merely render alike (another stream, another checkout's
 * service, different control codes) are different output.
 */
function sameOutput(a: LogEntry, b: LogEntry): boolean {
	return (
		a.message === b.message &&
		a.stream === b.stream &&
		a.service === b.service &&
		logIdentity(a) === logIdentity(b) &&
		(a.service_domain ?? null) === (b.service_domain ?? null)
	);
}

// A fold's identity has to outlive its members: new records join at its end,
// and the bounded store evicts records from its start, including its first.
// Each member remembers the fold it was last part of, and a fold takes the
// identity its earliest surviving member remembers.
const WHOLE_RECORD = -1;
type FoldMember = { entry: LogEntry; line: number };
const foldIds = new WeakMap<LogEntry, Map<number, number>>();
let nextFoldId = 0;

function foldKey(members: FoldMember[], taken: Set<number>): string {
	let id: number | undefined;
	for (const { entry, line } of members) {
		const remembered = foldIds.get(entry)?.get(line);
		// A fold split by a newly interleaved record keeps its identity in the first part only.
		if (remembered !== undefined && !taken.has(remembered)) {
			id = remembered;
			break;
		}
	}
	id ??= nextFoldId++;
	taken.add(id);
	for (const { entry, line } of members) {
		let lines = foldIds.get(entry);
		if (!lines) foldIds.set(entry, (lines = new Map()));
		lines.set(line, id);
	}
	return `fold:${id}`;
}

/** Call once per section, so nothing is folded across the recent/live boundary. */
export function readableLogBlocks(entries: LogEntry[]): ReadableLogBlock[] {
	const blocks: ReadableLogBlock[] = [];
	const taken = new Set<number>();
	let blanks: LogLineFragment[] = [];
	function flushBlanks() {
		if (blanks.length > 2) {
			blocks.push({ kind: 'blank', key: foldKey(blanks, taken), lines: blanks });
		} else {
			blocks.push(...blanks.map((line) => ({ kind: 'line' as const, ...line })));
		}
		blanks = [];
	}
	for (let start = 0; start < entries.length; ) {
		let end = start + 1;
		while (end < entries.length && sameOutput(entries[start], entries[end])) end += 1;
		const run = entries.slice(start, end);
		const lines = recordLines(run[0]);
		// Repeated blank output belongs to the blank-line fold, which also spans
		// blank lines that differ in whitespace or color.
		if (run.length > 1 && lines.some((line) => !isBlank(line.text))) {
			flushBlanks();
			const members = run.map((entry) => ({ entry, line: WHOLE_RECORD }));
			blocks.push({ kind: 'repeat', key: foldKey(members, taken), entries: run, lines });
		} else {
			for (const fragment of run.flatMap((entry, index) => (index ? recordLines(entry) : lines))) {
				if (isBlank(fragment.text)) blanks.push(fragment);
				else {
					flushBlanks();
					blocks.push({ kind: 'line', ...fragment });
				}
			}
		}
		start = end;
	}
	flushBlanks();
	return blocks;
}

// Log times are local wall-clock times in one fixed 24-hour form, so they
// align in a monospace column whatever the browser's locale.
const clocks = new Map<string | undefined, Intl.DateTimeFormat>();
function clockParts(timestamp: number, timeZone?: string) {
	let clock = clocks.get(timeZone);
	if (!clock) {
		clock = new Intl.DateTimeFormat('en-US', {
			month: 'short',
			day: 'numeric',
			hour: '2-digit',
			minute: '2-digit',
			second: '2-digit',
			hourCycle: 'h23',
			timeZone
		});
		clocks.set(timeZone, clock);
	}
	const part = Object.fromEntries(
		clock.formatToParts(timestamp * 1000).map(({ type, value }) => [type, value])
	);
	return {
		day: `${part.month} ${part.day}`,
		minute: `${part.hour}:${part.minute}`,
		second: `${part.hour}:${part.minute}:${part.second}`
	};
}

/** When a record was captured, to the second: `11:58:12`. */
export function logTime(timestamp: number, timeZone?: string): string {
	return clockParts(timestamp, timeZone).second;
}

/**
 * When a run of records was captured. Seconds are shown while they
 * distinguish the two ends; a span across midnight names both days.
 */
export function logTimeSpan(first: number, last: number, timeZone?: string): string {
	const from = clockParts(first, timeZone);
	const to = clockParts(last, timeZone);
	if (from.day !== to.day) return `${from.day} ${from.minute}–${to.day} ${to.minute}`;
	if (last === first) return from.second;
	return last - first < 60 ? `${from.second}–${to.second}` : `${from.minute}–${to.minute}`;
}
