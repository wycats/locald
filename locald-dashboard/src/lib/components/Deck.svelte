<script lang="ts">
	/* eslint-disable svelte/no-navigation-without-resolve */
	import {
		ArrowLeft,
		AppWindow,
		ExternalLink,
		Terminal as TerminalIcon,
		Activity
	} from 'lucide-svelte';
	import Terminal from './Terminal.svelte';
	import DaemonControlCenter from './DaemonControlCenter.svelte';
	import { fade, fly } from 'svelte/transition';
	import { cubicOut } from 'svelte/easing';
	import { projects, services } from '$lib/stores/services';
	import { projectList } from '$lib/stores/projects';
	import { serviceIdentity } from '$lib/types';
	import { checkoutIdentity, type CheckoutIdentity } from '$lib/rack-projects';
	import {
		DAEMON_MONITOR,
		MONITORING_RETURN_ID,
		MONITORING_VIEW_ID
	} from '$lib/dashboard-navigation';
	import {
		isPublishedService,
		publicationGuidance,
		serviceStatusLabel,
		serviceDestination,
		serviceDisplayName
	} from '$lib/service-presentation';

	interface Props {
		monitored: string[];
		onToggleMonitor: (name: string) => void;
		/** The checkout monitoring was opened over; null returns to all project logs. */
		returnTo: CheckoutIdentity | null;
		onReturn: () => void;
	}

	let {
		monitored = [],
		// eslint-disable-next-line @typescript-eslint/no-unused-vars
		onToggleMonitor = (_name: string) => {},
		returnTo = null,
		onReturn = () => {}
	}: Props = $props();

	// Managed services not yet monitored, grouped by checkout. The checkout
	// monitoring was opened from comes first.
	let addable = $derived(
		$projects
			.map((project) => ({
				checkout: project.path ? checkoutIdentity(project.path, $projectList, $projects) : null,
				name: project.name,
				services: project.services.filter(
					(service) => !isPublishedService(service) && !monitored.includes(serviceIdentity(service))
				)
			}))
			.filter((group) => group.services.length > 0)
			.sort(
				(a, b) =>
					Number(b.checkout?.path === returnTo?.path) -
						Number(a.checkout?.path === returnTo?.path) || a.name.localeCompare(b.name)
			)
	);

	function stopButtonId(identity: string): string {
		return `stop-monitoring-${identity}`;
	}

	function stopMonitoring(identity: string) {
		// Keep focus in the view while another card remains. Closing the last
		// card leaves monitoring, and the page restores focus from there.
		const index = monitored.indexOf(identity);
		const neighbor = monitored[index + 1] ?? monitored[index - 1];
		if (neighbor) document.getElementById(stopButtonId(neighbor))?.focus();
		onToggleMonitor(identity);
	}

	function addService(event: Event & { currentTarget: HTMLSelectElement }) {
		const identity = event.currentTarget.value;
		event.currentTarget.value = '';
		if (identity) onToggleMonitor(identity);
	}
</script>

