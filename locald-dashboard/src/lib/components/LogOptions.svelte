<script lang="ts">
	import { onMount, tick } from 'svelte';
	import { MoreHorizontal, Download, X } from 'lucide-svelte';
	let {
		raw = $bindable(false),
		count,
		onDownload
	}: { raw?: boolean; count: number; onDownload: () => void } = $props();
	const id = $props.id();
	let trigger: HTMLButtonElement;
	let panel: HTMLDivElement;
	let checkbox: HTMLInputElement;
	let open = $state(false);
	let left = $state(12);
	let top = $state(12);
	function position() {
		if (!panel?.matches(':popover-open') || !trigger) return;
		const anchor = trigger.getBoundingClientRect();
		const viewport = window.visualViewport;
		const x = viewport?.offsetLeft ?? 0,
			y = viewport?.offsetTop ?? 0;
		const width = viewport?.width ?? window.innerWidth,
			height = viewport?.height ?? window.innerHeight;
		panel.style.maxWidth = `${Math.max(0, width - 24)}px`;
		panel.style.maxHeight = `${Math.max(0, height - 24)}px`;
		const bounds = panel.getBoundingClientRect();
		left = Math.max(x + 12, Math.min(anchor.right - bounds.width, x + width - bounds.width - 12));
		const below = anchor.bottom + 6;
		top = Math.max(
			y + 12,
			Math.min(
				below + bounds.height <= y + height - 12 ? below : anchor.top - bounds.height - 6,
				y + height - bounds.height - 12
			)
		);
	}
	async function toggle() {
		open = panel.matches(':popover-open');
		if (open) {
			await tick();
			if (!panel.matches(':popover-open')) return;
			position();
			checkbox.focus({ preventScroll: true });
		} else if (panel.contains(document.activeElement) || document.activeElement === document.body)
			trigger.focus({ preventScroll: true });
	}
	function close() {
		panel.hidePopover();
		trigger.focus({ preventScroll: true });
	}
	function keydown(event: KeyboardEvent) {
		event.stopPropagation();
		if (event.key === 'Escape') {
			event.preventDefault();
			close();
		}
	}
	onMount(() => {
		window.addEventListener('resize', position);
		document.addEventListener('scroll', position, true);
		window.visualViewport?.addEventListener('resize', position);
		window.visualViewport?.addEventListener('scroll', position);
		return () => {
			window.removeEventListener('resize', position);
			document.removeEventListener('scroll', position, true);
			window.visualViewport?.removeEventListener('resize', position);
			window.visualViewport?.removeEventListener('scroll', position);
		};
	});
</script>

<div class="log-options">
	{#if raw}<button
			class="raw-indicator"
			aria-label="Raw output on. Return to readable logs"
			onclick={() => {
				raw = false;
				trigger.focus();
			}}>Raw output<X size={12} aria-hidden="true" /></button
		>{/if}
	<button
		class="options-trigger"
		bind:this={trigger}
		popovertarget={id}
		aria-label="Log options"
		title="Log options"
		aria-haspopup="dialog"
		aria-expanded={open}><MoreHorizontal size={16} aria-hidden="true" /></button
	>
</div>
<div
	bind:this={panel}
	{id}
	class="options-panel"
	popover="auto"
	role="dialog"
	aria-label="Log options"
	tabindex="-1"
	style:left="{left}px"
	style:top="{top}px"
	ontoggle={toggle}
	onkeydown={keydown}
>
	<label
		><input bind:this={checkbox} type="checkbox" aria-label="Raw output" bind:checked={raw} /><span
			>Raw output<span class="option-hint">Show each original entry</span></span
		></label
	>
	<button
		class="download"
		disabled={count === 0}
		onclick={() => {
			onDownload();
			close();
		}}><Download size={14} aria-hidden="true" />Download JSON</button
	>
	<p>Keeps the latest 1,000 records per service.</p>
</div>

<style>
	.log-options {
		margin-left: auto;
		display: flex;
		align-items: center;
		gap: 8px;
	}
	button {
		font: inherit;
		cursor: pointer;
	}
	.options-trigger {
		display: flex;
		align-items: center;
		justify-content: center;
		width: 30px;
		height: 30px;
		padding: 0;
		border: 1px solid transparent;
		border-radius: 5px;
		background: transparent;
		color: #a1a1aa;
	}
	.options-trigger:hover,
	.options-trigger[aria-expanded='true'] {
		background: #1d1d24;
		border-color: #32323c;
		color: #f0f0f3;
	}
	.raw-indicator {
		display: inline-flex;
		align-items: center;
		gap: 6px;
		min-height: 28px;
		padding: 0 8px;
		border-radius: 5px;
		background: #222331;
		border: 1px solid #494b66;
		color: #d6daff;
		font-size: 0.6875rem;
	}
	.options-panel {
		position: fixed;
		inset: auto;
		margin: 0;
		box-sizing: border-box;
		width: 264px;
		overflow: auto;
		padding: 6px;
		border: 1px solid #3f3f46;
		border-radius: 7px;
		background: #18181b;
		color: #e4e4e7;
		box-shadow: 0 8px 28px #0008;
		font-size: 0.75rem;
	}
	label,
	.download {
		display: flex;
		align-items: center;
		gap: 10px;
		padding: 8px;
		border-radius: 4px;
		min-height: 34px;
		box-sizing: border-box;
		cursor: pointer;
	}
	label:hover,
	.download:hover {
		background: #27272f;
	}
	input {
		margin: 0;
		accent-color: #a5adff;
	}
	.option-hint {
		display: block;
		margin-top: 3px;
		font-size: 0.6875rem;
		color: #9696a5;
	}
	.download {
		margin-top: 4px;
		width: 100%;
		border: 0;
		background: transparent;
		color: #e4e4e7;
		text-align: left;
	}
	.download:disabled {
		opacity: 0.45;
		cursor: default;
	}
	p {
		margin: 6px 2px 0;
		border-top: 1px solid #303039;
		padding: 9px 6px 3px;
		color: #9696a5;
		font-size: 0.6875rem;
		line-height: 1.5;
	}
	:is(button, input):focus-visible {
		outline: 2px solid #a5adff;
		outline-offset: 2px;
	}
</style>
