<script lang="ts">
	/* eslint-disable svelte/no-navigation-without-resolve */
	import { connection } from '$lib/stores/connection';
	import { services } from '$lib/stores/services';
	import { projectList } from '$lib/stores/projects';
	import { logs } from '$lib/stores/logs';
	import { missingExecutables } from '$lib/startup-failure';
	import {
		pauseProjectWithFeedback,
		resumeProjectWithFeedback,
		setProjectAlwaysOnWithFeedback
	} from '$lib/actions/project';
	import {
		availabilityLabel,
		availabilityMessage,
		formatTransition,
		KEEP_AVAILABLE_SUMMARY,
		keepAvailable,
		projectCanPause,
		projectCanResume,
		projectVerificationPending,
		transitionLabel
	} from '$lib/availability';
	import type { ProjectListEntry } from '$lib/api';
	import { serviceIdentity, type ServiceStatus } from '$lib/types';
	import {
		isPublishedService,
		publicationGuidance,
		managedServices,
		serviceCondition,
		serviceDisplayAuthority,
		serviceDestination,
		serviceDisplayName,
		serviceIsReady,
		serviceStatusLabel
	} from '$lib/service-presentation';
	import { ExternalLink, Pause, Play, ChevronDown, ChevronRight } from 'lucide-svelte';
	import { projectLogSource } from '$lib/project-logs';
	import KeepAvailableSetting from './KeepAvailableSetting.svelte';
	import ProjectLogs from './ProjectLogs.svelte';
	import DraftActions from './DraftActions.svelte';
	import StartupFailureNotice from './StartupFailureNotice.svelte';
	import ServiceDestination from './ServiceDestination.svelte';

	type ProjectAction = 'resume' | 'pause' | 'keep-available';

	interface Props {
		projectPath: string;
		/** The service the sidebar selected inside this checkout, if any. */
		selectedService?: string | null;
		onShowAllServices?: () => void;
		/** Opens monitoring on the services whose logs are shown. */
		onExpandLogs?: (identities: string[]) => void;
	}

	let {
		projectPath,
		selectedService = null,
		onShowAllServices = () => {},
		onExpandLogs = () => {}
	}: Props = $props();

	let project = $derived(
		$projectList.find((p: ProjectListEntry) => p.project_path === projectPath)
	);

	let projectServices = $derived($services.filter((s: ServiceStatus) => s.path === projectPath));
	let managedProjectServices = $derived(managedServices(projectServices));
	let logSource = $derived(projectLogSource(projectServices, selectedService));
	let projectAction = $state<ProjectAction | null>(null);
	let detailsOpen = $state(false);
	let detailsProject: string | undefined;
	$effect(() => {
		// A refreshed project list also updates the parent prop. Only navigation
		// to another checkout should close the setting and discard its focus.
		if (detailsProject !== projectPath) {
			detailsProject = projectPath;
			detailsOpen = false;
		}
	});

	let displayName = $derived(project?.project_name || projectPath.split('/').pop() || 'Unknown');
	let availabilityState = $derived(availabilityLabel(project?.availability));
	let availabilityExplanation = $derived(availabilityMessage(project?.availability));
	let keepAvailableSetting = $derived(
		keepAvailable(project?.availability, {
			now: Date.now(),
			current: $connection.state === 'connected'
		})
	);
	let nextTransition = $derived(formatTransition(project?.availability?.next_transition_at));

	let destinations = $derived(projectServices.filter((service) => serviceDestination(service)));
	let mainDestination = $derived(destinations.length === 1 ? destinations[0] : null);
	let mainDestinationReady = $derived(mainDestination && serviceIsReady(mainDestination));
	let failed = $derived(['failed', 'degraded'].includes(project?.availability?.state ?? ''));
	let startupRepairs = $derived(failed ? missingExecutables(managedProjectServices, $logs) : []);
	let primaryResume = $derived(
		projectCanResume(project?.availability) && !mainDestinationReady && startupRepairs.length === 0
	);
	let unavailableServices = $derived(projectServices.filter((s) => !serviceIsReady(s)));
	let failureSummary = $derived(
		unavailableServices.length === 1
			? `${getDisplayName(unavailableServices[0])} is not ready.`
			: unavailableServices.length > 1
				? `${unavailableServices.length} services are not ready.`
				: 'The project could not become ready.'
	);
	let retry = $derived(
		nextTransition && transitionLabel(project?.availability) === 'Next retry'
			? nextTransition
			: null
	);

	function getDisplayName(service: ServiceStatus): string {
		return serviceDisplayName(service, displayName);
	}

	/** Runs one project action at a time; every action control is locked until it settles. */
	async function runProjectAction(
		action: ProjectAction,
		perform: (project: ProjectListEntry) => Promise<unknown>
	) {
		if (!project || projectAction) return;
		projectAction = action;
		try {
			await perform(project);
		} finally {
			projectAction = null;
		}
	}

	function displayUrl(service: ServiceStatus): string {
		return serviceDisplayAuthority(service);
	}
