<script lang="ts">
	import { tick } from 'svelte';
	import { logs, MAX_LOGS } from '$lib/stores/logs';
	import { connection } from '$lib/stores/connection';
	import { serviceIdentity, logIdentity, type LogEntry } from '$lib/types';
	import { EXPAND_LOGS_ID } from '$lib/dashboard-navigation';
	import {
		logSourceLabel,
		readableLogBlocks,
		selectProjectLogs,
		logTime,
		logTimeSpan,
		recordLines,
		type LogLineFragment,
		type ManagedLogSource
	} from '$lib/project-logs';
	import LogLine from './LogLine.svelte';
	import LogOptions from './LogOptions.svelte';
	import { ChevronRight, Maximize2 } from 'lucide-svelte';

	let {
		source,
		projectName,
		onShowAll = () => {},
		onExpand = () => {}
	}: {
		/** The sidebar's choice for this checkout. This section shows it and does not change it. */
		source: ManagedLogSource;
		projectName: string;
		onShowAll?: () => void;
		/** Opens monitoring on exactly the services shown here. */
		onExpand?: (identities: string[]) => void;
	} = $props();
	let original = $state(false);
	let following = $state(true);
	let viewport: HTMLDivElement;
	let identities = $derived(source.services.map(serviceIdentity));
	let history = $derived(selectProjectLogs($logs, identities));
	let count = $derived(history.recent.length + history.live.length);
	let multi = $derived(identities.length > 1);
	let sourceWidth = $derived(
		Math.min(
			24,
			Math.max(
				8,
				...[...history.recent, ...history.live].map(
					(entry) => (entry.service_name ?? entry.service).length
				)
			)
		)
	);
	let sections = $derived([
		{ name: 'Recent history', entries: history.recent, blocks: readableLogBlocks(history.recent) },
		{ name: 'Live', entries: history.live, blocks: readableLogBlocks(history.live) }
	]);

	let atLimit = $derived(
		identities.some((identity) => {
			const captured = $logs[identity];
			return captured && captured.recent.length + captured.live.length >= MAX_LOGS;
		})
	);
	function blankSource(lines: LogLineFragment[]): LogEntry | undefined {
		return lines.every((line) => logIdentity(line.entry) === logIdentity(lines[0].entry))
			? lines[0].entry
			: undefined;
	}
	function keepTextSelection(event: MouseEvent) {
		const selection = window.getSelection();
		if (
			event.detail > 0 &&
			selection &&
			!selection.isCollapsed &&
			selection.anchorNode &&
			(event.currentTarget as HTMLElement).contains(selection.anchorNode)
		)
			event.preventDefault();
	}
	$effect(() => {
		// Follow appended output only while the reader remains at the bottom.
		void history;
		if (following)
			void tick().then(() => {
				if (viewport) viewport.scrollTop = viewport.scrollHeight;
			});
	});
	function download() {
		const url = URL.createObjectURL(
			new Blob([JSON.stringify(history, null, 2)], { type: 'application/json' })
		);
		const link = document.createElement('a');
		link.href = url;
		link.download = `${projectName}-logs.json`;
		link.click();
		URL.revokeObjectURL(url);
	}
</script>

<section
	class="project-logs"
	aria-label="Logs for {projectName}"
	style:--source-width="{sourceWidth}ch"
