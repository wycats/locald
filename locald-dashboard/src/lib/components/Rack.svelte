<script lang="ts">
	import { afterUpdate, beforeUpdate } from 'svelte';
	import { projects, services, servicesError, servicesLoading } from '$lib/stores/services';
	import {
		projectList,
		activeProjects,
		alwaysOnProjects,
		recentProjects
	} from '$lib/stores/projects';
	import { removeProject, type ProjectListEntry } from '$lib/api';
	import { toasts } from '$lib/stores/toasts';
	import { availabilityLabel, KEEP_AVAILABLE_SUMMARY } from '$lib/availability';
	import { connection } from '$lib/stores/connection';
	import {
		Activity,
		Pin,
		Search,
		Layers,
		Folder,
		ChevronRight,
		ChevronDown,
		RefreshCw,
		AppWindow,
		CircleAlert,
		Terminal
	} from 'lucide-svelte';
	import { serviceIdentity, type ServiceStatus } from '$lib/types';
	import { DAEMON_MONITOR, rackRows } from '$lib/dashboard-navigation';
	import {
		isPublishedService,
		serviceCondition,
		serviceDestination,
		serviceDisplayName,
		serviceStatusLabel
	} from '$lib/service-presentation';
	import {
		buildRackEntries,
		everydayRackEntries,
		groupRackCheckouts,
		currentSection,
		type EverydaySection,
		type RackDisplayEntry,
		type ProjectGroup
	} from '$lib/rack-projects';
	import ServiceDestination from './ServiceDestination.svelte';
	import Spinner from './Spinner.svelte';

	export let monitored: string[] = [];
	export let selectedProject: string | null = null;
	/** The service selected inside the checkout: the one whose logs it shows. */
	export let selectedService: string | null = null;
	export let onSelectProject: (path: string | null) => void = () => {};
	export let onSelectService: (path: string, identity: string) => void = () => {};
	export let onToggleMonitor: (identity: string) => void = () => {};

	let collapsedGroups: string[] = [];
	$: clearAttachedGroupCollapse($projectList);

	function clearAttachedGroupCollapse(entries: ProjectListEntry[]) {
		const retained = collapsedGroups.filter(
			(key) => !entries.some((entry) => entry.project_path === key)
		);
		if (retained.length !== collapsedGroups.length) collapsedGroups = retained;
	}

	let rack: HTMLElement;
	let focusedBeforeUpdate: HTMLElement | null = null;
	let focusedNavBeforeUpdate: { kind: string; key?: string } | null = null;
	beforeUpdate(() => {
		const active = document.activeElement;
		focusedBeforeUpdate = active instanceof HTMLElement && rack?.contains(active) ? active : null;
		focusedNavBeforeUpdate =
			focusedBeforeUpdate?.dataset.rackNav != null
				? {
						kind: focusedBeforeUpdate.dataset.rackNav,
						key: focusedBeforeUpdate.dataset.rackKey
					}
				: null;
	});
	afterUpdate(() => {
		// Moving a keyed row between condition groups or checkout groups can blur
		// or recreate its focused control. Restore the surviving or moved control,
		// never a removed row or another region.
		if (document.activeElement === document.body) {
			if (focusedBeforeUpdate?.isConnected) {
				focusedBeforeUpdate.focus({ preventScroll: true });
			} else if (focusedNavBeforeUpdate && rack) {
				const target = focusedNavBeforeUpdate;
				const moved = rackRows(rack).find(
					(candidate) =>
						candidate.dataset.rackNav === target.kind &&
						(target.key === undefined || candidate.dataset.rackKey === target.key)
				);
				moved?.focus({ preventScroll: true });
			}
		}
		focusedBeforeUpdate = null;
		focusedNavBeforeUpdate = null;
	});
	let contextMenu: { x: number; y: number; project: ProjectListEntry } | null = null;

	let query = '';
	let collapsedSections: EverydaySection[] = ['Stopped', 'Missing'];
	$: allEntries = buildRackEntries(
		$activeProjects,
		$alwaysOnProjects,
		$recentProjects,
		$projects,
		[]
	);
	$: selectedGroup = allEntries.find(
		(entry) => entry.kind === 'project' && entry.path === selectedProject
	);
	$: selectedSection = selectedGroup?.kind === 'project' ? currentSection(selectedGroup) : null;
	$: revealSelectedSection(selectedProject, selectedSection);

	function revealSelectedSection(path: string | null, section: EverydaySection | null) {
		// Reveal a new selection or its changed condition. Reading collapse state
		// inside this helper keeps an explicit collapse from triggering a reveal.
		if (path && section && collapsedSections.includes(section)) {
			collapsedSections = collapsedSections.filter((candidate) => candidate !== section);
		}
	}
	const SECTION_COPY: Record<EverydaySection, { label: string; subtitle: string }> = {
		Running: { label: 'Running', subtitle: 'Available or starting now' },
		Attention: { label: 'Needs attention', subtitle: 'Projects that need help' },
		Stopped: { label: 'Stopped', subtitle: 'Paused and inactive projects' },
		Missing: {
			label: 'Checkout missing',
			subtitle: 'Registrations kept for checkouts no longer on disk'
		}
	};

	function toggleSectionCollapse(section: EverydaySection) {
		if (collapsedSections.includes(section)) {
			collapsedSections = collapsedSections.filter((s) => s !== section);
		} else {
			collapsedSections = [...collapsedSections, section];
		}
	}

	// Build an ordered list: section headers interleaved with projects and grouped checkouts
	$: rackEntries = groupRackCheckouts(everydayRackEntries(allEntries, collapsedSections, query));

	function rackEntryKey(entry: RackDisplayEntry): string {
		if (entry.kind === 'section') return `section:${entry.section}`;
		if (entry.kind === 'checkout-group') return `checkout-group:${entry.key}`;
		return `project:${entry.key}`;
	}

	function handleProjectContextMenu(e: MouseEvent, project: ProjectListEntry) {
		e.preventDefault();
		e.stopPropagation();
		contextMenu = { x: e.clientX, y: e.clientY, project };
	}

	function closeContextMenu() {
		contextMenu = null;
	}

	async function handleRemoveProject() {
		if (!contextMenu) return;
		const { project } = contextMenu;
		const name = project.project_name || project.project_path.split('/').pop() || 'this project';
		closeContextMenu();

		if (project.is_running) {
			if (!confirm(`"${name}" is running. Remove will stop all its services. Continue?`)) return;
		}

		try {
			await removeProject(project.project_path);
			await projectList.refresh();
			if (selectedProject === project.project_path) {
				onSelectProject(null);
			}
			toasts.success(`Removed ${name}`);
		} catch (e) {
			toasts.error(e instanceof Error ? e.message : String(e));
		}
	}

	const KEY_STEPS: Record<string, 1 | -1> = { j: 1, ArrowDown: 1, k: -1, ArrowUp: -1 };

	// j/k and the arrow keys walk the sidebar's rows. They act on a focused row;
	// j/k also enter the list while nothing else holds focus, and ArrowDown
	// leaves the search field for its first result. Typing, links, menus,
	// dialogs and log scrolling keep these keys.
	function handleKeydown(event: KeyboardEvent) {
		if (event.key === 'Escape') {
			closeContextMenu();
			return;
		}
		if (event.defaultPrevented || event.altKey || event.ctrlKey || event.metaKey) return;
		const step = KEY_STEPS[event.key];
		if (!step) return;
		const target = event.target instanceof HTMLElement ? event.target : null;
		const rows = rackRows(rack);
		const row = target?.closest<HTMLElement>('[data-rack-nav]') ?? null;
		let next: HTMLElement | undefined;
		if (row) {
			const index = rows.indexOf(row);
			next = rows[Math.max(0, Math.min(rows.length - 1, index + step))];
		} else if (target?.matches('.project-search input') && event.key === 'ArrowDown') {
			next = rows.find((candidate) => candidate.dataset.rackNav === 'project');
		} else if (target === document.body && (event.key === 'j' || event.key === 'k')) {
			// Start from where the user is: the scoped service, else its project.
			next =
				rows.findLast((candidate) => candidate.matches('[aria-current]')) ??
				rows.find(
					(candidate) =>
						candidate.dataset.rackNav === 'project' && candidate.dataset.rackKey === selectedProject
				) ??
				rows[0];
		}
		if (!next) return;
		event.preventDefault();
		next.focus({ preventScroll: true });
		next.scrollIntoView({ block: 'nearest' });
	}

	function selectService(project: ProjectGroup, service: ServiceStatus) {
		const identity = serviceIdentity(service);
		// A service reported without a checkout path has no project page, so
		// monitoring is the only place its output can be shown.
		if (!project.path) onToggleMonitor(identity);
		else onSelectService(project.path, identity);
	}

	function toggleGroupCollapse(group: string) {
		if (collapsedGroups.includes(group)) {
			collapsedGroups = collapsedGroups.filter((g) => g !== group);
		} else {
			collapsedGroups = [...collapsedGroups, group];
		}
	}

	function toggleSystemMonitor() {
		onToggleMonitor(DAEMON_MONITOR);
	}

	function projectCountLabel(count: number): string {
		return `${count} project${count === 1 ? '' : 's'}`;
	}

	function projectStateLabel(
		availability: ProjectListEntry['availability'],
		inAttentionSection: boolean
	): string {
		if (!availability) return 'Unknown';
		if (inAttentionSection && availability.state === 'verifying' && availability.last_error) {
			return 'Check failed';
		}
		return availabilityLabel(availability);
	}
