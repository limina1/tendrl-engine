// Image hosts the reader loads from on its own (engine: `<data_dir>/media.json`,
// `GET|PUT /api/v1/media/prefs`). Read once, lazily, the first time an image
// renders; an image from any other host waits behind a show / always control.
// `shown` is this session's one-off loads — view state, never persisted.

import * as api from '$lib/api';
import { hostAllowed } from '$lib/layers/links';

class MediaPrefs {
	hosts = $state<string[]>([]);
	loaded = $state(false);
	/** Image URLs shown once this session. */
	shown = $state<Set<string>>(new Set());
	#loading: Promise<void> | null = null;

	ensureLoaded(): void {
		if (this.loaded || this.#loading) return;
		this.#loading = api
			.getMediaPrefs()
			.then((p) => {
				this.hosts = p.image_hosts;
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
		this.loaded = true;
	}
}

export const mediaPrefs = new MediaPrefs();