>
	<div class="log-toolbar">
		<h3>
			Logs
			<span class="log-scope" class:unavailable={source.kind === 'unavailable'}
				><span class="scope-separator" aria-hidden="true">·</span>
				{logSourceLabel(source, projectName)}</span
			>
		</h3>
		{#if source.narrowed}<button onclick={onShowAll}>Show all services</button>{/if}
		<div class="log-actions">
			<button
				id={EXPAND_LOGS_ID}
				class="expand"
				aria-label="Expand logs"
				title="Open these logs in monitoring"
				disabled={identities.length === 0}
				onclick={() => onExpand(identities)}
				><Maximize2 size={13} aria-hidden="true" />Expand</button
			>
			<LogOptions bind:raw={original} {count} onDownload={download} />
		</div>
	</div>
	<div
		class="log-content"
		bind:this={viewport}
		onscroll={() => {
			following = viewport.scrollHeight - viewport.scrollTop - viewport.clientHeight < 40;
		}}
	>
		{#if count === 0}
			<div class="empty-logs">
				{source.kind === 'unavailable'
					? 'The selected service is not currently reported.'
					: $connection.state === 'connected'
						? 'No captured output.'
						: 'Waiting for a connection to locald…'}
			</div>
		{:else}
			{#if atLimit}<div class="log-limit">Showing the latest 1,000 records per service.</div>{/if}
			{#each sections.filter((section) => section.entries.length > 0) as section (section.name)}
				<div class="history-boundary">{section.name}</div>
				{#if original}
					{#each section.entries as entry (entry)}
						<div class="log-line" class:multi>
							{#if multi}<span class="log-source" title={entry.service}
									>{entry.service_name ?? entry.service}</span
								>{/if}
							<pre class="log-text">{entry.message}</pre>
						</div>
					{/each}
				{:else}
					{#each section.blocks as block (block.key)}
						{#if block.kind === 'line'}
							<div
								class="log-line"
								class:multi
								title={new Date(block.entry.timestamp * 1000).toLocaleString()}
							>
								{#if multi}<span class="log-source" title={block.entry.service}
										>{block.entry.service_name ?? block.entry.service}</span
									>{/if}
								<span class="log-text"><LogLine message={block.text || ' '} /></span>
							</div>
						{:else if block.kind === 'blank'}
							{@const source = blankSource(block.lines)}
							<details class="log-fold blank-fold">
								<summary class:multi
									><ChevronRight size={12} aria-hidden="true" />
									{#if multi}<span class="log-source"
											>{source?.service_name ?? source?.service ?? ''}</span
										>{/if}
									<span class="log-text blank-label">{block.lines.length} blank lines</span>
								</summary>
								<div class="fold-body">
									{#each block.lines as line (line.key)}
										<div class="log-line" class:multi>
											{#if multi}<span class="log-source" title={line.entry.service}
													>{line.entry.service_name ?? line.entry.service}</span
												>{/if}
											<span class="log-text"><LogLine message={line.text || ' '} /></span>
										</div>
									{/each}
								</div>
							</details>
						{:else}
							{@const first = block.entries[0]}
							{@const last = block.entries[block.entries.length - 1]}
							<details class="log-fold repeat-fold">
								<summary class:multi onclick={keepTextSelection}
									><ChevronRight size={12} aria-hidden="true" />
									{#if multi}<span class="log-source" title={first.service}
											>{first.service_name ?? first.service}</span
										>{/if}
									<span class="log-text repeat-content">
										<span class="fold-message"
											><LogLine message={block.lines.map((line) => line.text).join('\n')} /></span
										>
										<span class="repeat-meta"
											><span class="repeat-count"
												><span aria-hidden="true">×{block.entries.length}</span><span
													class="visually-hidden">repeated {block.entries.length} times</span
												></span
											>
											<span
												class="repeat-time"
												title="{new Date(first.timestamp * 1000).toLocaleString()} – {new Date(
													last.timestamp * 1000
												).toLocaleString()}">{logTimeSpan(first.timestamp, last.timestamp)}</span
											></span
										>
									</span>
								</summary>
								<div class="fold-body">
									{#each block.entries as entry (entry)}
										<div
											class="log-line"
											class:multi
											title={new Date(entry.timestamp * 1000).toLocaleString()}
										>
											{#if multi}<span class="log-source" title={entry.service}
													>{entry.service_name ?? entry.service}</span
												>{/if}
											<span class="log-text repeat-content"
												><span class="fold-message"
													><LogLine
														message={recordLines(entry)
															.map((line) => line.text)
															.join('\n')}
													/></span
												><span class="log-time">{logTime(entry.timestamp)}</span></span
											>
										</div>
									{/each}
								</div>
							</details>
						{/if}
					{/each}
				{/if}
			{/each}
		{/if}
	</div>
	{#if !following}<button
			class="follow"
			onclick={() => {
				following = true;
			}}>Jump to latest</button
		>{/if}
</section>

<style>
	.project-logs {
		display: flex;
		flex-direction: column;
		flex: 1;
		min-height: 200px;
		min-width: 0;
		position: relative;
	}
	.log-toolbar {
		display: flex;
		align-items: center;
		flex-wrap: wrap;
		gap: 12px;
		padding: 0 0 10px;
		border-bottom: 1px solid #292930;
	}
	h3 {
		margin: 0;
		min-width: 0;
		font-size: 0.8125rem;
		font-weight: 600;
		color: #e4e4e7;
		overflow-wrap: anywhere;
	}
	.log-scope {
		color: #c8c8d3;
		font-weight: 500;
	}
	.log-scope.unavailable {
		color: #d9bb76;
	}
	.scope-separator {
		margin: 0 2px;
		color: #6f6f7c;
	}
	.log-actions {
		display: flex;
		align-items: center;
		gap: 8px;
		margin-left: auto;
	}
	.expand {
		display: inline-flex;
		align-items: center;
		gap: 6px;
	}
	.expand:disabled {
		opacity: 0.5;
		cursor: default;
	}
	button {
		color: #c8c8d3;
		background: #1b1b22;
		border: 1px solid #3a3a45;
		border-radius: 5px;
		padding: 5px 8px;
		font: inherit;
		font-size: 0.75rem;
	}
	button {
		cursor: pointer;
	}
	:is(button, summary):focus-visible {
		outline: 2px solid #a5adff;
		outline-offset: 2px;
	}
	.log-content {
		flex: 1;
		overflow: auto;
		min-height: 0;
		padding: 4px 3px 20px;
		scroll-padding-block: 8px;
		font: 12px/1.65 var(--font-mono, monospace);
		font-variant-numeric: tabular-nums;
	}
	.history-boundary {
		display: flex;
		align-items: center;
		gap: 12px;
		margin: 12px 0;
		color: #8f8f9e;
		font-size: 0.6875rem;
	}
	.history-boundary::after {
		content: '';
		flex: 1;
		height: 1px;
		background: #292930;
	}
	.log-line,
	summary {
		display: grid;
		grid-template-columns: 16px minmax(0, 1fr);
		column-gap: 4px;
		align-items: baseline;
		min-height: 1.65em;
		font: inherit;
	}
	.multi {
		grid-template-columns: 16px var(--source-width) minmax(0, 1fr);
		column-gap: 12px;
	}
	.log-text {
		grid-column: 2;
		min-width: 0;
		white-space: pre-wrap;
		overflow-wrap: anywhere;
	}
	.multi .log-text {
		grid-column: 3;
	}
	.log-source {
		grid-column: 2;
		min-width: 0;
		color: #9999a9;
		font-size: 0.6875rem;
		white-space: nowrap;
		overflow: hidden;
		text-overflow: ellipsis;
	}
	pre {
		margin: 0;
		font: inherit;
	}
	.log-fold {
		margin: 3px 0;
	}
	summary {
		min-height: 28px;
		box-sizing: border-box;
		padding: 4px 0;
		border-radius: 4px;
		list-style: none;
		cursor: pointer;
	}
	summary::-webkit-details-marker {
		display: none;
	}
	summary :global(svg) {
		grid-column: 1;
		align-self: start;
		margin-top: 4px;
		color: #8b8b9b;
		transition: transform 0.12s ease;
	}
	.log-fold[open] > summary :global(svg) {
		transform: rotate(90deg);
	}
	summary:hover {
		background: #1b1b23;
	}
	.log-fold[open] > summary {
		background: #17171e;
	}
	.blank-label {
		display: flex;
		align-items: center;
		gap: 12px;
		color: #9999aa;
	}
	.blank-label::after {
		content: '';
		height: 1px;
		background: #25252f;
		flex: 1;
	}
	.fold-body {
		position: relative;
		padding: 4px 0 8px;
	}
	.fold-body::before {
		position: absolute;
		content: '';
		left: 6px;
		top: 2px;
		bottom: 6px;
		width: 1px;
		background: #34343f;
	}
	.repeat-content {
		display: flex;
		flex-wrap: wrap;
		align-items: baseline;
		gap: 4px 14px;
	}
	.fold-message {
		flex: 1 1 270px;
		min-width: 0;
	}
	.repeat-meta {
		display: inline-flex;
		align-items: baseline;
		gap: 8px;
		margin-left: auto;
		font-size: 0.6875rem;
		color: #9a9aaa;
		white-space: nowrap;
	}
	.repeat-count {
		padding: 0 5px;
		line-height: 1.55;
		border: 1px solid #343440;
		border-radius: 4px;
		background: #202028;
		color: #ceceda;
	}
	.log-time {
		color: #9292a4;
		font-size: 0.6875rem;
		margin-left: auto;
		white-space: nowrap;
	}
	.log-limit {
		padding: 8px 0 0;
		font-size: 0.6875rem;
		color: #aaaab5;
	}
	.empty-logs {
		padding: 12px 0;
		color: #8f8f9b;
		font: 13px var(--font-sans, sans-serif);
	}
	.follow {
		align-self: flex-end;
		flex-shrink: 0;
		margin: 6px 16px 8px;
	}
	.visually-hidden {
		position: absolute;
		width: 1px;
		height: 1px;
		overflow: hidden;
		clip-path: inset(50%);
	}
	@media (max-width: 850px) {
		.multi {
			grid-template-columns: 16px min(var(--source-width), 14ch) minmax(0, 1fr);
			column-gap: 8px;
		}
	}
</style>