</script>

<svelte:window on:keydown={handleKeydown} />

<!-- a11y: Click-to-close has keyboard alternative via Escape key in handleKeydown -->
<!-- svelte-ignore a11y-click-events-have-key-events -->
<!-- svelte-ignore a11y-no-noninteractive-element-interactions -->
<div
	class="rack"
	bind:this={rack}
	on:click={() => {
		closeContextMenu();
	}}
	role="navigation"
	aria-label="Projects"
>
	<div class="rack-header">
		<div class="logo">locald</div>
	</div>

	<label class="project-search"
		><Search size={14} /><input
			aria-label="Find a project"
			placeholder="Find a project…"
			bind:value={query}
		/></label
	>
	<button
		class="all-projects"
		class:current={!selectedProject && monitored.length === 0}
		aria-current={!selectedProject && monitored.length === 0 ? 'page' : undefined}
		data-rack-nav="all-logs"
		on:click={() => onSelectProject(null)}>All project logs</button
	>
	<div class="rack-list">
		{#if $servicesLoading && $projects.length === 0}
			<div class="rack-state">
				<Spinner size={24} />
				<span class="state-title">Loading services...</span>
			</div>
		{:else if $servicesError}
			<div class="rack-state error">
				<CircleAlert size={24} />
				<span class="state-title">Failed to load services</span>
				<span class="state-message">{$servicesError}</span>
				<button class="retry-btn" on:click={() => services.refresh()}>
					<RefreshCw size={14} />
					Retry
				</button>
			</div>
		{:else if $projects.length === 0 && $projectList.length === 0}
			<div class="rack-state empty">
				<Layers size={24} />
				<span class="state-title">No services found</span>
				<span class="state-message">
					Run <code>locald up</code> in a project directory to start services.
				</span>
			</div>
		{:else}
			{#if query.trim() && rackEntries.length === 0}<p class="rack-state">
					No projects match “{query}”.
				</p>{/if}
			{#each rackEntries as rackEntry (rackEntryKey(rackEntry))}
				{#if rackEntry.kind === 'section'}
					{@const sectionCollapsed = !query.trim() && collapsedSections.includes(rackEntry.section)}
					{@const sectionCopy = SECTION_COPY[rackEntry.section]}
					<button
						class="rack-section-header"
						class:attention={rackEntry.section === 'Attention'}
						data-rack-nav="section"
						title={sectionCopy.subtitle}
						aria-expanded={!sectionCollapsed}
						on:click={() => toggleSectionCollapse(rackEntry.section)}
					>
						<div class="section-title-row">
							<span>{sectionCopy.label}</span>
							<span class="section-count" title={projectCountLabel(rackEntry.count)}
								>{rackEntry.count}</span
							>
							{#if sectionCollapsed}<ChevronRight size={12} />{:else}<ChevronDown size={12} />{/if}
						</div>
					</button>
				{:else if rackEntry.kind === 'checkout-group'}
					{@const group = rackEntry}
					{@const inAttention = group.section === 'Attention'}
					{@const allDisabled = group.checkouts.every(
						(c) => c.entry?.availability != null && !c.entry.availability.desired
					)}
					<div class="rack-project-unit rack-checkout-group" role="group" aria-label={group.name}>
						<div
							class="rack-checkout-group-heading"
							class:disabled={allDisabled}
							title={group.name}
						>
							<span class="group-mark" aria-hidden="true"><Folder size={14} /></span>
							<span class="group-name">{group.name}</span>
						</div>
						<div class="checkout-children">
							{#each group.checkouts as project (project.key)}
								{@const inSelectedProject =
									project.path != null && selectedProject === project.path}
								{@const isCollapsed = collapsedGroups.includes(project.key)}
								{@const availability = project.entry?.availability}
								{@const projectIssue = Boolean(
									availability &&
									(['failed', 'degraded', 'missing'].includes(availability.state) ||
										(availability.state === 'verifying' && Boolean(availability.last_error)))
								)}
								{@const showProjectState =
									availability?.state !== 'missing' &&
									availability?.state !== 'ready' &&
									(projectIssue || project.services.length === 0)}
								{@const singleService =
									!isCollapsed && project.entry && project.services.length === 1
										? project.services[0]
										: null}
								{@const displayLabel = project.checkoutLabel ?? project.name}
								<div class="rack-checkout-item" class:is-singleton={Boolean(singleService)}>
									{#if singleService}
										{@const identity = serviceIdentity(singleService)}
										{@const destination = serviceDestination(singleService)}
										{@const published = isPublishedService(singleService)}
										{@const condition = serviceCondition(singleService)}
										{@const mark =
											condition === 'problem' || projectIssue
												? 'problem'
												: published
													? 'app'
													: 'logs'}
										{@const current = inSelectedProject}
										{@const showSingletonServiceState =
											!showProjectState && (published || condition !== 'ready')}
										<!-- svelte-ignore a11y-no-static-element-interactions -->
										<div
											id="service-{identity}"
											class="rack-group-header singleton-row checkout-row"
											data-project-path={project.path}
											data-testid="service-row"
											data-service-key={identity}
											class:disabled={availability != null && !availability.desired}
											class:context={inSelectedProject}
											class:current
											class:published
											on:contextmenu={(e) =>
												project.entry && handleProjectContextMenu(e, project.entry)}
										>
											<button
												class="group-title singleton-title checkout-title"
												type="button"
												data-rack-nav="project"
												data-rack-key={project.path ?? project.key}
												aria-current={current ? 'page' : undefined}
												title={project.path ?? project.name}
												on:click={() => onSelectProject(project.path)}
											>
												<span
													class="service-mark"
													data-mark={mark}
													data-condition={projectIssue ? 'problem' : condition}
													aria-hidden="true"
													>{#if mark === 'problem'}<CircleAlert
															size={14}
														/>{:else if mark === 'app'}<AppWindow size={14} />{:else}<Terminal
															size={14}
														/>{/if}</span
												>
												<span class="group-title-line">
													<span
														class="group-name checkout-child-name"
														data-testid="checkout-label"
														title={project.path ?? undefined}>{displayLabel}</span
													>
													{#if project.entry?.draft}<span
															class="group-state"
															title="Setup stored by locald, not yet saved to locald.toml"
															>Draft</span
														>{/if}
													{#if showProjectState}
														<span class="group-state" class:failed={projectIssue}
															>{projectStateLabel(availability, inAttention)}</span
														>
													{/if}
													<span
														class="service-state"
														class:publication-state={published}
														class:visually-hidden={!showSingletonServiceState}
														>{serviceStatusLabel(singleService)}</span
													>
													{#if availability?.always_on}<span
															class="policy-pin"
															aria-label="{KEEP_AVAILABLE_SUMMARY}: On"
															title="{KEEP_AVAILABLE_SUMMARY}: On"><Pin size={12} /></span
														>{/if}
												</span>
											</button>
											<ServiceDestination
												{identity}
												serviceName={singleService.name}
												{destination}
												compact={true}
												service={singleService}
											/>
										</div>
									{:else}
										<!-- svelte-ignore a11y-no-static-element-interactions -->
										<div
											class="rack-group-header checkout-row"
											class:attention-row={inAttention}
											data-project-path={project.path}
											class:disabled={availability != null && !availability.desired}
											class:context={inSelectedProject}
											on:contextmenu={(e) =>
												project.entry && handleProjectContextMenu(e, project.entry)}
										>
											<button
												class="group-title checkout-title"
												type="button"
												data-rack-nav="project"
												data-rack-key={project.path ?? project.key}
												aria-current={inSelectedProject && selectedService === null
													? 'page'
													: undefined}
												aria-expanded={project.entry ? undefined : !isCollapsed}
												title={project.path ?? project.name}
												on:click={() =>
													project.entry
														? onSelectProject(project.path)
														: toggleGroupCollapse(project.key)}
											>
												{#if inAttention || projectIssue}
													<span
														class="service-mark"
														data-mark="problem"
														data-condition="problem"
														aria-hidden="true"
													>
														<CircleAlert size={14} />
													</span>
												{/if}
												<span class="group-title-line">
													<span
														class="group-name checkout-child-name"
														data-testid="checkout-label"
														title={project.path ?? undefined}>{displayLabel}</span
													>
													{#if project.entry?.draft}<span
															class="group-state"
															title="Setup stored by locald, not yet saved to locald.toml"
															>Draft</span
														>{/if}
													{#if showProjectState}
														<span class="group-state" class:failed={projectIssue}
															>{projectStateLabel(availability, inAttention)}</span
														>
													{/if}
													{#if availability?.always_on}<span
															class="policy-pin"
															aria-label="{KEEP_AVAILABLE_SUMMARY}: On"
															title="{KEEP_AVAILABLE_SUMMARY}: On"><Pin size={12} /></span
														>{/if}
												</span>
											</button>
										</div>

										{#if !isCollapsed && project.services.length > 0}
											<div
												class="project-services nested-services"
												role="group"
												aria-label="Services for {project.name} · {displayLabel}"
											>
												{#each project.services as service (serviceIdentity(service))}
													{@const identity = serviceIdentity(service)}
													{@const displayName = serviceDisplayName(service, project.name)}
													{@const destination = serviceDestination(service)}
													{@const published = isPublishedService(service)}
													{@const condition = serviceCondition(service)}
													{@const mark =
														condition === 'problem' ? 'problem' : published ? 'app' : 'logs'}
													{@const current =
														project.path != null &&
														selectedProject === project.path &&
														selectedService === identity}

													<div
														id="service-{identity}"
														class="rack-item"
														data-testid="service-row"
														data-service-key={identity}
														class:current
														class:published
													>
														<button
															type="button"
															class="item-content service-select"
															data-rack-nav="service"
															data-rack-key={identity}
															aria-current={current ? 'true' : undefined}
															title={published
																? 'App-managed service'
																: project.path
																	? `Show logs for ${displayName}`
																	: `Monitor ${service.name}`}
															disabled={!project.path && published}
															on:click={() => selectService(project, service)}
														>
															<span class="service-name"
																><span
																	class="service-mark"
																	data-mark={mark}
																	data-condition={condition}
																	aria-hidden="true"
																	>{#if mark === 'problem'}<CircleAlert
																			size={14}
																		/>{:else if mark === 'app'}<AppWindow
																			size={14}
																		/>{:else}<Terminal size={14} />{/if}</span
																><span class="service-label" title={service.name}
																	>{displayName}</span
																></span
															>
															<span
																class="service-state"
																class:publication-state={published}
																class:visually-hidden={!published && condition === 'ready'}
																>{serviceStatusLabel(service)}</span
															>
														</button>
														<ServiceDestination
															{identity}
															serviceName={service.name}
															{destination}
															compact={true}
															{service}
														/>
													</div>
												{/each}
											</div>
										{/if}
									{/if}
								</div>
							{/each}
						</div>
					</div>
				{:else}
					{@const project = rackEntry}
					{@const section = currentSection(project)}
					{@const inAttention = section === 'Attention'}
					{@const inSelectedProject = project.path != null && selectedProject === project.path}
					{@const isCollapsed = collapsedGroups.includes(project.key)}
					{@const availability = project.entry?.availability}
					{@const projectIssue = Boolean(
						availability &&
						(['failed', 'degraded', 'missing'].includes(availability.state) ||
							(availability.state === 'verifying' && Boolean(availability.last_error)))
					)}
					{@const showProjectState =
						availability?.state !== 'missing' &&
						availability?.state !== 'ready' &&
						(projectIssue || project.services.length === 0)}
					{@const singleService =
						!isCollapsed && project.entry && project.services.length === 1
							? project.services[0]
							: null}
					<div class="rack-project-unit" class:is-singleton={Boolean(singleService)}>
						{#if singleService}
							{@const identity = serviceIdentity(singleService)}
							{@const destination = serviceDestination(singleService)}
							{@const published = isPublishedService(singleService)}
							{@const condition = serviceCondition(singleService)}
							{@const mark =
								condition === 'problem' || projectIssue ? 'problem' : published ? 'app' : 'logs'}
							{@const current = inSelectedProject}
							{@const showSingletonServiceState =
								!showProjectState && (published || condition !== 'ready')}
							<!-- svelte-ignore a11y-no-static-element-interactions -->
							<div
								id="service-{identity}"
								class="rack-group-header singleton-row"
								data-project-path={project.path}
								data-testid="service-row"
								data-service-key={identity}
								class:disabled={availability != null && !availability.desired}
								class:context={inSelectedProject}
								class:current
								class:published
								on:contextmenu={(e) => project.entry && handleProjectContextMenu(e, project.entry)}
							>
								<button
									class="group-title singleton-title"
									type="button"
									data-rack-nav="project"
									data-rack-key={project.path ?? project.key}
									aria-current={current ? 'page' : undefined}
									title={project.path ?? project.name}
									on:click={() => onSelectProject(project.path)}
								>
									<span
										class="service-mark"
										data-mark={mark}
										data-condition={projectIssue ? 'problem' : condition}
										aria-hidden="true"
										>{#if mark === 'problem'}<CircleAlert
												size={14}
											/>{:else if mark === 'app'}<AppWindow size={14} />{:else}<Terminal
												size={14}
											/>{/if}</span
									>
									<span class="group-title-line">
										<span class="group-name">{project.name}</span>
										{#if project.checkoutLabel}
											<span
												class="checkout-label"
												data-testid="checkout-label"
												title={project.path ?? undefined}
											>
												/ {project.checkoutLabel}
											</span>
										{/if}
										{#if project.entry?.draft}<span
												class="group-state"
												title="Setup stored by locald, not yet saved to locald.toml">Draft</span
											>{/if}
										{#if showProjectState}
											<span class="group-state" class:failed={projectIssue}
												>{projectStateLabel(availability, inAttention)}</span
											>
										{/if}
										<span
											class="service-state"
											class:publication-state={published}
											class:visually-hidden={!showSingletonServiceState}
											>{serviceStatusLabel(singleService)}</span
										>
										{#if availability?.always_on}<span
												class="policy-pin"
												aria-label="{KEEP_AVAILABLE_SUMMARY}: On"
												title="{KEEP_AVAILABLE_SUMMARY}: On"><Pin size={12} /></span
											>{/if}
									</span>
								</button>
								<ServiceDestination
									{identity}
									serviceName={singleService.name}
									{destination}
									compact={true}
									service={singleService}
								/>
							</div>
						{:else}
							<!-- svelte-ignore a11y-no-static-element-interactions -->
							<div
								class="rack-group-header"
								class:attention-row={inAttention}
								data-project-path={project.path}
								class:disabled={availability != null && !availability.desired}
								class:context={inSelectedProject}
								on:contextmenu={(e) => project.entry && handleProjectContextMenu(e, project.entry)}
							>
								<button
									class="group-title"
									type="button"
									data-rack-nav="project"
									data-rack-key={project.path ?? project.key}
									aria-current={inSelectedProject && selectedService === null ? 'page' : undefined}
									aria-expanded={project.entry ? undefined : !isCollapsed}
									title={project.path ?? project.name}
									on:click={() =>
										project.entry
											? onSelectProject(project.path)
											: toggleGroupCollapse(project.key)}
								>
									{#if inAttention || projectIssue}
										<span
											class="service-mark"
											data-mark="problem"
											data-condition="problem"
											aria-hidden="true"
										>
											<CircleAlert size={14} />
										</span>
									{/if}
									<span class="group-title-line">
										<span class="group-name">{project.name}</span>
										{#if project.checkoutLabel}
											<span
												class="checkout-label"
												data-testid="checkout-label"
												title={project.path ?? undefined}
											>
												/ {project.checkoutLabel}
											</span>
										{/if}
										{#if project.entry?.draft}<span
												class="group-state"
												title="Setup stored by locald, not yet saved to locald.toml">Draft</span
											>{/if}
										{#if showProjectState}
											<span class="group-state" class:failed={projectIssue}
												>{projectStateLabel(availability, inAttention)}</span
											>
										{/if}
										{#if availability?.always_on}<span
												class="policy-pin"
												aria-label="{KEEP_AVAILABLE_SUMMARY}: On"
												title="{KEEP_AVAILABLE_SUMMARY}: On"><Pin size={12} /></span
											>{/if}
									</span>
								</button>
							</div>

							{#if !isCollapsed && project.services.length > 0}
								<div
									class="project-services"
									role="group"
									aria-label="Services for {project.name}{project.checkoutLabel
										? ` · ${project.checkoutLabel}`
										: ''}"
								>
									{#each project.services as service (serviceIdentity(service))}
										{@const identity = serviceIdentity(service)}
										{@const displayName = serviceDisplayName(service, project.name)}
										{@const destination = serviceDestination(service)}
										{@const published = isPublishedService(service)}
										{@const condition = serviceCondition(service)}
										{@const mark = condition === 'problem' ? 'problem' : published ? 'app' : 'logs'}
										{@const current =
											project.path != null &&
											selectedProject === project.path &&
											selectedService === identity}

										<div
											id="service-{identity}"
											class="rack-item"
											data-testid="service-row"
											data-service-key={identity}
											class:current
											class:published
										>
											<button
												type="button"
												class="item-content service-select"
												data-rack-nav="service"
												data-rack-key={identity}
												aria-current={current ? 'true' : undefined}
												title={published
													? 'App-managed service'
													: project.path
														? `Show logs for ${displayName}`
														: `Monitor ${service.name}`}
												disabled={!project.path && published}
												on:click={() => selectService(project, service)}
											>
												<span class="service-name"
													><span
														class="service-mark"
														data-mark={mark}
														data-condition={condition}
														aria-hidden="true"
														>{#if mark === 'problem'}<CircleAlert
																size={14}
															/>{:else if mark === 'app'}<AppWindow size={14} />{:else}<Terminal
																size={14}
															/>{/if}</span
													><span class="service-label" title={service.name}>{displayName}</span
													></span
												>
												<span
													class="service-state"
													class:publication-state={published}
													class:visually-hidden={!published && condition === 'ready'}
													>{serviceStatusLabel(service)}</span
												>
											</button>
											<ServiceDestination
												{identity}
												serviceName={service.name}
												{destination}
												compact={true}
												{service}
											/>
										</div>
									{/each}
								</div>
							{/if}
						{/if}
					</div>
				{/if}
			{/each}
		{/if}
	</div>

	<button
		class="rack-footer"
		class:active={monitored.includes(DAEMON_MONITOR)}
		data-daemon-toggle
		title="Monitor the locald daemon"
		on:click={toggleSystemMonitor}
		aria-pressed={monitored.includes(DAEMON_MONITOR)}
	>
		<div class="status-summary">
			<Activity size={16} />
			<span
				>{$connection.state === 'connected'
					? 'Connected to locald'
					: $connection.state === 'connecting'
						? 'Connecting to locald…'
						: 'Connection lost'}</span
			>
		</div>
	</button>

	{#if contextMenu}
		<!-- svelte-ignore a11y-no-static-element-interactions -->
		<!-- svelte-ignore a11y-click-events-have-key-events -->
		<div
			class="rack-context-menu"
			style="top: {contextMenu.y}px; left: {contextMenu.x}px;"
			on:click|stopPropagation
		>
			<button on:click={handleRemoveProject}>Remove project</button>
		</div>
	{/if}
</div>

<style>
	.rack {
		--rail: 20px;
		background: #111113;
		border-right: 1px solid #29292d;
		display: flex;
		flex-direction: column;
		height: 100%;
		min-height: 0;
	}
	.rack-header {
		padding: 24px var(--rail) 20px;
	}
	.logo {
		color: #ededf0;
		font-size: 1.25rem;
		font-weight: 650;
		letter-spacing: -0.6px;
		line-height: 1.2;
	}
	.project-search {
		margin: 0 12px 8px;
		display: flex;
		align-items: center;
		gap: 8px;
		min-height: 36px;
		padding: 0 8px;
		color: #8e8e99;
		border: 1px solid #303035;
		border-radius: 6px;
		background: #18181b;
	}
	.project-search input {
		min-width: 0;
		width: 100%;
		border: 0;
		outline: none;
		color: #e4e4e7;
		background: none;
		font: inherit;
		font-size: 0.75rem;
	}
	.project-search:focus-within {
		outline: 2px solid #a5adff;
		outline-offset: 2px;
	}
	.all-projects {
		margin: 0 12px 4px;
		padding: 0 8px;
		min-height: 32px;
		text-align: left;
		border: 0;
		border-radius: 5px;
		color: #a1a1aa;
		background: none;
		font: inherit;
		font-size: 0.75rem;
		cursor: pointer;
	}
	.all-projects:hover,
	.all-projects.current {
		color: #ededf0;
	}
	.all-projects.current {
		font-weight: 550;
	}
	/* One square-ended rule moves along the same gutter. The project remains
	   context when a service owns the selection; focus uses its own outline. */
	:is(.all-projects, .group-title, .service-select) {
		position: relative;
	}
	:is(.all-projects, .group-title, .service-select)[aria-current]::before {
		content: '';
		position: absolute;
		left: var(--selection-offset);
		top: 50%;
		transform: translateY(-50%);
		width: 2px;
		height: 16px;
		background: #c8c8d3;
		pointer-events: none;
	}
	.all-projects {
		--selection-offset: 0px;
	}
	.group-title {
		--selection-offset: -8px;
	}
	.group-title.checkout-title {
		--selection-offset: -24px;
	}
	.service-select {
		--selection-offset: -20px;
	}
	.nested-services .service-select {
		--selection-offset: -36px;
	}
	.rack-list {
		--row-min-block: 24px;
		flex: 1;
		overflow-y: auto;
		overflow-x: hidden;
		min-height: 0;
		padding: 0 12px 24px;
	}
	@media (pointer: coarse) {
		.rack-list {
			--row-min-block: 44px;
		}
	}
	.rack-section-header {
		display: block;
		width: 100%;
		min-block-size: calc(var(--row-min-block) + 6px);
		margin-top: 0.75rem;
		padding: 0.5rem 8px 0.125rem;
		border: 0;
		border-top: 1px solid rgba(255, 255, 255, 0.07);
		border-radius: 0;
		background: none;
		color: #82828f;
		text-align: left;
		cursor: pointer;
	}
	.rack-section-header:hover {
		color: #b4b4bf;
	}
	.rack-section-header.attention {
		color: #e9a79e;
	}
	.rack-section-header.attention .section-count {
		color: #e9a79e;
		opacity: 0.85;
	}
	.rack-section-header:first-child {
		margin-top: 0;
		padding-top: 0;
		min-block-size: var(--row-min-block);
		border-top: 0;
	}
	/* Closed sections are neighbouring rows, not empty blocks. */
	.rack-section-header + .rack-section-header {
		margin-top: 0.25rem;
	}
	.section-title-row {
		display: flex;
		width: 100%;
		align-items: center;
		gap: 6px;
		font-size: 0.65625rem;
		font-weight: 600;
		letter-spacing: 0.06em;
		text-transform: uppercase;
		line-height: 1.4;
	}
	.section-count {
		margin-left: auto;
		font-variant-numeric: tabular-nums;
		font-size: 0.65625rem;
		font-weight: 500;
		letter-spacing: 0;
		color: #777782;
	}
	/* Dense interactive chrome (strict 2-edge full-bleed alignment):
	   - Optical air ratio at 13px/24px exceeds 1.2, so rows pack at 0px gap.
	   - Single-service projects collapse onto one line keeping the `>_` service
	     mark on the left; multi-service projects expand with a guide rail and
	     get a subtle 4px exit break around their expanded subtree. */
	.rack-project-unit {
		display: flex;
		flex-direction: column;
		row-gap: 0;
		margin-top: 0;
	}
	.rack-project-unit:has(> .project-services),
	.rack-project-unit.rack-checkout-group {
		margin-block: 4px;
	}
	.rack-section-header + .rack-project-unit:has(> .project-services),
	.rack-section-header + .rack-project-unit.rack-checkout-group {
		margin-top: 0;
	}
	.rack-checkout-group-heading {
		display: flex;
		align-items: center;
		gap: 8px;
		min-block-size: var(--row-min-block);
		min-inline-size: 0;
		padding-inline: 8px;
		color: #d4d4da;
		font-size: 0.78125rem;
		font-weight: 500;
		line-height: 1.3;
	}
	.rack-checkout-group-heading.disabled {
		color: #a1a1aa;
	}
	.group-mark {
		display: flex;
		flex-shrink: 0;
		color: #7c7c88;
	}
	.checkout-children {
		position: relative;
		display: flex;
		flex-direction: column;
		row-gap: 0;
		min-inline-size: 0;
	}
	/* Paint the vertical guide rail directly beneath the 14px heading icon (8px + 7px = 15px)
	   when 2+ checkouts share the project heading. */
	.checkout-children:has(> .rack-checkout-item:nth-child(2))::before {
		content: '';
		position: absolute;
		inset-block: 3px;
		inset-inline-start: 15px;
		inline-size: 1px;
		background: rgba(255, 255, 255, 0.12);
		pointer-events: none;
	}
	.rack-checkout-item {
		display: flex;
		flex-direction: column;
		min-inline-size: 0;
	}
	.checkout-child-name {
		font-size: 0.75rem;
		font-weight: 400;
		color: #c2c2cc;
	}
	.rack-group-header.checkout-row:hover .checkout-child-name,
	.rack-group-header.checkout-row.current .checkout-child-name,
	.rack-group-header.checkout-row .group-title[aria-current] .checkout-child-name {
		color: #fafafa;
	}
	.rack-group-header.checkout-row .group-title[aria-current] .checkout-child-name {
		font-weight: 500;
	}
	.project-services.nested-services .rack-item {
		padding-inline: 36px 8px;
	}
	.project-services.nested-services:has(> .rack-item:nth-child(2))::before {
		inset-inline-start: 27px;
	}
	.rack-group-header {
		display: grid;
		grid-template-columns: minmax(0, 1fr) auto;
		align-items: center;
		column-gap: 6px;
		min-block-size: calc(var(--row-min-block) + 2px);
		min-inline-size: 0;
		padding-inline: 8px;
		border: 1px solid transparent;
		border-radius: 5px;
		background-clip: padding-box;
	}
	.rack-group-header.singleton-row {
		padding-inline: 8px 6px;
	}
	/* Must follow .singleton-row so grouped 1-service checkouts keep their tree indent. */
	.rack-group-header.checkout-row {
		padding-inline: 24px 6px;
	}
	/* Hovering or selecting changes type and the gutter mark, never a row box.
	   Focus is temporary and separate from the gutter's persistent selection. */
	.rack-group-header:has(.group-title:focus-visible) {
		outline: 2px solid #a5adff;
		outline-offset: -2px;
	}
	.group-title:focus-visible {
		outline: none;
	}
	.service-select:focus-visible {
		outline: 2px solid #a5adff;
		outline-offset: 2px;
	}
	.group-title {
		display: flex;
		align-items: center;
		gap: 8px;
		width: 100%;
		min-block-size: var(--row-min-block);
		min-width: 0;
		padding: 1px 0;
		border: 0;
		background: none;
		color: #d4d4da;
		font: inherit;
		font-size: 0.78125rem;
		font-weight: 500;
		line-height: 1.3;
		text-align: left;
		cursor: pointer;
	}
	.group-title.singleton-title {
		font-weight: 400;
	}
	.group-title-line {
		display: flex;
		align-items: baseline;
		gap: 6px;
		min-width: 0;
		width: 100%;
	}
	.group-name {
		flex: 0 1 auto;
		min-width: 0;
		overflow: hidden;
		text-overflow: ellipsis;
		white-space: nowrap;
	}
	.rack-group-header.disabled .group-title {
		color: #a1a1aa;
	}
	.rack-group-header.context .group-title {
		color: #e4e4e7;
	}
	.rack-group-header .group-title:hover,
	.rack-group-header .group-title[aria-current] {
		color: #fafafa;
	}
	.group-title[aria-current] {
		font-weight: 500;
	}
	.group-state {
		margin-left: auto;
		flex-shrink: 0;
		font-size: 0.6875rem;
		font-weight: 400;
		color: #90909c;
	}
	.group-state.failed {
		color: #9e8a88;
	}
	.policy-pin {
		margin-left: auto;
		display: flex;
		flex-shrink: 0;
		align-items: center;
		justify-content: center;
		width: 16px;
		color: #757580;
	}
	.group-title-line .service-state:not(.visually-hidden) {
		margin-left: auto;
		flex-shrink: 0;
	}
	.group-state + .policy-pin,
	.group-title-line .service-state:not(.visually-hidden) + .policy-pin {
		margin-left: 0;
	}
	.checkout-label {
		flex: 0 1 auto;
		min-width: 0;
		overflow: hidden;
		text-overflow: ellipsis;
		white-space: nowrap;
		color: #7e7e8a;
		font: 400 0.65625rem/1.3 var(--font-mono, monospace);
	}
	.project-services {
		position: relative;
		display: flex;
		flex-direction: column;
		row-gap: 0;
		min-inline-size: 0;
	}
	/* Gate the guide rail strictly on multi-service branches (k >= 2) and paint
	   it inside the reserved indent so labels stay on the exact same 20px edge. */
	.project-services:has(> .rack-item:nth-child(2))::before {
		content: '';
		position: absolute;
		inset-block: 3px;
		inset-inline-start: 11px;
		inline-size: 1px;
		background: rgba(255, 255, 255, 0.12);
		pointer-events: none;
	}
	.rack-item {
		display: grid;
		grid-template-columns: minmax(0, 1fr) auto;
		align-items: center;
		column-gap: 6px;
		min-block-size: calc(var(--row-min-block) + 2px);
		min-inline-size: 0;
		padding-inline: 20px 8px;
		border: 1px solid transparent;
		border-radius: 5px;
		background-clip: padding-box;
	}
	.item-content {
		display: grid;
		grid-template-columns: minmax(0, 1fr) auto;
		align-items: center;
		gap: 8px;
		min-block-size: var(--row-min-block);
		min-width: 0;
		width: 100%;
	}
	.service-select {
		border: 0;
		padding: 0;
		border-radius: 3px;
		background: none;
		color: inherit;
		font: inherit;
		text-align: left;
		cursor: pointer;
	}
	/* One mark, then the name. Every row keeps the mark's column, so names
	   align whatever the mark shows. */
	.service-name {
		display: grid;
		grid-template-columns: 14px minmax(0, 1fr);
		align-items: center;
		column-gap: 8px;
		color: #aaaab5;
		font-size: 0.75rem;
		font-weight: 400;
		line-height: 1.5;
		overflow-wrap: anywhere;
	}
	/* The mark's shape says what the row is: locald's logs for the service, an
	   app-managed service that keeps its own, or a problem the service reports.
	   Its color is the service's condition, which selection and hover leave alone. */
	.service-mark {
		display: flex;
		color: #85858f;
	}
	.service-mark[data-condition='ready'] {
		color: #7dcba3;
	}
	.service-mark[data-condition='starting'] {
		color: #d9bb76;
	}
	.service-mark[data-condition='problem'] {
		color: #e9a79e;
	}
	.service-select:not(:disabled):hover .service-name {
		color: #e4e4e7;
	}
	.rack-item.current .service-name {
		color: #f4f4f5;
		font-weight: 550;
	}
	.service-select:disabled {
		cursor: default;
	}
	.service-state {
		font-size: 0.6875rem;
		line-height: 1.45;
		font-weight: 400;
		color: #93939e;
		text-align: right;
		max-width: 100px;
	}
	.service-state.visually-hidden {
		position: absolute;
		width: 1px;
		height: 1px;
		overflow: hidden;
		clip-path: inset(50%);
	}
	.rack-footer {
		background: none;
		border: 0;
		border-top: 1px solid #29292d;
		padding: 0 var(--rail);
		min-height: 48px;
		color: #9696a2;
		font: inherit;
		font-size: 0.6875rem;
		cursor: pointer;
		text-align: left;
	}
	.rack-footer.active {
		background: #232329;
	}
	.status-summary {
		display: flex;
		gap: 8px;
		align-items: center;
	}
	.rack-state {
		display: flex;
		flex-direction: column;
		align-items: center;
		gap: 8px;
		padding: 24px 8px;
		color: #a1a1aa;
		text-align: center;
	}
	.state-title {
		font-weight: 600;
	}
	.state-message {
		font-size: 0.75rem;
	}
	.retry-btn {
		display: flex;
		gap: 6px;
		background: #27272a;
		color: #e4e4e7;
		border: 1px solid #3f3f46;
		padding: 6px 10px;
		border-radius: 6px;
		cursor: pointer;
	}
	.rack-context-menu {
		position: fixed;
		z-index: 200;
		background: #18181b;
		border: 1px solid #3f3f46;
		border-radius: 6px;
		padding: 4px;
	}
	.rack-context-menu button {
		background: none;
		border: 0;
		padding: 8px;
		color: #ef9999;
		cursor: pointer;
	}
	button:focus-visible {
		outline: 2px solid #a5adff;
		outline-offset: 2px;
	}
	@media (max-width: 640px) {
		.rack {
			max-height: 50vh;
			border-right: 0;
			border-bottom: 1px solid #29292d;
		}
	}
</style>