<div id={MONITORING_VIEW_ID} class="monitoring">
	<header class="monitoring-header">
		<button id={MONITORING_RETURN_ID} class="return" title={returnTo?.path} onclick={onReturn}>
			<ArrowLeft size={14} aria-hidden="true" />
			{#if returnTo}
				<span>Back to {returnTo.name}</span>
				{#if returnTo.checkoutLabel}
					<span class="checkout">{returnTo.checkoutLabel}</span>
				{/if}
			{:else}
				<span>All project logs</span>
			{/if}
		</button>
		<h1>Monitoring</h1>
		{#if addable.length > 0}
			<select class="add-service" aria-label="Add a service to monitoring" onchange={addService}>
				<option value="">Add a service…</option>
				{#each addable as group (group.checkout?.path ?? group.name)}
					<optgroup
						label="{group.name}{group.checkout?.checkoutLabel
							? ` · ${group.checkout.checkoutLabel}`
							: ''}"
					>
						{#each group.services as service (serviceIdentity(service))}
							<option value={serviceIdentity(service)}
								>{serviceDisplayName(service, group.name)}</option
							>
						{/each}
					</optgroup>
				{/each}
			</select>
		{/if}
	</header>
	<div class="deck" data-testid="deck" class:single={monitored.length === 1}>
		{#each monitored as identity (identity)}
			{@const service = $services.find((candidate) => serviceIdentity(candidate) === identity)}
			{@const title =
				identity === DAEMON_MONITOR ? 'Daemon Control Center' : (service?.name ?? identity)}
			{@const destination = service ? serviceDestination(service) : null}
			{@const checkout = service?.path
				? checkoutIdentity(service.path, $projectList, $projects)
				: null}
			{@const accessibleTitle = checkout?.checkoutLabel
				? `${title} · ${checkout.checkoutLabel}`
				: title}
			<section
				class="terminal-card"
				aria-label={accessibleTitle}
				in:fly={{ y: 20, duration: 300, easing: cubicOut }}
				out:fade={{ duration: 200 }}
			>
				<div class="terminal-header">
					<div class="header-left">
						{#if identity === DAEMON_MONITOR}
							<Activity size={14} class="icon locald-icon" />
						{:else if service && isPublishedService(service)}
							<AppWindow size={14} class="icon" />
						{:else}
							<TerminalIcon size={14} class="icon" />
						{/if}
						<span class="term-title">{title}</span>
						{#if checkout?.checkoutLabel}
							<span class="card-checkout" title={checkout.path}>{checkout.checkoutLabel}</span>
						{/if}
					</div>
					<div class="header-right">
						{#if destination}
							<a
								class="card-action"
								href={destination}
								target="_blank"
								rel="noreferrer"
								aria-label="Open {accessibleTitle}"
								>Open <ExternalLink size={12} aria-hidden="true" /></a
							>
						{/if}
						<button
							id={stopButtonId(identity)}
							class="card-action"
							aria-label="Stop monitoring {accessibleTitle}"
							onclick={() => stopMonitoring(identity)}>Stop monitoring</button
						>
					</div>
				</div>
				<div class="terminal-body">
					{#if identity === DAEMON_MONITOR}
						<DaemonControlCenter />
					{:else if service && isPublishedService(service)}
						<div class="publication-panel">
							<span>Started by another application</span>
							<strong>{serviceStatusLabel(service)}</strong>
							{#if service.publication}
								<p>{publicationGuidance(service.publication).explanation}</p>
								{#if publicationGuidance(service.publication).next_step}
									<p class="next-step">{publicationGuidance(service.publication).next_step}</p>
								{/if}
							{:else}
								<p>The application has not reported its status.</p>
							{/if}
						</div>
					{:else}
						<Terminal filter={identity} />
					{/if}
				</div>
			</section>
		{/each}
	</div>
</div>

<style>
	.monitoring {
		--gutter: 32px;
		display: flex;
		flex-direction: column;
		height: 100%;
		min-height: 0;
		background: #0d0d10;
	}
	.monitoring-header {
		display: flex;
		align-items: center;
		flex-wrap: wrap;
		gap: 8px 16px;
		padding: 24px var(--gutter) 16px;
	}
	.return {
		display: inline-flex;
		align-items: center;
		gap: 8px;
		min-width: 0;
		min-height: 30px;
		padding: 0 10px;
		border: 1px solid #35353f;
		border-radius: 5px;
		background: #1a1a21;
		color: #c8c8d2;
		font: inherit;
		font-size: 0.75rem;
		cursor: pointer;
	}
	.return:hover {
		background: #25252e;
	}
	.return span {
		overflow-wrap: anywhere;
		text-align: left;
	}
	.return .checkout {
		color: #9898a3;
		font-family: var(--font-mono, monospace);
		font-size: 0.6875rem;
	}
	h1 {
		margin: 0;
		color: #f0f0f3;
		font-size: 0.8125rem;
		font-weight: 600;
		line-height: 20px;
	}
	.add-service {
		margin-left: auto;
		min-height: 30px;
		max-width: 100%;
		padding: 0 8px;
		border: 1px solid #35353f;
		border-radius: 5px;
		background: #1a1a21;
		color: #c8c8d2;
		font: inherit;
		font-size: 0.75rem;
	}
	.return:focus-visible,
	.add-service:focus-visible,
	.card-action:focus-visible {
		outline: 2px solid #a5adff;
		outline-offset: 2px;
	}
	.deck {
		display: grid;
		gap: 16px;
		padding: 0 var(--gutter) 24px;
		flex: 1;
		min-height: 0;
		overflow-y: auto;
		grid-template-columns: repeat(auto-fit, minmax(min(100%, 600px), 1fr));
		align-content: start;
	}

	.deck.single {
		grid-template-columns: 1fr;
	}

	.terminal-card {
		background: #09090b;
		border: 1px solid #27272a; /* Zinc-800 */
		border-radius: 8px;
		display: flex;
		flex-direction: column;
		overflow: hidden;
		min-height: 400px;
		height: 100%;
		box-shadow:
			0 4px 6px -1px rgba(0, 0, 0, 0.1),
			0 2px 4px -1px rgba(0, 0, 0, 0.06);
		transition: border-color 0.2s ease;
	}

	.terminal-card:hover {
		border-color: #3f3f46; /* Zinc-700 */
	}

	.terminal-header {
		background: #18181b; /* Zinc-900 */
		border-bottom: 1px solid #27272a;
		padding: 0 12px;
		height: 40px;
		display: flex;
		gap: 12px;
		justify-content: space-between;
		align-items: center;
		flex-shrink: 0;
	}

	.header-left {
		display: flex;
		align-items: center;
		gap: 8px;
		color: #e4e4e7; /* Zinc-200 */
		min-width: 0;
		font-size: 0.8125rem;
		font-weight: 500;
	}
	.term-title {
		overflow: hidden;
		text-overflow: ellipsis;
		white-space: nowrap;
	}
	.card-checkout {
		flex-shrink: 0;
		color: #9898a3;
		font: 11px/16px var(--font-mono, monospace);
	}
	.header-right {
		display: flex;
		align-items: center;
		flex-shrink: 0;
		gap: 4px;
	}

	/* Global icon class for lucide icons */
	:global(.icon) {
		color: #a1a1aa; /* Zinc-400 */
	}

	:global(.locald-icon) {
		color: #10b981; /* Emerald-500 */
	}

	.card-action {
		display: inline-flex;
		align-items: center;
		gap: 6px;
		min-height: 28px;
		padding: 0 8px;
		border: 0;
		border-radius: 4px;
		background: none;
		color: #a1a1aa;
		font: inherit;
		font-size: 0.75rem;
		text-decoration: none;
		cursor: pointer;
	}
	.card-action:hover {
		background: #27272a;
		color: #fafafa;
	}

	.terminal-body {
		flex: 1;
		position: relative;
		background: #09090b;
		min-height: 0;
		padding: 4px; /* Slight padding for terminal content */
	}

	.publication-panel {
		display: flex;
		flex-direction: column;
		gap: 8px;
		padding: 24px;
		color: #a1a1aa;
	}
	.publication-panel span {
		font-size: 0.625rem;
		font-weight: 700;
		letter-spacing: 0.08em;
		text-transform: uppercase;
		color: #38bdf8;
	}
	.publication-panel strong {
		color: #e4e4e7;
	}
	.publication-panel p {
		margin: 0;
	}
	.publication-panel .next-step {
		color: #d4d4d8;
	}
	@media (max-width: 850px) {
		.monitoring {
			--gutter: 24px;
		}
	}
</style>
