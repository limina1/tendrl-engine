<script lang="ts">
	// An event's content with its references resolved — for the views that
	// show a whole event body outside the reader (comments, annotations).
	// The engine picks the syntax by kind: a 1111 comment reads NIP-27
	// `nostr:npub…` mentions only; a 30041 also reads nostrdown `{{ }}`
	// (incl. `{{@npub…}}`). Mentioned profiles not yet local are pulled
	// (detached) so the `@handle` fills in when the kind 0 lands.
	import * as api from '$lib/api';
	import RichContent from './RichContent.svelte';
	import { prefetchAuthors } from '$lib/discussions/authors.svelte';
	import type { HighlightSpan } from '$lib/discussions/highlights';
	import type { ResolvedRef } from '$lib/nostr/nostrdown';

	let {
		event,
		spans = []
	}: {
		event: { id: string; kind: number; pubkey: string; content: string; tags: string[][] };
		spans?: HighlightSpan[];
	} = $props();

	let refs = $state<ResolvedRef[]>([]);

	function coordOf(e: typeof event): string | undefined {
		if (e.kind < 30000 || e.kind >= 40000) return undefined;
		return `${e.kind}:${e.pubkey}:${e.tags.find((t) => t[0] === 'd')?.[1] ?? ''}`;
	}

	$effect(() => {
		const e = event;
		const content = e.content;
		refs = [];
		// No `{{`, `[[` or `nostr:` → nothing the engine would find.
		if (!/\{\{|\[\[|nostr:/i.test(content)) return;
		const key = e.id;
		void api.resolveNostrdownProgressive(
			[{ key, content, kind: e.kind, author: e.pubkey, coord: coordOf(e) }],
			(m) => {
				if (event.id !== key) return;
				const got = m[key] ?? [];
				refs = got;
				const unnamed = got
					.filter((r) => r.kind === 'mention' && r.author_pubkey && !r.title)
					.map((r) => r.author_pubkey!);
				if (unnamed.length) prefetchAuthors(unnamed);
			}
		);
	});
</script>

<RichContent content={event.content} {refs} {spans} />
