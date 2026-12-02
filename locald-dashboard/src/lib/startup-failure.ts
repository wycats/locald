import type { LogHistory } from './stores/logs';
import { serviceIdentity, type ServiceStatus } from './types';

export interface MissingExecutable {
	service: ServiceStatus;
	executable: string;
}

/**
 * A narrow reading of the latest shell diagnostic, not a filesystem diagnosis.
 * Looking only at the last meaningful output avoids promoting an old failure
 * after a different startup result. The original record remains untouched.
 */
function missingExecutable(history: LogHistory | undefined): string | null {
	if (!history) return null;
	const entries = [...history.recent, ...history.live];
	for (let index = entries.length - 1; index >= 0; index--) {
		// eslint-disable-next-line no-control-regex
		const lines = entries[index].message.replace(/\x1b\[[\d;]*m/g, '').split(/[\r\n]/);
		const last = lines.findLast((line) => line.trim());
		if (!last) continue;
		const match = last
			.trim()
			.match(
				/^(?:\/[^\s:]+\/)?(?:sh|bash|dash|zsh):\s+(?:(?:line )?\d+:\s+)?(.+?):\s+(?:No such file or directory|command not found|not found)$/
			);
		return match?.[1] ?? null;
	}
	return null;
}

/** Only stopped managed services can currently need this startup repair. */
export function missingExecutables(
	services: ServiceStatus[],
	histories: Record<string, LogHistory>
): MissingExecutable[] {
	return services.flatMap((service) => {
		if (service.service_type === 'published' || service.status !== 'stopped') return [];
		const executable = missingExecutable(histories[serviceIdentity(service)]);
		return executable ? [{ service, executable }] : [];
	});
}
