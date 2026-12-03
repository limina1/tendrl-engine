// Default broadcast relays: the relays the broadcast picker pre-ticks
// (events still start unticked). Set only by an explicit choice — the bulk
// confirm's "Yes + make these my default relays" — and cleared from the
// picker. Per-device view preference in localStorage, never a Nostr event.

import { browser } from '$app/environment';

const KEY = 'tendrl.broadcast.defaultRelays';

function read(): string[] {
	if (!browser) return [];
	try {
		const v = JSON.parse(localStorage.getItem(KEY) ?? '[]');
		return Array.isArray(v) ? v.filter((u): u is string => typeof u === 'string') : [];
	} catch {
		return [];
	}
}

class BroadcastDefaults {
	relays = $state<string[]>(read());

	set(relays: string[]): void {
		this.relays = [...new Set(relays)];
		if (!browser) return;
		try {
			if (this.relays.length) localStorage.setItem(KEY, JSON.stringify(this.relays));
			else localStorage.removeItem(KEY);
		} catch {
			/* private mode — the default lasts this session */
		}
	}

	clear(): void {
		this.set([]);
	}
}

export const broadcastDefaults = new BroadcastDefaults();
