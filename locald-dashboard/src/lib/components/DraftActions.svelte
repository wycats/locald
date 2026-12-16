<script lang="ts">
	import { FilePlus, Trash2, X } from 'lucide-svelte';
	import { saveDraft, discardDraft, type ProjectListEntry } from '$lib/api';
	import { projectList } from '$lib/stores/projects';
	import { services } from '$lib/stores/services';

	let { project }: { project: ProjectListEntry } = $props();
	let review = $state<'save' | 'discard' | null>(null);
	let busy = $state(false);
	let error = $state('');

	async function confirm() {
		busy = true;
		error = '';
		try {
			if (review === 'save' && project.draft)
				await saveDraft(project.project_path, project.draft.configuration);
			else await discardDraft(project.project_path);
			await Promise.all([projectList.refresh(), services.refresh()]);
			review = null;
		} catch (cause) {
			error = cause instanceof Error ? cause.message : String(cause);
		} finally {
			busy = false;
		}
	}
</script>

{#if project.draft}
	<section class="draft" aria-label="Draft setup">
		<div class="draft-line">
			<span><strong>Draft setup</strong> · Not saved to locald.toml.</span>
			<div class="actions">
				<button
					onclick={() => {
						review = 'save';
						error = '';
					}}
					disabled={busy}><FilePlus size={14} />Save to project</button
				>
				<button
					onclick={() => {
						review = 'discard';
						error = '';
					}}
					disabled={busy}><Trash2 size={14} />Discard…</button
				>
			</div>
		</div>
		<p class="explanation">
			Locald manages this project with the same availability and recovery before and after you save
			its setup.
		</p>
		{#if project.draft.terminal}<p class="outcome">{project.draft.terminal}</p>{/if}
		{#if review}
			<div class="review">
				{#if review === 'save'}
					<h2>Save locald.toml</h2>
					<p>
						Save this setup to locald.toml to review and share it with the repo. Saving keeps the
						project’s availability, recovery, and current state unchanged.
					</p>
					<pre aria-label="Configuration to save">{project.draft.configuration}</pre>
				{:else}
					<h2>Discard this setup?</h2>
					<p>
						Stop this project and remove its unsaved setup from locald. Project files are kept.
						Export any logs you want to keep before discarding.
					</p>
				{/if}
				{#if error}<p role="alert">{error}</p>{/if}
				<div class="actions">
					<button onclick={confirm} disabled={busy}
						>{busy
							? 'Working…'
							: review === 'save'
								? 'Save locald.toml'
								: 'Stop and discard'}</button
					>
					<button onclick={() => (review = null)} disabled={busy}><X size={14} />Cancel</button>
				</div>
			</div>
		{/if}
	</section>
{/if}

<style>
	.draft {
		border-top: 1px solid var(--border-color, #333);
		padding-top: 12px;
		margin-top: 12px;
		font-size: 0.75rem;
	}
	.draft-line {
		display: flex;
		align-items: baseline;
		justify-content: space-between;
		gap: 16px;
		flex-wrap: wrap;
	}
	.actions {
		display: flex;
		align-items: center;
		gap: 16px;
	}
	button {
		display: inline-flex;
		align-items: center;
		gap: 6px;
		background: none;
		border: 0;
		padding: 4px 0;
		color: inherit;
		font: inherit;
		cursor: pointer;
	}
	button:hover {
		text-decoration: underline;
	}
	button:focus-visible {
		outline: 2px solid currentColor;
		outline-offset: 4px;
	}
	button:disabled {
		opacity: 0.5;
		cursor: wait;
	}
	.review {
		border-left: 2px solid var(--border-color, #555);
		margin-top: 16px;
		padding: 0 0 0 16px;
		max-width: 680px;
	}
	h2 {
		font-size: 0.8125rem;
		margin: 0 0 8px;
	}
	p {
		margin: 8px 0 12px;
		line-height: 1.5;
	}
	pre {
		font-family: 'Geist Mono Variable', monospace;
		font-size: 0.75rem;
		line-height: 1.6;
		overflow-x: auto;
		padding: 12px 0;
		margin: 0;
	}
	[role='alert'] {
		color: var(--color-error, #f87171);
	}
	.outcome {
		margin-bottom: 0;
	}
	.explanation {
		max-width: 680px;
		margin-bottom: 0;
	}
</style>
