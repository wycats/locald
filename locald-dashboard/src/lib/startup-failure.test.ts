import { describe, expect, it } from 'vitest';
import { missingExecutables } from './startup-failure';
import type { LogHistory } from './stores/logs';
import { serviceIdentity, type LogEntry, type ServiceStatus } from './types';

const executable = '/opt/homebrew/Cellar/node/25.8.2/bin/node';
const diagnostic = `sh: ${executable}: No such file or directory\r`;
const reader: ServiceStatus = {
	name: 'sample-project:reader',
	instance_id: 'reader-instance',
	service_name: 'reader',
	service_type: 'exec',
	pid: null,
	port: null,
	status: 'stopped',
	url: null,
	connection_url: null,
	domain: null,
	health_status: 'unhealthy',
	health_source: 'tcp',
	path: '/projects/reader',
	workspace: null,
	constellation: null,
	warnings: []
};

function log(message: string): LogEntry {
	return {
		timestamp: 1,
		service: reader.name,
		instance_id: reader.instance_id,
		service_name: reader.service_name,
		stream: 'stdout',
		message
	};
}

function histories(recent: string[], live: string[] = []): Record<string, LogHistory> {
	return {
		[serviceIdentity(reader)]: { recent: recent.map(log), live: live.map(log) }
	};
}

describe('startup repair from shell output', () => {
	it('recognizes the captured reader failure without changing raw log data', () => {
		const captured = histories([diagnostic]);
		const original = structuredClone(captured);
		expect(missingExecutables([reader], captured)).toEqual([{ service: reader, executable }]);
		expect(captured).toEqual(original);
	});

	it('keeps same-name checkouts separate and does not use legacy or missing history', () => {
		const other = { ...reader, instance_id: 'other-checkout' };
		expect(missingExecutables([other], histories([diagnostic]))).toEqual([]);
		expect(
			missingExecutables([reader], { [reader.name]: { recent: [log(diagnostic)], live: [] } })
		).toEqual([]);
		expect(missingExecutables([reader], {})).toEqual([]);
	});

	it('does not keep an old diagnosis after a different startup result', () => {
		expect(missingExecutables([reader], histories([diagnostic], ['Server ready']))).toEqual([]);
		expect(missingExecutables([reader], histories([`${diagnostic}\nDifferent failure`]))).toEqual(
			[]
		);
	});

	it('ignores trailing blank output and color without rewriting the record', () => {
		const captured = histories([`\u001b[31m${diagnostic}\u001b[0m\n`], ['\r\n']);
		const original = structuredClone(captured);
		expect(missingExecutables([reader], captured)[0]?.executable).toBe(executable);
		expect(captured).toEqual(original);
	});

	it('does not diagnose running or app-managed services from old output', () => {
		for (const service of [
			{ ...reader, status: 'running' as const },
			{ ...reader, service_type: 'published' as const }
		]) {
			expect(missingExecutables([service], histories([diagnostic]))).toEqual([]);
		}
	});

	it.each([
		`/bin/sh: ${executable}: No such file or directory`,
		`bash: line 1: ${executable}: command not found`,
		`sh: 1: ${executable}: not found`
	])('recognizes a shell diagnostic: %s', (message) => {
		expect(missingExecutables([reader], histories([message]))[0]?.executable).toBe(executable);
	});

	it.each([
		'Error: ENOENT: no such file or directory, open /project/data.json',
		`Unable to launch ${executable}: No such file or directory`,
		'Error: command not found',
		'Server listening on port 3000'
	])('does not turn application output into a missing executable diagnosis: %s', (message) => {
		expect(missingExecutables([reader], histories([message]))).toEqual([]);
	});
});
