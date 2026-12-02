<script lang="ts">
	/* eslint-disable svelte/no-navigation-without-resolve */
	import { onMount, tick } from 'svelte';
	import { page } from '$app/stores';
	import { goto } from '$app/navigation';
	import { projects, services } from '$lib/stores/services';
	import { projectList } from '$lib/stores/projects';
	import { connectEvents } from '$lib/api';
	import { checkoutIdentity } from '$lib/rack-projects';
	import {
		MONITORING_RETURN_ID,
		MONITORING_VIEW_ID,
		focusFirst,
		focusRemains,
		monitoringSearch,
		placeFocusOrder,
		projectSearch,
		rackMonitorControl,
		readLocation,
		returnFocusOrder,
		serviceSearch,
		toggledMonitor,
		type FocusTarget
	} from '$lib/dashboard-navigation';
	import Rack from '$lib/components/Rack.svelte';
	import Deck from '$lib/components/Deck.svelte';
	import Stream from '$lib/components/Stream.svelte';
	import ProjectView from '$lib/components/ProjectView.svelte';

	// All view state derives from the URL. Navigation writes back via goto().
	let place = $derived(readLocation($page.url.searchParams, $projectList, $services));
	let monitoring = $derived(place.monitor.length > 0);
	let checkout = $derived(
		place.project ? checkoutIdentity(place.project, $projectList, $projects) : null
	);
	let title = $derived(
		[
			checkout?.checkoutLabel ? `${checkout.name} (${checkout.checkoutLabel})` : checkout?.name,
			monitoring && 'Monitoring',
			'Locald'
		]
			.filter(Boolean)
			.join(' · ')
	);

	// The control that opened monitoring, so leaving can return focus to it.
	let monitoringOpener: FocusTarget | null = null;

	// Focus stays on the control that was used; where that control leaves the
	// page with its view, the caller places focus explicitly afterwards.
	async function navigate(search: string) {
		await goto(`${$page.url.pathname}${search}`, { replaceState: true, keepFocus: true });
		await tick();
	}

	function selectProject(path: string | null) {
		monitoringOpener = null;
		void navigate(projectSearch(path));
	}

	function selectService(path: string, identity: string) {
		monitoringOpener = null;
		void navigate(serviceSearch(path, identity));
	}

	// Showing all services is the checkout's own selection, made from its log pane.
	async function showAllServices() {
		await navigate(projectSearch(place.project));
		// The control that was used leaves with the scope it cleared.
		if (!focusRemains()) focusFirst(placeFocusOrder(place));
	}

	async function setMonitor(next: string[], opener: FocusTarget | null = null) {
		const before = place;
		if (before.monitor.length === 0) monitoringOpener = opener;
		await navigate(monitoringSearch($page.url.searchParams, next));
		if (next.length === 0) {
			// The monitoring view goes, and with it any control inside it.
			if (!focusRemains(document.getElementById(MONITORING_VIEW_ID))) {
				focusFirst(returnFocusOrder(monitoringOpener, before));
			}
			monitoringOpener = null;
		} else if (!focusRemains()) {
			// The control that was used left the page (the project's Expand
			// button, or an emptied Add menu): land on the way back.
			document.getElementById(MONITORING_RETURN_ID)?.focus();
		}
	}

	// Monitoring opens on exactly the sources the Logs section shows.
	function expandLogs(identities: string[]) {
		if (identities.length > 0) void setMonitor(identities, { kind: 'expand-logs' });
	}

	function toggleRackMonitor(identity: string) {
		void setMonitor(toggledMonitor(place.monitor, identity), rackMonitorControl(identity));
	}

	function toggleMonitoredService(identity: string) {
		void setMonitor(toggledMonitor(place.monitor, identity));
	}

	// --- Data loading ---

	onMount(() => {
		services.refresh();
		let refreshProjectsInFlight: Promise<void> | null = null;
		const refreshProjects = () => {
			if (refreshProjectsInFlight) return refreshProjectsInFlight;
			refreshProjectsInFlight = projectList.refresh().finally(() => {
				refreshProjectsInFlight = null;
			});
			return refreshProjectsInFlight;
		};
		void refreshProjects();
		const cleanupEvents = connectEvents(refreshProjects);
		const refreshInterval = window.setInterval(refreshProjects, 30_000);
		window.addEventListener('focus', refreshProjects);
		return () => {
			cleanupEvents();
			window.clearInterval(refreshInterval);
			window.removeEventListener('focus', refreshProjects);
		};
	});
</script>

<svelte:head>
	<title>{title}</title>
</svelte:head>

<div class="workspace">
	<Rack
		monitored={place.monitor}
		selectedProject={place.project}
		selectedService={place.service}
		onSelectProject={selectProject}
		onSelectService={selectService}
		onToggleMonitor={toggleRackMonitor}
	/>

	<div class="main-view">
		{#if monitoring}
			<Deck
				monitored={place.monitor}
				onToggleMonitor={toggleMonitoredService}
				returnTo={checkout}
				onReturn={() => setMonitor([])}
			/>
		{:else if place.project}
			<ProjectView
				projectPath={place.project}
				selectedService={place.service}
				onShowAllServices={showAllServices}
				onExpandLogs={expandLogs}
			/>
		{:else}
			<Stream />
		{/if}
	</div>
</div>

<style>
	.workspace {
		display: grid;
		grid-template-columns: 300px minmax(0, 1fr);
		height: 100dvh;
	}

	.main-view {
		background: #09090b;
		display: flex;
		flex-direction: column;
		min-height: 0;
		min-width: 0;
		overflow: hidden;
	}

	@media (max-width: 640px) {
		.workspace {
			grid-template-columns: 1fr;
		}
	}
</style>
