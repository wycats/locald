<script lang="ts">
	import { ChevronRight } from 'lucide-svelte';
	import type { MissingExecutable } from '$lib/startup-failure';
	import { serviceDisplayName } from '$lib/service-presentation';
	import { serviceIdentity } from '$lib/types';
	let {
		repairs,
		summary,
		retry,
		diagnostic,
		projectName
	}: {
		repairs: MissingExecutable[];
		summary: string;
		retry: string | null;
		diagnostic: string;
		projectName: string;
	} = $props();
	function program(executable: string) {
		const name = executable.split('/').pop() || executable;
		return name === 'node' ? 'Node' : name;
	}
	let programs = $derived([...new Set(repairs.map((repair) => program(repair.executable)))]);
	let subject = $derived(
		repairs.length === 1
			? serviceDisplayName(repairs[0].service, projectName)
			: `${repairs.length} services`
	);
	let headline = $derived(
		repairs.length
			? `${subject} cannot start: ${programs.length === 1 ? `${programs[0]} was` : 'programs were'} not found.`
			: summary
	);
</script>

<div class="attention-notice" role="group" aria-label="Failure">
	<div class="failure-heading">
		<strong class="failure-headline">{headline}</strong>{#if retry}<span class="failure-retry"
				>Retrying {retry}</span
			>{/if}
	</div>
	{#if repairs.length}<p class="failure-step">
			Restore {programs.length === 1 ? programs[0] : 'the missing programs'}, or update {repairs.length ===
			1
				? 'the service command'
				: 'the service commands'} in <code>locald.toml</code> to use an installed copy.{#if !retry}
				Then resume the project.{/if}
		</p>{/if}
	<details class="diagnostic">
		<summary><ChevronRight size={13} aria-hidden="true" />Diagnostic</summary>
		<dl class="diagnostic-facts">
			{#each repairs as repair (serviceIdentity(repair.service))}<div>
					<dt>
						{repairs.length > 1
							? `${serviceDisplayName(repair.service, projectName)} executable`
							: 'Executable'}
					</dt>
					<dd><code>{repair.executable}</code></dd>
				</div>{/each}
			<div>
				<dt>Reported by locald</dt>
				<dd><pre>{diagnostic}</pre></dd>
			</div>
		</dl>
	</details>
</div>

<style>
	.attention-notice {
		margin-top: 16px;
		padding: 13px 16px 10px;
		border: 1px solid #442f2c;
		border-radius: 6px;
		background: #1c1514;
		color: #cbb4ae;
		font-size: 0.75rem;
		line-height: 1.5;
	}
	.failure-heading {
		display: flex;
		align-items: baseline;
		flex-wrap: wrap;
		gap: 4px 16px;
	}
	.failure-headline {
		color: #f0c4bc;
		font-size: 0.8125rem;
		font-weight: 500;
	}
	.failure-retry {
		margin-left: auto;
		font-size: 0.6875rem;
		color: #b89c97;
		white-space: nowrap;
		font-variant-numeric: tabular-nums;
	}
	.failure-step {
		margin: 5px 0 0;
	}
	code,
	pre {
		font: 11.5px/1.6 var(--font-mono, monospace);
		overflow-wrap: anywhere;
	}
	summary {
		display: flex;
		align-items: center;
		gap: 5px;
		width: fit-content;
		min-height: 28px;
		margin: 7px 0 0 -5px;
		padding: 0 5px;
		list-style: none;
		cursor: pointer;
		border-radius: 4px;
		color: #d4b8b2;
	}
	summary::-webkit-details-marker {
		display: none;
	}
	summary:hover {
		background: #ffffff0d;
		color: #f0dcd8;
	}
	summary:focus-visible {
		outline: 2px solid #a5adff;
		outline-offset: 2px;
	}
	summary :global(svg) {
		transition: transform 0.12s ease;
	}
	details[open] summary :global(svg) {
		transform: rotate(90deg);
	}
	.diagnostic-facts {
		display: grid;
		gap: 12px;
		margin: 8px 0 3px;
		padding-top: 12px;
		border-top: 1px solid #e9a79e29;
	}
	dt {
		font-size: 0.6875rem;
		color: #b39a95;
		margin-bottom: 4px;
	}
	dd {
		margin: 0;
		color: #e6d2ce;
	}
	dd code {
		user-select: all;
	}
	pre {
		margin: 0;
		white-space: pre-wrap;
		color: #cbb4ae;
	}
</style>
