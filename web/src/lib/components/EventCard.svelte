<script lang="ts">
	// A publication leaf that is not prose: a video, picture or poll, or a kind
	// tendrl has no renderer for. Everything shown is engine-derived
	// (`contents.rs` EventCard). Nothing is loaded from a media host until the
	// reader presses play, except images from hosts on the auto-load list.
	import type { EventCard } from '$lib/types';
	import { mediaPrefs } from '$lib/media-prefs.svelte';
	import { hostOf } from '$lib/layers/links';
	import { getAppState } from '$lib/state.svelte';

	let { card, title = null, onmenu = undefined }: {
		card: EventCard;
		title?: string | null;
		/** Open the event's own menu. */
		onmenu?: (() => void) | undefined;
	} = $props();

	const app = getAppState();
	// Several `imeta` videos are variants of one video (NIP-71): play the first.
	const video = $derived(card.media.find((m) => m.role === 'video'));
	const audio = $derived(video ? undefined : card.media.find((m) => m.role === 'audio'));
	const images = $derived(card.media.filter((m) => m.role === 'image'));
	const text = $derived(card.text && card.text !== title ? card.text : null);
	const poster = $derived(video?.poster && mediaPrefs.allows(video.poster) ? video.poster : undefined);
	const ratio = $derived(/^\d+x\d+$/.test(video?.dim ?? '') ? video!.dim!.replace('x', ' / ') : '16 / 9');

	let failed = $state(false);
	let started = $state(false);
	let tracks = $state<{ src: string; kind: string; lang: string | null }[]>([]);

	// Captions come from another origin, which <track> refuses unless the
	// video itself is fetched with CORS — so they are read here, on first play.
	$effect(() => {
		if (!started) return;
		let gone = false;
		const urls: string[] = [];
		for (const t of card.tracks) {
			fetch(t.url, { referrerPolicy: 'no-referrer' })
				.then((r) => (r.ok ? r.blob() : Promise.reject(new Error(String(r.status)))))
				.then((b) => {
					if (gone) return;
					const src = URL.createObjectURL(new Blob([b], { type: 'text/vtt' }));
					urls.push(src);
					tracks = [...tracks, { src, kind: t.kind, lang: t.lang }];
				})
				.catch((e) => console.warn('[media] captions failed', t.url, e));
		}
		return () => {
			gone = true;
			urls.forEach((u) => URL.revokeObjectURL(u));
			tracks = [];
		};
	});

	function clock(s: number | null): string {
		if (!s) return '';
		const n = Math.round(s);
		return `${Math.floor(n / 60)}:${String(n % 60).padStart(2, '0')}`;
	}
	async function always(url: string) {
		try {
			await mediaPrefs.update({ add: [hostOf(url)] });
		} catch {
			app.pushToast(`Couldn't save ${hostOf(url)}`, 'error');
		}
	}
	const trackKind = (k: string) => (['subtitles', 'captions', 'chapters', 'descriptions'].includes(k) ? k : 'metadata') as 'captions';
</script>

<div class="ec">
	{#if video && failed}
		<div class="ec__note">
			This video didn't load from {video.urls.map(hostOf).join(', ')}.
			<a href={video.urls[0]} rel="noopener noreferrer">Open it in the browser ↗</a>
		</div>
	{:else if video}
		<!-- svelte-ignore a11y_media_has_caption -->
		<video controls playsinline preload="none" {poster} style="aspect-ratio: {ratio}" aria-label={video.alt ?? title ?? 'video'} onplay={() => (started = true)}>
			{#each video.urls as u, i (u)}
				<source src={u} type={i === 0 ? (video.mime ?? undefined) : undefined} onerror={() => i === video.urls.length - 1 && (failed = true)} />
			{/each}
			{#each tracks as t (t.src)}
				<track src={t.src} kind={trackKind(t.kind)} srclang={t.lang ?? 'en'} label={t.lang ?? t.kind} />
			{/each}
		</video>
		<div class="ec__meta">{[card.kind_name, clock(video.duration), hostOf(video.urls[0])].filter(Boolean).join(' · ')}{#if !started}<span> · loads when you press play</span>{/if}</div>
		{#if video.poster && !poster && mediaPrefs.loaded}
			<div class="ec__meta">
				<button class="ec__btn" onclick={() => mediaPrefs.showOnce(video.poster!)}>show preview image</button>
				<button class="ec__btn" onclick={() => always(video.poster!)}>always from {hostOf(video.poster)}</button>
			</div>
		{/if}
	{/if}
	{#if audio}
		<audio controls preload="none" aria-label={audio.alt ?? title ?? 'audio'}>
			{#each audio.urls as u (u)}<source src={u} />{/each}
		</audio>
	{/if}
	{#each images as im (im.urls[0])}
		{#if mediaPrefs.allows(im.urls[0])}
			<img src={im.urls[0]} alt={im.alt ?? ''} loading="lazy" referrerpolicy="no-referrer" />
		{:else if mediaPrefs.loaded}
			<div class="ec__note">
				{card.kind_name ?? 'image'} · {hostOf(im.urls[0])}{im.alt ? ` — ${im.alt}` : ''}
				<button class="ec__btn" onclick={() => mediaPrefs.showOnce(im.urls[0])}>show</button>
				<button class="ec__btn" onclick={() => always(im.urls[0])}>always from {hostOf(im.urls[0])}</button>
			</div>
		{/if}
	{/each}
	{#if text}<p class="ec__text">{text}</p>{/if}
	{#if card.options.length > 0}
		<ul class="ec__options">{#each card.options as o, i (i)}<li>{o}</li>{/each}</ul>
	{/if}
	{#if card.media.length === 0}
		<div class="ec__note">
			{card.kind_name ?? 'event'} · kind {card.kind} — shown as a card, tendrl can't open this kind in the text.
			{#if onmenu}<button class="ec__btn" onclick={onmenu}>event menu</button>{/if}
		</div>
	{/if}
</div>

<style>
	.ec { display: flex; flex-direction: column; gap: 8px; margin: 0.4em 0 0.8em; }
	video { width: 100%; max-height: 70vh; background: #000; border-radius: var(--r-sm); }
	audio { width: 100%; }
	img { max-width: 100%; max-height: 70vh; object-fit: contain; align-self: flex-start; border-radius: var(--r-sm); }
	.ec__text { margin: 0; white-space: pre-wrap; overflow-wrap: anywhere; }
	.ec__options { margin: 0; padding-left: 1.4em; }
	.ec__meta, .ec__note { font-family: var(--font-mono); font-size: var(--t-2xs); color: var(--fg-muted); }
	.ec__meta { display: flex; flex-wrap: wrap; gap: 6px; }
	.ec__note { border: 1px dashed var(--panel-border); border-radius: var(--r-sm); padding: 6px 10px; overflow-wrap: anywhere; }
	.ec__note a { color: var(--id-remote, var(--cyan)); }
	.ec__btn {
		background: none;
		border: 1px solid var(--border);
		border-radius: var(--r-sm);
		color: var(--fg);
		font: inherit;
		padding: 1px 8px;
		cursor: pointer;
	}
	.ec__btn:hover { border-color: var(--id-yours); }
</style>
