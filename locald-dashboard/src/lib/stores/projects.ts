import { writable, derived } from 'svelte/store';
import { getProjects, type ProjectListEntry } from '$lib/api';

function createProjectsStore() {
	const { subscribe, set } = writable<ProjectListEntry[]>([]);

	return {
		subscribe,
		set,
		refresh: async () => {
			try {
				const projects = await getProjects();
				set(projects);
			} catch {
				// Retain checkout identity through reconnects. A failed read is not
				// evidence that the projects disappeared; the connection UI marks it stale.
			}
		}
	};
}

export const projectList = createProjectsStore();

export const activeProjects = derived(projectList, ($list) =>
	$list.filter((p) => p.section === 'Active')
);

export const alwaysOnProjects = derived(projectList, ($list) =>
	$list.filter((p) => p.section === 'AlwaysOn')
);

export const recentProjects = derived(projectList, ($list) =>
	$list.filter((p) => p.section === 'Recent')
);
