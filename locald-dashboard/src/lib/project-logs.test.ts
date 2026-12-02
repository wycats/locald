import { describe, expect, it } from 'vitest';
import {
	logSourceLabel,
	logTime,
	logTimeSpan,
	projectLogSource,
	readableLogBlocks,
	selectProjectLogs,
	type ManagedLogSource
} from './project-logs';
import { serviceIdentity, type LogEntry, type ServiceStatus } from './types';

const entry = (instance: string, message: string, extra: Partial<LogEntry> = {}): LogEntry => ({
	instance_id: instance,
	service_name: 'web',
	service: 'same:web',
	timestamp: 1,
	stream: 'stdout',
	message,
	...extra
});
const kinds = (entries: LogEntry[]) => readableLogBlocks(entries).map((block) => block.kind);
const fold = (entries: LogEntry[], kind: 'repeat' | 'blank') => {
	const found = readableLogBlocks(entries).filter((block) => block.kind === kind);
	expect(found).toHaveLength(1);
	return found[0];
};

const service = (name: string, extra: Partial<ServiceStatus> = {}): ServiceStatus => ({
	name: `shop:${name}`,
	instance_id: 'first',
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
	warnings: [],
	...extra
});

describe('checkout log source', () => {
	const web = service('web');
	const api = service('api');
	const docs = service('docs', { service_type: 'published', status: 'externally_managed' });
	const shown = (services: ServiceStatus[], selected: string | null) =>
		projectLogSource(services, selected).services.map(serviceIdentity);
	const label = (services: ServiceStatus[], selected: string | null) =>
		logSourceLabel(projectLogSource(services, selected) as ManagedLogSource, 'shop');

	it('shows every managed service of a checkout, and never an app-managed one', () => {
		const source = projectLogSource([web, docs, api], null);
		expect(source).toMatchObject({ kind: 'all', narrowed: false });
		expect(source.services).toEqual([web, api]);
		expect(label([web, docs, api], null)).toBe('All services');
	});

	it('shows exactly the selected service, and knows the checkout has more', () => {
		const source = projectLogSource([web, docs, api], serviceIdentity(api));
		expect(source).toMatchObject({ kind: 'service', narrowed: true });
		expect(source.services).toEqual([api]);
		expect(label([web, docs, api], serviceIdentity(api))).toBe('api');
	});

	it('names a lone managed service instead of calling it all, selected or not', () => {
		expect(label([web, docs], null)).toBe('web');
		expect(label([web, docs], serviceIdentity(web))).toBe('web');
		// Showing all services would show nothing more, so there is nothing to offer.
		expect(projectLogSource([web, docs], serviceIdentity(web)).narrowed).toBe(false);
	});

	it('keeps a selection that is not reported empty instead of widening it', () => {
		const stale = 'first/worker';
		expect(projectLogSource([web, api], stale)).toEqual({
			kind: 'unavailable',
			services: [],
			narrowed: true
		});
		expect(label([web, api], stale)).toBe('Selected service unavailable');
		// The same service name in another checkout is another service.
		expect(shown([web, api], 'second/web')).toEqual([]);
		expect(projectLogSource([], stale)).toMatchObject({ kind: 'unavailable', narrowed: false });
	});

	it('gives an app-managed selection no managed output of its own', () => {
		expect(projectLogSource([web, docs], serviceIdentity(docs))).toEqual({
			kind: 'app-managed',
			service: docs,
			services: [],
			narrowed: true
		});
		expect(projectLogSource([docs], serviceIdentity(docs)).narrowed).toBe(false);
	});
});

describe('checkout log scope', () => {
	it('keeps expanded folds attached to their output as older records are evicted', () => {
		const first = entry('first', 'old');
		const retained = entry('first', 'before\n\n\n\nafter');
		const before = readableLogBlocks([first, retained]).find((block) => block.kind === 'blank');
		const after = readableLogBlocks([retained]).find((block) => block.kind === 'blank');
		expect(after?.key).toBe(before?.key);
	});
	it('carries ANSI color across lines of a record without changing its payload', () => {
		const source = entry('first', '\x1b[31mfirst\nsecond\x1b[0m');
		const blocks = readableLogBlocks([source]);
		expect(blocks[1].kind === 'line' && blocks[1].text).toBe('\x1b[31msecond\x1b[0m');
		expect(source.message).toBe('\x1b[31mfirst\nsecond\x1b[0m');
	});
	it('isolates identical service names, including an empty selection', () => {
		const first = entry('first', 'mine');
		const second = entry('second', 'theirs');
		const histories = {
			'first/web': { recent: [first], live: [] },
			'second/web': { recent: [], live: [second] }
		};
		expect(selectProjectLogs(histories, ['first/web'])).toEqual({ recent: [first], live: [] });
		expect(selectProjectLogs(histories, [])).toEqual({ recent: [], live: [] });
		expect(selectProjectLogs(histories, ['missing/web'])).toEqual({ recent: [], live: [] });
	});
	it('folds blank output without changing payloads or interpreting literal escapes', () => {
		const message = 'before\n\n\x1b[0J\n\nlast\\nline';
		const original = entry('first', message);
		const blocks = readableLogBlocks([original]);
		expect(blocks.map((block) => block.kind)).toEqual(['line', 'blank', 'line']);
		expect(blocks[1].kind === 'blank' && blocks[1].lines.length).toBe(3);
		expect(blocks[2].kind === 'line' && blocks[2].text).toBe('last\\nline');
		expect(original.message).toBe(message);
	});
});

