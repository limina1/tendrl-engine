<script lang="ts" module>
	// Documents whose attached-events provenance round already ran this
	// session: later opens read the local store only (⟳ widens on demand).
	const attachedRound = new Set<string>();
</script>

<script lang="ts">
	import RefreshIcon from '$lib/components/RefreshIcon.svelte';
	import type { NostrEvent, SearchResult, EditorInsertMode } from '$lib/types';
	import ProfileName from './ProfileName.svelte';
	import { untrack } from 'svelte';
	import { countsLabel, wantHighlightCounts } from '$lib/discussions/highlight-counts.svelte';
	import ReplyBox from './ReplyBox.svelte';
	import { getAppState } from '$lib/state.svelte';
	import { isHex64, stripNostrPrefix } from '$lib/nostr/nip19';
	import * as api from '$lib/api';
	import { getRelayInfo, normalizeRelayUrl, type Nip11Status } from '$lib/relay/nip11';
	import { requestRelayFocus } from '$lib/relay/focus.svelte';
	import { getActiveStore } from '$lib/wm/buffer-store.svelte';
	import { runTour, consumeArmedTour } from '$lib/wm/discovery.svelte';
	import { openMenuHelp } from '$lib/wm/menu-help.svelte';
	import { promptText } from '$lib/wm/text-prompt.svelte';
	import { askOpenLink } from '$lib/link-gate.svelte';
	import type { ShelfSummary } from '$lib/types';

	let {
		event,
		insertMode = 'append',
		onclose,
		onspawnreader,
		onspawneventreader,
		onfindcontaining,
		oninsert
	}: {
		event: NostrEvent | SearchResult;
		/** Compose insert mode for the "Insert into compose" action. */
		insertMode?: EditorInsertMode;
		onclose: () => void;
		onspawnreader?: (pubkey: string, d_tag: string, label: string | null) => void;
		onspawneventreader?: (eventId: string, label: string | null, kind?: number) => void;
		onfindcontaining?: (kind: number, pubkey: string, d_tag: string) => void;
		oninsert?: (event: NostrEvent | SearchResult, mode: EditorInsertMode) => void;
	} = $props();

	const app = getAppState();

	// If the menu walkthrough was armed from afar (the global W, with no menu
	// open), it asked the user to open a menu — now that we've mounted, run it.
	// `consumeArmedTour` self-clears, so the re-run on the next reactive pass is
	// a no-op (it can't double-fire).
	$effect(() => {
		if (consumeArmedTour('menu-overview')) runTour('menu-overview');
	});

	// Breadcrumb of events visited via chained nav within this modal session.
	// Reset when the displayed event id doesn't match the most recent nav
	// target (i.e. the event was set externally — e.g. history popover replay
	// or a fresh "View JSON" click). Each entry stores the original event so
	// breadcrumb-back can restore it without a refetch.
	type Crumb = { event: NostrEvent | SearchResult; label: string; id: string };
	let breadcrumb: Crumb[] = $state([]);
	let pendingNavTarget: string | null = null;

	type Normalized = {
		id: string;
		pubkey: string;
		kind: number;
		tags: string[][];
		content: string;
		created_at: number;
		title: string | null;
	};

	function normalize(input: NostrEvent | SearchResult): Normalized {
		if ('event_id' in input) {
			return {
				id: input.event_id,
				pubkey: input.author,
				kind: input.kind,
				tags: input.tags,
				content: input.preview,
				created_at: input.created_at,
				title: input.title
			};
		}
		const titleTag = input.tags.find((t) => t[0] === 'title');
		return {
			id: input.id,
			pubkey: input.pubkey,
			kind: input.kind,
			tags: input.tags,
			content: input.content,
			created_at: input.created_at,
			title: titleTag?.[1] ?? null
		};
	}

	const n = $derived(normalize(event));
	const dTag = $derived(n.tags.find((t) => t[0] === 'd')?.[1] ?? null);
	const addrRef = $derived(dTag ? `${n.kind}:${n.pubkey}:${dTag}` : null);
	let tagsOpen = $state(false);
	let rawOpen = $state(false);

	// POOL row — live view of the reference pool. The viewed event may or
	// may not have a ContextItem yet; `poolItem` is null until the user
	// first toggles a square (which creates it via addToPool). Squares,
	// lock, and drop all reflect and mutate the real `app.items` array.
	const poolItem = $derived(app.findPoolItem(event));
	const inPool = $derived(poolItem != null);
	const inContext = $derived(poolItem?.in_context ?? false);
	const inCompose = $derived(poolItem?.in_compose ?? false);
	const isHeld = $derived(poolItem?.held ?? false);
	// `readonly` only carries meaning once the item exists. When nothing's
	// in the pool yet the lock button is disabled — there's nothing to
	// lock — but we show the *would-be* default for affordance: imports
	// default locked, everything else unlocked.
	const wouldBeLocked = $derived(n.kind === 30041 || n.kind === 30040);
	const locked = $derived(poolItem ? poolItem.readonly : wouldBeLocked);

	// ===== Chord system =====
	// Top-level keys c / a / p enter a prefix; the next key dispatches to
	// the prefix's sub-action and clears the prefix. Esc clears an active
	// prefix (or closes the modal if none). t and r are bare toggles.
	let chordPrefix: null | 'c' | 'a' | 'p' | 'i' = $state(null);

	// NIP-19 identifiers, encoded engine-side. We pre-encode on display (rather
	// than per-click) so the copy handler can stay synchronous — `clipboard
	// .writeText` after an `await` can lose the user-gesture activation and get
	// blocked by the browser. Re-runs on every event swap; cleared first so a
	// stale npub never copies for the wrong event.
	let encoded = $state<{ npub?: string; nevent?: string; naddr?: string }>({});

	$effect(() => {
		const id = n.id;
		const pubkey = n.pubkey;
		const kind = n.kind;
		const d = dTag;
		const currentId = id.toLowerCase();
		encoded = {};
		(async () => {
			try {
				const [nevent, npub, naddr] = await Promise.all([
					api.encode({ kind: 'nevent', event_id: id }),
					api.encode({ kind: 'npub', pubkey }),
					d
						? api.encode({ kind: 'naddr', kind_int: kind, pubkey, d_tag: d })
						: Promise.resolve(undefined)
				]);
				// Drop if the user navigated away while encoding.
				if (n.id.toLowerCase() !== currentId) return;
				encoded = { nevent, npub, naddr };
			} catch {
				// Leave `encoded` empty — copy() then surfaces an error toast.
			}
		})();
	});

	function copy(kind: 'id' | 'nevent' | 'naddr' | 'npub'): void {
		if (kind === 'id') {
			copyText(n.id, 'id');
			return;
		}
		const value =
			kind === 'nevent' ? encoded.nevent : kind === 'naddr' ? encoded.naddr : encoded.npub;
		if (!value) {
			app.pushToast(`Couldn't encode ${kind}`, 'error');
			return;
		}
		copyText(value, kind);
	}

	let tagsContainer: HTMLElement | null = $state(null);

	function focusFirstTagChip() {
		// Tags are conditionally rendered; wait for the DOM to settle.
		queueMicrotask(() => {
			const btn = tagsContainer?.querySelector<HTMLButtonElement>('button');
			btn?.focus();
		});
	}

	function navTagChips(e: KeyboardEvent) {
		if (!(e.target instanceof HTMLButtonElement)) return;
		if (e.key !== 'ArrowLeft' && e.key !== 'ArrowRight') return;
		const buttons = Array.from(
			tagsContainer?.querySelectorAll<HTMLButtonElement>('button') ?? []
		);
		const idx = buttons.indexOf(e.target);
		if (idx < 0) return;
		e.preventDefault();
		const next = e.key === 'ArrowRight' ? idx + 1 : idx - 1;
		buttons[(next + buttons.length) % buttons.length]?.focus();
	}

	// Containing publications — kind-30040 indexes that reference the
	// currently-displayed event by `#a` (preferred, for replaceable kinds)
	// or `#e`. Refetched on every event swap; the app-level cache makes
	// repeat visits cheap. Hidden entirely for kinds where the lookup
	// isn't meaningful (anything outside 30041/30818/30040/30023).
	const ZETTEL_KINDS = new Set([30041, 30818, 30040, 30023]);
	const containingApplicable = $derived(ZETTEL_KINDS.has(n.kind));
	const isZettel = $derived(ZETTEL_KINDS.has(n.kind));

	// Kind-aware label for the primary "Read" action.
	const readLabel = $derived(
		n.kind === 30040
			? 'Read publication'
			: n.kind === 32176
				? 'Listen'
			: n.kind === 30041
				? 'Read section'
				: n.kind === 30023
					? 'Read article'
					: n.kind === 30818
						? 'Read wiki page'
						: n.kind === 9802
							? 'Read highlight'
							: n.kind === 1111
								? 'Read comment'
								: 'Read event'
	);
	let containingIndexes: { id: string; pubkey: string; d_tag: string; title: string }[] = $state([]);

	// ===== Attached =====
	// What hangs off this event — the publication row (index this section /
	// recording / comment belongs to, with publisher + date) and one chip
	// per attached kind. Engine-bucketed (`GET /attached`); the first open
	// per document runs the ungated provenance round (the relays the
	// document came from), ⟳ runs the gated widening round. A chip with one
	// event opens that event's menu in place (breadcrumb back); with
	// several it unfolds a list.
	type AttGroup = 'comments' | 'highlights' | 'narration_index' | 'index' | 'narration_leaves';
	const ATT_CHIPS: { key: AttGroup; label: string; color: string; title: string }[] = [
		{ key: 'comments', label: 'comments', color: '#e8872b', title: 'NIP-22 comments on this event' },
		{ key: 'highlights', label: 'highlights', color: '#d4b400', title: 'NIP-84 highlights of this event' },
		{ key: 'narration_index', label: 'narration index', color: '#3cab5a', title: 'Kind-32176 narration indexes (Blossom piece-index roots) bound to the publication' },
		{ key: 'index', label: '30040 index', color: '#3b82f6', title: 'The publication index this event belongs to' },
		{ key: 'narration_leaves', label: 'audio', color: '#9b5de5', title: 'Kind-32176 narration leaves — one Blossom audio blob each' }
	];
	// What the publication itself contains: one chip per kind the engine found
	// walking its tree (`contents`), whatever the kinds are.
	const CONTENT_COLORS: Record<number, string> = {
		30040: '#3b82f6', 30041: '#2bb5a8', 30023: '#2bb5a8', 30818: '#7aa35a', 30817: '#7aa35a',
		21: '#e0527a', 22: '#e0527a', 34235: '#e0527a', 34236: '#e0527a', 20: '#c779d0', 1068: '#d08b4c'
	};
	const contentKey = (b: api.KindBucket) => `kind:${b.kind ?? '?'}`;
	const kindText = (b: api.KindBucket) =>
		b.kind === null ? 'not fetched' : (KIND_LABEL[b.kind] ?? b.name ?? `kind ${b.kind}`);
	/** Two kinds can share a name (video: 21 and 34235) — then the number tells. */
	const contentLabel = (b: api.KindBucket) => {
		const text = kindText(b);
		const twin = attached?.contents?.some((o) => o !== b && kindText(o) === text);
		return twin ? `${text} ${b.kind}` : text;
	};
	// Everything but identity lists can hang off, or sit in, a document.
	const NOT_ATTACHED = new Set([0, 3]);
	let attached = $state<api.AttachedResponse | null>(null);
	let attachedLoading = $state(false);
	/** The unfolded chip: an attached group, or `kind:<n>` for a content chip. */
	let attachedOpen = $state<string | null>(null);
	const attachedOpenList = $derived(attachedOpen ? attList(attachedOpen) : []);
	const attIsSelf = $derived(
		!!attached?.publication && attached.publication.id.toLowerCase() === n.id.toLowerCase()
	);

	$effect(() => {
		const currentId = n.id.toLowerCase();
		const coord = addrRef;
		const kind = n.kind;
		attached = null;
		attachedOpen = null;
		if (NOT_ATTACHED.has(kind)) return;
		const key = coord ?? currentId;
		const policy: 'local_only' | 'local_first' = attachedRound.has(key) ? 'local_only' : 'local_first';
		attachedRound.add(key);
		void loadAttached(currentId, coord, policy);
	});

	async function loadAttached(
		currentId: string,
		coord: string | null,
		policy: 'local_only' | 'local_first' | 'fetch_always'
	) {
		attachedLoading = true;
		try {
			const r = await api.getAttached(coord ? { coord, policy } : { id: currentId, policy });
			if (n.id.toLowerCase() !== currentId) return;
			attached = r;
		} catch (e) {
			console.warn('attached lookup failed:', e);
		} finally {
			if (n.id.toLowerCase() === currentId) attachedLoading = false;
		}
	}

	function refetchAttached() {
		void loadAttached(n.id.toLowerCase(), addrRef, 'fetch_always');
	}

	function attNav(ev: api.AttachedEvent) {
		pushBreadcrumb();
		pendingNavTarget = ev.id.toLowerCase();
		app.eventModalData = ev as NostrEvent;
	}

	function attList(key: string): api.AttachedEvent[] {
		if (key.startsWith('kind:')) return attached?.contents?.find((b) => contentKey(b) === key)?.events ?? [];
		return attached?.[key as AttGroup] ?? [];
	}

	function attClick(g: string) {
		const list = attList(g);
		if (list.length === 1) attNav(list[0]);
		else if (list.length > 1) attachedOpen = attachedOpen === g ? null : g;
	}

	// Hovering a highlight row says what hangs off it (annotations,
	// comments) — counts are asked for when the list unfolds.
	$effect(() => {
		const ids = attachedOpenList.filter((ev) => ev.kind === 9802).map((ev) => ev.id);
		if (ids.length) untrack(() => wantHighlightCounts(ids));
	});

	function attTag(ev: api.AttachedEvent, name: string): string | null {
		return ev.tags.find((t) => t[0] === name)?.[1] ?? null;
	}

	/** One-line label for an attached row, by kind. */
	function attLabel(ev: api.AttachedEvent): string {
		const clip = (t: string, len = 90) => {
			const s = t.replace(/\s+/g, ' ').trim();
			return s.length > len ? s.slice(0, len - 1) + '…' : s;
		};
		switch (ev.kind) {
			case 1111:
				return clip(ev.content) || '(empty comment)';
			case 9802:
				return `“${clip(ev.content)}”`;
			case 32176: {
				const children = ev.tags.filter((t) => t[0] === 'a').length;
				const voice = attTag(ev, 'voice');
				const base = attTag(ev, 'title') ?? attTag(ev, 'd') ?? 'narration';
				return `${base}${voice ? ` · ${voice}` : ''}${children ? ` · ${children} section${children === 1 ? '' : 's'}` : ''}`;
			}
			default:
				return attTag(ev, 'title') ?? attTag(ev, 'd') ?? (clip(ev.content) || shortHex(ev.id, 6, 4));
		}
	}

	$effect(() => {
		// Re-run when the event id changes. `event` is read inside the
		// async call below — capture it locally so the closure sees the
		// version that was current when this effect fired (avoids races
		// when the user clicks chips quickly).
		const currentEvent = event;
		const currentId = n.id.toLowerCase();
		containingIndexes = [];
		if (!containingApplicable) return;
		app.findContainingIndexes(currentEvent).then((r) => {
			// Drop stale results if the user navigated away in the meantime.
			if (n.id.toLowerCase() !== currentId) return;
			containingIndexes = r.indexes;
		});
	});

	// Clicking a containing publication recurses into *its* JSON within this
	// same modal — chained via the breadcrumb so the reader can climb the
	// reference graph one index at a time and step back down. The per-row
	// "read" button keeps the old escape-to-reader behaviour.
	function onRecurseContaining(idx: { id: string }) {
		pushBreadcrumb();
		pendingNavTarget = idx.id.toLowerCase();
		app.getEventForModal(idx.id);
	}

	function onReadContaining(idx: { pubkey: string; d_tag: string; title: string }) {
		onclose();
		onspawnreader?.(idx.pubkey, idx.d_tag, idx.title);
	}

	// ===== Primary actions =====

	// IMPORTANT — order matters here.  onclose() sets app.eventModalData
	// to null on the parent, which makes the `event` prop go null
	// synchronously in this component.  Anything that reads `event` or
	// `n` (the derived normalize(event)) after that point will crash —
	// normalize(null) throws on `'event_id' in input`.  So: snapshot
	// what we need into locals, run the action, *then* close.

	function onReadAction() {
		const kind = n.kind;
		const pubkey = n.pubkey;
		const id = n.id;
		const title = n.title;
		const d = dTag;
		onclose();
		if (kind === 32176 && d) {
			// A recording: the publication reader when the narrated document
			// is local, else the audio view of the kind-32176 tree.
			void app.openNarrationEvent(pubkey, d, title);
		} else if (kind === 30040 && d) {
			onspawnreader?.(pubkey, d, title);
		} else {
			onspawneventreader?.(id, title, kind);
		}
	}

	function onFindAction() {
		if (!dTag) return;
		const kind = n.kind;
		const pubkey = n.pubkey;
		const d = dTag;
		onclose();
		onfindcontaining?.(kind, pubkey, d);
	}

	function onInsertAction() {
		if (!isZettel) return;
		const ev = event;
		const mode = insertMode;
		onclose();
		oninsert?.(ev, mode);
	}

	// Ignore (hide) actions. `i p` hides this publication/event by id; `i n`
	// hides its author by pubkey (all their events). Both update the feed
	// optimistically via the shared app handlers and close the modal, since the
	// event the menu describes is now hidden. Un-hide from the `ignored` buffer.
	function onIgnorePublicationAction() {
		const id = n.id;
		const coord = addrRef ?? undefined;
		app.ignorePublication(id, coord);
		onclose();
	}
	function onIgnoreAuthorAction() {
		const pk = n.pubkey;
		app.ignoreAuthor(pk);
		onclose();
	}

	// Broadcast: re-send this already-signed event — and, if wanted, what is
	// connected to it (a publication's tree, its highlights / comments / …) —
	// to relays picked in the broadcast modal. Nothing is signed. Explicit,
	// per-event opt-in ([[project-publishing-philosophy]]); works in local
	// mode. The modal takes over, so the menu closes (one dialog at a time).
	function onBroadcastAction() {
		app.broadcastModal = {
			...(dTag ? { coord: `${n.kind}:${n.pubkey}:${dTag}` } : { id: n.id }),
			title: null
		};
		onclose();
	}

	// ===== Discussion actions: comment on / delete this event =====
	// The universal fallback (worksheet C4): (a c) comments on ANY event of
	// any kind — the engine routes coordinates / regular events / kind-1111
	// (which becomes a threaded reply) without the modal caring. (a d)
	// publishes a NIP-09 deletion request, own events only (worksheet B4).
	let commentOpen = $state(false);
	const isOwnEvent = $derived(
		!!app.identityStatus?.pubkey && n.pubkey === app.identityStatus.pubkey
	);

	function onCommentAction() {
		commentOpen = !commentOpen;
	}

	// Annotate — open the insertion composer anchored here (NKBIP-01
	// insertions). A 30040 is its own root; a 30041 roots at the publication
	// the reader had open (app.eventModalRoot), else at a containing index
	// found by the lookup above, else at itself (a standalone note).
	// A long-form document (30023 article, 30818 wiki, 30817 spec) is, like
	// a 30040, its own root.
	const LONGFORM_ROOTS = new Set([30023, 30818, 30817]);
	const canAnnotate = $derived(
		(n.kind === 30040 || n.kind === 30041 || LONGFORM_ROOTS.has(n.kind)) && !!addrRef
	);
	/** Where a note about this event belongs: a 30040 is its own root; a
	 *  30041 roots at the publication the reader had open (app.eventModalRoot),
	 *  else a containing index found by the lookup above, else itself (a
	 *  standalone note). Shared by Annotate and Ask. */
	function resolveAnchor(): {
		root: string;
		rootTitle: string | null;
		roots?: { coord: string; title: string | null }[];
		parent?: string;
		parentTitle?: string | null;
		parentEventId?: string;
	} | null {
		if (!canAnnotate || !addrRef) return null;
		if (n.kind === 30040 || LONGFORM_ROOTS.has(n.kind)) return { root: addrRef, rootTitle: n.title ?? null };
		const hint = app.eventModalRoot;
		// Several versions of one index are one root — dedupe by coordinate.
		const seen = new Set<string>();
		const roots: { coord: string; title: string | null }[] = [];
		for (const c of containingIndexes) {
			const coord = `30040:${c.pubkey}:${c.d_tag}`;
			if (seen.has(coord)) continue;
			seen.add(coord);
			roots.push({ coord, title: c.title || null });
		}
		let root: string;
		let rootTitle: string | null;
		if (hint && hint.coord !== addrRef) {
			root = hint.coord;
			rootTitle = hint.title;
		} else if (roots.length > 0) {
			root = roots[0].coord;
			rootTitle = roots[0].title;
		} else {
			root = addrRef;
			rootTitle = n.title ?? null;
		}
		return {
			root,
			rootTitle,
			roots: roots.length > 1 ? roots : undefined,
			parent: addrRef,
			parentTitle: n.title ?? null,
			parentEventId: n.id
		};
	}
	function onAnnotateAction() {
		const a = resolveAnchor();
		if (!a) return;
		app.insertionComposer = a;
		onclose();
	}
	// Ask — open the "ask for notes" window on this place (a local request
	// the user's agent answers; nothing is signed unless they choose to).
	function onAskAction() {
		const a = resolveAnchor();
		if (!a) return;
		// The section's own content, for the vocabulary output's word marking —
		// only from a full event; a SearchResult's preview is truncated to
		// 200 chars, so the window fetches the parent itself in that case.
		const full = !('event_id' in event) && n.kind === 30041;
		app.annotationRequest = full ? { ...a, content: n.content } : a;
		onclose();
	}

	// Edit — reopen one of my replaceable (NIP-01 kind 0/3, 10000–19999) or
	// addressable (30000–39999) events in the generic composer, tags and
	// content prefilled, so publishing replaces it. Publication indexes and
	// sections are excluded: the publication composer (reader toolbar
	// `edit`) owns those, snapshot semantics and all. (a e)
	const isReplaceableKind = $derived(
		n.kind === 0 ||
			n.kind === 3 ||
			(n.kind >= 10000 && n.kind < 20000) ||
			(n.kind >= 30000 && n.kind < 40000)
	);
	// Publications, sections and articles open in the composer instead —
	// for anyone signed in: your own republish in place, someone else's
	// become a fork + kind-818 merge request (Sign shows which).
	const COMPOSER_KINDS = new Set([30040, 30041, 30023, 30818, 30817]);
	const composerEdit = $derived(COMPOSER_KINDS.has(n.kind) && !!app.identityStatus?.pubkey);
	const canEdit = $derived(
		composerEdit || (isOwnEvent && isReplaceableKind && n.kind !== 30040 && n.kind !== 30041)
	);
	const editLabel = $derived(
		n.kind === 30041 ? 'Edit section' : n.kind === 30040 ? 'Edit publication' : 'Edit'
	);
	const editTitle = $derived(
		!composerEdit
			? "Edit this replaceable event's tags and content in the composer and publish the replacement (yours only)"
			: n.kind === 30041
				? isOwnEvent
					? 'Edit this section on its own — Sign republishes just this note'
					: 'Edit this section on its own — Sign publishes your copy of this note and sends the author a merge request'
				: n.kind === 30040
					? 'Edit the whole publication, every section unlocked'
					: isOwnEvent
						? 'Edit in the composer — Sign republishes it (same d)'
						: 'Edit in the composer — Sign publishes your copy (same d, NIP-54 fork) and sends the author a merge request'
	);
	let editLoading = $state(false);

	async function fullEvent(id: string): Promise<api.AttachedEvent | null> {
		try {
			const ev = (await api.getEvent(id, { policy: 'local_only' })).event as api.AttachedEvent | null;
			return ev && Array.isArray(ev.tags) && typeof ev.content === 'string' ? ev : null;
		} catch {
			return null;
		}
	}

	async function onComposerEdit() {
		editLoading = true;
		try {
			const ev = await fullEvent(n.id);
			if (!ev) {
				app.pushToast("This event isn't in your local store yet — fetch it first", 'info');
				return;
			}
			if (ev.kind === 30041) {
				let pub = attached?.publication && !attIsSelf ? attached.publication : null;
				if (!pub) {
					try {
						pub = (await api.getAttached({ id: ev.id, policy: 'local_only' })).publication;
					} catch {
						pub = null;
					}
				}
				// The publication is only placement (the edit's `index`); the
				// composer holds this one section, so a missing index is fine.
				const index = pub ? await fullEvent(pub.id) : null;
				onclose();
				app.editSectionInComposer(ev, index);
			} else if (ev.kind === 30040) {
				onclose();
				await app.editPublicationInComposer(ev);
			} else {
				onclose();
				app.editAtomicInComposer(ev);
			}
		} finally {
			editLoading = false;
		}
	}

	function onMergeRequestsAction() {
		const self = `${n.kind}:${n.pubkey}:${dTag}`;
		// A publication's requests include the ones on its sections.
		const children =
			n.kind === 30040 ? n.tags.filter((t) => t[0] === 'a' && t[1]).map((t) => t[1]) : [];
		onclose();
		app.mergeRequests = { targets: [self, ...children] };
	}

	async function onEditAction() {
		if (!canEdit || editLoading) return;
		if (composerEdit) return onComposerEdit();
		// Snapshot before closing (see the note above onReadAction). The
		// menu may hold a search result whose `content` is the truncated
		// preview, so the full event is fetched from the engine first.
		const id = n.id;
		const kind = n.kind;
		let tags = n.tags;
		let content = n.content;
		editLoading = true;
		try {
			const full = (await api.getEvent(id, { policy: 'local_only' })).event as {
				tags?: string[][];
				content?: string;
			} | null;
			if (full && Array.isArray(full.tags) && typeof full.content === 'string') {
				tags = full.tags;
				content = full.content;
			}
		} catch {
			// fall back to what the card carries
		} finally {
			editLoading = false;
		}
		onclose();
		app.eventComposer = { prefill: { kind, content, tags } };
	}

	// Shelve — put a publication index on one of my kind-30045 shelves.
	// Opens a picker row (my shelves + "new shelf…"); the engine derives
	// the next shelf version, we sign it, save local-first.
	const DEFAULT_SHELF = 'my-book-collection';
	const canShelve = $derived(n.kind === 30040 && !!dTag && !!app.identityStatus?.pubkey);
	let shelveOpen = $state(false);
	let myShelves = $state<ShelfSummary[]>([]);
	let shelvePick = $state(DEFAULT_SHELF);
	let shelving = $state(false);

	async function onShelveAction() {
		if (!canShelve) return;
		shelveOpen = !shelveOpen;
		if (shelveOpen) myShelves = await app.listMyShelves();
	}

	async function doShelve() {
		if (!addrRef || shelving) return;
		let target: string | null = shelvePick === DEFAULT_SHELF ? null : shelvePick;
		if (shelvePick === '__new__') {
			const title = await promptText({
				title: 'New bookshelf',
				placeholder: 'Shelf name',
				hint: 'A named kind-30045 shelf; the d-tag is derived from the name.',
				confirmLabel: 'Create'
			});
			if (!title) return;
			const d = await app.createShelf(title);
			if (!d) return;
			target = d;
			shelvePick = d;
		}
		shelving = true;
		const hint = (event as { relays?: string[] }).relays?.[0];
		const ok = await app.shelveBook(addrRef, target, hint);
		shelving = false;
		if (ok) shelveOpen = false;
	}

	// Delete: the broadcast picker in delete mode, rooted here — this event
	// and everything connected to it, nothing ticked; you pick which of
	// your events to retract and on which relays, with a count before
	// anything is signed (no browser dialog, never every publish relay).
	function onDeleteAction() {
		if (!isOwnEvent) return;
		app.broadcastModal = {
			...(dTag ? { coord: `${n.kind}:${n.pubkey}:${dTag}` } : { id: n.id }),
			title: null,
			mode: 'delete'
		};
		onclose();
	}

	function onModalKeydown(e: KeyboardEvent) {
		// The comment box is the one text input in the modal — while typing
		// in it, bare letters are text, not chords. Esc still bubbles from
		// the box's own handler (which closes the box, not the modal).
		const target = e.target as HTMLElement | null;
		if (target && (target.tagName === 'TEXTAREA' || target.tagName === 'INPUT')) return;
		if (e.key === 'Escape') {
			e.preventDefault();
			if (chordPrefix !== null) {
				chordPrefix = null;
				return;
			}
			onclose();
			return;
		}
		const k = e.key.toLowerCase();

		// In a prefix — dispatch and clear.
		if (chordPrefix === 'c') {
			chordPrefix = null;
			if (k === 'i' || k === 'e' || k === 'n') {
				e.preventDefault();
				copy(k === 'i' ? 'id' : k === 'e' ? 'nevent' : 'npub');
			} else if (k === 'a' && addrRef && dTag) {
				e.preventDefault();
				copy('naddr');
			}
			return;
		}
		if (chordPrefix === 'i') {
			chordPrefix = null;
			if (k === 'p') {
				e.preventDefault();
				onIgnorePublicationAction();
			} else if (k === 'n') {
				e.preventDefault();
				onIgnoreAuthorAction();
			}
			return;
		}
		if (chordPrefix === 'a') {
			chordPrefix = null;
			if (k === 'r') {
				e.preventDefault();
				onReadAction();
			} else if (k === 'f' && dTag) {
				e.preventDefault();
				onFindAction();
			} else if (k === 'i' && isZettel) {
				e.preventDefault();
				onInsertAction();
			} else if (k === 'b') {
				e.preventDefault();
				onBroadcastAction();
			} else if (k === 'c') {
				e.preventDefault();
				onCommentAction();
			} else if (k === 'n' && canAnnotate) {
				e.preventDefault();
				onAskAction();
			} else if (k === 'q' && canAnnotate) {
				e.preventDefault();
				onAnnotateAction();
			} else if (k === 's' && canShelve) {
				e.preventDefault();
				void onShelveAction();
			} else if (k === 'd' && isOwnEvent) {
				e.preventDefault();
				onDeleteAction();
			} else if (k === 'e' && canEdit) {
				e.preventDefault();
				void onEditAction();
			} else if (k === 'm' && isOwnEvent && COMPOSER_KINDS.has(n.kind) && dTag) {
				e.preventDefault();
				onMergeRequestsAction();
			}
			return;
		}
		if (chordPrefix === 'p') {
			chordPrefix = null;
			if (k === 'c') {
				e.preventDefault();
				app.togglePoolMembership(event, 'context');
			} else if (k === 'm') {
				e.preventDefault();
				app.togglePoolMembership(event, 'compose');
			} else if (k === 'r') {
				e.preventDefault();
				app.togglePoolMembership(event, 'held');
			} else if (k === 'i') {
				e.preventDefault();
				if (inPool) app.togglePoolReadonly(event);
			} else if (k === 'x') {
				e.preventDefault();
				if (inPool) app.dropFromPool(event);
			}
			return;
		}

		// Top-level — prefixes (c/a/p) and bare toggles (t/r). The modal
		// has no text inputs, so bare letters are safe.
		if (k === 'c') {
			e.preventDefault();
			chordPrefix = 'c';
		} else if (k === 'a') {
			e.preventDefault();
			chordPrefix = 'a';
		} else if (k === 'p') {
			e.preventDefault();
			chordPrefix = 'p';
		} else if (k === 'i') {
			e.preventDefault();
			chordPrefix = 'i';
		} else if (k === 't') {
			e.preventDefault();
			tagsOpen = !tagsOpen;
			if (tagsOpen) focusFirstTagChip();
		} else if (k === 'r') {
			e.preventDefault();
			rawOpen = !rawOpen;
		}
	}

	function focusModal(el: HTMLElement) {
		el.focus();
	}

	// Breadcrumb reset: when n.id changes, if it isn't the expected chained
	// target, the user came in via external nav (popover replay, fresh open)
	// and the breadcrumb is stale. The check runs after each prop change.
	$effect(() => {
		const id = n.id.toLowerCase();
		if (pendingNavTarget !== null && id === pendingNavTarget) {
			pendingNavTarget = null;
		} else if (pendingNavTarget === null && breadcrumb.length > 0) {
			const top = breadcrumb[breadcrumb.length - 1];
			// Back-step landed: do nothing (breadcrumb already trimmed).
			if (top.id === id) return;
			// External nav — chain is broken.
			breadcrumb = [];
		}
	});

	function pushBreadcrumb() {
		breadcrumb = [
			...breadcrumb,
			{ event, label: n.title ?? shortHex(n.id, 6, 4), id: n.id.toLowerCase() }
		];
	}

	function gotoBreadcrumb(idx: number) {
		if (idx < 0 || idx >= breadcrumb.length) return;
		const target = breadcrumb[idx];
		breadcrumb = breadcrumb.slice(0, idx);
		pendingNavTarget = target.id;
		app.eventModalData = target.event;
	}

	const KIND_LABEL: Record<number, string> = {
		0: 'profile',
		1: 'note',
		3: 'contacts',
		1111: 'comment',
		10002: 'relay list',
		30023: 'long-form',
		30040: 'publication index',
		30041: 'publication section',
		9802: 'highlight',
		30817: 'spec',
		30818: 'wiki page',
		30045: 'bookshelf',
		32176: 'narration',
		20: 'picture',
		21: 'video',
		22: 'short video',
		34235: 'video',
		34236: 'short video',
		1068: 'poll'
	};

	function formatTime(ts: number): string {
		return new Date(ts * 1000).toLocaleString();
	}

	function copyText(s: string, label = 'value'): void {
		try {
			navigator.clipboard?.writeText(s);
			app.pushToast(`${label} copied`, 'success');
		} catch {
			app.pushToast(`Couldn't copy ${label}`, 'error');
		}
	}

	// A search hit carries a 200-char `preview`, never the content — copy
	// the stored event's full content instead.
	async function copyContent(): Promise<void> {
		if (!('event_id' in event)) return copyText(event.content, 'Content');
		try {
			const full = (await api.getEvent(n.id, { policy: 'local_only' })).event as { content?: string } | null;
			if (full?.content != null) return copyText(full.content, 'Content');
		} catch {
			/* fall through */
		}
		app.pushToast("Couldn't load the full content to copy", 'error');
	}

	function shortHex(s: string, head = 8, tail = 6): string {
		if (s.length <= head + tail + 1) return s;
		return `${s.slice(0, head)}…${s.slice(-tail)}`;
	}

	// ===== Tag click dispatch =====

	type TagAction =
		| { kind: 'none' }
		| { kind: 'event'; eventId: string }
		| { kind: 'reader'; pubkey: string; d_tag: string; label: string | null }
		| { kind: 'addr-nonindex'; addr: string }
		| { kind: 'search'; query: string }
		/** An `r` tag holding a web URL — opens outward, never a filter. */
		| { kind: 'link'; url: string };

	function tagAction(tag: string[]): TagAction {
		if (!Array.isArray(tag) || tag.length < 1) return { kind: 'none' };
		const key = tag[0];
		const rawValue = tag[1] ?? '';
		const value = stripNostrPrefix(rawValue).trim();
		if (!value) return { kind: 'none' };

		if (key === 'e' || key === 'q' || key === 'note') {
			if (isHex64(value)) return { kind: 'event', eventId: value.toLowerCase() };
			return { kind: 'none' };
		}
		if (key === 'p') {
			if (!isHex64(value)) return { kind: 'none' };
			// The search parser accepts a bare 64-hex `by:` author filter, so we
			// query by hex directly — no client-side npub encoding needed.
			return { kind: 'search', query: `by:${value.toLowerCase()}` };
		}
		if (key === 'a') {
			const parts = value.split(':');
			if (parts.length < 3) return { kind: 'none' };
			const kind = Number(parts[0]);
			const pubkey = parts[1];
			const d_tag = parts.slice(2).join(':');
			if (!Number.isFinite(kind) || !isHex64(pubkey)) return { kind: 'none' };
			if (kind === 30040) {
				return { kind: 'reader', pubkey, d_tag, label: null };
			}
			return { kind: 'addr-nonindex', addr: value };
		}
		// An `r` tag holding a web URL is an outward link, not a filter.
		if (key === 'r' && /^https?:\/\//i.test(value)) return { kind: 'link', url: value };
		if (key === 'd') return { kind: 'search', query: `d:${quoteTagValue(value)}` };
		if (key === 't') return { kind: 'search', query: `t:${quoteTagValue(value)}` };
		// Generic tag filter — both single-char (NIP-01 short tags: `T`, `d`,
		// `L`, …) and multi-char names (author, client, imeta, alt, …) are
		// accepted by the parser (src/search.rs:506); single-letter names
		// filter at the NIP-01 layer, longer ones post-filter the local
		// store. A value with spaces is quoted (`T:"What's Up?"`); a
		// paragraph-length value (summary, alt) stays a plain chip.
		const validName = /^[A-Za-z][A-Za-z0-9_]*$/.test(key);
		const validValue = !value.startsWith('/') && value.length <= 120;
		if (validName && validValue) {
			return { kind: 'search', query: `${key}:${quoteTagValue(value)}` };
		}
		return { kind: 'none' };
	}

	/** Search-DSL spelling of a tag value: bare when it has no whitespace or
	 *  quotes, double-quoted otherwise. */
	function quoteTagValue(value: string): string {
		if (/^[^\s"]+$/.test(value)) return value;
		return `"${value.replace(/"/g, '\\"')}"`;
	}

	/** Chip label: opaque ids (the nanoid `d`, 64-hex refs) and long values
	 *  are shortened; the full value stays in the tooltip and the search. */
	function chipLabel(key: string, value: string): string {
		if (key === 'd') return value.length > 10 ? `${value.slice(0, 6)}…` : value;
		if (isHex64(value)) return `${value.slice(0, 8)}…`;
		return value.length > 40 ? `${value.slice(0, 38)}…` : value;
	}

	async function onTagClick(tag: string[]) {
		const action = tagAction(tag);
		if (action.kind === 'none') return;
		if (action.kind === 'event') {
			// Chained nav — keep modal open, swap content via getEventForModal.
			pushBreadcrumb();
			pendingNavTarget = action.eventId;
			app.getEventForModal(action.eventId);
			return;
		}
		if (action.kind === 'link') {
			askOpenLink(action.url);
			return;
		}
		if (action.kind === 'reader') {
			onclose();
			onspawnreader?.(action.pubkey, action.d_tag, action.label);
			return;
		}
		if (action.kind === 'addr-nonindex') {
			// Version-aware: query all kinds-by-pubkey-by-d, show newest in modal.
			const parts = action.addr.split(':');
			const k = Number(parts[0]);
			const pk = parts[1];
			const d = parts.slice(2).join(':');
			try {
				const resp = await api.queryEvents(
					[{ kinds: [k], authors: [pk], '#d': [d] }],
					'local_only'
				);
				const evts = (resp?.events ?? []) as NostrEvent[];
				evts.sort((a, b) => b.created_at - a.created_at);
				if (evts[0]) {
					pushBreadcrumb();
					pendingNavTarget = evts[0].id.toLowerCase();
					app.eventModalData = evts[0];
					app.pushHistoryEntry({
						kind: 'naddr',
						coord: { kind: k, pubkey: pk, d_tag: d },
						title: evts[0].tags.find((t) => t[0] === 'title')?.[1],
						lastRunAt: Date.now()
					});
				}
			} catch (e) {
				console.error('a-tag non-index lookup failed:', e);
			}
			return;
		}
		// search
		onclose();
		app.handleSearch(action.query, { scopeToMe: false });
	}

	// Tags shown in the chip block — exclude the title tag (already in the
	// header) and the d tag (rendered as the addr identifier above).
	// `title` is the header; `d` leads the row as a button — searching it
	// finds every version of this addressable event (and anything that
	// reuses the identifier).
	const tagChips = $derived([
		...n.tags.filter((t) => t[0] === 'd'),
		...n.tags.filter((t) => t[0] !== 'title' && t[0] !== 'd')
	]);

	// ===== Found on =====
	// Relays this event has been seen on / broadcast to. The modal can't
	// open without the event being locally cached, so the local-cache
	// chip is always present. Network relays come from `event.relays`
	// (only on full `NostrEvent`, not on `SearchResult` — that's by
	// design per the provenance plan). Insertion order from nostrdb is
	// preserved; no sort.
	const eventRelays = $derived(
		'event_id' in event ? [] : (event as NostrEvent).relays ?? []
	);
	const RELAY_COLLAPSE_THRESHOLD = 5;
	let relaysExpanded = $state(false);
	const visibleRelays = $derived(
		relaysExpanded || eventRelays.length <= RELAY_COLLAPSE_THRESHOLD
			? eventRelays
			: eventRelays.slice(0, RELAY_COLLAPSE_THRESHOLD)
	);
	const hiddenRelayCount = $derived(
		Math.max(0, eventRelays.length - visibleRelays.length)
	);

	// NIP-11 lookups for each chip — populated lazily on hover/focus so we
	// don't fire one fetch per relay just to render the modal. The
	// `getRelayInfo` helper dedups across components within the tab.
	let relayInfo: Record<string, Nip11Status> = $state({});
	function primeRelayInfo(url: string) {
		const key = normalizeRelayUrl(url);
		if (relayInfo[key]?.state === 'loaded' || relayInfo[key]?.state === 'loading') return;
		const s = getRelayInfo(url, (next) => {
			relayInfo = { ...relayInfo, [key]: next };
		});
		relayInfo = { ...relayInfo, [key]: s };
	}
	function relayTooltip(url: string): string {
		const status = relayInfo[normalizeRelayUrl(url)];
		if (!status || status.state === 'pending') return url;
		if (status.state === 'loading') return `${url}\n(loading NIP-11…)`;
		if (status.state === 'failed') return `${url}\n(NIP-11: ${status.error})`;
		const doc = status.doc;
		const parts: string[] = [url];
		if (doc.name) parts.push(doc.name);
		if (doc.description) parts.push(doc.description);
		if (doc.software) parts.push(doc.software + (doc.version ? ` ${doc.version}` : ''));
		return parts.join('\n');
	}
	// Open the relays buffer focused on the clicked relay — sets a
	// one-shot focus signal that RelaysBuffer consumes on mount/update
	// to expand and scroll that specific row into view.
	function openRelayInfo(url: string) {
		try {
			requestRelayFocus(url);
			getActiveStore().openBuffer({
				className: 'work',
				buffer: { id: 'relays', kind: 'relays', label: 'relays', kicker: 'config' }
			});
			onclose();
		} catch {
			copyText(url, 'relay url');
		}
	}
	function shortenRelay(url: string): string {
		return url.replace(/^wss?:\/\//, '').replace(/\/$/, '');
	}
</script>

<!-- svelte-ignore a11y_click_events_have_key_events -->
<div class="evm-backdrop" onclick={onclose} role="presentation">
	<div
		class="evm"
		onclick={(e) => e.stopPropagation()}
		onkeydown={onModalKeydown}
		role="dialog"
		tabindex="-1"
		use:focusModal
	>
		<header class="evm__header" data-tour="menu-header">
			<div class="evm__title-row">
				<span class="evm__title">{n.title ?? '[Untitled]'}</span>
				<span class="evm__kind">{KIND_LABEL[n.kind] ?? `kind ${n.kind}`}</span>
				<!-- Menu's own affordances, mirroring the mode-line / composer /
				     search W / ? pair: W tours the menu's sections, ? opens the
				     reference (chord keys + what each section does). -->
				<button
					class="affordance affordance--walkthrough"
					onclick={() => runTour('menu-overview')}
					title="Tour the event menu — copy, actions, pool, provenance"
					aria-label="Event menu walkthrough"
				>W</button>
				<button
					class="affordance affordance--help"
					onclick={openMenuHelp}
					title="Event menu reference — the chord keys and what each section does"
					aria-label="Event menu help"
				>?</button>
				<button class="evm__close" onclick={onclose} title="Close (Esc)">✕</button>
			</div>
			<div class="evm__meta">
				<ProfileName pubkey={n.pubkey} />
				<span class="evm__time">{formatTime(n.created_at)}</span>
			</div>
		</header>

		{#if breadcrumb.length > 0}
			<nav class="evm__crumbs" aria-label="In-modal navigation">
				{#each breadcrumb as crumb, i (crumb.id + ':' + i)}
					<button class="evm__crumb" onclick={() => gotoBreadcrumb(i)} title="Back to {crumb.label}">
						{crumb.label}
					</button>
					<span class="evm__crumb-sep">›</span>
				{/each}
				<span class="evm__crumb evm__crumb--current">{n.title ?? shortHex(n.id, 6, 4)}</span>
			</nav>
		{/if}

		{#if attached || attachedLoading}
			<section class="evm__section evm__att" data-tour="menu-attached">
				{#if attached?.publication && !attIsSelf}
					{@const pub = attached.publication}
					<button
						class="evm__att-pub"
						onclick={() => attNav(pub)}
						title="Open the {KIND_LABEL[pub.kind] ?? `kind ${pub.kind}`} this event belongs to"
					>
						<span class="evm__att-kind">{KIND_LABEL[pub.kind] ?? `kind ${pub.kind}`}</span>
						<span class="evm__att-title">{attTag(pub, 'title') ?? attTag(pub, 'd') ?? '[Untitled]'}</span>
					</button>
					<div class="evm__att-meta">
						<ProfileName pubkey={pub.pubkey} />
						<span class="evm__att-dim">· published {formatTime(pub.created_at)}</span>
					</div>
				{/if}
				<div class="evm__att-chips">
					{#each ATT_CHIPS as c (c.key)}
						{@const count = attached?.[c.key]?.length ?? 0}
						{#if !(c.key === 'index' && (n.kind === 30040 || count === 0))}
							<button
								class="evm__att-chip"
								class:evm__att-chip--open={attachedOpen === c.key}
								class:evm__att-chip--empty={count === 0}
								style="--att: {c.color}"
								disabled={count === 0}
								onclick={() => attClick(c.key)}
								title={count === 0 ? `${c.title} — none locally` : c.title}
							>
								<span class="evm__att-dot" aria-hidden="true"></span>
								{c.label}
								<span class="evm__att-n">{count}</span>
							</button>
						{/if}
					{/each}
					<span class="evm__copy-spacer"></span>
					{#if attached?.fetched_from?.length}
						<span class="evm__att-dim" title={attached.fetched_from.join('\n')}>via {attached.fetched_from.length} relay{attached.fetched_from.length === 1 ? '' : 's'}</span>
					{/if}
					<button
						class="evm__att-refresh"
						onclick={refetchAttached}
						disabled={attachedLoading}
						title="Fetch attached events from relays — the relays this document came from, then your general set (Confirm mode asks for the second)"
						aria-label="Fetch attached events"
					><RefreshIcon spinning={attachedLoading} /></button>
				</div>
				{#if attached?.contents?.length}
					<div class="evm__att-chips">
						<span class="evm__att-dim">in this publication</span>
						{#each attached.contents as b (contentKey(b))}
							{@const local = b.events.length}
							<button
								class="evm__att-chip"
								class:evm__att-chip--open={attachedOpen === contentKey(b)}
								class:evm__att-chip--empty={local === 0}
								style="--att: {CONTENT_COLORS[b.kind ?? -1] ?? '#8a8f98'}"
								disabled={local === 0}
								onclick={() => attClick(contentKey(b))}
								title="{b.kind === null ? 'Listed by event id' : `Kind ${b.kind}`} — {b.total} listed{b.missing ? `, ${b.missing} not fetched yet (⟳ fetches them)` : ''}"
							>
								<span class="evm__att-dot" aria-hidden="true"></span>
								{contentLabel(b)}
								<span class="evm__att-n">{b.missing && local ? `${local}/${b.total}` : b.total}</span>
							</button>
						{/each}
					</div>
				{/if}
				{#if attachedOpen && attachedOpenList.length > 0}
					<div class="evm__att-list">
						{#each attachedOpenList as ev (ev.id)}
							<button
								class="evm__att-row"
								onclick={() => attNav(ev)}
								title={ev.kind === 9802 && countsLabel(ev.id)
									? `${countsLabel(ev.id)} — open this highlight's menu`
									: "Open this event's menu"}
							>
								<span class="evm__att-rowwho"><ProfileName pubkey={ev.pubkey} /></span>
								<span class="evm__att-rowlabel">{attLabel(ev)}</span>
								<span class="evm__att-dim">{formatTime(ev.created_at)}</span>
							</button>
						{/each}
					</div>
				{/if}
			</section>
		{/if}

		<section class="evm__section" data-tour="menu-copy" class:evm__section--active={chordPrefix === 'c' || chordPrefix === 'i'}>
			<h3 class="evm__heading">
				<span class="evm__key evm__key--head" class:evm__key--active={chordPrefix === 'c'}>c</span>
				Copy as
			</h3>
			<div class="evm__copy-bar">
				<button
					class="evm__copy-pill"
					onclick={() => copy('id')}
					title="Copy hex id ({n.id})"
				>
					<span class="evm__key">i</span>
					<span class="evm__copy-label">id</span>
				</button>
				<button
					class="evm__copy-pill"
					onclick={() => copy('nevent')}
					title="Copy as nevent1… (bech32m event id)"
				>
					<span class="evm__key">e</span>
					<span class="evm__copy-label">nevent</span>
				</button>
				{#if addrRef && dTag}
					<button
						class="evm__copy-pill"
						onclick={() => copy('naddr')}
						title="Copy as naddr1… (bech32m {n.kind}:{shortHex(n.pubkey, 6, 4)}:{dTag})"
					>
						<span class="evm__key">a</span>
						<span class="evm__copy-label">naddr</span>
					</button>
				{/if}
				<button
					class="evm__copy-pill"
					onclick={() => copy('npub')}
					title="Copy author npub1… (bech32 pubkey)"
				>
					<span class="evm__key">n</span>
					<span class="evm__copy-label">npub</span>
				</button>
				<!-- Ignore (hide) — right-aligned, destructive. `i p` hides this
				     publication, `i n` hides its author. Two keycaps so the chord
				     reads unambiguously next to the single-key copy pills. -->
				<span class="evm__copy-spacer"></span>
				<button
					class="evm__copy-pill evm__copy-pill--danger"
					onclick={onIgnorePublicationAction}
					title="Hide this publication — drops it (and any re-published version) from the feed (undo in the ignored buffer)"
				>
					<span class="evm__key">i</span>
					<span class="evm__key">p</span>
					<span class="evm__copy-label">hide</span>
				</button>
				<button
					class="evm__copy-pill evm__copy-pill--danger"
					onclick={onIgnoreAuthorAction}
					title="Hide this author — ignore every event from this pubkey (undo in the ignored buffer)"
				>
					<span class="evm__key">i</span>
					<span class="evm__key">n</span>
					<span class="evm__copy-label">hide author</span>
				</button>
			</div>
		</section>

		<section class="evm__section" data-tour="menu-actions" class:evm__section--active={chordPrefix === 'a'}>
			<h3 class="evm__heading">
				<span class="evm__key evm__key--head" class:evm__key--active={chordPrefix === 'a'}>a</span>
				Actions
			</h3>
			<div class="evm__actions">
				<button class="evm__action" onclick={onReadAction}>
					<span class="evm__key">r</span>
					<span class="evm__action-label">{readLabel}</span>
				</button>
				{#if dTag}
					<button class="evm__action" onclick={onFindAction}>
						<span class="evm__key">f</span>
						<span class="evm__action-label">Find containing publications</span>
					</button>
				{/if}
				{#if isZettel}
					<button class="evm__action" onclick={onInsertAction}>
						<span class="evm__key">i</span>
						<span class="evm__action-label">Insert into compose</span>
					</button>
				{/if}
				<button
					class="evm__action"
					onclick={onBroadcastAction}
					title="Broadcast — re-send this signed event, and anything connected to it you tick, to relays you pick. Nothing is re-signed; works in local mode."
				>
					<span class="evm__key">b</span>
					<span class="evm__action-label">Broadcast…</span>
				</button>
				<button
					class="evm__action"
					class:evm__action--open={commentOpen}
					onclick={onCommentAction}
					title="Publish a NIP-22 comment scoped to this event"
				>
					<span class="evm__key">c</span>
					<span class="evm__action-label">Comment</span>
				</button>
				{#if canAnnotate}
					<button
						class="evm__action"
						onclick={onAskAction}
						title="Annotate this place: ask your agent for notes, a kasten, vocabulary definitions, or an answer to your question — a local request it answers over MCP; the same window as annotate mode"
					>
						<span class="evm__key">n</span>
						<span class="evm__action-label">Annotate</span>
					</button>
					<button
						class="evm__action"
						onclick={onAnnotateAction}
						title={n.kind === 30040
							? 'Write a note yourself and attach it to this publication — front matter, an appendix, or a margin note (NKBIP-01 insertion)'
							: 'Write a note yourself and attach it to this section — a post-it, or a page inserted before/after it (NKBIP-01 insertion)'}
					>
						<span class="evm__key">q</span>
						<span class="evm__action-label">Write a note</span>
					</button>
				{/if}
				{#if canShelve}
					<button
						class="evm__action"
						class:evm__action--open={shelveOpen}
						onclick={onShelveAction}
						title="Put this publication on one of your bookshelves (kind 30045)"
					>
						<span class="evm__key">s</span>
						<span class="evm__action-label">Shelve</span>
					</button>
				{/if}
				{#if canEdit}
					<button
						class="evm__action"
						onclick={onEditAction}
						disabled={editLoading}
						title={editTitle}
					>
						<span class="evm__key">e</span>
						<span class="evm__action-label">{editLoading ? 'Loading…' : editLabel}</span>
					</button>
				{/if}
				{#if isOwnEvent && COMPOSER_KINDS.has(n.kind) && dTag}
					<button
						class="evm__action"
						onclick={onMergeRequestsAction}
						title="Merge requests (kind 818) proposed for this event — review, merge or decline"
					>
						<span class="evm__key">m</span>
						<span class="evm__action-label">Merge requests</span>
					</button>
				{/if}
				{#if isOwnEvent}
					<button
						class="evm__action evm__action--danger"
						onclick={onDeleteAction}
						title="Delete — pick which of your events (this one and anything connected to it) to retract, and on which relays; NIP-09 deletion requests, signed only after you confirm"
					>
						<span class="evm__key">d</span>
						<span class="evm__action-label">Delete…</span>
					</button>
				{/if}
			</div>
			{#if shelveOpen}
				<div class="evm__shelve">
					<label class="evm__shelve-label" for="evm-shelf-pick">shelf</label>
					<select id="evm-shelf-pick" class="evm__shelve-pick" bind:value={shelvePick}>
						{#if !myShelves.some((s) => s.d_tag === DEFAULT_SHELF)}
							<option value={DEFAULT_SHELF}>my books</option>
						{/if}
						{#each myShelves as sh (sh.d_tag)}
							<option value={sh.d_tag}>{sh.d_tag === DEFAULT_SHELF ? 'my books' : (sh.title ?? sh.d_tag)} ({sh.count})</option>
						{/each}
						<option value="__new__">+ new shelf…</option>
					</select>
					<button class="evm__action evm__shelve-go" onclick={doShelve} disabled={shelving}>
						<span class="evm__action-label">{shelving ? 'Shelving…' : shelvePick === '__new__' ? 'Create & add' : 'Add'}</span>
					</button>
				</div>
			{/if}
			{#if commentOpen}
				<div class="evm__comment-box">
					<ReplyBox
						root={{ event_id: n.id, kind: n.kind, pubkey: n.pubkey }}
						placeholder="Comment on this {KIND_LABEL[n.kind] ?? `kind ${n.kind}`}…"
						autofocus
						compact
						onposted={() => (commentOpen = false)}
						oncancel={() => (commentOpen = false)}
					/>
				</div>
			{/if}
		</section>

		<!-- POOL — live view of the reference pool. The three squares show
		     which memberships this event currently has; clicking toggles
		     them on/off (creating the ContextItem on first touch).
		     Lock reflects the item's `readonly` and is only interactive
		     once the item is in the pool. Drop removes every flag and
		     gc()s the item out. -->
		<section class="evm__section" data-tour="menu-pool" class:evm__section--active={chordPrefix === 'p'}>
			<h3 class="evm__heading">
				<span class="evm__key evm__key--head" class:evm__key--active={chordPrefix === 'p'}>p</span>
				Pool
				{#if !inPool}
					<span class="evm__heading-meta">not in pool</span>
				{/if}
			</h3>
			<div class="evm__pool">
				<div class="evm__pool-members">
					<button
						class="evm__pool-sq"
						class:evm__pool-sq--on={inContext}
						onclick={() => app.togglePoolMembership(event, 'context')}
						title={inContext ? 'In context — click to remove' : 'Add to chat context'}
					>
						<span class="evm__key">c</span>
						<span class="evm__pool-box">{inContext ? '▣' : '▢'}</span>
						context
					</button>
					<button
						class="evm__pool-sq"
						class:evm__pool-sq--on={inCompose}
						onclick={() => app.togglePoolMembership(event, 'compose')}
						title={inCompose ? 'In compose — click to remove' : 'Add to compose'}
					>
						<span class="evm__key">m</span>
						<span class="evm__pool-box">{inCompose ? '▣' : '▢'}</span>
						compose
					</button>
					<button
						class="evm__pool-sq"
						class:evm__pool-sq--on={isHeld}
						onclick={() => app.togglePoolMembership(event, 'held')}
						title={isHeld ? 'Held in refs — click to release' : 'Hold in refs (no routing)'}
					>
						<span class="evm__key">r</span>
						<span class="evm__pool-box">{isHeld ? '▣' : '▢'}</span>
						refs
					</button>
				</div>
				<div class="evm__pool-state">
					<button
						class="evm__pool-lock"
						class:evm__pool-lock--locked={locked}
						class:evm__pool-lock--disabled={!inPool}
						onclick={() => inPool && app.togglePoolReadonly(event)}
						disabled={!inPool}
						title={!inPool
							? 'Lock applies once the item is in the pool'
							: locked
								? 'Imported — locked to source; click to claim'
								: 'Claimed — click to re-lock as imported'}
					>
						<span class="evm__key">i</span>
						<svg class="evm__lock" viewBox="0 0 16 16" aria-hidden="true">
							<rect x="3" y="7.2" width="10" height="6.8" rx="1.6" />
							<path
								class="evm__lock-shackle"
								d={locked
									? 'M5.5 7.2 V5 a2.5 2.5 0 0 1 5 0 V7.2'
									: 'M5.5 7.2 V5 a2.5 2.5 0 0 1 5 0'}
							/>
						</svg>
						{locked ? 'imported' : 'claimed'}
					</button>
					<button
						class="evm__pool-drop"
						class:evm__pool-drop--disabled={!inPool}
						onclick={() => inPool && app.dropFromPool(event)}
						disabled={!inPool}
						title={inPool ? 'Drop from every pool' : 'Nothing to drop'}
					>
						<span class="evm__key">x</span>
						drop
					</button>
				</div>
			</div>
		</section>

		<!-- FOUND ON — relays this event id has been seen on or successfully
		     broadcast to, plus a "Local cache" chip (always shown — the modal
		     can't open without the event being locally cached). Built from
		     `event.relays` (only present on full NostrEvent; absent on
		     SearchResult, deliberately). Order matches nostrdb insertion;
		     no sort. Collapsed past five chips with an "expand all" link. -->
		<section class="evm__section" data-tour="menu-found">
			<h3 class="evm__heading">
				Found on
				<span class="evm__heading-meta">
					{#if eventRelays.length === 0}
						(local cache only)
					{:else}
						({eventRelays.length + 1} {eventRelays.length + 1 === 1 ? 'source' : 'sources'})
					{/if}
				</span>
			</h3>
			{#if eventRelays.length === 0}
				<div class="evm__found-empty">
					<span class="evm__relay-chip evm__relay-chip--local" title="Locally cached only — not seen on any relay yet">
						<span class="evm__relay-dot"></span>
						Local cache
					</span>
					<span class="evm__placeholder">Only in local cache — not seen on any relay yet.</span>
				</div>
			{:else}
				<div class="evm__found-row">
					<span
						class="evm__relay-chip evm__relay-chip--local"
						title="This event is in the local nostrdb cache"
					>
						<span class="evm__relay-dot"></span>
						Local cache
					</span>
					{#each visibleRelays as url (url)}
						<button
							class="evm__relay-chip evm__relay-chip--remote"
							onclick={() => openRelayInfo(url)}
							onmouseenter={() => primeRelayInfo(url)}
							onfocus={() => primeRelayInfo(url)}
							title={relayTooltip(url)}
						>
							<span class="evm__relay-dot evm__relay-dot--remote"></span>
							{shortenRelay(url)}
						</button>
					{/each}
					{#if hiddenRelayCount > 0}
						<button
							class="evm__relay-more"
							onclick={() => (relaysExpanded = true)}
							title="Show every relay this event has been seen on"
						>+ {hiddenRelayCount} more</button>
					{:else if relaysExpanded && eventRelays.length > RELAY_COLLAPSE_THRESHOLD}
						<button
							class="evm__relay-more"
							onclick={() => (relaysExpanded = false)}
							title="Collapse to first {RELAY_COLLAPSE_THRESHOLD}"
						>show fewer</button>
					{/if}
				</div>
			{/if}
		</section>

		<section class="evm__section">
			<button class="evm__raw-toggle" onclick={() => (tagsOpen = !tagsOpen)}>
				<span class="evm__raw-arrow" class:open={tagsOpen}>{tagsOpen ? '▾' : '▸'}</span>
				<span class="evm__key evm__key--head">t</span>
				Tags <span class="evm__heading-meta">({tagChips.length})</span>
			</button>
			{#if tagsOpen}
				{#if tagChips.length === 0}
					<div class="evm__placeholder">No tags.</div>
				{:else}
					<!-- svelte-ignore a11y_no_noninteractive_element_interactions -->
					<div class="evm__chips" bind:this={tagsContainer} onkeydown={navTagChips} role="group">
						{#each tagChips as tag, i (i)}
							{@const action = tagAction(tag)}
							{@const value = tag.slice(1).join(' ')}
							<!-- Clicking a chip copies its value; the chip's own action
							     (search / open / read / link) sits on the ↗ beside it. -->
							<span class="evm__chip evm__chip--{tag[0]}">
								<button
									class="evm__chip-copy"
									onclick={() => copyText(value, `${tag[0]} tag`)}
									title="{tag[0]}: {value} — click to copy"
								>
									<span class="evm__chip-key">{tag[0]}</span>
									<span class="evm__chip-val">{chipLabel(tag[0], tag[1] ?? '')}</span>
								</button>
								{#if action.kind !== 'none'}
									<button
										class="evm__chip-go"
										onclick={() => onTagClick(tag)}
										aria-label={action.kind === 'link' ? 'Open link' : action.kind === 'search' ? 'Search for it' : 'Open'}
										title={action.kind === 'link' ? `open ${action.url}` : action.kind === 'search' ? `search ${action.query}` : 'open it'}
										>↗</button
									>
								{/if}
							</span>
						{/each}
					</div>
				{/if}
			{/if}
		</section>

		<!-- Only rendered when there are results — discovery when empty is
		     the "Find containing publications" action's job. -->
		{#if containingIndexes.length > 0}
			<section class="evm__section">
				<h3 class="evm__heading">
					Containing publications
					<span class="evm__heading-meta">({containingIndexes.length})</span>
				</h3>
				<div class="evm__containing">
					{#each containingIndexes as idx (idx.id)}
						<div class="evm__containing-row">
							<button
								class="evm__containing-btn"
								onclick={() => onRecurseContaining(idx)}
								title="View JSON for {idx.title} — climb to this index"
							>
								<span class="evm__containing-title">{idx.title}</span>
								<span class="evm__containing-dtag">{idx.d_tag}</span>
							</button>
							<button
								class="evm__containing-read"
								onclick={() => onReadContaining(idx)}
								title="Open {idx.title} in the reader"
							>read</button>
						</div>
					{/each}
				</div>
			</section>
		{/if}

		<section class="evm__section">
			<div class="evm__raw-head">
				<button class="evm__raw-toggle" onclick={() => (rawOpen = !rawOpen)}>
					<span class="evm__raw-arrow" class:open={rawOpen}>{rawOpen ? '▾' : '▸'}</span>
					<span class="evm__key evm__key--head">r</span>
					Raw JSON
				</button>
				<button
					class="evm__raw-copy"
					title="Copy the whole event as JSON"
					onclick={() => copyText(JSON.stringify(event, null, 2), 'Event JSON')}
				>copy event</button>
				{#if n.content}
					<button
						class="evm__raw-copy"
						title="Copy the event's content field"
						onclick={copyContent}
					>copy content</button>
				{/if}
			</div>
			{#if rawOpen}
				<pre class="evm__raw">{JSON.stringify(event, null, 2)}</pre>
			{/if}
		</section>
	</div>
</div>

<style>
	.evm-backdrop {
		position: fixed;
		/* Stop short of the modeline so the search-history pill stays
		   clickable while the modal is open. */
		inset: 0 0 var(--modeline-h, 0) 0;
		z-index: 100;
		background: var(--scrim);
		display: flex;
		align-items: center;
		justify-content: center;
	}

	.evm {
		background: var(--bg);
		border: 1px solid var(--border);
		border-radius: var(--radius);
		width: min(720px, 90vw);
		max-height: 80dvh;
		display: flex;
		flex-direction: column;
		/* One scroll container for the whole modal — sections flow at their
		   natural height; Raw JSON doesn't get a cramped scroll box of its
		   own (it's often tiny). */
		overflow-y: auto;
	}

	.evm__header {
		padding: 10px 14px;
		border-bottom: 1px solid var(--border);
	}

	.evm__title-row {
		display: flex;
		align-items: center;
		gap: 8px;
	}

	.evm__title {
		flex: 1;
		font-weight: 600;
		font-size: var(--t-sm);
		overflow: hidden;
		text-overflow: ellipsis;
		white-space: nowrap;
	}

	.evm__kind {
		font-size: var(--t-3xs);
		padding: 1px 6px;
		border-radius: 4px;
		background: var(--border);
		color: var(--fg-muted);
		text-transform: lowercase;
	}

	.evm__close {
		background: none;
		border: none;
		color: var(--fg-muted);
		cursor: pointer;
		font-size: var(--t-sm);
		padding: 2px 6px;
	}

	.evm__close:hover {
		color: var(--fg);
	}

	.evm__meta {
		display: flex;
		align-items: center;
		gap: 10px;
		margin-top: 4px;
		font-size: var(--t-2xs);
		color: var(--fg-muted);
	}

	/* Chained-nav breadcrumb. Each crumb is the title (or shortened id) of an
	   event we navigated away from via an e/q/a click. Click to pop back. */
	.evm__crumbs {
		display: flex;
		align-items: center;
		gap: 4px;
		padding: 6px 14px;
		border-bottom: 1px solid var(--border);
		background: color-mix(in srgb, var(--id-yours) 6%, transparent);
		font-size: var(--t-3xs);
		flex-wrap: wrap;
	}
	.evm__crumb {
		background: none;
		border: none;
		color: var(--id-yours);
		font-family: inherit;
		font-size: inherit;
		padding: 1px 4px;
		border-radius: var(--r-sm);
		cursor: pointer;
		max-width: 200px;
		overflow: hidden;
		text-overflow: ellipsis;
		white-space: nowrap;
	}
	.evm__crumb:hover {
		background: color-mix(in srgb, var(--id-yours) 18%, transparent);
	}
	.evm__crumb--current {
		color: var(--fg);
		cursor: default;
	}
	.evm__crumb--current:hover {
		background: none;
	}
	.evm__crumb-sep {
		color: var(--fg-muted);
		font-size: var(--t-xs);
	}

	.evm__section {
		padding: 10px 14px;
		border-bottom: 1px solid var(--border);
	}

	.evm__section:last-child {
		border-bottom: none;
	}

	.evm__heading {
		font-size: var(--t-3xs);
		text-transform: uppercase;
		letter-spacing: 0.06em;
		color: var(--fg-muted);
		margin-bottom: 6px;
		font-weight: 600;
	}
	.evm__heading-meta {
		color: var(--fg-muted);
		font-weight: 400;
	}

	.evm__placeholder {
		font-size: var(--t-2xs);
		color: var(--fg-muted);
		font-style: italic;
	}

	/* Containing publications block */
	.evm__containing {
		display: flex;
		flex-direction: column;
		gap: 4px;
		margin-bottom: 6px;
	}
	.evm__containing-row {
		display: flex;
		gap: 4px;
	}
	.evm__containing-btn {
		flex: 1;
		min-width: 0;
		display: flex;
		align-items: center;
		gap: 10px;
		background: none;
		border: 1px solid var(--border);
		border-radius: var(--r-sm);
		padding: 6px 10px;
		text-align: left;
		cursor: pointer;
		color: var(--fg);
		font-size: var(--t-2xs);
	}
	.evm__containing-btn:hover {
		background: color-mix(in srgb, var(--id-yours) 12%, transparent);
		border-color: var(--id-yours);
	}
	.evm__containing-read {
		flex-shrink: 0;
		background: none;
		border: 1px solid var(--border);
		border-radius: var(--r-sm);
		padding: 0 10px;
		cursor: pointer;
		color: var(--fg-muted);
		font-size: var(--t-3xs);
	}
	.evm__containing-read:hover {
		color: var(--id-yours);
		border-color: var(--id-yours);
	}
	.evm__containing-title {
		flex: 1;
		font-weight: 500;
		overflow: hidden;
		text-overflow: ellipsis;
		white-space: nowrap;
	}
	.evm__containing-dtag {
		font-family: var(--font-mono);
		font-size: var(--t-3xs);
		color: var(--fg-muted);
		max-width: 200px;
		overflow: hidden;
		text-overflow: ellipsis;
		white-space: nowrap;
	}
	/* Actions fill the section as one row of buttons that wraps onto a
	   second line when the set (read · find · insert · broadcast · comment ·
	   shelve · delete — up to seven at once) outgrows the modal. Each button
	   sizes to its label (`flex-basis: auto`, never shrinks below it) and
	   grows to share the leftover space on its line, so a label never spills
	   over its neighbour and a narrow window simply gets more rows. The Pool
	   config row (Phase B) sits below as a sibling. */
	.evm__actions {
		display: flex;
		flex-wrap: wrap;
		gap: 6px;
	}
	/* Shelve picker row — opens under the actions like the comment box. */
	.evm__shelve {
		display: flex;
		align-items: center;
		gap: 8px;
		margin-top: 8px;
	}
	.evm__shelve-label { font-family: var(--font-mono); font-size: var(--t-3xs); color: var(--fg-muted); }
	.evm__shelve-pick {
		flex: 1;
		min-width: 0;
		font-family: var(--font-mono);
		font-size: var(--t-xs);
		padding: 3px 6px;
		background: var(--panel-bg-soft);
		border: 1px solid var(--border);
		border-radius: var(--r-sm);
		color: var(--fg);
	}
	.evm__action.evm__shelve-go { flex: 0 0 auto; }
	.evm__action {
		flex: 1 1 auto;
		display: flex;
		align-items: center;
		justify-content: center;
		gap: 6px;
		background: none;
		border: 1px solid var(--border);
		border-radius: var(--r-sm);
		padding: 8px 6px;
		text-align: center;
		cursor: pointer;
		color: var(--fg);
		font-size: var(--t-2xs);
		line-height: 1.3;
	}
	.evm__action:hover {
		background: color-mix(in srgb, var(--id-yours) 12%, transparent);
		border-color: var(--id-yours);
	}
	.evm__action--open {
		border-color: var(--id-yours);
		color: var(--id-yours);
	}
	.evm__action--danger:hover {
		background: color-mix(in srgb, var(--danger) 12%, transparent);
		border-color: var(--danger);
		color: var(--danger);
	}
	.evm__comment-box {
		margin-top: 8px;
	}
	/* Keycap — small monochrome key hint used everywhere a chord key
	   exists (section headings, action buttons, copy pills, pool buttons).
	   `--head` is for section-heading keycaps; `--active` lights up while
	   that section's prefix is held. */
	.evm__action-key,
	.evm__key {
		flex-shrink: 0;
		font-family: var(--font-mono);
		font-size: var(--t-3xs);
		color: var(--fg-muted);
		border: 1px solid var(--border);
		border-radius: 3px;
		padding: 0 3px;
		line-height: 1.5;
	}
	.evm__key--head {
		font-size: var(--t-3xs);
		font-weight: 600;
	}
	.evm__key--active {
		color: var(--id-yours);
		border-color: var(--id-yours);
		background: color-mix(in srgb, var(--id-yours) 22%, transparent);
	}
	/* While a prefix is active, the relevant section gets a subtle tint
	   so it's obvious which sub-keys are now armed. */
	.evm__section--active {
		background: color-mix(in srgb, var(--id-yours) 5%, transparent);
	}

	/* Pool row — membership squares (left) + provenance lock & drop
	   (right). Static preview; Phase B wires it to the reference pool. */
	.evm__pool {
		display: flex;
		align-items: center;
		justify-content: space-between;
		gap: 8px;
		flex-wrap: wrap;
	}
	.evm__pool-members,
	.evm__pool-state {
		display: flex;
		gap: 6px;
	}
	.evm__pool-sq {
		display: flex;
		align-items: center;
		gap: 5px;
		background: none;
		border: 1px solid var(--border);
		border-radius: var(--r-sm);
		padding: 4px 9px;
		cursor: pointer;
		color: var(--fg-muted);
		font-size: var(--t-2xs);
	}
	.evm__pool-sq:hover {
		border-color: var(--id-yours);
	}
	.evm__pool-sq--on {
		color: var(--fg);
		border-color: var(--id-yours);
		background: color-mix(in srgb, var(--id-yours) 12%, transparent);
	}
	.evm__pool-box {
		font-size: var(--t-xs);
		line-height: 1;
		color: var(--id-yours);
	}
	.evm__pool-lock,
	.evm__pool-drop {
		background: none;
		border: 1px solid var(--border);
		border-radius: var(--r-sm);
		padding: 4px 9px;
		cursor: pointer;
		font-size: var(--t-3xs);
		color: var(--fg-muted);
	}
	.evm__pool-lock:hover,
	.evm__pool-drop:hover {
		border-color: var(--id-yours);
		color: var(--fg);
	}
	.evm__pool-lock {
		display: inline-flex;
		align-items: center;
		gap: 5px;
	}
	/* Imported (locked) gets the --id-imported accent so the state reads
	   at a glance; claimed falls back to the muted default. */
	.evm__pool-lock--locked {
		color: var(--id-imported);
		border-color: color-mix(in srgb, var(--id-imported) 45%, var(--border));
	}
	/* Lock/drop are nonsense until the item exists in the pool. We keep
	   them visible (so the keycaps stay legible) but render them as
	   clearly inert: muted text, dashed border, no pointer affordance. */
	.evm__pool-lock--disabled,
	.evm__pool-drop--disabled {
		opacity: 0.45;
		border-style: dashed;
		cursor: not-allowed;
	}
	.evm__pool-lock--disabled:hover,
	.evm__pool-drop--disabled:hover {
		border-color: var(--border);
		color: var(--fg-muted);
	}
	.evm__lock {
		width: 12px;
		height: 12px;
		flex-shrink: 0;
	}
	.evm__lock rect {
		fill: currentColor;
	}
	.evm__lock-shackle {
		fill: none;
		stroke: currentColor;
		stroke-width: 1.7;
	}

	/* Identifiers block — compact "Copy as" pill bar. Each pill is a
	   clipboard icon + format label; click copies that encoding to the
	   clipboard. Replaces the older per-row layout (id / addr / author
	   each on its own row with separate copy buttons). */
	.evm__copy-bar {
		display: flex;
		flex-wrap: wrap;
		gap: 6px;
	}
	.evm__copy-pill {
		display: inline-flex;
		align-items: center;
		gap: 4px;
		background: color-mix(in srgb, var(--id-yours) 10%, transparent);
		border: 1px solid color-mix(in srgb, var(--id-yours) 30%, transparent);
		color: var(--id-yours);
		font-family: var(--font-mono);
		font-size: var(--t-3xs);
		padding: 2px 8px;
		border-radius: var(--r-sm);
		cursor: pointer;
	}
	.evm__copy-pill:hover {
		background: color-mix(in srgb, var(--id-yours) 20%, transparent);
		border-color: var(--id-yours);
	}
	.evm__copy-pill:active {
		background: color-mix(in srgb, var(--id-yours) 30%, transparent);
	}
	.evm__copy-label {
		font-weight: 500;
	}

	/* Push the ignore pills to the right edge of the copy row. */
	.evm__copy-spacer {
		margin-left: auto;
	}
	/* Destructive ignore pills — red, to read as "hide / remove". */
	.evm__copy-pill--danger {
		background: color-mix(in srgb, var(--state-error) 10%, transparent);
		border-color: color-mix(in srgb, var(--state-error) 30%, transparent);
		color: var(--state-error);
	}
	.evm__copy-pill--danger:hover {
		background: color-mix(in srgb, var(--state-error) 20%, transparent);
		border-color: var(--state-error);
	}
	.evm__copy-pill--danger:active {
		background: color-mix(in srgb, var(--state-error) 30%, transparent);
	}

	/* Tag chips */
	.evm__chips {
		display: flex;
		flex-wrap: wrap;
		gap: 4px;
	}
	.evm__chip {
		display: inline-flex;
		align-items: center;
		gap: 4px;
		background: var(--border);
		color: var(--fg);
		border: 1px solid transparent;
		border-radius: var(--r-sm);
		padding: 2px 6px;
		font-family: var(--font-mono);
		font-size: var(--t-3xs);
		max-width: 100%;
	}
	.evm__chip-copy,
	.evm__chip-go {
		display: inline-flex;
		align-items: center;
		gap: 4px;
		min-width: 0;
		padding: 0;
		font: inherit;
		color: inherit;
		background: none;
		border: none;
		cursor: pointer;
	}
	.evm__chip:has(.evm__chip-copy:hover) {
		border-color: var(--id-yours);
	}
	.evm__chip-go {
		padding-left: 4px;
		border-left: 1px solid color-mix(in srgb, var(--fg-muted) 40%, transparent);
		color: var(--fg-muted);
	}
	.evm__chip-go:hover {
		color: var(--id-yours);
	}
	.evm__chip-key {
		color: var(--fg-muted);
		font-size: var(--t-3xs);
		font-weight: 600;
	}
	.evm__chip-val {
		overflow: hidden;
		text-overflow: ellipsis;
		white-space: nowrap;
		max-width: 240px;
	}
	/* Per-kind tints for the most common tags */
	.evm__chip--e .evm__chip-key,
	.evm__chip--q .evm__chip-key,
	.evm__chip--note .evm__chip-key { color: var(--id-yours); }
	.evm__chip--a .evm__chip-key { color: var(--id-imported); }
	.evm__chip--p .evm__chip-key { color: var(--id-remote); }
	.evm__chip--t .evm__chip-key,
	.evm__chip--d .evm__chip-key { color: var(--cyan); }

	/* Found on — relay provenance row. Local-cache chip is rendered
	   distinctly (no host, --id-local tint) from the network-relay chips.
	   Insertion order from nostrdb is preserved; no sort. */
	.evm__found-row {
		display: flex;
		flex-wrap: wrap;
		align-items: center;
		gap: 6px;
	}
	.evm__found-empty {
		display: flex;
		flex-wrap: wrap;
		align-items: center;
		gap: 8px;
	}
	.evm__relay-chip {
		display: inline-flex;
		align-items: center;
		gap: 6px;
		font-family: var(--font-mono);
		font-size: var(--t-3xs);
		padding: 2px 8px;
		border-radius: var(--r-sm);
		border: 1px solid var(--border);
		background: none;
		color: var(--fg);
		cursor: default;
		max-width: 100%;
	}
	.evm__relay-chip--remote {
		cursor: pointer;
		border-color: color-mix(in srgb, var(--id-remote, var(--id-yours)) 35%, transparent);
		background: color-mix(in srgb, var(--id-remote, var(--id-yours)) 8%, transparent);
		color: var(--id-remote, var(--fg));
	}
	.evm__relay-chip--remote:hover {
		border-color: var(--id-remote, var(--id-yours));
		background: color-mix(in srgb, var(--id-remote, var(--id-yours)) 18%, transparent);
	}
	/* Local-cache chip — distinct token so it never looks like a network
	   relay. Falls back to id-imported / id-yours if the local token is
	   missing in a given theme. */
	.evm__relay-chip--local {
		border-color: color-mix(in srgb, var(--id-local, var(--id-imported, var(--id-yours))) 45%, transparent);
		background: color-mix(in srgb, var(--id-local, var(--id-imported, var(--id-yours))) 10%, transparent);
		color: var(--id-local, var(--id-imported, var(--fg)));
	}
	.evm__relay-dot {
		display: inline-block;
		width: 6px;
		height: 6px;
		border-radius: 50%;
		background: var(--id-local, var(--id-imported, var(--fg-muted)));
	}
	.evm__relay-dot--remote {
		background: var(--id-remote, var(--id-yours));
	}
	.evm__relay-more {
		font-family: var(--font-mono);
		font-size: var(--t-3xs);
		padding: 2px 8px;
		border-radius: var(--r-sm);
		background: color-mix(in srgb, var(--accent, var(--id-yours)) 10%, transparent);
		border: 1px solid color-mix(in srgb, var(--accent, var(--id-yours)) 40%, transparent);
		color: var(--accent, var(--id-yours));
		cursor: pointer;
		font-weight: 600;
	}
	.evm__relay-more:hover {
		background: color-mix(in srgb, var(--accent, var(--id-yours)) 22%, transparent);
		border-color: var(--accent, var(--id-yours));
	}

	.evm__raw-head {
		display: flex;
		align-items: center;
		gap: 10px;
	}

	.evm__raw-toggle {
		background: none;
		border: none;
		color: var(--fg);
		cursor: pointer;
		font-size: var(--t-2xs);
		font-weight: 500;
		padding: 0;
		display: flex;
		align-items: center;
		gap: 6px;
	}

	.evm__raw-copy {
		font-family: var(--font-mono);
		font-size: var(--t-3xs);
		padding: 1px 8px;
		border: 1px solid var(--border);
		border-radius: var(--r-sm, 4px);
		background: transparent;
		color: var(--fg-muted, var(--fg));
		cursor: pointer;
	}
	.evm__raw-copy:hover {
		border-color: var(--accent, var(--id-yours));
		color: var(--accent, var(--id-yours));
	}

	.evm__raw-arrow {
		display: inline-block;
		font-size: var(--t-3xs);
	}

	.evm__raw {
		margin-top: 8px;
		font-family: var(--font-mono);
		font-size: var(--t-3xs);
		color: var(--fg-muted);
		white-space: pre-wrap;
		word-break: break-all;
	}

	/* ATTACHED — the publication row + one chip per attached kind. */
	.evm__att {
		display: flex;
		flex-direction: column;
		gap: 6px;
	}
	.evm__att-pub {
		display: flex;
		align-items: baseline;
		gap: 10px;
		min-width: 0;
		background: none;
		border: 1px solid var(--border);
		border-radius: var(--r-sm);
		padding: 5px 10px;
		text-align: left;
		cursor: pointer;
		color: var(--fg);
		font: inherit;
	}
	.evm__att-pub:hover {
		background: color-mix(in srgb, #3b82f6 12%, transparent);
		border-color: #3b82f6;
	}
	.evm__att-kind {
		flex-shrink: 0;
		font-size: var(--t-3xs);
		text-transform: uppercase;
		letter-spacing: 0.04em;
		color: #3b82f6;
	}
	.evm__att-title {
		flex: 1;
		min-width: 0;
		font-weight: 500;
		overflow: hidden;
		text-overflow: ellipsis;
		white-space: nowrap;
	}
	.evm__att-meta {
		display: flex;
		align-items: center;
		gap: 6px;
		padding: 0 10px;
		font-size: var(--t-xs);
	}
	.evm__att-dim {
		color: var(--fg-muted);
		font-size: var(--t-3xs);
		white-space: nowrap;
	}
	.evm__att-chips {
		display: flex;
		flex-wrap: wrap;
		align-items: center;
		gap: 6px;
	}
	.evm__att-chip {
		display: inline-flex;
		align-items: center;
		gap: 6px;
		background: color-mix(in srgb, var(--att) 10%, transparent);
		border: 1px solid color-mix(in srgb, var(--att) 55%, var(--border));
		border-radius: 999px;
		padding: 2px 10px 2px 7px;
		font-size: var(--t-xs);
		color: var(--fg);
		cursor: pointer;
		font-family: inherit;
	}
	.evm__att-chip:hover:not(:disabled),
	.evm__att-chip--open {
		background: color-mix(in srgb, var(--att) 22%, transparent);
		border-color: var(--att);
	}
	.evm__att-chip--empty {
		opacity: 0.45;
		cursor: default;
	}
	.evm__att-dot {
		width: 8px;
		height: 8px;
		border-radius: 50%;
		background: var(--att);
		flex-shrink: 0;
	}
	.evm__att-n {
		font-family: var(--font-mono);
		font-size: var(--t-3xs);
		color: var(--fg-muted);
	}
	.evm__att-refresh {
		background: none;
		border: 1px solid var(--border);
		border-radius: var(--r-sm);
		width: 24px;
		height: 22px;
		color: var(--fg-muted);
		cursor: pointer;
		font-size: var(--t-xs);
		display: inline-flex;
		align-items: center;
		justify-content: center;
		padding: 0;
	}
	.evm__att-refresh:hover:not(:disabled) {
		color: var(--id-yours);
		border-color: var(--id-yours);
	}
	.evm__att-list {
		display: flex;
		flex-direction: column;
		gap: 3px;
		max-height: 220px;
		overflow: auto;
	}
	.evm__att-row {
		display: flex;
		align-items: center;
		gap: 8px;
		min-width: 0;
		background: none;
		border: 1px solid var(--border);
		border-radius: var(--r-sm);
		padding: 4px 8px;
		text-align: left;
		cursor: pointer;
		color: var(--fg);
		font: inherit;
		font-size: var(--t-xs);
	}
	.evm__att-row:hover {
		background: color-mix(in srgb, var(--id-yours) 12%, transparent);
		border-color: var(--id-yours);
	}
	.evm__att-rowwho {
		flex-shrink: 0;
		max-width: 10em;
		overflow: hidden;
		text-overflow: ellipsis;
		white-space: nowrap;
	}
	.evm__att-rowlabel {
		flex: 1;
		min-width: 0;
		overflow: hidden;
		text-overflow: ellipsis;
		white-space: nowrap;
	}
</style>
