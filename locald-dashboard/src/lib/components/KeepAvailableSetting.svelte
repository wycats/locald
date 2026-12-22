<script lang="ts">
	import {
		KEEP_AVAILABLE_DESCRIPTION,
		KEEP_AVAILABLE_LABEL,
		type KeepAvailable
	} from '$lib/availability';

	interface Props {
		setting: KeepAvailable;
		/** True while a project action is in flight. The stored choice stays on screen. */
		busy?: boolean;
		hasAppManagedServices?: boolean;
		onChange: (enabled: boolean) => void;
	}

	let { setting, busy = false, hasAppManagedServices = false, onChange }: Props = $props();

	let locked = $derived(!setting.changeable || busy);

	function toggle() {
		if (locked || setting.enabled === null) return;
		onChange(!setting.enabled);
	}
</script>

<div class="setting">
	<div class="setting-heading">
		<span class="setting-label" id="keep-available-label">{KEEP_AVAILABLE_LABEL}</span>
		{#if setting.enabled !== null}
			<!-- aria-disabled, not disabled: the switch keeps keyboard focus while a change is saved. -->
			<button
				type="button"
				role="switch"
				class="switch"
				aria-checked={setting.enabled}
				aria-disabled={locked}
				aria-labelledby="keep-available-label"
				aria-describedby={`keep-available-description keep-available-outlook${hasAppManagedServices ? ' keep-available-ownership' : ''}`}
				aria-busy={busy || undefined}
				onclick={toggle}
			>
				<span class="switch-track"></span>
				<span class="switch-state" aria-hidden="true">{setting.enabled ? 'On' : 'Off'}</span>
			</button>
		{/if}
	</div>
	<p id="keep-available-description">{KEEP_AVAILABLE_DESCRIPTION}</p>
	<p class="setting-outlook" id="keep-available-outlook">{setting.outlook}</p>
	{#if hasAppManagedServices}
		<p id="keep-available-ownership">
			For app-managed services, this setting controls their local addresses. Their own application
			starts and stops their servers.
		</p>
	{/if}
</div>

<style>
	.setting {
		color: #aaaab7;
		font-size: 0.75rem;
		line-height: 1.6;
	}
	.setting-heading {
		display: flex;
		align-items: center;
		flex-wrap: wrap;
		gap: 8px 16px;
		min-height: 20px;
	}
	.setting-label {
		color: #e4e4e8;
		font-weight: 600;
	}
	p {
		max-width: 80ch;
		text-wrap: pretty;
		margin: 8px 0 0;
	}
	.setting-outlook {
		color: #c8c8d1;
	}
	.switch {
		display: inline-flex;
		align-items: center;
		gap: 8px;
		padding: 0;
		border: 0;
		border-radius: 8px;
		background: transparent;
		color: #c8c8d1;
		font: inherit;
		font-weight: 500;
		line-height: 1.35;
		cursor: pointer;
	}
	.switch-track {
		position: relative;
		flex-shrink: 0;
		width: 28px;
		height: 16px;
		border-radius: 8px;
		background: #3a3a45;
	}
	.switch-track::after {
		content: '';
		position: absolute;
		top: 2px;
		left: 2px;
		width: 12px;
		height: 12px;
		border-radius: 50%;
		background: #b4b4c0;
	}
	.switch[aria-checked='true'] .switch-track {
		background: #e4e4e9;
	}
	.switch[aria-checked='true'] .switch-track::after {
		left: 14px;
		background: #1b1b24;
	}
	.switch-state {
		min-width: 3ch;
		text-align: left;
	}
	.switch[aria-disabled='true'] {
		opacity: 0.5;
		cursor: default;
	}
	.switch:focus-visible {
		outline: 2px solid #a5adff;
		outline-offset: 3px;
	}
</style>