describe('repeated output', () => {
	const failure = 'sh: /missing/node: No such file or directory\r';

	it('shows consecutive identical records once and keeps every record, in order, untouched', () => {
		const records = [10, 310, 610].map((timestamp) => entry('first', failure, { timestamp }));
		const copies = structuredClone(records);
		const blocks = readableLogBlocks([entry('first', 'start'), ...records, entry('first', 'end')]);
		expect(blocks.map((block) => block.kind)).toEqual(['line', 'repeat', 'line']);
		const repeat = blocks[1];
		if (repeat.kind !== 'repeat') throw new Error('expected a repeat fold');
		expect(repeat.entries).toHaveLength(3);
		repeat.entries.forEach((record, index) => expect(record).toBe(records[index]));
		expect(repeat.lines.map((line) => line.text)).toEqual([failure.trimEnd() + '\r']);
		expect(records).toEqual(copies);
	});

	it('leaves a single occurrence as an ordinary line', () => {
		expect(kinds([entry('first', 'a'), entry('first', 'b'), entry('first', 'a')])).toEqual([
			'line',
			'line',
			'line'
		]);
	});

	it('never joins output that only looks the same', () => {
		const base = entry('first', failure);
		for (const other of [
			entry('first', failure, { stream: 'stderr' }),
			entry('second', failure),
			entry('first', failure, { service_name: 'api' }),
			entry('first', failure, { service: 'other:web' }),
			entry('first', `\x1b[2K${failure}`),
			entry('first', failure.replace('\r', ''))
		]) {
			expect(kinds([base, other])).toEqual(['line', 'line']);
		}
	});

	it('ends a run at any record between two identical ones', () => {
		const blocks = kinds([
			entry('first', failure),
			entry('first', failure),
			entry('second', 'another checkout'),
			entry('first', failure)
		]);
		expect(blocks).toEqual(['repeat', 'line', 'line']);
	});

	it('leaves repeated blank records to the blank-line fold', () => {
		const blanks = Array.from({ length: 24 }, () => entry('first', '\r'));
		const blocks = readableLogBlocks([...blanks, entry('first', 'ready')]);
		expect(blocks.map((block) => block.kind)).toEqual(['blank', 'line']);
		expect(blocks[0].kind === 'blank' && blocks[0].lines.map((line) => line.entry)).toEqual(blanks);
	});
});

describe('fold identity', () => {
	it('survives records joining at the end and leaving from the start, including the first', () => {
		const records = Array.from({ length: 5 }, (_, index) =>
			entry('first', 'again', { timestamp: index })
		);
		const original = fold(records.slice(0, 3), 'repeat').key;
		// A new repetition arrives.
		expect(fold(records.slice(0, 4), 'repeat').key).toBe(original);
		// The buffer is full: each arrival now evicts the oldest record.
		expect(fold(records.slice(1, 5), 'repeat').key).toBe(original);
		expect(fold(records.slice(3, 5), 'repeat').key).toBe(original);
	});

	it('survives the same changes for a blank-line fold made of separate records', () => {
		const blanks = Array.from({ length: 6 }, () => entry('first', '\r'));
		const original = fold(blanks.slice(0, 4), 'blank').key;
		expect(fold(blanks.slice(0, 5), 'blank').key).toBe(original);
		expect(fold(blanks.slice(2, 6), 'blank').key).toBe(original);
	});

	it('gives separate folds separate identities, including two parts of a split fold', () => {
		const again = Array.from({ length: 4 }, () => entry('first', 'again'));
		const whole = fold(again, 'repeat').key;
		const split = readableLogBlocks([
			again[0],
			again[1],
			entry('second', 'interleaved'),
			again[2],
			again[3]
		]);
		expect(split.map((block) => block.kind)).toEqual(['repeat', 'line', 'repeat']);
		expect(split[0].key).toBe(whole);
		expect(split[2].key).not.toBe(whole);
		const record = entry('first', 'a\n\n\n\nb\n\n\n\nc');
		const keys = readableLogBlocks([record]).map((block) => block.key);
		expect(new Set(keys).size).toBe(keys.length);
		// Both blank folds inside one record keep their own identity on the next pass.
		expect(readableLogBlocks([record]).map((block) => block.key)).toEqual(keys);
	});
});

describe('log times', () => {
	const at = (time: string) => Date.parse(`2026-12-01T${time}Z`) / 1000;

	it('shows seconds only while they distinguish the two ends of a span', () => {
		expect(logTime(at('09:02:11'), 'UTC')).toBe('09:02:11');
		expect(logTimeSpan(at('09:02:11'), at('09:02:11'), 'UTC')).toBe('09:02:11');
		expect(logTimeSpan(at('09:02:11'), at('09:02:40'), 'UTC')).toBe('09:02:11–09:02:40');
		expect(logTimeSpan(at('09:02:11'), at('11:42:07'), 'UTC')).toBe('09:02–11:42');
		expect(logTimeSpan(at('00:00:05'), at('23:59:59'), 'UTC')).toBe('00:00–23:59');
	});

	it('names both days when a span crosses midnight in the viewer’s time zone', () => {
		const first = Date.parse('2026-11-30T23:58:00Z') / 1000;
		expect(logTimeSpan(first, first + 300, 'UTC')).toBe('Nov 30 23:58–Dec 1 00:03');
		// The same two instants fall on one day in Los Angeles.
		expect(logTimeSpan(first, first + 300, 'America/Los_Angeles')).toBe('15:58–16:03');
	});
});
