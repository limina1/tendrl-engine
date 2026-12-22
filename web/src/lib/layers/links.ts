// Links and images a markup base found — pure, from its style spans.
//
// A base marks a link's whole extent (`link`, or a bare `url`), the exact
// address it opens (`href`, web / mail only — never shown) and an image
// (`image`). This pairs them: one entry per link with its address, so the
// reader renders the link's runs as an anchor and an image after its source
// run. The text itself is never touched (offsets hold for highlight capture).
//
// Leaf module: no imports from components, wm or state.

import type { StyleSpan } from './registry';
import { IMAGE_EXT } from './bases/lines';

export interface LinkTarget {
	/** UTF-16 extent of the whole link (every run in it opens `href`). */
	start: number;
	end: number;
	href: string;
	/** An image: the reader shows it after the link's last run. */
	image: boolean;
}

export function linkTargets(content: string, styles: StyleSpan[]): LinkTarget[] {
	const links = styles.filter((s) => s.cls === 'link');
	const images = styles.filter((s) => s.cls === 'image');
	const out: LinkTarget[] = [];
	const seen = new Set<string>();
	for (const h of styles) {
		if (h.cls !== 'href' || h.end <= h.start) continue;
		// The innermost link around the address, else the address itself (a
		// bare URL is its own link).
		let c: { start: number; end: number } = h;
		for (const l of links) {
			if (l.start <= h.start && l.end >= h.end && (c === h || l.end - l.start < c.end - c.start)) c = l;
		}
		const key = `${c.start}:${c.end}`;
		if (seen.has(key)) continue;
		seen.add(key);
		const href = content.slice(h.start, h.end);
		out.push({
			start: c.start,
			end: c.end,
			href,
			// An image markup says so, or a bare URL to an image file (how
			// most Nostr notes carry pictures).
			image: images.some((i) => i.start <= c.start && i.end >= c.end) || (c === h && IMAGE_EXT.test(href))
		});
	}
	return out.sort((a, b) => a.start - b.start);
}

/** The link covering source offset `at`, if any. */
export function linkAt(targets: LinkTarget[], at: number): LinkTarget | undefined {
	return targets.find((t) => t.start <= at && at < t.end);
}

/** Whether `url`'s host is one of `hosts` (or a subdomain of one). */
export function hostAllowed(url: string, hosts: string[]): boolean {
	let host: string;
	try {
		host = new URL(url).hostname.toLowerCase();
	} catch {
		return false;
	}
	return hosts.some((h) => host === h || host.endsWith('.' + h));
}

export function hostOf(url: string): string {
	try {
		return new URL(url).hostname.toLowerCase().replace(/^www\./, '');
	} catch {
		return '';
	}
}
