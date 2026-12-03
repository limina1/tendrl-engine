<script lang="ts">
	// One annotation (a kind-30041 parented on a highlight) in the highlight
	// view: its text with the highlights made on it painted in, a capture
	// boundary (`data-section-addr` = its coordinate) so highlight mode can
	// highlight inside it, and its own NIP-22 comment thread. The capture
	// surface itself is mounted once by the host buffer; `version` bumps
	// after a post there so the card re-reads.
	import * as api from '$lib/api';
	import { getAppState } from '$lib/state.svelte';
	import EventContent from './EventContent.svelte';
	import ProfileName from './ProfileName.svelte';
	import CommentThread from './CommentThread.svelte';
	import ReplyBox from './ReplyBox.svelte';
	import { highlightFromEvent, type HighlightSpan } from '$lib/discussions/highlights';
	import { countThread, type ThreadNode } from '$lib/discussions/thread';
	import { prefetchAuthors } from '$lib/discussions/authors.svelte';

	let {
		annotation,
		own = false,
		version = 0
	}: {
		annotation: api.DiscussionEvent;
		/** Written by the highlighter (their "why"). */
		own?: boolean;
		/** Bumped by the host after a highlight is captured here. */
		version?: number;
	} = $props();

	const app = getAppState();

	const coord = $derived.by(() => {
		const d = annotation.tags.find((t) => t[0] === 'd')?.[1] ?? '';
		return `${annotation.kind}:${annotation.pubkey}:${d}`;
	});

	let spans = $state<HighlightSpan[]>([]);
	let highlightCount = $state(0);
	let threads = $state<ThreadNode[]>([]);
	let commentsOpen = $state(false);

	async function load(target: string, content: string) {
		try {
			const resp = await api.getDiscussionList({
				addresses: [target],
				kinds: [1111, 9802],
				policy: 'local_only',
				limit: 500,
				threaded: true
			});
			if (target !== coord) return;
			threads = resp.threads_by_address?.[target] ?? [];
			const hls = resp.events.filter((e) => e.kind === 9802).map(highlightFromEvent);
			highlightCount = hls.length;
			const authors = new Set(resp.events.map((e) => e.pubkey));
			if (authors.size > 0) prefetchAuthors([...authors]);
			spans = hls.length
				? ((await api.resolveHighlights([{ key: 'a', content, highlights: hls }]))['a'] ?? [])
				: [];
		} catch (e) {
			console.warn('[AnnotationCard] load failed', e);
		}
	}
	$effect(() => {
		void version;
		void load(coord, annotation.content);
	});

	const commentCount = $derived(countThread(threads));
	const highlighting = $derived(app.highlightMode);
	function fmtTime(ts: number): string {
		return new Date(ts * 1000).toLocaleString();
	}
</script>

<article class="ann" class:ann--own={own}>
	<div class="ann__by">
		<ProfileName pubkey={annotation.pubkey} />
		{#if own}<span class="ann__tag">highlighter's note</span>{/if}
		<span class="ann__time">{fmtTime(annotation.created_at)}</span>
	</div>
	<div class="ann__body" data-section-addr={coord}>
		<EventContent event={annotation} {spans} />
	</div>
	<div class="ann__actions">
		<button
			class="ann__act"
			class:on={highlighting}
			aria-pressed={highlighting}
			onclick={() => app.toggleHighlightMode()}
			title={highlighting
				? 'Highlight mode is on — select text in an annotation to highlight it'
				: 'Turn on highlight mode, then select text in the annotation'}
			>highlight{#if highlightCount}<span class="ann__n">{highlightCount}</span>{/if}</button
		>
		<button
			class="ann__act"
			class:on={commentsOpen}
			aria-expanded={commentsOpen}
			onclick={() => (commentsOpen = !commentsOpen)}
			>comment{#if commentCount}<span class="ann__n">{commentCount}</span>{/if}</button
		>
		<button
			class="ann__act ann__act--menu"
			onclick={() => app.getEventForModal(annotation.id)}
			title="Open this annotation's menu"
			>menu</button
		>
	</div>
	{#if commentsOpen}
		<div class="ann__comments">
			{#if threads.length > 0}
				<CommentThread nodes={threads} replyable onposted={() => load(coord, annotation.content)} />
			{/if}
			<ReplyBox
				root={{ address: coord, kind: annotation.kind, pubkey: annotation.pubkey }}
				placeholder="Comment on this annotation…"
				compact
				onposted={() => load(coord, annotation.content)}
			/>
		</div>
	{/if}
</article>

<style>
	.ann {
		display: flex;
		flex-direction: column;
		gap: 6px;
		padding: 8px 10px;
		border: 1px solid var(--danger, #d64545);
		border-radius: var(--r-sm);
	}
	.ann--own {
		border-width: 2px;
	}
	.ann__by {
		display: flex;
		align-items: baseline;
		gap: 8px;
		font-size: var(--t-xs);
		color: var(--base5);
	}
	.ann__tag {
		font-family: var(--font-mono);
		color: var(--danger, #d64545);
	}
	.ann__time {
		margin-left: auto;
		font-family: var(--font-mono);
	}
	.ann__actions {
		display: flex;
		gap: 6px;
	}
	.ann__act {
		display: inline-flex;
		align-items: center;
		gap: 4px;
		font-family: var(--font-mono);
		font-size: var(--t-xs);
		padding: 2px 8px;
		color: var(--base5);
		background: transparent;
		border: 1px solid var(--panel-border);
		border-radius: var(--r-sm);
		cursor: pointer;
	}
	.ann__act:hover,
	.ann__act.on {
		color: var(--fg);
		border-color: var(--base5);
	}
	.ann__act--menu {
		margin-left: auto;
	}
	.ann__n {
		color: var(--base5);
	}
	.ann__comments {
		display: flex;
		flex-direction: column;
		gap: 8px;
		padding-left: 8px;
	}
</style>
