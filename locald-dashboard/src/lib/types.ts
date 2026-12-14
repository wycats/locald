import type {
	LogEntry,
	PublicationState,
	PublicationStatus,
	ServiceState,
	ServiceStatus,
	ServiceType
} from './generated/wire-types';

export type {
	LogEntry,
	PublicationState,
	PublicationStatus,
	ServiceState,
	ServiceStatus,
	ServiceType
};

export interface ServiceInspectResponse {
	name: string;
	instance_id: string;
	pid: number | null;
	port: number | null;
	url: string | null;
	connection_url?: string;
	health_status: string;
	health_source: string;
	path: string | null;
	container_id: string | null;
	warnings: string[];
	publication?: PublicationStatus;
	config?: unknown;
}

export function serviceIdentity(
	service: Pick<ServiceStatus, 'instance_id' | 'name'> &
		Partial<Pick<ServiceStatus, 'service_name'>>
): string {
	return service.instance_id
		? `${service.instance_id}/${service.service_name ?? service.name}`
		: service.name;
}

export function resolveServiceSelector(selector: string, candidates: ServiceStatus[]): string {
	if (
		selector === 'locald' ||
		candidates.some((service) => serviceIdentity(service) === selector)
	) {
		return selector;
	}
	const legacyMatches = candidates.filter((service) => service.name === selector);
	return legacyMatches.length === 1 ? serviceIdentity(legacyMatches[0]) : selector;
}

export function logIdentity(
	entry: Pick<LogEntry, 'instance_id' | 'service'> & Partial<Pick<LogEntry, 'service_name'>>
): string {
	return entry.instance_id
		? `${entry.instance_id}/${entry.service_name ?? entry.service}`
		: entry.service;
}
