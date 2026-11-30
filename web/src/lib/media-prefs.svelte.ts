// Image hosts the reader loads from on its own (engine: `<data_dir>/media.json`,
// `GET|PUT /api/v1/media/prefs`). An image from any other host waits behind a
// show / always control. `shown` is this session's one-off loads — view
// state, never persisted.
//
// Rendering never waits on the engine: the last list seen is kept in
// localStorage (a per-device cache, not the source of truth) and used at
// once; the engine's copy is fetched in the background on module load and
// replaces it. Without the cache every image sat blank until the prefs GET
// got a connection — behind the SSE streams and whatever relay-bound
// requests held the browser's per-origin slots.

import { browser } from '$app/environment';
import * as api from '$lib/api';
import { hostAllowed } from '$lib/layers/links';

const CACHE_KEY = 'tendrl.media.hosts';

function readCache(): string[] | null {
	if (!browser) return null;
	try {
		const v = JSON.parse(localStorage.getItem(CACHE_KEY) ?? 'null');
		return Array.isArray(v) && v.every((h) => typeof h === 'string') ? v : null;
	} catch {
		return null;
	}
}
function writeCache(hosts: string[]): void {
	if (!browser) return;
	try {
		localStorage.setItem(CACHE_KEY, JSON.stringify(hosts));
	} catch {
		/* private mode — the cache just doesn't persist */
	}
}

class MediaPrefs {
	hosts = $state<string[]>(readCache() ?? []);
	/** True once a list is known — cached or fetched. Before that an image
	 *  from an unlisted host shows nothing (not a show / always box that
	 *  might flip to the image a moment later). */
	loaded = $state(readCache() !== null);
	/** Image URLs shown once this session. */
	shown = $state<Set<string>>(new Set());
	#fetched = false;
	#loading: Promise<void> | null = null;

	/** Fetch the engine's list once per page load (cheap to call often). */
	ensureLoaded(): void {
		if (!browser || this.#fetched || this.#loading) return;
		this.#loading = api
			.getMediaPrefs()
			.then((p) => {
				this.hosts = p.image_hosts;
				writeCache(p.image_hosts);
				this.#fetched = true;
			})
			.catch((e) => console.warn('[media] prefs load failed', e))
			.finally(() => {
				this.loaded = true;
				this.#loading = null;
			});
	}

	allows(url: string): boolean {
		return this.shown.has(url) || hostAllowed(url, this.hosts);
	}

	showOnce(url: string): void {
		this.shown = new Set([...this.shown, url]);
	}

	async update(change: { add?: string[]; remove?: string[] }): Promise<void> {
		const p = await api.updateMediaPrefs(change);
		this.hosts = p.image_hosts;
		writeCache(p.image_hosts);
		this.loaded = true;
		this.#fetched = true;
	}
}

export const mediaPrefs = new MediaPrefs();
// Ask early — before the feed / relay requests take the connection slots.
mediaPrefs.ensureLoaded();
