// What hangs off each highlight — annotation and comment counts — for hover
// text ("2 annotations, 3 comments"). One shared, batched cache over the
// engine's `POST /highlights/attached` (local store only): callers ask with
// `wantHighlightCounts(ids)` and read `highlightCounts(id)` reactively; a
// kind-1111 / 30041 ingest re-reads what was asked for, so a new comment or
// annotation shows up in the next hover.

import * as api from '$lib/api';
import { onKindsIngested } from '$lib/network/ingest';

export type HighlightCounts = { annotations: number; comments: number };

const counts = $state<Record<string, HighlightCounts>>({});
const asked = new Set<string>();
const queue = new Set<string>();
let timer: ReturnType<typeof setTimeout> | null = null;
let subscribed = false;

async function flush() {
	timer = null;
	const ids = [...queue];
	queue.clear();
	for (let i = 0; i < ids.length; i += 200) {
		const batch = ids.slice(i, i + 200);
		try {
			const { items } = await api.highlightsAttached(batch);
			for (const id of batch) {
				const it = items[id];
				counts[id] = {
					annotations: it?.annotations?.length ?? (it?.annotation ? 1 : 0),
					comments: it?.comment_count ?? 0
				};
			}
		} catch (e) {
			console.warn('[highlight-counts] lookup failed', e);
		}
	}
}

function schedule() {
	if (!timer && queue.size) timer = setTimeout(flush, 150);
}

/** Ask for the counts of these highlight ids (batched, once per id until an
 *  ingest of comments / annotations invalidates them). */
export function wantHighlightCounts(ids: Iterable<string>) {
	if (!subscribed) {
		subscribed = true;
		onKindsIngested([1111, 30041], () => {
			for (const id of asked) queue.add(id);
			schedule();
		});
	}
	for (const raw of ids) {
		const id = raw.toLowerCase();
		if (!/^[0-9a-f]{64}$/.test(id) || asked.has(id)) continue;
		asked.add(id);
		queue.add(id);
	}
	schedule();
}

/** The counts for one highlight, or null while unknown. Reactive. */
export function highlightCounts(id: string): HighlightCounts | null {
	return counts[id.toLowerCase()] ?? null;
}

/** "1 annotation, 3 comments" — empty while unknown. */
export function countsLabel(id: string): string {
	const c = highlightCounts(id);
	if (!c) return '';
	const n = (k: number, one: string) => `${k} ${one}${k === 1 ? '' : 's'}`;
	return `${n(c.annotations, 'annotation')}, ${n(c.comments, 'comment')}`;
}
