<script lang="ts">
	// A document's cover (its `image` tag) — the feed row's thumbnail and the
	// reader's title card. Same trust rule as images in the text
	// (media-prefs): a host on the auto-load list renders; any other shows
	// `show` (this session) / `always` (adds the host). Clicks never reach
	// the row underneath (a feed row opens on click).
	import { getAppState } from '$lib/state.svelte';
	import { mediaPrefs } from '$lib/media-prefs.svelte';
	import { hostOf } from '$lib/layers/links';
	import { untrack } from 'svelte';

	let { url, variant = 'cover' }: { url: string; variant?: 'thumb' | 'cover' } = $props();
	const app = getAppState();

	// Only web images; anything else is not ours to fetch.
	const ok = $derived(/^https?:\/\//i.test(url));
	$effect(() => {
		if (ok) untrack(() => mediaPrefs.ensureLoaded());
	});
	let broken = $state(false);

	async function always(e: MouseEvent) {
		e.stopPropagation();
		try {
			await mediaPrefs.update({ add: [url] });
			app.pushToast(`Images from ${hostOf(url)} now load automatically`, 'success');
		} catch {
			app.pushToast(`Couldn't add ${hostOf(url)}`, 'error');
		}
	}
</script>

{#if ok && !broken}
	{#if mediaPrefs.allows(url)}
		<img
			class="cover cover--{variant}"
			src={url}
			alt=""
			loading="lazy"
			referrerpolicy="no-referrer"
			onerror={() => (broken = true)}
		/>
	{:else if mediaPrefs.loaded}
		<!-- svelte-ignore a11y_click_events_have_key_events -->
		<!-- svelte-ignore a11y_no_static_element_interactions -->
		<span class="cover-ask cover-ask--{variant}" onclick={(e) => e.stopPropagation()} title="Cover image on {hostOf(url)}">
			<span class="cover-ask__glyph" aria-hidden="true">🖼</span>
			<button
				onclick={(e) => {
					e.stopPropagation();
					mediaPrefs.showOnce(url);
				}}
				title="Load this cover once">show</button
			>
			<button onclick={always} title="Always load images from {hostOf(url)} (Settings › Media)">always</button>
		</span>
	{/if}
{/if}

<style>
	.cover {
		display: block;
		object-fit: cover;
		border-radius: var(--r-sm);
		background: var(--bg-surface);
	}
	.cover--thumb {
		width: 56px;
		height: 56px;
		flex-shrink: 0;
	}
	.cover--cover {
		max-width: min(40%, 220px);
		max-height: 180px;
		width: auto;
		height: auto;
		flex-shrink: 0;
	}
	.cover-ask {
		display: inline-flex;
		flex-direction: column;
		align-items: center;
		justify-content: center;
		gap: 2px;
		flex-shrink: 0;
		border: 1px dashed var(--panel-border);
		border-radius: var(--r-sm);
		font-family: var(--font-mono);
		font-size: calc(var(--t-xs) - 2px);
		color: var(--base5);
	}
	.cover-ask--thumb {
		width: 56px;
		height: 56px;
	}
	.cover-ask--cover {
		width: 96px;
		height: 96px;
	}
	.cover-ask__glyph {
		font-size: var(--t-sm);
		line-height: 1;
	}
	.cover-ask button {
		font: inherit;
		padding: 0 4px;
		color: var(--fg-muted, var(--fg));
		background: transparent;
		border: none;
		cursor: pointer;
		text-decoration: underline dotted;
	}
	.cover-ask button:hover {
		color: var(--fg);
	}
</style>
