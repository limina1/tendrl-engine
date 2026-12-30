// Leaving the app is asked first. Any web link — a reader anchor, a link row,
// a settings link, a tag — goes through here: `<LinkConfirmModal />` (mounted
// once in +layout) says where it goes and opens it in the browser on a yes.
// Anchors need no wiring: the modal catches their clicks at the document.
// Code that used `window.open` calls `askOpenLink` instead.
//
// Leaf module: no imports from components, wm or state.

export const linkGate = $state<{ url: string | null }>({ url: null });

/** The address a link would open outside the app, else null (in-app links,
 *  downloads and blobs are not asked about). Pure. */
export function externalUrl(href: string, origin: string): string | null {
	let u: URL;
	try {
		u = new URL(href, origin);
	} catch {
		return null;
	}
	if (u.protocol === 'mailto:') return u.href;
	if (u.protocol !== 'http:' && u.protocol !== 'https:') return null;
	return u.origin === origin ? null : u.href;
}

export function askOpenLink(url: string): void {
	const ext = externalUrl(url, location.origin);
	if (ext) linkGate.url = ext;
}

export function answerLink(open: boolean): void {
	const url = linkGate.url;
	linkGate.url = null;
	if (open && url) window.open(url, '_blank', 'noopener,noreferrer');
}
