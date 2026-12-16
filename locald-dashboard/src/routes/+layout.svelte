<script lang="ts">
	import '@fontsource/geist/400.css';
	import '@fontsource/geist/500.css';
	import '@fontsource/geist/600.css';
	import '@fontsource-variable/geist-mono';
	import '@design-axioms/layout/style.css';
	import '../app.css';
	import { onMount } from 'svelte';
	import { dev } from '$app/environment';
	import { defineAxiomaticLayout } from '@design-axioms/layout';
	import favicon from '$lib/assets/favicon.svg';
	import CommandPalette from '$lib/components/CommandPalette.svelte';
	import ConnectionBanner from '$lib/components/ConnectionBanner.svelte';
	import Toast from '$lib/components/Toast.svelte';

	let { children } = $props();

	onMount(() => {
		defineAxiomaticLayout();
		if (dev) {
			void import('@design-axioms/devtools/overlay').then(({ mountAxiomaticDevtools }) => {
				mountAxiomaticDevtools(document);
			});
		}
	});
</script>

<svelte:head>
	<title>Locald</title>
	<link rel="icon" href={favicon} />
</svelte:head>

<ConnectionBanner />
{@render children()}
<CommandPalette />
<Toast />