</script>

<div class="project-view">
	<header class="project-header">
		<axiomatic-layout>
			<div data-axm="Stack" data-axm-attachment="distinct">
				<div
					class="heading-row"
					data-axm="Switcher"
					data-axm-attachment="related"
					data-axm-framing="framed"
				>
					<div class="identity" data-axm="Stack" data-axm-attachment="tight">
						<h1 data-axm-atom="wrap">{displayName}</h1>
						<div class="project-path" title={projectPath} data-axm-atom="wrap">{projectPath}</div>
					</div>
					{#if mainDestination && mainDestinationReady}
						<a
							class="open-app"
							href={serviceDestination(mainDestination) ?? undefined}
							target="_blank"
							rel="noreferrer"
							data-axm-atom>Open {getDisplayName(mainDestination)} <ExternalLink size={14} /></a
						>
					{:else if primaryResume}
						<button
							class="primary-action"
							disabled={projectAction !== null}
							onclick={() => runProjectAction('resume', resumeProjectWithFeedback)}
							data-axm-atom
							><Play size={14} />{projectAction === 'resume'
								? 'Resuming…'
								: 'Resume project'}</button
						>
					{/if}
				</div>
				{#if project}
					<div class="project-summary" data-axm="Cluster" data-axm-attachment="distinct">
						<div class="status-fact" data-axm-atom>
							<span class="fact-label">Status</span>
							<span class="status" data-state={project.availability?.state}
								><i></i>{!project.availability?.paused &&
								(project.draft?.terminal_outcome === 'succeeded' ||
									project.draft?.terminal?.startsWith('Finished.'))
									? 'Finished'
									: availabilityState}</span
							>
						</div>
						{#if keepAvailableSetting.enabled !== null}
							<div class="setting-fact" data-axm-atom>
								<span class="fact-label">{KEEP_AVAILABLE_SUMMARY}</span>
								<strong>{keepAvailableSetting.enabled ? 'On' : 'Off'}</strong>
							</div>
						{/if}
						<div class="project-actions" data-axm="Cluster" data-axm-attachment="related">
							{#if projectCanPause(project.availability)}
								<button
									class="lifecycle-action"
									disabled={projectAction !== null}
									onclick={() => runProjectAction('pause', pauseProjectWithFeedback)}
									data-axm-atom
									><Pause size={13} />{projectAction === 'pause' ? 'Pausing…' : 'Pause'}</button
								>
							{:else if projectCanResume(project.availability) && !primaryResume}
								<button
									class="lifecycle-action"
									title={failed && !project.availability?.paused
										? 'Retry starting with the current command'
										: undefined}
									disabled={projectAction !== null}
									onclick={() => runProjectAction('resume', resumeProjectWithFeedback)}
									data-axm-atom
									><Play size={13} />{projectAction === 'resume' ? 'Resuming…' : 'Resume'}</button
								>
							{/if}
							<button
								class="details-toggle"
								aria-expanded={detailsOpen}
								aria-controls="project-details"
								onclick={() => (detailsOpen = !detailsOpen)}
								data-axm-atom
							>
								{#if detailsOpen}<ChevronDown size={13} />{:else}<ChevronRight
										size={13}
									/>{/if}Details
							</button>
						</div>
					</div>
				{:else}
					<p class="stale-status" data-axm-atom="wrap">Waiting for project status…</p>
				{/if}
			</div>
		</axiomatic-layout>
		{#if project}
			{#if failed}
				{#key projectPath}
					<StartupFailureNotice
						repairs={startupRepairs}
						summary={failureSummary}
						{retry}
						diagnostic={availabilityExplanation}
						projectName={displayName}
					/>
				{/key}
			{/if}
			{#if detailsOpen}
				<div class="detail-copy" id="project-details">
					<KeepAvailableSetting
						setting={keepAvailableSetting}
						busy={projectAction !== null}
						hasAppManagedServices={projectServices.some(isPublishedService)}
						onChange={(enabled) =>
							runProjectAction('keep-available', (project) =>
								setProjectAlwaysOnWithFeedback(project, enabled)
							)}
					/>
					{#if project.availability?.state === 'missing'}
						<pre>{availabilityExplanation}</pre>
						{#if retry}<p>Retrying {retry}</p>{/if}
					{/if}
				</div>
			{/if}
			{#key projectPath}<DraftActions {project} />{/key}
			{#if $connection.state !== 'connected'}<p class="stale-status">
					Reconnecting · last known status
				</p>{/if}
		{/if}
	</header>
	<div class="project-content">
		{#if projectVerificationPending(project?.availability)}
			<div class="project-notice">
				<strong
					>{project?.availability?.last_error
						? 'Startup checks need attention'
						: 'Checking this project'}</strong
				>
				<p>{availabilityExplanation}</p>
			</div>
		{:else if project?.availability?.state === 'missing'}
			<div class="project-notice">
				<strong>Checkout missing</strong>
				<p>
					Restore this checkout to resume it. Its registration and settings have been preserved.
				</p>
			</div>
		{:else if projectServices.length === 0}
			<div class="project-notice">
				<strong>No services running</strong>
				<p>
					{project?.availability?.paused
						? 'Resume the project when you are ready to work.'
						: 'Services appear when this checkout is started with locald up.'}
				</p>
			</div>
		{/if}
		{#if projectServices.length > 0}
			<section class="service-list" aria-label="Project services">
				{#each projectServices as service (serviceIdentity(service))}
					{@const published = isPublishedService(service)}
					{@const destination = serviceDestination(service)}
					<div class="service-entry">
						<div
							class="service-row"
							class:service-selected={selectedService === serviceIdentity(service)}
						>
							<div class="service-identity">
								<span class="service-indicator" data-condition={serviceCondition(service)}></span>
								<strong>{getDisplayName(service)}</strong>
								<span
									class="service-status"
									class:visually-hidden={serviceIsReady(service) && !published}
									>{serviceStatusLabel(service)}</span
								>
								{#if published}<span class="app-managed">App-managed</span>{/if}
								{#if destination}<span class="service-address" title={destination}
										>{service.open_url && !published
											? service.open_url.replace(/^https?:\/\//, '')
											: displayUrl(service)}</span
									>{/if}
							</div>
							<div class="service-controls">
								{#if destination}<a
										class="row-open"
										class:available={serviceIsReady(service)}
										href={destination}
										target="_blank"
										rel="noreferrer"
										aria-label="Open {getDisplayName(service)}">Open <ExternalLink size={12} /></a
									>{/if}
								<ServiceDestination
									identity={'project-' + serviceIdentity(service)}
									serviceName={service.name}
									{destination}
									{service}
									showLink={false}
								/>
							</div>
						</div>
						{#if service.publication}<div class="publication-guidance">
								<p>{publicationGuidance(service.publication).explanation}</p>
								{#if publicationGuidance(service.publication).next_step}<p>
										{publicationGuidance(service.publication).next_step}
									</p>{/if}
							</div>{/if}
					</div>
				{/each}
			</section>
		{/if}
		{#if logSource.kind === 'app-managed'}
			<div class="project-notice">
				<p>Logs are managed by the application running this service.</p>
				{#if logSource.narrowed}
					<button onclick={onShowAllServices}>View all managed logs</button>
				{/if}
			</div>
		{:else if managedProjectServices.length > 0 || logSource.kind === 'unavailable'}
			{#key projectPath}<ProjectLogs
					source={logSource}
					projectName={displayName}
					onShowAll={onShowAllServices}
					onExpand={onExpandLogs}
				/>{/key}
		{/if}
	</div>
</div>

<style>
	.project-view {
		--gutter: 32px;
		display: flex;
		flex-direction: column;
		flex: 1;
		min-height: 0;
		overflow: auto;
		background: #0d0d10;
	}
	.project-header {
		padding: 32px var(--gutter) 24px;
	}
	.heading-row {
		align-items: flex-start;
		justify-content: space-between;
	}
	.identity {
		min-width: 0;
	}
	h1 {
		margin: 0;
		color: #f0f0f3;
		font-size: 1.5rem;
		line-height: 1.35;
		font-weight: 600;
		letter-spacing: -0.025em;
		overflow-wrap: anywhere;
		text-wrap: balance;
	}
	.project-path {
		color: #9999a5;
		font: 0.75rem/1.6 var(--font-mono, monospace);
		overflow-wrap: anywhere;
	}
	.open-app,
	button.primary-action {
		display: inline-flex;
		align-items: center;
		gap: 8px;
		flex-shrink: 0;
		min-height: 36px;
		box-sizing: border-box;
		padding: 0 12px;
		color: #1b1b24;
		background: #e4e4e9;
		border: 1px solid #e4e4e9;
		border-radius: 6px;
		font-size: 0.75rem;
		font-weight: 600;
		text-decoration: none;
	}
	.open-app:hover,
	button.primary-action:hover {
		background: #fafafa;
	}
	.project-summary {
		align-items: center;
		min-height: 2rem;
		font-size: 0.75rem;
	}
	.status-fact,
	.setting-fact {
		display: flex;
		align-items: center;
		gap: 0.625rem;
	}
	.fact-label {
		color: #858592;
	}
	.setting-fact strong {
		color: #c8c8d1;
		font-weight: 500;
	}
	.project-actions {
		align-items: center;
		margin-inline-start: auto;
	}
	.status {
		display: inline-flex;
		align-items: center;
		gap: 7px;
		color: #c4c4d0;
		font-weight: 500;
	}
	.status i,
	.service-indicator {
		width: 6px;
		height: 6px;
		background: #777785;
		border-radius: 50%;
		flex-shrink: 0;
	}
	.status[data-state='ready'] {
		color: #8bd1ac;
	}
	.status[data-state='ready'] i,
	.service-indicator[data-condition='ready'] {
		background: #7dcba3;
	}
	.status[data-state='verifying'] i,
	.status[data-state='starting'] i,
	.service-indicator[data-condition='starting'] {
		background: #d9bb76;
	}
	.status[data-state='verifying'],
	.status[data-state='starting'] {
		color: #d9bb76;
	}
	.status[data-state='failed'],
	.status[data-state='degraded'],
	.status[data-state='missing'] {
		color: #e9a79e;
	}
	.status[data-state='failed'] i,
	.status[data-state='degraded'] i,
	.status[data-state='missing'] i,
	.service-indicator[data-condition='problem'] {
		background: #e9a79e;
	}
	.stale-status {
		margin: 12px 0 0;
		color: #d9bb76;
		font-size: 0.75rem;
	}
	.details-toggle {
		display: inline-flex;
		align-items: center;
		gap: 5px;
		border: 0;
		background: transparent;
		color: #aaaab7;
	}
	.detail-copy {
		margin-top: 20px;
		padding: 20px 0 0;
		border-top: 1px solid #29292f;
		color: #aaaab7;
		font-size: 0.75rem;
		line-height: 1.6;
	}
	.detail-copy p {
		margin: 8px 0 0;
	}
	.detail-copy pre {
		margin: 16px 0 0;
		white-space: pre-wrap;
		overflow-wrap: anywhere;
		color: #d4b0ab;
		font: 11px/1.7 var(--font-mono, monospace);
	}
	button {
		border: 1px solid #35353f;
		border-radius: 5px;
		background: #1a1a21;
		color: #c8c8d2;
		font: inherit;
		font-size: 0.75rem;
		padding: 6px 10px;
		cursor: pointer;
	}
	button:hover {
		background: #25252e;
	}
	button:disabled {
		opacity: 0.5;
		cursor: wait;
	}
	.lifecycle-action {
		display: inline-flex;
		align-items: center;
		gap: 6px;
		min-height: 30px;
	}
	.project-content {
		display: flex;
		flex-direction: column;
		flex: 1;
		min-height: 260px;
		padding: 0 var(--gutter) 24px;
		gap: 24px;
	}
	.service-list {
		border-block: 1px solid #29292f;
	}
	.service-row {
		display: flex;
		align-items: center;
		gap: 16px;
		min-height: 72px;
		box-sizing: border-box;
		padding: 16px 0;
		font-size: 0.75rem;
	}
	.service-entry + .service-entry {
		border-top: 1px solid #232329;
	}
	.service-identity {
		display: grid;
		grid-template-columns: 6px auto 1fr;
		align-items: center;
		gap: 6px 12px;
		min-width: 0;
		flex: 1;
	}
	.service-identity strong {
		color: #d4d4dc;
		font-weight: 500;
	}
	.service-selected .service-identity strong {
		color: #f0f0f3;
	}
	.service-address {
		grid-column: 2 / -1;
		color: #a1a1ae;
		font: 11px/1.6 var(--font-mono);
		min-width: 0;
		overflow-wrap: anywhere;
		user-select: all;
	}
	.service-controls {
		display: flex;
		align-items: center;
		justify-content: flex-end;
		gap: 12px;
		flex-shrink: 0;
	}
	.service-status,
	.app-managed {
		color: #a1a1ad;
		font-size: 0.6875rem;
	}
	.app-managed {
		grid-column: 2 / -1;
	}
	.row-open {
		display: inline-flex;
		align-items: center;
		gap: 6px;
		min-height: 28px;
		color: #a1a1ad;
		text-decoration: none;
	}
	.row-open.available {
		color: #dedee7;
	}
	.row-open:hover {
		color: #fff;
		text-decoration: underline;
	}
	.visually-hidden {
		position: absolute;
		width: 1px;
		height: 1px;
		overflow: hidden;
		clip-path: inset(50%);
	}
	.project-notice {
		padding: 16px 0;
		border-top: 1px solid #29292f;
		font-size: 0.8125rem;
		color: #c6c6d4;
	}
	.project-notice p {
		color: #9898ab;
		line-height: 1.6;
		margin-bottom: 0;
	}
	.project-notice button {
		margin-top: 12px;
	}
	.publication-guidance {
		font-size: 0.75rem;
		line-height: 1.6;
		color: #a0a0b1;
		margin: 0 0 16px 18px;
	}
	:is(a, button):focus-visible {
		outline: 2px solid #a5adff;
		outline-offset: 3px;
	}
	@media (max-width: 850px) {
		.project-view {
			--gutter: 24px;
		}
		.heading-row {
			flex-wrap: wrap;
			gap: 16px;
		}
		h1 {
			font-size: 1.375rem;
		}
		.project-summary {
			gap: 12px 24px;
		}
		.service-row {
			align-items: flex-start;
			flex-wrap: wrap;
			gap: 8px;
		}
		.service-identity {
			flex-basis: 100%;
		}
		.service-controls {
			margin-left: 18px;
		}
	}
</style>
