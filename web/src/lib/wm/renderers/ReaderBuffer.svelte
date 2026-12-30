<script module lang="ts">
	// The nonce of the last table→reader jump this module applied
	// (docs/annotations-table-contract.org). Module scope on purpose: a
	// reader that remounts after a buffer switch must not replay a jump it
	// already made, and a jump is never state — nothing renders from it.
	let appliedJumpNonce = 0;
	// Nonce of the last relink this reader reloaded for (module-scope: not
	// view state, and never a $state read inside the effect's async path).
	let appliedRelinkNonce = 0;
</script>

<script lang="ts">
	import RefreshIcon from '$lib/components/RefreshIcon.svelte';
	import { tick, untrack } from 'svelte';
	import * as api from '$lib/api';
	import { getAppState } from '$lib/state.svelte';
	import { annotationsBufferId } from '$lib/components/annotations/table-model';
	import ContinuousView from '$lib/components/ContinuousView.svelte';
	import PaginatedView from '$lib/components/PaginatedView.svelte';
	import FocusGraph, { type GraphNode } from '$lib/components/FocusGraph.svelte';
	import SectionCard from '$lib/components/SectionCard.svelte';
	import NoteView from '$lib/components/NoteView.svelte';
	import type { NostrEvent, SearchResult } from '$lib/types';
	import { isProseKind, isSlotAddr, tagFromEvent } from '$lib/types';
	import ProfileName from '$lib/components/ProfileName.svelte';
	import PoolStateBadges from '$lib/components/PoolStateBadges.svelte';
	import { getActiveStore, type NavAction } from '../buffer-store.svelte';
	import { onStoreEvent, concernsRoot, type StoreEvent } from '$lib/store-events.svelte';
	import { shell } from '../shell.svelte';
	import { DEFAULT_TREE_DEPTH, rememberDepth, rememberedDepth } from '$lib/reader-depth';
	import { layers, bindMimetype, bindPublication, setHideMarkers } from '$lib/layers/store.svelte';
	import { LAYERS, SOURCE_ID, layerById, formatLabel } from '$lib/layers/registry';
	import { resolveLayer, type LayerPick } from '$lib/layers/resolve';
	import { mobileNav } from '../mobile-nav.svelte';
	import { ResolutionTracker } from '$lib/nostr/resolution-progress.svelte';
	import { findAnchor, revealAnchor, utf8ToUtf16, type AnchorEntry } from '$lib/reader/xref';
	import type {
		LazySection,
		NAddr,
		PubLoadEvent,
		EventCard,
		PublicationDetail,
		TagEntry,
		ViewMode,
		ContextItem
	} from '$lib/types';
	import type { Buffer } from '../types';
	import { sectionState, segmentSections } from '$lib/compose/state';
	import { threadContainsId, type ThreadNode } from '$lib/discussions/thread';
	import {
		highlightFromEvent,
		highlighterFromTags,
		type Highlight,
		type Highlighter
	} from '$lib/discussions/highlights';
	import { highlighterChoice } from '$lib/discussions/highlighter-choice.svelte';
	import { identityCanSign } from '$lib/identity/signer';
	import CommentThread from '$lib/components/CommentThread.svelte';
	import ReplyBox from '$lib/components/ReplyBox.svelte';
	import HighlightCapture from '$lib/components/HighlightCapture.svelte';
	import ReadingControls from '$lib/components/ReadingControls.svelte';
	import HighlightList from '$lib/components/HighlightList.svelte';
	import NarrationDrawer from '$lib/components/NarrationDrawer.svelte';
	import NarrationControls from '$lib/components/NarrationControls.svelte';
	import * as nar from '$lib/narration.svelte';
	import * as history from '$lib/history.svelte';
	import CoverImage from '$lib/components/CoverImage.svelte';
	import { readerActions } from '$lib/wm/reader-actions';
	import HighlightsDrawer, {
		type DrawerHighlight
	} from '$lib/components/HighlightsDrawer.svelte';
	import { prefetchAuthors, refreshAuthors } from '$lib/discussions/authors.svelte';

	let { buffer }: { buffer: Buffer } = $props();

	const app = getAppState();

	// Aggregate nostrdown reference-resolution progress across this reader's
	// sections (each RichContent reports in via the `resolution` prop). Drives the
	// "N/M refs" indicator so a reference-heavy document shows it's still resolving
	// — the not-local embeds fetch from relays and can take a while.
	const resolution = new ResolutionTracker();
	const store = getActiveStore();

	// ── Reading place ───────────────────────────────────────────────────
	// The renderer unmounts on every buffer switch, so everything below that
	// isn't derivable from the events — where you were (mode, section, the
	// refocus breadcrumbs), how deep the tree is loaded, and which nested
	// indexes / drawers you opened — is parked in store.bufferState on
	// teardown and re-seeded here on the next mount. Emacs save-place, per
	// publication. Ephemeral view state, owned by the frontend by design.
	type ReaderViewState = {
		viewMode: ViewMode;
		currentSection: number;
		treeDepth: number;
		focusStack: FocusCrumb[];
		focusMarker: number;
		visitLog: FocusCrumb[];
		visitIndex: number;
		outlineExpanded: Record<string, boolean>;
		continuousExpanded: Record<string, boolean>;
		summaryOpen: boolean;
		publicationThreadsOpen: boolean;
		treeOpen: boolean;
		toolsOpen: boolean;
		/** The reader asked for this publication's annotations once — a
		 *  remount re-reads them from the local store (no relay pull). */
		insertionsLoaded: boolean;
		insertionsScope: 'mine' | 'anyone';
		/** Which tools-sheet sections are expanded (actions by default). */
		toolsSecs?: Record<string, boolean>;
		/** Rendering-layer pick for this buffer: undefined = automatic (declared
		 *  format + bindings), null = source, else a layer id. Un-promoted, so
		 *  it lives with the other view state and dies with the buffer. */
		layerPick?: LayerPick;
		/** Pixel offsets of the two scrollers (the reader's content column and
		 *  the scroll view's own container — whichever one actually scrolls in
		 *  the current layout). Tracked live: a torn-down element reads 0. */
		scroll: { content: number; continuous: number };
		/** The highlights drawer: open, its filters, which authors are
		 *  expanded and where the keyboard cursor was — so moving to another
		 *  window (which unmounts this renderer) and back loses nothing. */
		hl?: {
			open: boolean;
			labelFilter: string | null;
			hidden: string[];
			showOld: boolean;
			expanded: string[];
			cursor: string | null;
		};
	};
	// Plain object, not $state — nothing renders from it; it is written on
	// every scroll event and read once, in the teardown below.
	const scrollTops = { content: 0, continuous: 0 };
	// svelte-ignore state_referenced_locally
	const savedView = store.bufferState.get(buffer.id) as ReaderViewState | undefined;
	// Park the view state. Runs on teardown — and explicitly before a split
	// (`openTable`), because replacing this leaf with a split node mounts
	// the new reader instance before the old one tears down, so the
	// teardown save would land after the remount had already read it.
	function saveView() {
		store.bufferState.set(buffer.id, {
			viewMode,
			currentSection,
			treeDepth,
			focusStack: $state.snapshot(focusStack),
			focusMarker,
			visitLog: $state.snapshot(visitLog),
			visitIndex,
			outlineExpanded: $state.snapshot(outlineExpanded),
			continuousExpanded: $state.snapshot(continuousExpanded),
			summaryOpen,
			publicationThreadsOpen,
			treeOpen,
			toolsOpen,
			insertionsLoaded,
			insertionsScope,
			toolsSecs: { ...toolsSecs },
			layerPick,
			scroll: { ...scrollTops },
			hl: {
				open: drawerOpen,
				labelFilter: hlLabelFilter,
				hidden: [...hlHiddenAuthors],
				showOld: hlShowOld,
				expanded: [...hlExpanded],
				cursor: hlCursor
			}
		} satisfies ReaderViewState);
	}
	$effect(() => {
		return () => saveView();
	});

	let publication = $state<PublicationDetail | null>(null);
	let pristineSections = $state<LazySection[]>([]);

	// Walkthrough: the reader tour (reader-open → menu → edit) is opt-in only —
	// it's declared as this buffer kind's `tour` in the WM registry and runs
	// from the mode-line W, never auto-thrown on every publication load.

	// Cross-publication navigation has two axes.
	//
	// `focusStack` is the *breadcrumb*: an append-only list of the distinct
	// 30040 indexes ever focused, in first-visit order. `focusMarker` points
	// at the current focus — not necessarily the tail, since cycling back to
	// an already-visited index just moves the marker. Crumbs past the marker
	// are the loop tail, reachable ahead of the current focus.
	type FocusCrumb = { pubkey: string; d_tag: string; title: string };
	let focusStack = $state<FocusCrumb[]>(savedView?.focusStack ?? []);
	let focusMarker = $state(savedView?.focusMarker ?? 0);
	// `visitLog` is the *temporal* axis: every focus in entry order, revisits
	// included. `Prev Level` steps `visitIndex` back through it. There is no
	// Next — inward movement is the refocus action, not a forward step.
	let visitLog = $state<FocusCrumb[]>(savedView?.visitLog ?? []);
	let visitIndex = $state(savedView?.visitIndex ?? 0);
	// The accumulated 30040 reference graph behind the graph panel. Every
	// index event seen — across all focuses and depths — merges in here and
	// is never dropped, so the panel shows the structure discovered so far
	// and grows as depth rises or sub-publications are refocused into.
	// Keyed by addrKey (`kind:pubkey:d_tag`).
	let focusGraph = $state<Record<string, GraphNode>>({});
	let graphOpen = $state(false);
	// Target eager-expansion depth: how many levels of the tree are *fully*
	// loaded. `treeDepth` N loads levels 0..N-1 and leaves level N as d-tag
	// preview stubs — so the engine is asked for `treeDepth - 1` (its
	// `max_depth` counts the deepest fully-loaded level). Minimum 1: level 0
	// (the focused index itself) is always loaded.
	const MAX_DEPTH = 6;
	// The buffer's own view state first, else the depth last chosen for this
	// publication on this device (reader-depth.ts), else the default.
	// svelte-ignore state_referenced_locally
	const depthCoord = (() => {
		const a = parseBufferId(buffer.id);
		return a && a.kind === 30040 ? `30040:${a.pubkey}:${a.dTag}` : null;
	})();
	let treeDepth = $state(
		savedView?.treeDepth ?? (depthCoord ? rememberedDepth(depthCoord) : undefined) ?? DEFAULT_TREE_DEPTH
	);
	// Depth the current focus's tree has actually been streamed to. Lowering
	// `treeDepth` at or below this is a no-op — the deeper tree stays loaded
	// and ready, so no re-stream and no counter reset.
	let loadedDepth = $state(-1);
	// True while an SSE stream is actively loading the tree.
	let loaderRunning = $state(false);
	// Bumped on every fresh load (buffer change / refocus / breadcrumb /
	// depth change) so events from a superseded stream are discarded.
	let loadGeneration = 0;
	// The in-flight publication SSE stream — closed to abort the engine loader.
	let streamSource: EventSource | null = null;
	// Per-event load counter for the modeline: `resolvedCount` (i) is events
	// resolved so far; `knownCount` (N) is the in-horizon total, climbing as
	// indexes reveal their `a`-tag children. `loadingPath` is the truncated
	// root->node name path of the most recently resolved node.
	let resolvedCount = $state(0);
	let knownCount = $state(0);
	// `displayedCount` is `resolvedCount` ramped — it steps toward the real
	// count a chunk per frame, so a fast DB burst (~40 events resolved in one
	// frame) reads as a smooth climb rather than a jump. On a slow relay load
	// it just tracks the real count 1:1.
	let displayedCount = $state(0);
	let loadingPath = $state('');
	// Per-focus result cache, keyed by publication address. Refocusing into a
	// sub-publication and breadcrumbing back restores instantly from here
	// instead of re-streaming — stepping back out must not re-fetch. Only
	// completed loads are cached.
	type FocusCacheEntry = {
		publication: PublicationDetail;
		sections: LazySection[];
		/** Depth this focus's tree was streamed to. */
		loadedDepth: number;
	};
	const focusCache = new Map<string, FocusCacheEntry>();
	const focusKey = (pubkey: string, d_tag: string) => `${pubkey}:${d_tag}`;
	// A node in the streamed tree, keyed by addr; assembled as events arrive.
	type StreamNode = {
		addr: NAddr;
		title: string | null;
		/** summary/description tag off an index event — only the root's is
		 *  surfaced (the reader's summary drawer). */
		summary?: string | null;
		/** The index event's cover — only the root's is shown (title card). */
		image?: string | null;
		isIndex: boolean;
		content: string | null;
		/** addr-keys of children, in tree order (from the index event). */
		childKeys: string[];
		/** addr-key of the parent index — set when the parent is processed.
		 *  Lets the modeline show the root->node name path of a loading node. */
		parentKey?: string;
		status: 'pending' | 'loaded' | 'error';
		error?: string;
		/** Outward web links (http(s) `r` tags), engine-derived per leaf. */
		links?: string[];
		/** Provenance pulled from the matching PubLoadEvent. Stays undefined
		 *  for stub children (the index event named them but their own
		 *  Leaf/Index hasn't streamed yet) — PoolStateBadges suppresses the
		 *  pill on undefined so half-loaded rows don't lie. */
		relays?: string[];
		signed?: boolean;
		/** NIP-54 fork marker on this node's index event (Leaf nodes never
		 *  set it — the marker only lives on 30040 index events). */
		forked?: boolean;
		/** Engine-resolved content format (own `m` tag, else inherited from the
		 *  nearest enclosing index) — drives the rendering-layer decision. */
		effectiveFormat?: string | null;
		formatSource?: 'own' | 'kind' | 'inherited' | 'none';
		/** Explicit AsciiDoc anchors (UTF-8 byte offsets) off the leaf event —
		 *  carried onto the section so a `<<id>>` can find its target. */
		anchors?: AnchorEntry[];
		eventId?: string | null;
		card?: EventCard | null;
	};
	// Two reading modes — paged (one section per page) and scroll
	// (continuous). The outline view is gone (2026-09-11): the § toc
	// drawer is the outline. Default to paged; `?highlight=<id>` keeps
	// paged so the highlight overlay is visible right away.
	let viewMode = $state<ViewMode>(savedView?.viewMode ?? 'paginated');
	let currentSection = $state(savedView?.currentSection ?? 0);
	// The continuous view's expanded-index set, lifted here (bind:expanded)
	// so it survives with the rest of the reading place.
	let continuousExpanded = $state<Record<string, boolean>>(savedView?.continuousExpanded ?? {});
	let loading = $state(true);
	// Secondary line under "Loading…" while a standalone event/addressable
	// falls through the local cache to a relay round-trip.
	let loadingStatus = $state<string | null>(null);
	let error = $state<string | null>(null);

	// NIP-22 comments + NIP-84 highlights referencing each event. Keyed by
	// the `a` tag value (kind:pubkey:d-tag). Populated in two phases: a
	// fast local_only query for instant indicators, then if online a
	// fetch_always query to pick up new events from connected relays.
	let discussionCounts = $state<Record<string, api.DiscussionCount>>({});
	let discussionSource = $state<{ local_count: number; relay_count: number } | null>(null);
	let discussionLoading = $state(false);
	let discussionRefreshedAt = $state<number | null>(null);

	// Full discussion-event payloads keyed by section addr (kind:pk:dtag).
	// Comments and highlights both land here; downstream renderers split
	// by event.kind. Populated alongside discussionCounts so the reader's
	// inline threads stay in sync with the badges.
	let discussionEvents = $state<Record<string, api.DiscussionEvent[]>>({});

	const loadingPromises = new Map<number, Promise<void>>();

	function addrKey(addr: { kind: number; pubkey: string; d_tag: string }): string {
		return `${addr.kind}:${addr.pubkey}:${addr.d_tag}`;
	}

	function publicationAddresses(): string[] {
		if (!publication) return [];
		const keys = new Set<string>();
		keys.add(addrKey(publication.addr));
		for (const s of pristineSections) keys.add(addrKey(s.addr));
		return Array.from(keys);
	}

	async function loadDiscussionCounts(
		policy: 'local_only' | 'local_first' | 'fetch_always',
		options: { bypassOffline?: boolean } = {}
	) {
		const addrs = publicationAddresses();
		if (addrs.length === 0) return;
		try {
			// Pull the full event payloads so we can render inline threads,
			// plus the engine's per-address badge tallies (resp.counts) in the
			// same round trip. The badge counts are NOT re-derived here — the
			// engine reduces the same event set it returns (api.rs
			// tally_discussion_counts), so there's one source of truth.
			const resp = await api.getDiscussionList({
				addresses: addrs,
				kinds: [1111, 9802],
				policy,
				bypassOffline: options.bypassOffline,
				limit: 500,
				threaded: true
			});
			// Group the returned events by referenced address for inline thread
			// rendering (view concern). Tag scan is grouping-only; the counts
			// come pre-computed from the engine.
			const byAddr: Record<string, api.DiscussionEvent[]> = {};
			for (const a of addrs) byAddr[a] = [];
			const addrSet = new Set(addrs);
			for (const ev of resp.events) {
				const matched = new Set<string>();
				for (const tag of ev.tags) {
					if (!tag || tag.length < 2) continue;
					if (tag[0] !== 'a' && tag[0] !== 'A') continue;
					const value = tag[1];
					if (addrSet.has(value)) matched.add(value);
				}
				for (const m of matched) byAddr[m].push(ev);
			}
			discussionEvents = byAddr;
			hlPlacement = resp.highlight_placement ?? {};
			void loadHighlightAttached(
				resp.events.filter((ev) => ev.kind === 9802).map((ev) => ev.id)
			);
			// Per-section thread forests, built engine-side (threaded: true).
			threadsBySection = resp.threads_by_address ?? {};
			discussionCounts = resp.counts;
			discussionSource = resp.source;
			discussionRefreshedAt = Date.now();

			// Kick a debounced prefetch for every distinct discussion
			// author so names land in the profile cache without us
			// blocking on it. The drawer and inline threads pick them up
			// reactively via getAuthorDisplayName.
			const authors = new Set<string>();
			for (const ev of resp.events) authors.add(ev.pubkey);
			if (authors.size > 0) prefetchAuthors([...authors]);

			console.debug('[ReaderBuffer] discussions loaded', {
				policy,
				requested: addrs.length,
				events: resp.events.length,
				authors: authors.size,
				source: resp.source
			});
		} catch (e) {
			console.warn('[ReaderBuffer] discussion load failed', e);
		}
	}

	// Post-success refresh: the engine ingested the new event before
	// responding, so a local-only refetch already includes it — instant,
	// no relay round-trip, threading stays engine-side.
	function refreshDiscussionsLocal() {
		void loadDiscussionCounts('local_only');
	}

	// --- NKBIP-01 insertions: loaded on demand, pointing at their anchor ---
	// Never part of the tree stream (decision-insertions-load-on-demand):
	// "load annotations" runs the engine's #A pass (Confirm-gated when it
	// reaches relays); each result carries its anchor so the views can hang
	// it under the right section. A note whose coordinate is already in the
	// index has been promoted — it renders as a section, not a card.
	let insertions = $state<api.LoadedInsertion[]>([]);
	let insertionsLoaded = $state<boolean>(savedView?.insertionsLoaded ?? false);
	let insertionsScope = $state<'mine' | 'anyone'>(savedView?.insertionsScope ?? 'mine');
	let insertionsLoading = $state(false);
	let insertionsQuery = $state<string | null>(null);
	// Plain (non-reactive) bookkeeping for the loaders. The effects that
	// trigger a load must never read state the load writes — an async
	// loader called from an effect that also tracks its outputs re-fires on
	// every write and floods the engine (the 2026-09 query-flood lesson;
	// reproduced here as hundreds of /insertions/load calls per second).
	const insBook = { inflight: false, loaded: savedView?.insertionsLoaded ?? false };
	const insertionsByParent = $derived.by(() => {
		const indexed = new Set(pristineSections.map((x) => addrKey(x.addr)));
		const m: Record<string, api.LoadedInsertion[]> = {};
		for (const i of insertions) {
			if (indexed.has(i.coordinate)) continue;
			// A signed annotation request is a 30041 too, but it is drawn by
			// RequestCard from the merged request list — never a pending note.
			if (i.role === 'request') continue;
			(m[i.anchor.parent] ??= []).push(i);
		}
		return m;
	});
	const pendingInsertionCount = $derived(
		Object.values(insertionsByParent).reduce((n, l) => n + l.length, 0)
	);
	function insertionsForSection(addr: { kind: number; pubkey: string; d_tag: string }) {
		return insertionsByParent[addrKey(addr)] ?? [];
	}
	const rootInsertions = $derived.by(() => {
		if (!publication) return { before: [], after: [] };
		const tops = insertionsByParent[addrKey(publication.addr)] ?? [];
		return {
			before: tops.filter((i) => i.anchor.placement === 'before'),
			after: tops.filter((i) => i.anchor.placement !== 'before')
		};
	});
	// "mine" = the user's key + the assistant's, resolved at call time, plus
	// whoever answered a request on this publication (the answerer's key is
	// recorded on the answer, so the notes stay reachable after the assistant
	// identity changes or a restart drops it). An empty list means anyone.
	async function insertionAuthors(): Promise<string[]> {
		if (insertionsScope === 'anyone') return [];
		const out: string[] = [];
		const me = app.identityStatus?.pubkey;
		if (me) out.push(me);
		try {
			const a = await api.getAssistantIdentity();
			if (a?.pubkey && !out.includes(a.pubkey)) out.push(a.pubkey);
		} catch {
			// No assistant identity — the user's own notes only.
		}
		for (const r of requests) {
			const by = r.answer?.by;
			if (by && !out.includes(by)) out.push(by);
		}
		return out;
	}
	async function loadInsertionsNow(policy: 'local_only' | 'fetch_always') {
		if (!publication || insBook.inflight) return;
		insBook.inflight = true;
		insertionsLoading = true;
		try {
			const resp = await api.loadInsertions({
				root: addrKey(publication.addr),
				authors: await insertionAuthors(),
				policy,
				modeConfirm: policy !== 'local_only'
			});
			insertions = resp.insertions;
			insertionsQuery = resp.query;
			insBook.loaded = true;
			insertionsLoaded = true;
			const authors = new Set(resp.insertions.map((i) => i.event.pubkey));
			if (authors.size > 0) prefetchAuthors([...authors]);
		} catch (e) {
			app.pushToast(api.errorMessage(e, 'Loading annotations failed'), 'error', 5000);
		} finally {
			insBook.inflight = false;
			insertionsLoading = false;
		}
	}
	function hideInsertions() {
		insertions = [];
		insBook.loaded = false;
		insertionsLoaded = false;
		insertionsQuery = null;
	}
	function openInsertionReader(ins: api.LoadedInsertion) {
		const title = ins.event.tags.find((t) => t[0] === 'title')?.[1] ?? null;
		store.openBuffer({
			className: 'work',
			buffer: {
				id: `reader:event:${ins.event.id}`,
				kind: 'reader',
				label: 'section',
				kicker: title ?? ins.event.id.slice(0, 8)
			}
		});
	}
	function onInsertionPromoted(resp: api.PromotionResponse) {
		// The owner's promotion is a new version of this very index — reload
		// so the note renders as a section. A derivative is another
		// publication; it shows up in the feed under your key. A glossary
		// change republishes the index only when it is the owner's (`index`
		// set); otherwise the glossary lives under their key alone and the
		// definition card just re-reads its `promoted` flag.
		if (!publication) return;
		if ('derivative' in resp && resp.derivative) return;
		if ('glossary' in resp && !resp.index) {
			void loadInsertionsNow('local_only');
			return;
		}
		// load() restores a seen focus from focusCache without re-streaming;
		// the index just changed, so evict it first.
		focusCache.delete(focusKey(publication.addr.pubkey, publication.addr.d_tag));
		void load();
	}
	// A relink signed new versions of this publication's sections (and maybe
	// its index / glossary): the modal is portaled, so it signals root +
	// nonce and the reader showing that root evicts its focus cache and
	// re-streams the tree (the readerJump idiom, applied once).
	$effect(() => {
		const done = app.relinkDone;
		untrack(() => {
			if (!done || !publication || done.nonce <= appliedRelinkNonce) return;
			if (!tableRoot || done.root !== tableRoot) return;
			appliedRelinkNonce = done.nonce;
			focusCache.delete(focusKey(publication.addr.pubkey, publication.addr.d_tag));
			void load();
		});
	});
	// An insertion published from the composer lands in the local store;
	// re-read if this reader is showing annotations.
	$effect(() => {
		void app.insertionsVersion;
		untrack(() => {
			if (insBook.loaded) void loadInsertionsNow('local_only');
		});
	});

	// --- Annotation requests: the question sits where the answer lands ---
	// Local records (no relay, no confirm): read on mount and whenever the
	// window or a card changes one. Rendered under the anchor section in
	// both views, unsigned or signed alike.
	let requests = $state<api.AnnotationRequest[]>([]);
	const requestsByParent = $derived.by(() => {
		const m: Record<string, api.AnnotationRequest[]> = {};
		for (const r of requests) (m[r.parent] ??= []).push(r);
		return m;
	});
	function requestsForSection(addr: { kind: number; pubkey: string; d_tag: string }) {
		return requestsByParent[addrKey(addr)] ?? [];
	}
	const rootRequests = $derived(
		publication ? (requestsByParent[addrKey(publication.addr)] ?? []) : []
	);
	async function loadRequests() {
		if (!publication) return;
		try {
			const resp = await api.listRequests({ root: addrKey(publication.addr) });
			requests = resp.requests;
		} catch {
			requests = [];
		}
		// An answered request is an ask the user made and someone fulfilled:
		// its notes are wanted here, so read them from the local store (no
		// relay, no confirm) when the reader is not already showing notes.
		if (!insBook.loaded && requests.some((r) => r.status === 'answered')) {
			void loadInsertionsNow('local_only');
		}
	}
	// Re-read when the window or a card changed a request. The first read
	// happens in the once-per-focus hydrate below, next to discussions.
	$effect(() => {
		void app.requestsVersion;
		untrack(() => {
			if (publication) void loadRequests();
		});
	});

	// Live: the engine's store stream names what just landed. When a handle
	// concerns this publication (anchored to it or to one of its sections, a
	// request on it, a new version of one of its own events), re-read the
	// affected slice from the local store after a short debounce. The
	// listener is an event callback, not an effect, so the loaders' writes
	// cannot re-trigger it (the query-flood lesson); the effect below only
	// installs and removes it.
	const liveTimers: Record<string, ReturnType<typeof setTimeout> | undefined> = {};
	function liveDebounce(key: string, fn: () => void) {
		clearTimeout(liveTimers[key]);
		liveTimers[key] = setTimeout(fn, 300);
	}
	function onLiveStoreEvent(ev: StoreEvent) {
		if (!publication) return;
		const root = addrKey(publication.addr);
		const mine =
			concernsRoot(ev, root) ||
			(ev.type === 'ingested' &&
				pristineSections.some((s) => ev.addrs.includes(addrKey(s.addr)) || ev.coordinate === addrKey(s.addr)));
		if (!mine) return;
		if (ev.type === 'request') {
			liveDebounce('requests', () => void loadRequests());
			return;
		}
		if (ev.kind === 30041 || ev.kind === 30040) {
			if (insBook.loaded) liveDebounce('insertions', () => void loadInsertionsNow('local_only'));
			// A new version of one of the publication's own events: re-stream
			// the tree so the page shows it (the focus cache would hide it).
			if (ev.coordinate === root) {
				focusCache.delete(focusKey(publication.addr.pubkey, publication.addr.d_tag));
				liveDebounce('tree', () => void load());
			}
		}
		if (ev.kind === 1111 || ev.kind === 9802) {
			liveDebounce('discussions', () => refreshDiscussionsLocal());
		}
	}
	$effect(() => onStoreEvent(onLiveStoreEvent));
	// Highlighters (docs/highlighters-contract.org): the drawer's label filter
	// also filters what the reader paints; a mark clicked in the text opens
	// the drawer on it (`focusHighlight`, imperative).
	let hlLabelFilter = $state<string | null>(savedView?.hl?.labelFilter ?? null);
	// Per-author visibility (the drawer's swatches) and whether highlights
	// made on an old version of their section show at all (default: no).
	let hlHiddenAuthors = $state<Set<string>>(new Set(savedView?.hl?.hidden ?? []));
	let hlShowOld = $state(savedView?.hl?.showOld ?? false);
	// The drawer's expanded authors + keyboard cursor (a highlight id or an
	// author pubkey) — held here so they outlive the drawer's own mount.
	let hlExpanded = $state<Set<string>>(new Set(savedView?.hl?.expanded ?? []));
	let hlCursor = $state<string | null>(savedView?.hl?.cursor ?? null);
	// Engine placement per highlight id: the section it renders in + whether
	// it was made on an old version (discussions/list `highlight_placement`).
	let hlPlacement = $state<Record<string, api.HighlightPlacement>>({});
	let drawerRef = $state<
		{ focusHighlight: (id: string) => void; focusList: () => void; hasFocus: () => boolean } | undefined
	>();
	function passesLabelFilter(ev: { id: string; pubkey: string; tags: string[][] }): boolean {
		if (hlHiddenAuthors.has(ev.pubkey)) return false;
		if (!hlShowOld && hlPlacement[ev.id]?.stale) return false;
		return hlLabelFilter === null || (highlighterFromTags(ev.tags)?.label ?? '') === hlLabelFilter;
	}
	function onReaderClick(e: MouseEvent) {
		const mark = (e.target as HTMLElement | null)?.closest<HTMLElement>('mark.hl-overlay');
		if (!mark) return;
		if ((e.target as HTMLElement).closest('a, button')) return; // a link under a highlight
		const sel = window.getSelection();
		if (sel && !sel.isCollapsed) return; // selecting, not clicking
		const ids = (mark.dataset.hlIds ?? '').split(' ').filter(Boolean);
		const id = ids[ids.length - 1];
		if (!id) return;
		drawerOpen = true;
		drawerRef?.focusHighlight(id);
	}
	async function restyleHighlight(id: string, highlighter: Highlighter | null) {
		try {
			const resp = await api.restyleHighlight({ event_id: id, highlighter });
			const { successful, total } = resp.broadcast;
			app.pushToast(
				total === 0
					? 'Recoloured locally (no publish relays)'
					: `Recoloured — new highlight published (${successful}/${total} relays)`,
				successful === 0 && total > 0 ? 'error' : 'success'
			);
			refreshDiscussionsLocal();
		} catch (e) {
			app.pushToast(api.errorMessage(e, 'Recolour failed'), 'error', 5000);
		}
	}
	async function deleteHighlight(id: string) {
		try {
			const resp = await api.deleteDiscussion({ event_id: id, reason: 'deleted by author' });
			const { successful, total } = resp.broadcast;
			app.pushToast(
				total === 0
					? 'Highlight deleted locally (no publish relays)'
					: `Highlight deleted — deletion request sent (${successful}/${total} relays)`,
				successful === 0 && total > 0 ? 'error' : 'success'
			);
			refreshDiscussionsLocal();
		} catch (e) {
			app.pushToast(api.errorMessage(e, 'Delete failed'), 'error', 5000);
		}
	}
	// Per-highlight annotation + comments for the drawer, loaded after each
	// discussions load (not from an effect — see the drawer's focus note).
	let hlAttached = $state<Record<string, api.HighlightAttached>>({});
	async function loadHighlightAttached(ids: string[]) {
		if (ids.length === 0) return;
		try {
			hlAttached = (await api.highlightsAttached(ids)).items;
		} catch (e) {
			console.warn('[ReaderBuffer] highlight annotations/comments failed', e);
		}
	}
	async function commentOnHighlight(id: string, text: string) {
		const ev = drawerHighlights.find((h) => h.id === id);
		try {
			const resp = await api.publishComment({
				root: { event_id: id, kind: 9802, pubkey: ev?.pubkey },
				content: text
			});
			const { successful, total } = resp.broadcast;
			app.pushToast(
				total === 0 ? 'Comment saved locally (no publish relays)' : `Comment published (${successful}/${total} relays)`,
				successful === 0 && total > 0 ? 'error' : 'success'
			);
			refreshDiscussionsLocal();
		} catch (e) {
			app.pushToast(api.errorMessage(e, 'Comment failed'), 'error', 5000);
			throw e;
		}
	}
	async function annotateHighlight(id: string, text: string) {
		try {
			const resp = await api.annotateHighlight({
				highlight_id: id,
				content: text,
				root: publication ? addrKey(publication.addr) : undefined
			});
			const { successful, total } = resp.broadcast;
			app.pushToast(
				total === 0 ? 'Annotation saved locally (no publish relays)' : `Annotation published (${successful}/${total} relays)`,
				successful === 0 && total > 0 ? 'error' : 'success'
			);
			refreshDiscussionsLocal();
		} catch (e) {
			app.pushToast(api.errorMessage(e, 'Annotation failed'), 'error', 5000);
			throw e;
		}
	}
	function adoptHighlighter(h: Highlighter) {
		highlighterChoice.set(h);
		app.pushToast(`Style picked${h.label ? `: ${h.label}` : ""} — your next highlight uses it`, 'info');
	}

	const canSignNow = $derived(identityCanSign(app.identityStatus));

	// Source content for highlight capture, by section address. No event-id
	// pin — the engine pins its local latest version, which is what this
	// buffer rendered.
	function highlightContentFor(addr: string): { content: string } | null {
		const s = pristineSections.find((x) => addrKey(x.addr) === addr);
		return s?.content ? { content: s.content } : null;
	}

	async function refreshDiscussions() {
		if (discussionLoading) return;
		discussionLoading = true;
		try {
			// Explicit user action: bypass the engine's offline-mode
			// downgrade so the button actually reaches out to relays even
			// when the global network mode is offline. The user's workflow
			// for the offline case is "click the button to pull manually".
			await loadDiscussionCounts('fetch_always', { bypassOffline: true });
			// Same click also force-refetches kind 0 for every distinct
			// author we now know about, so renamed/avatar-updated profiles
			// surface in the drawer and inline threads. We do this after
			// the discussions land so the author set is fully populated.
			const authors = new Set<string>();
			for (const events of Object.values(discussionEvents)) {
				for (const ev of events) authors.add(ev.pubkey);
			}
			if (authors.size > 0) {
				try {
					await refreshAuthors([...authors]);
				} catch (e) {
					console.warn('[ReaderBuffer] author refresh failed', e);
				}
			}
		} finally {
			discussionLoading = false;
		}
	}

	function discussionFor(addr: { kind: number; pubkey: string; d_tag: string }): api.DiscussionCount {
		return discussionCounts[addrKey(addr)] ?? { comments: 0, highlights: 0 };
	}

	const publicationDiscussion = $derived(
		publication ? discussionFor(publication.addr) : { comments: 0, highlights: 0 }
	);
	const totalDiscussion = $derived.by(() => {
		let comments = 0;
		let highlights = 0;
		for (const v of Object.values(discussionCounts)) {
			comments += v.comments;
			highlights += v.highlights;
		}
		return { comments, highlights };
	});

	// Buffer ids may carry a `?highlight=<eventId>` or
	// `?focus_comment=<eventId>` suffix when the search router sends the
	// user here from a discussion hit. We strip those for address
	// parsing and surface them as separate fields.
	function splitBufferId(id: string): {
		core: string;
		highlightId: string | null;
		focusCommentId: string | null;
	} {
		// Take everything before the first `?`, then parse the query.
		const q = id.indexOf('?');
		if (q < 0) return { core: id, highlightId: null, focusCommentId: null };
		const core = id.slice(0, q);
		const params = new URLSearchParams(id.slice(q + 1));
		const hl = params.get('highlight');
		const fc = params.get('focus_comment');
		const isHex = (s: string | null) => (s && /^[0-9a-fA-F]{64}$/.test(s) ? s.toLowerCase() : null);
		return {
			core,
			highlightId: isHex(hl),
			focusCommentId: isHex(fc)
		};
	}

	function parseBufferId(id: string): { kind: number; pubkey: string; dTag: string } | null {
		const { core } = splitBufferId(id);
		const match = core.match(/^reader:(\d+):([0-9a-fA-F]{64}):(.+)$/);
		if (!match) return null;
		const kind = parseInt(match[1], 10);
		if (!Number.isFinite(kind)) return null;
		return { kind, pubkey: match[2].toLowerCase(), dTag: match[3] };
	}

	function parseEventId(id: string): string | null {
		const { core } = splitBufferId(id);
		const match = core.match(/^reader:event:([0-9a-fA-F]{64})$/);
		return match ? match[1].toLowerCase() : null;
	}

	const parsedAddr = $derived(parseBufferId(buffer.id));
	const parsedEventId = $derived(parseEventId(buffer.id));
	const parsedHighlightId = $derived(splitBufferId(buffer.id).highlightId);
	const parsedFocusCommentId = $derived(splitBufferId(buffer.id).focusCommentId);

	// Per-section NIP-22 thread forests, keyed by section addr. Built
	// engine-side (`POST /discussions/list` with `threaded: true`) and stored
	// from the response in loadDiscussionCounts — the reader renders these
	// directly. Highlights (kind 9802) are excluded engine-side; they surface
	// as section badges + overlays, not inline comments. The client-side
	// `discussionEvents` grouping is kept only for those highlights + author
	// prefetch, not for threading.
	let threadsBySection = $state<Record<string, ThreadNode[]>>({});

	function threadsForSection(addr: { kind: number; pubkey: string; d_tag: string }): ThreadNode[] {
		return threadsBySection[addrKey(addr)] ?? [];
	}

	// Comments scoped to the publication index (kind 30040) itself rather
	// than a specific section. Surfaced near the title so that
	// article-level discussion isn't invisible when the user is paging
	// through individual 30041 sections.
	const publicationThreads = $derived<ThreadNode[]>(
		publication ? threadsBySection[addrKey(publication.addr)] ?? [] : []
	);
	// Threads are collapsed by default — same posture as the highlights
	// drawer. The user expands the block they care about; routine reading
	// isn't interrupted by walls of comments.
	let publicationThreadsOpen = $state(savedView?.publicationThreadsOpen ?? false);
	// Auto-open when the user arrives via ?focus_comment=<id> and the
	// focused comment lives in the publication-level thread.
	$effect(() => {
		if (threadContainsId(publicationThreads, parsedFocusCommentId)) {
			untrack(() => {
				publicationThreadsOpen = true;
			});
		}
	});

	// All NIP-84 highlights to overlay on a given section. Two sources:
	//   - Events tagging this section's addr directly.
	//   - Events tagging the publication root (kind 30040); we cascade
	//     these down to whichever section's content their substring
	//     actually matches. This was a documented open question in the
	//     plan and the user's content shows highlights almost always
	//     scope to the publication, so substring-matching them onto
	//     individual sections is the only way they show at all.
	function highlightsForSection(addr: {
		kind: number;
		pubkey: string;
		d_tag: string;
	}): Highlight[] {
		const out: Highlight[] = [];
		const seen = new Set<string>();
		const push = (ev: api.DiscussionEvent) => {
			if (seen.has(ev.id) || ev.kind !== 9802 || !passesLabelFilter(ev)) return;
			seen.add(ev.id);
			// Carry offset/context tags through so the engine resolver can pin
			// exact positions instead of substring-guessing.
			out.push(highlightFromEvent(ev));
		};
		const key = addrKey(addr);
		for (const ev of discussionEvents[key] ?? []) push(ev);
		if (publication) {
			// A document-level highlight paints only in the section the engine
			// placed it in (unplaced: offered to every section, as before).
			for (const ev of discussionEvents[addrKey(publication.addr)] ?? []) {
				const at = hlPlacement[ev.id]?.section;
				if (at === undefined || at === key) push(ev);
			}
		}
		return out;
	}

	// Outline-specific helpers: the inline list is the de-duped set of
	// highlights actually attributable to this section — direct refs
	// plus publication-cascaded ones whose content substring-matches the
	// section's text. Count + list are computed off the same set so they
	// always agree.
	type SectionHighlightEntry = Highlight & { created_at: number };

	function effectiveHighlightsForSection(addr: {
		kind: number;
		pubkey: string;
		d_tag: string;
	}): SectionHighlightEntry[] {
		const section = pristineSections.find((s) => addrKey(s.addr) === addrKey(addr));
		const content = (section?.content ?? '').toLowerCase();
		const out: SectionHighlightEntry[] = [];
		const seen = new Set<string>();
		const push = (ev: api.DiscussionEvent) => {
			if (seen.has(ev.id) || ev.kind !== 9802) return;
			seen.add(ev.id);
			out.push({ ...highlightFromEvent(ev), created_at: ev.created_at });
		};
		const key = addrKey(addr);
		for (const ev of discussionEvents[key] ?? []) push(ev);
		if (publication && content) {
			for (const ev of discussionEvents[addrKey(publication.addr)] ?? []) {
				if (ev.kind !== 9802) continue;
				const at = hlPlacement[ev.id]?.section;
				if (at !== undefined) {
					if (at === key) push(ev);
					continue;
				}
				const needle = (ev.content ?? '').trim().toLowerCase();
				if (needle && content.includes(needle)) push(ev);
			}
		}
		return out;
	}

	function effectiveHighlightCount(addr: {
		kind: number;
		pubkey: string;
		d_tag: string;
	}): number {
		return effectiveHighlightsForSection(addr).length;
	}

	// Nested 30040 indexes fold in the § toc drawer, keyed by addr.
	// Collapsed by default — the reader expands deeper levels
	// deliberately, by index or all at once (tree row).
	let outlineExpanded = $state<Record<string, boolean>>(savedView?.outlineExpanded ?? {});
	const nestedAddrKey = (a: { kind: number; pubkey: string; d_tag: string }) =>
		`${a.kind}:${a.pubkey}:${a.d_tag}`;
	const isNestedIndex = (s: LazySection) => s.addr?.kind === 30040;

	// The § toc drawer is the outline now: nested indexes fold/unfold in
	// it, and the tree row's expand/collapse drive the same state.
	function toggleOutlineIndex(addr: { kind: number; pubkey: string; d_tag: string }) {
		const k = nestedAddrKey(addr);
		outlineExpanded = { ...outlineExpanded, [k]: !(outlineExpanded[k] ?? false) };
	}
	function expandAllOutline() {
		const next: Record<string, boolean> = {};
		for (const s of pristineSections) if (isNestedIndex(s)) next[nestedAddrKey(s.addr)] = true;
		outlineExpanded = next;
	}
	function collapseAllOutline() {
		outlineExpanded = {};
	}

	// Direct-child + descendant counts per nested-index position in the
	// flattened TOC. An index with zero descendants sits beyond the depth
	// horizon — expandable only via refocus, not in place.
	const outlineChildInfo = $derived.by(() => {
		const info = new Map<number, { direct: number; descendants: number }>();
		for (let i = 0; i < pristineSections.length; i++) {
			if (!isNestedIndex(pristineSections[i])) continue;
			const d = pristineSections[i].depth ?? 0;
			let direct = 0;
			let descendants = 0;
			for (let j = i + 1; j < pristineSections.length; j++) {
				const dj = pristineSections[j].depth ?? 0;
				if (dj <= d) break;
				descendants++;
				if (dj === d + 1) direct++;
			}
			info.set(i, { direct, descendants });
		}
		return info;
	});

	// The outline rows actually on screen — entries under a collapsed
	// nested index are hidden until it's expanded. `hideDeeperThan` holds
	// the depth of the nearest collapsed ancestor.
	const outlineVisible = $derived.by(() => {
		const rows: { section: LazySection; index: number }[] = [];
		let hideDeeperThan: number | null = null;
		for (let i = 0; i < pristineSections.length; i++) {
			const s = pristineSections[i];
			const d = s.depth ?? 0;
			if (hideDeeperThan !== null) {
				if (d > hideDeeperThan) continue;
				hideDeeperThan = null;
			}
			rows.push({ section: s, index: i });
			if (
				isNestedIndex(s) &&
				!(outlineExpanded[nestedAddrKey(s.addr)] ?? false) &&
				(outlineChildInfo.get(i)?.descendants ?? 0) > 0
			) {
				hideDeeperThan = d;
			}
		}
		return rows;
	});

	const outlineIndexCount = $derived(pristineSections.filter(isNestedIndex).length);

	// ── Modeline loading indicator ──────────────────────────────────────
	// A small live progress line shown ONLY in the WM modeline (not the
	// buffer switcher or pane headers): a spinner, the truncated root->node
	// name path of the node that just resolved, and the stream's i/N. The
	// path scrubs through the tree as events arrive — finer-grained feedback
	// than a bare counter, which jumps when many events land in one frame.
	// Empty string when not loading.
	const modelineStatus = $derived.by(() => {
		// Stay visible after the stream ends until the ramped count catches
		// up, so the user always sees i reach N.
		if (!loaderRunning && displayedCount >= resolvedCount) return '';
		return `⟳ ${loadingPath || '…'}: ${displayedCount}/${knownCount}`;
	});
	$effect(() => {
		const s = modelineStatus;
		untrack(() => {
			if (s) store.setModelineStatus(buffer.id, s);
			else store.clearModelineStatus(buffer.id);
		});
	});
	// Cleanup on unmount — abort the stream and clear the modeline status.
	// Done via an `$effect` teardown, not `onDestroy`: lifecycle hooks are
	// unreliable under BufferRenderer's `{#key}{#if}` dispatch (see
	// FeedBuffer), whereas an effect's teardown is tied to the effect tree.
	// No reactive reads → the effect runs once; its teardown fires on destroy.
	$effect(() => {
		return () => {
			streamSource?.close();
			store.clearModelineStatus(buffer.id);
		};
	});

	// Drawer state. `drawerOpen` is toggled from the discussion summary
	// chip. `drawerHighlights` walks every distinct kind-9802 event in
	// discussionEvents (a single event can appear under multiple addr
	// keys when it cascades, so we dedupe by id) and resolves each one
	// to the section addr whose content actually contains its text —
	// that's what makes click-to-scroll work for publication-level
	// highlights that don't carry a section addr themselves.
	let drawerOpen = $state(savedView?.hl?.open ?? false);
	// SPC t h (readerActions): open the drawer with the keyboard in it; from
	// inside the drawer the same chord closes it and hands focus back.
	function toggleHighlightsFromKeys() {
		if (drawerOpen && drawerRef?.hasFocus()) {
			drawerOpen = false;
			(document.activeElement as HTMLElement | null)?.blur();
			return;
		}
		drawerOpen = true;
		requestAnimationFrame(() => drawerRef?.focusList());
	}
	$effect(() => {
		const id = buffer.id;
		readerActions.set(id, { toggleHighlights: toggleHighlightsFromKeys });
		return () => readerActions.delete(id);
	});
	// Recordings drawer (kind-32176 narrations bound to this tree).
	let narrationOpen = $state(false);
	// The player's controls sit right above the pager (or the top of the
	// scroll) while the loaded playlist is THIS publication's; the fixed
	// dock (which owns the audio element) hides itself when the work pane
	// shows this reader — it reads that off the buffer store, nothing is
	// registered from here.
	const readerCoord = $derived(parsedAddr?.kind === 30040 ? `30040:${parsedAddr.pubkey}:${parsedAddr.dTag}` : null);
	const playerHere = $derived(!!readerCoord && nar.player.playlist.length > 0 && nar.player.pubCoord === readerCoord);
	const narrationSummary = $derived(
		parsedAddr?.kind === 30040 ? nar.summary(parsedAddr.pubkey, parsedAddr.dTag) : { sections: 0, narrated: 0, recordings: 0 }
	);
	// ── AsciiDoc cross-references across sections ──────────────────────
	// RichContent handles an anchor in its own section; any other `<<id>>`
	// bubbles up as a `reader-xref` DOM event (so it crosses SectionCard
	// without a prop chain). Look the id up in the sections' engine anchors,
	// go to that section (continuous: load if pending + scrollToSection;
	// paginated: gotoSection), then reveal + flash the anchor once the
	// section's body is in the DOM. A plain listener, not a lifecycle hook.
	let xrefSeq = 0;
	function followXref(id: string): boolean {
		const hit = findAnchor(pristineSections, id);
		if (!hit) return false;
		const idx = hit.index;
		const sec = pristineSections[idx];
		const key = addrKey(sec.addr);
		if (viewMode === 'continuous') {
			handleLoadSection(idx);
			continuousView?.scrollToSection(idx);
		} else if (idx !== currentSection) {
			gotoSection(idx, 'teleport');
			handleLoadSection(idx);
		}
		const seq = ++xrefSeq;
		let tries = 0;
		const attempt = () => {
			if (seq !== xrefSeq) return; // a newer jump superseded this one
			const cur = pristineSections[idx];
			const body = contentWrap?.querySelector(
				`[data-section-addr="${CSS.escape(key)}"] .section__main pre.section-content`
			);
			if (body && cur?.content) {
				const [offset] = utf8ToUtf16(cur.content, [hit.start]);
				if (revealAnchor(body, id, offset)) return;
			}
			if (++tries < 40) setTimeout(attempt, 75);
		};
		setTimeout(attempt, 60);
		return true;
	}
	$effect(() => {
		const el = contentWrap;
		if (!el) return;
		const onXref = (e: Event) => {
			const detail = (e as CustomEvent<{ id: string; handled: boolean }>).detail;
			if (detail && !detail.handled && followXref(detail.id)) detail.handled = true;
		};
		el.addEventListener('reader-xref', onXref);
		return () => el.removeEventListener('reader-xref', onXref);
	});

	function goToSectionCoord(coord: string) {
		const idx = sectionIndexForAddr(coord);
		if (idx < 0) return;
		if (viewMode === 'continuous') {
			continuousView?.scrollToSection(idx);
		} else {
			currentSection = idx;
		}
	}

	// ── Reading history (persistent, engine-side) ───────────────────────
	// The reading *place* above is per-buffer and dies with the session;
	// the history is the one line per document that survives it. Tracked:
	// publication indexes (30040) with the section last shown, and the
	// atomic documents (30023 articles, 30818 wikis). A section is only
	// ever recorded *inside* its publication — a 30041 opened on its own
	// leaves no entry. For publications, recording waits until the resume
	// check in `finish` has run (`placeReady`), so a fresh open never
	// overwrites the saved place with section 0 before jumping to it.
	const HISTORY_KINDS = new Set([30040, 30023, 30818]);
	let placeReady = $state(!!savedView);
	$effect(() => {
		if (!publication || !parsedAddr || !HISTORY_KINDS.has(parsedAddr.kind)) return;
		const coord = `${parsedAddr.kind}:${parsedAddr.pubkey}:${parsedAddr.dTag}`;
		const meta = { title: publication.title, author: publication.author_pubkey };
		if (parsedAddr.kind !== 30040) {
			untrack(() => history.recordRead(coord, meta));
			return;
		}
		if (!placeReady) return;
		const sec = pristineSections[currentSection];
		if (!sec || sec.addr.kind !== 30041) return;
		const place = { coord: addrKey(sec.addr), title: sec.title };
		untrack(() => history.recordRead(coord, meta, place));
	});
	function resumeFromHistory() {
		if (placeReady || parsedAddr?.kind !== 30040) {
			placeReady = true;
			return;
		}
		const pubCoord = `30040:${parsedAddr.pubkey}:${parsedAddr.dTag}`;
		void history.ensureLoaded().then(() => {
			const h = history.entryFor(pubCoord);
			if (h?.section && sectionIndexForAddr(h.section.coord) > 0) goToSectionCoord(h.section.coord);
			placeReady = true;
		});
	}

	// Summary drawer — a publication/article/wiki `summary` tag renders
	// under the title, open by default, closable from the title-row chip.
	let summaryOpen = $state(savedView?.summaryOpen ?? true);

	// ── Aux tools row ───────────────────────────────────────────────────
	// Strip chrome: § toc · paged|scroll · tree · T · M. `tree` drops the
	// nesting row (load depth, expand/collapse, graph) for nested
	// publications; `T` drops the tools panel (actions, pool, reading
	// typography). Both ride along in the saved reading place.
	let treeOpen = $state(savedView?.treeOpen ?? false);
	let toolsOpen = $state(savedView?.toolsOpen ?? false);
	// The tools sheet grew long: each section folds behind its own ▸ head,
	// only `actions` open by default, and the sheet is height-capped.
	let toolsSecs = $state<Record<string, boolean>>(savedView?.toolsSecs ?? { actions: true });
	const toggleToolsSec = (k: string) => (toolsSecs[k] = !toolsSecs[k]);
	let tocOpen = $state(false);
	// ContinuousView instance — its exported scrollToSection keeps a TOC
	// jump in-place instead of flipping the view mode.
	let continuousView = $state<
		| {
				scrollToSection: (i: number) => void;
				expandAll: () => void;
				collapseAll: () => void;
				scrollTo: (top: number) => void;
		  }
		| undefined
	>();
	// Companion (preamble) sections — a 30041 sharing pubkey + d-tag with a
	// 30040 index (or the publication root) is that index's own body text.
	// The TOC drawer skips them: their title duplicates the index row above.
	// Mirrors ContinuousView's isCompanion.
	const companionOwnerKeys = $derived.by(() => {
		const keys = new Set<string>();
		for (const s of pristineSections) {
			if (s.addr.kind === 30040) keys.add(`${s.addr.pubkey}:${s.addr.d_tag}`);
		}
		if (publication) keys.add(`${publication.addr.pubkey}:${publication.addr.d_tag}`);
		return keys;
	});
	const isCompanionSection = (s: LazySection) =>
		s.addr.kind !== 30040 && companionOwnerKeys.has(`${s.addr.pubkey}:${s.addr.d_tag}`);

	function tocJump(i: number) {
		if (viewMode === 'continuous') {
			continuousView?.scrollToSection(i);
			handleNavigate(i);
		} else {
			viewMode = 'paginated';
			handleNavigate(i);
		}
		// A TOC jump is a teleport — Back returns to where you jumped from.
		mobileNav.pushViewChange(buffer.id);
		tocOpen = false;
	}

	// Hardware Back closes these before it walks panel history. Registration
	// is idempotent by id; the teardown re-registers a dead closer so a
	// stale closure can't consume Back after unmount. (Buffer components
	// must not use lifecycle hooks — $effect teardown only.)
	mobileNav.registerCloser('reader-toc', 58, {
		isOpen: () => tocOpen,
		close: () => (tocOpen = false)
	});
	mobileNav.registerCloser('reader-highlights', 57, {
		isOpen: () => drawerOpen,
		close: () => (drawerOpen = false)
	});
	$effect(() => () => {
		mobileNav.registerCloser('reader-toc', 58, { isOpen: () => false, close: () => {} });
		mobileNav.registerCloser('reader-highlights', 57, { isOpen: () => false, close: () => {} });
	});

	// Edge-swipe right opens the TOC drawer; swipe left (anywhere, drawer
	// open) closes it. Threshold-based — no follow-finger animation.
	let touchStartX = 0;
	let touchStartY = 0;
	let touchFromEdge = false;
	let touchWithDrawer = false;
	function onReaderTouchStart(e: TouchEvent) {
		if (shell.mode !== 'mobile') return;
		const t = e.touches[0];
		touchStartX = t.clientX;
		touchStartY = t.clientY;
		touchFromEdge = !tocOpen && t.clientX < 28;
		touchWithDrawer = tocOpen;
	}
	function onReaderTouchEnd(e: TouchEvent) {
		if (shell.mode !== 'mobile') return;
		const t = e.changedTouches[0];
		const dx = t.clientX - touchStartX;
		const dy = t.clientY - touchStartY;
		if (Math.abs(dx) < 50 || Math.abs(dy) > Math.abs(dx)) return;
		if (touchFromEdge && dx > 0 && showTocButton) tocOpen = true;
		else if (touchWithDrawer && dx < 0) tocOpen = false;
	}

	const drawerHighlights = $derived.by<DrawerHighlight[]>(() => {
		const byId = new Map<string, api.DiscussionEvent>();
		for (const events of Object.values(discussionEvents)) {
			for (const ev of events) {
				if (ev.kind === 9802 && !byId.has(ev.id)) byId.set(ev.id, ev);
			}
		}
		const out: DrawerHighlight[] = [];
		for (const ev of byId.values()) {
			const placed = hlPlacement[ev.id];
			const needle = placed ? '' : (ev.content ?? '').trim().toLowerCase();
			let sectionAddr: string | null = placed?.section ?? null;
			if (needle) {
				for (const s of pristineSections) {
					if ((s.content ?? '').toLowerCase().includes(needle)) {
						sectionAddr = addrKey(s.addr);
						break;
					}
				}
			}
			out.push({
				id: ev.id,
				pubkey: ev.pubkey,
				content: ev.content ?? '',
				created_at: ev.created_at,
				section_addr: sectionAddr,
				highlighter: highlighterFromTags(ev.tags),
				stale: placed?.stale ?? false
			});
		}
		return out.sort((a, b) => b.created_at - a.created_at);
	});

	// The drawer follows the view: on a page it lists only that page's
	// highlights (the section the pager shows); continuous lists them all.
	const pageAddr = $derived.by<string | null>(() => {
		if (viewMode !== 'paginated') return null;
		const s = pristineSections[currentSection];
		return s ? addrKey(s.addr) : null;
	});
	const drawerScoped = $derived(
		pageAddr === null
			? drawerHighlights
			: drawerHighlights.filter((h) => h.section_addr === pageAddr)
	);

	function sectionIndexForAddr(addr: string): number {
		return pristineSections.findIndex((s) => addrKey(s.addr) === addr);
	}

	function scrollToHighlight(highlightId: string, sectionAddr: string | null) {
		// Step 1: if the highlight lives in a section the pager isn't
		// currently showing, switch to it and into paginated view first.
		// Scroll view stays scroll view: load + scroll the section in place.
		if (sectionAddr) {
			const idx = sectionIndexForAddr(sectionAddr);
			if (idx >= 0 && viewMode === 'continuous') {
				handleLoadSection(idx);
				continuousView?.scrollToSection(idx);
			} else if (idx >= 0 && currentSection !== idx) {
				currentSection = idx;
			}
		}
		// Step 2: wait one frame so the DOM has settled, then locate the
		// mark and scroll it into view. We use the `~=` attribute
		// selector — `data-hl-ids` is a space-separated id list for
		// composite-highlight forward compatibility, even though today's
		// segmenter only ever puts one id per mark.
		// The section may still be loading / resolving its spans: retry a
		// few frames before giving up (the section itself is in view).
		const safeId = highlightId.replace(/"/g, '\\"');
		let tries = 0;
		const attempt = () => {
			const mark = (contentWrap ?? document).querySelector<HTMLElement>(
				`mark.hl-overlay[data-hl-ids~="${safeId}"]`
			);
			if (!mark) {
				if (++tries < 30) setTimeout(attempt, 80);
				return;
			}
			mark.scrollIntoView({ behavior: 'smooth', block: 'center' });
			mark.classList.add('hl-flash');
			setTimeout(() => mark.classList.remove('hl-flash'), 1200);
		};
		requestAnimationFrame(attempt);
	}

	// When parsedHighlightId is present, fetch the highlight event and
	// extract its content. Sections render with an overlay span around
	// any substring matching this text.
	let highlightText = $state<string | null>(null);
	let highlightMeta = $state<{ author: string; created_at: number } | null>(null);

	$effect(() => {
		const id = parsedHighlightId;
		if (!id) {
			highlightText = null;
			highlightMeta = null;
			return;
		}
		// Default into paginated view so the overlay is visible up front;
		// outline mode only shows titles and would hide the match.
		viewMode = 'paginated';
		untrack(async () => {
			try {
				const resp = await api.getEvent(id);
				const ev = resp.event as
					| { content?: string; pubkey?: string; created_at?: number; kind?: number }
					| null;
				if (ev && ev.kind === 9802) {
					highlightText = ev.content ?? '';
					highlightMeta = {
						author: ev.pubkey ?? '',
						created_at: ev.created_at ?? 0
					};
				}
			} catch (e) {
				console.warn('[ReaderBuffer] failed to load highlight', e);
			}
		});
	});

	// When the highlight text becomes available, try to jump to the
	// section containing it so the overlay is in view without scrolling.
	$effect(() => {
		const text = highlightText;
		if (!text) return;
		untrack(() => {
			const needle = text.trim().toLowerCase();
			if (!needle) return;
			const idx = pristineSections.findIndex(
				(s) => (s.content ?? '').toLowerCase().includes(needle)
			);
			if (idx >= 0) currentSection = idx;
		});
	});

	// When ?focus_comment=<id> is set and threads have loaded, jump to
	// the section whose thread contains that comment, switch to
	// paginated view, and let CommentThread scroll the matching node
	// into view from there.
	$effect(() => {
		const id = parsedFocusCommentId;
		if (!id) return;
		const idLc = id.toLowerCase();
		untrack(() => {
			for (let i = 0; i < pristineSections.length; i++) {
				const addr = pristineSections[i].addr;
				const events = discussionEvents[addrKey(addr)] ?? [];
				if (events.some((e) => e.id.toLowerCase() === idLc)) {
					currentSection = i;
					viewMode = 'paginated';
					return;
				}
			}
		});
	});

	// ReaderBuffer always shows the *pristine* published view fetched from
	// the engine. Draft state lives in a separate `draft-reader` buffer
	// (kind: 'draft-reader') so editing a publication can't bleed back into
	// the original article shown in the feed. To preview a draft, use
	// ComposeView's "Read" affordance which spawns the draft buffer.
	const isDraftMode = false;
	const sections = $derived<LazySection[]>(pristineSections);

	// ---- Rendering layers (lib/layers) ----
	// The per-buffer pick (chip in the T → render row). `undefined` = automatic.
	let layerPick = $state<LayerPick>(savedView?.layerPick);
	// A `?highlight=` deep link must land on byte-identical text → force source.
	const layerForce = $derived(!!parsedHighlightId);
	const pubCoord = $derived(
		publication && publication.addr.kind === 30040
			? `30040:${publication.addr.pubkey}:${publication.addr.d_tag}`
			: null
	);
	// The section the picker describes: the current page, or the first loaded
	// content section in scroll view (a mixed book may differ per section —
	// each section still decides for itself; this is the sheet's probe).
	const layerProbe = $derived(
		viewMode === 'paginated'
			? sections[currentSection]
			: sections.find((s) => s.status === 'loaded' && s.addr?.kind !== 30040)
	);
	const layerDecision = $derived(
		resolveLayer(
			{
				effectiveFormat: layerProbe?.effective_format ?? null,
				pubCoord,
				pick: layerPick,
				forceSource: layerForce
			},
			layers
		)
	);
	const layerHint = $derived.by(() => {
		const fmt = layerProbe?.effective_format ?? null;
		const base = layerById(layerDecision.layerId)?.label ?? 'source';
		switch (layerDecision.source) {
			case 'forced':
				return 'source — highlight link';
			case 'pick':
				return `${base} — your pick (this buffer)`;
			case 'publication':
				return `${base} — bound for this book`;
			case 'mimetype':
				return `${base} — bound for ${fmt}`;
			case 'format':
				switch (layerProbe?.format_source) {
					case 'inherited':
						return `${base} — from the book's m tag (${fmt})`;
					case 'kind':
						return `${base} — the kind's spec format (${fmt})`;
					default:
						return `${base} — from this section's m tag (${fmt})`;
				}
			case 'untagged':
				return `${base} — your fallback for untagged sections`;
			default:
				return fmt
					? `off — ${formatLabel(fmt)}, its layer is switched off`
					: 'off — no m tag; pick a markup, or set a fallback in Settings → Layers';
		}
	});
	// Two-step armed promotion ("always for …"): first click arms, second
	// commits; arming expires on its own.
	let layerArm = $state<'mimetype' | 'publication' | null>(null);
	let layerArmTimer: ReturnType<typeof setTimeout> | undefined;
	function promoteLayer(scope: 'mimetype' | 'publication') {
		if (layerArm !== scope) {
			layerArm = scope;
			clearTimeout(layerArmTimer);
			layerArmTimer = setTimeout(() => {
				if (layerArm === scope) layerArm = null;
			}, 4000);
			return;
		}
		clearTimeout(layerArmTimer);
		const value = layerPick === undefined ? layerDecision.layerId ?? SOURCE_ID : layerPick ?? SOURCE_ID;
		const label = layerById(value)?.label ?? 'source';
		if (scope === 'mimetype' && layerProbe?.effective_format) {
			bindMimetype(layerProbe.effective_format, value);
			app.pushToast(`${label} is now the base for ${layerProbe.effective_format}`);
		} else if (scope === 'publication' && pubCoord) {
			bindPublication(pubCoord, value);
			app.pushToast(`${label} is now the base for this book`);
		}
		layerArm = null;
		layerPick = undefined;
	}
	// (Down here, not with the rest of the mobile-TOC block: TS flags a
	// use-before-declaration on isDraftMode/sections up there, lazy or not.)
	const showTocButton = $derived(!isDraftMode && sections.length > 0);
	const segments = $derived<ReturnType<typeof segmentSections>>([]);

	async function load() {
		if (parsedEventId) {
			await loadEvent(parsedEventId);
			return;
		}
		if (!parsedAddr) {
			error = 'Buffer id does not encode a publication address';
			loading = false;
			return;
		}
		// Non-NKBIP-01 addressables (long-form articles 30023, wikis 30818,
		// etc.) don't have a separate index/section structure — they're a
		// single event with a content body. Fetch the addressable directly
		// and wrap it as a single-section view so the rest of the reader
		// (paginated/continuous, highlights, comments) works uniformly.
		if (parsedAddr.kind !== 30040) {
			await loadAddressable(parsedAddr.kind, parsedAddr.pubkey, parsedAddr.dTag);
			// A document on its own: one-node discovery feeds its player strip
			// (the relays it came from are asked, ungated).
			void nar.refreshNode(`${parsedAddr.kind}:${parsedAddr.pubkey}:${parsedAddr.dTag}`, 'local_first');
			return;
		}
		// Seed the focus stack with the buffer's own publication on first
		// load. Refocus / breadcrumb navigation mutates the stack and calls
		// load() again without the buffer id changing.
		if (focusStack.length === 0) {
			const seed = { pubkey: parsedAddr.pubkey, d_tag: parsedAddr.dTag, title: '' };
			focusStack = [seed];
			focusMarker = 0;
			visitLog = [seed];
			visitIndex = 0;
		}
		// Supersede any stream in flight.
		streamSource?.close();
		streamSource = null;
		loaderRunning = false;
		error = null;
		const focus = focusStack[focusMarker];
		const cached = focusCache.get(focusKey(focus.pubkey, focus.d_tag));
		if (cached) {
			// Seen before — restore instantly: no blank screen, no re-stream.
			loadGeneration++; // discard any late events from a prior stream
			publication = cached.publication;
			pristineSections = cached.sections;
			loadedDepth = cached.loadedDepth;
			loading = false;
			resolvedCount = 0;
			knownCount = 0;
			displayedCount = 0;
			if (cached.publication.title && !focus.title) {
				focusStack[focusMarker] = {
					...focusStack[focusMarker],
					title: cached.publication.title
				};
			}
			// If the target is deeper than what was cached, stream the rest.
			if (treeDepth > loadedDepth) runLoader();
		} else {
			// First visit — stream the tree from scratch.
			loading = true;
			publication = null;
			pristineSections = [];
			runLoader();
		}
	}

	/** Stream-load the current focus. Opens an SSE stream of per-node events
	 *  and assembles the tree from an addr-keyed map as they arrive (in
	 *  resolution order, not tree order). `resolvedCount` / `knownCount` drive
	 *  the modeline's per-event i/N. A bumped `loadGeneration` plus closing the
	 *  EventSource discard / abort a superseded stream. */
	function runLoader() {
		const focus = focusStack[focusMarker];
		if (!focus) return;
		const myGen = ++loadGeneration;
		streamSource?.close();
		loaderRunning = true;
		loadedDepth = -1;
		resolvedCount = 0;
		knownCount = 0;
		displayedCount = 0;
		loadingPath = '';
		error = null;

		// Ramp `displayedCount` toward `resolvedCount` a chunk per frame —
		// small gaps step ~10, large gaps close in ~6 frames so a huge load
		// never lags absurdly. Self-perpetuates each frame until it has caught
		// up and the loader has settled.
		const rampFrame = () => {
			if (myGen !== loadGeneration) return;
			const gap = resolvedCount - displayedCount;
			if (gap > 0) {
				displayedCount += Math.min(gap, Math.max(10, Math.ceil(gap / 6)));
			}
			if (loaderRunning || displayedCount < resolvedCount) {
				requestAnimationFrame(rampFrame);
			}
		};
		requestAnimationFrame(rampFrame);

		// The streamed tree under construction. Keyed by addr; `childKeys`
		// (captured from index events) gives tree order, so the engine's
		// concurrent, out-of-order delivery is a non-issue.
		const nodes = new Map<string, StreamNode>();
		let rootKey: string | null = null;
		const inHorizon = new Set<string>(); // addr-keys that count toward N

		const upsert = (key: string, patch: Partial<StreamNode> & { addr: NAddr }) => {
			const existing = nodes.get(key);
			if (existing) {
				Object.assign(existing, patch);
				return;
			}
			// Defaults + patch spread: an explicit field list here silently
			// dropped patch fields it didn't name (the root node — created
			// fresh, never merged — lost summary/relays/signed/forked).
			nodes.set(key, {
				title: null,
				summary: null,
				isIndex: false,
				content: null,
				childKeys: [],
				status: 'pending',
				...patch
			});
		};

		// Truncated root->node name path (e.g. "Douay:NewT:Matth") of a node,
		// for the modeline. Walks parentKey up; caps to the last 5 levels.
		const pathOf = (key: string): string => {
			const parts: string[] = [];
			let cur: string | undefined = key;
			let guard = 0;
			while (cur && guard++ < 32) {
				const n = nodes.get(cur);
				if (!n) break;
				const name = (n.title ?? n.addr.d_tag ?? '').trim();
				parts.push(name.slice(0, 6) || '·');
				cur = n.parentKey;
			}
			parts.reverse();
			return (parts.length > 5 ? ['…', ...parts.slice(-5)] : parts).join(':');
		};

		// Rebuild publication + pristineSections from the map. Throttled to a
		// frame so a burst of events paints once, not once per event.
		let commitScheduled = false;
		const commit = () => {
			commitScheduled = false;
			if (myGen !== loadGeneration || !rootKey) return;
			const root = nodes.get(rootKey);
			if (!root) return;
			publication = {
				addr: root.addr,
				title: root.title,
				summary: root.summary ?? null,
				image: root.image ?? null,
				author_pubkey: root.addr.pubkey,
				version: null,
				created_at: 0,
				index: null,
				relays: root.relays,
				signed: root.signed,
				forked: root.forked
			};
			// pristineSections is the root's subtree — its direct children at
			// depth 0, matching the old flattenToc. The root itself is
			// `publication`, not a section row.
			const acc: LazySection[] = [];
			// Depth-first flatten with a path-scoped cycle guard. `nodes` is a
			// graph, not a tree: a 30040 may reference one of its ancestors
			// (the loader's cycle data, e.g. E → A → C → E), and once the tree
			// is streamed deep enough to close that loop an unguarded walk
			// recurses forever. The cyclic node is still pushed — it shows as
			// a refocus target — but its subtree is not re-walked. `ancestors`
			// is the current root→node path, not a global visited set, so a
			// diamond (a node reached by two distinct paths) still expands
			// under each parent.
			const walk = (key: string, depth: number, ancestors: Set<string>) => {
				const n = nodes.get(key);
				if (!n) return;
				acc.push({
					addr: n.addr,
					title: n.title,
					content: n.content,
					position: acc.length,
					depth,
					status: n.status,
					error: n.error,
					relays: n.relays,
					signed: n.signed,
					links: n.links,
					forked: n.forked,
					effective_format: n.effectiveFormat ?? null,
					format_source: n.formatSource ?? 'none',
					anchors: n.anchors,
					event_id: n.eventId,
					card: n.card
				});
				if (ancestors.has(key)) return; // cycle — node shown, subtree cut
				const next = new Set(ancestors).add(key);
				for (const ck of n.childKeys) walk(ck, depth + 1, next);
			};
			for (const ck of root.childKeys) walk(ck, 0, new Set([rootKey]));
			pristineSections = acc;
			loading = false;
			if (publication?.title && !focus.title) {
				focusStack[focusMarker] = {
					...focusStack[focusMarker],
					title: publication.title
				};
			}
		};
		const scheduleCommit = () => {
			if (commitScheduled) return;
			commitScheduled = true;
			requestAnimationFrame(commit);
		};
		const finish = (total: number) => {
			if (myGen !== loadGeneration) return;
			streamSource?.close();
			streamSource = null;
			loaderRunning = false;
			loading = false;
			knownCount = total;
			if (!rootKey && !error) {
				error = 'Publication index could not be loaded';
			}
			commit();
			// Cache the completed tree + the depth it reached, so a refocus
			// back restores it and a depth change at or below `loadedDepth`
			// needs no re-stream.
			if (rootKey && publication) {
				loadedDepth = treeDepth;
				focusCache.set(focusKey(focus.pubkey, focus.d_tag), {
					publication,
					sections: pristineSections,
					loadedDepth: treeDepth
				});
				// Recordings ride along with the book: local store only here;
				// "fetch from relays" and the drawer's ⟳ reach relays.
				if (parsedAddr?.kind === 30040) void nar.refresh(parsedAddr.pubkey, parsedAddr.dTag, 'local_only');
				// Fresh open: continue at the last section the history remembers.
				resumeFromHistory();
			}
		};

		// `treeDepth` N fully loads levels 0..N-1; the engine's `max_depth` is
		// the deepest fully-loaded level, so it gets `treeDepth - 1`. Level N
		// comes back as d-tag preview stubs.
		const es = api.streamPublication(
			focus.pubkey,
			focus.d_tag,
			'local_first',
			Math.max(0, treeDepth - 1)
		);
		streamSource = es;

		es.onmessage = (msg) => {
			if (myGen !== loadGeneration) {
				es.close();
				return;
			}
			let ev: PubLoadEvent;
			try {
				ev = JSON.parse(msg.data) as PubLoadEvent;
			} catch {
				return;
			}
			if (ev.type === 'index') {
				const k = addrKey(ev.addr);
				upsert(k, {
					addr: ev.addr,
					title: ev.title,
					summary: ev.summary ?? null,
					image: ev.image ?? null,
					isIndex: true,
					status: 'loaded',
					childKeys: ev.children.map((c) => addrKey(c.addr)),
					relays: ev.relays ?? [],
					signed: ev.signed ?? true,
					forked: ev.forked ?? false,
					effectiveFormat: ev.effective_format ?? null,
					formatSource: ev.format_source ?? 'none'
				});
				if (ev.is_root) rootKey = k;
				for (const c of ev.children) {
					const ck = addrKey(c.addr);
					upsert(ck, { addr: c.addr, isIndex: c.is_index, parentKey: k });
					if (c.in_horizon) inHorizon.add(ck);
				}
				inHorizon.add(k);
				// Merge this index into the persistent reference graph: the
				// node itself plus stub entries for any nested 30040 it
				// references, so a child shows as a node before its own
				// index event arrives.
				{
					const g = { ...focusGraph };
					g[k] = {
						addr: ev.addr,
						title: ev.title,
						childKeys: ev.children.filter((c) => c.is_index).map((c) => addrKey(c.addr))
					};
					for (const c of ev.children) {
						if (!c.is_index) continue;
						const ck = addrKey(c.addr);
						if (!g[ck]) g[ck] = { addr: c.addr, title: null, childKeys: [] };
					}
					focusGraph = g;
				}
				resolvedCount++;
				knownCount = inHorizon.size;
				loadingPath = pathOf(k);
				scheduleCommit();
			} else if (ev.type === 'leaf') {
				const k = addrKey(ev.addr);
				upsert(k, {
					addr: ev.addr,
					title: ev.title,
					isIndex: false,
					content: ev.content,
					status: 'loaded',
					relays: ev.relays ?? [],
					signed: ev.signed ?? true,
					links: ev.links ?? [],
					effectiveFormat: ev.effective_format ?? null,
					formatSource: ev.format_source ?? 'none',
					anchors: ev.anchors ?? [],
					eventId: ev.event_id ?? null,
					card: ev.card ?? null
				});
				inHorizon.add(k);
				resolvedCount++;
				knownCount = inHorizon.size;
				loadingPath = pathOf(k);
				scheduleCommit();
			} else if (ev.type === 'error') {
				const k = addrKey(ev.addr);
				upsert(k, { addr: ev.addr, status: 'error', error: ev.message });
				inHorizon.add(k);
				resolvedCount++;
				knownCount = inHorizon.size;
				loadingPath = pathOf(k);
				scheduleCommit();
			} else if (ev.type === 'done') {
				finish(ev.total);
			}
		};
		es.onerror = () => {
			// A publication load is finite — EventSource would auto-reconnect
			// on a transient drop, so close it and finish with what landed.
			if (myGen !== loadGeneration) return;
			finish(knownCount);
		};
	}

	/** Refocus the reader on a nested 30040 index: push the current focus
	 *  onto the breadcrumb stack and load the nested publication at the same
	 *  depth, fetching whatever events haven't been loaded for this level. */
	/** Refocus the reader on the 30040 at `pubkey`/`d_tag`. Onto an already-
	 *  visited index it moves the breadcrumb marker (a cycle-back); onto a
	 *  new one it appends a crumb. Either way the temporal visit axis grows. */
	function refocusTo(pubkey: string, d_tag: string, title: string) {
		const crumb: FocusCrumb = { pubkey, d_tag, title };
		const key = focusKey(pubkey, d_tag);
		const existing = focusStack.findIndex((c) => focusKey(c.pubkey, c.d_tag) === key);
		if (existing >= 0) {
			// Cycle-back: the target is already a breadcrumb (a 30040 that
			// references an ancestor). Move the marker, don't duplicate it.
			focusMarker = existing;
		} else {
			// A publication not yet visited — append a crumb, advance marker.
			focusStack = [...focusStack, crumb];
			focusMarker = focusStack.length - 1;
		}
		// The temporal axis records every entry, revisits included.
		visitLog = [...visitLog, crumb];
		visitIndex = visitLog.length - 1;
		currentSection = 0;
		load();
	}

	function refocus(section: LazySection) {
		if (section.addr.kind !== 30040) return;
		refocusTo(section.addr.pubkey, section.addr.d_tag, section.title ?? 'Nested publication');
	}

	/** Graph-panel node click: refocus onto the node (paged view). */
	function navigateGraph(addr: NAddr) {
		graphOpen = false;
		viewMode = 'paginated';
		refocusTo(
			addr.pubkey,
			addr.d_tag,
			focusGraph[addrKey(addr)]?.title ?? 'Nested publication'
		);
	}

	// Upward containment: the kind-30040 indexes that reference the *current
	// focus* as a child. The downward structure (NESTED/graph) is the reader's
	// existing axis; this is the reverse — "what is this part of". Recomputed
	// per focus (a sub-publication can be contained somewhere its parent isn't).
	let containedIn = $state<{ id: string; pubkey: string; d_tag: string; title: string }[]>([]);
	$effect(() => {
		const focus = focusStack[focusMarker];
		if (!focus) {
			containedIn = [];
			return;
		}
		const coord = { kind: 30040, pubkey: focus.pubkey, d_tag: focus.d_tag };
		untrack(() => {
			app.containingByCoord(coord).then((idx) => {
				// The focus may have moved while the query was in flight.
				const cur = focusStack[focusMarker];
				if (cur && cur.pubkey === coord.pubkey && cur.d_tag === coord.d_tag) {
					containedIn = idx;
				}
			});
		});
	});

	/** "part of N" pill → find the publications that contain the current focus.
	 *  Mirrors the feed badge: reveal the search buffer and run the reverse
	 *  a-tag query so all containers (cross-author) list out. */
	function findContainers() {
		const focus = focusStack[focusMarker];
		if (!focus) return;
		store.openBuffer({
			className: 'research',
			buffer: { id: 'search', kind: 'search', label: 'search', kicker: 'containing' }
		});
		app.searchFor(`k:30040 a:30040:${focus.pubkey}:${focus.d_tag}`);
	}

	// Graph-panel inputs — addr-keyed so they line up with `focusGraph`.
	const crumbGraphKey = (c: FocusCrumb) =>
		addrKey({ kind: 30040, pubkey: c.pubkey, d_tag: c.d_tag });
	const graphRootKey = $derived(focusStack[0] ? crumbGraphKey(focusStack[0]) : '');
	const graphCurrentKey = $derived(
		focusStack[focusMarker] ? crumbGraphKey(focusStack[focusMarker]) : ''
	);
	const graphPathKeys = $derived(
		focusStack.slice(0, focusMarker + 1).map(crumbGraphKey)
	);
	// The graph is worth showing once it has more than the root node.
	// `hasGraph` doubles as the flat/nested signal: the root index always seeds
	// one node, and a *nested* publication seeds stub nodes for each child 30040
	// it references — so >1 node ⟺ nested. A flat publication (index → 30041
	// sections only) never adds a second node.
	const hasGraph = $derived(Object.keys(focusGraph).length > 1);
	// True once the root index has streamed in (parent-before-child ordering
	// guarantees it's the first graph node). Until then the flat/nested verdict
	// is unknown, so the toolbar shows neither hint — avoiding a SINGLE LEVEL →
	// NESTED flip as the root resolves.
	const rootLoaded = $derived(Object.keys(focusGraph).length >= 1);

	/** Move the focus marker to breadcrumb crumb `index` and reload it. */
	function breadcrumbTo(index: number) {
		if (index < 0 || index >= focusStack.length || index === focusMarker) return;
		focusMarker = index;
		visitLog = [...visitLog, focusStack[index]];
		visitIndex = visitLog.length - 1;
		currentSection = 0;
		load();
	}

	/** `Prev Level` — step back one focus along the temporal visit axis.
	 *  Walks `visitIndex` back through `visitLog` and re-points the
	 *  breadcrumb marker at that publication. No Next: inward movement is
	 *  the refocus action, not a deterministic forward step. */
	function prevLevel() {
		if (visitIndex <= 0) return;
		visitIndex--;
		const v = visitLog[visitIndex];
		const key = focusKey(v.pubkey, v.d_tag);
		const i = focusStack.findIndex((c) => focusKey(c.pubkey, c.d_tag) === key);
		if (i >= 0) focusMarker = i;
		currentSection = 0;
		load();
	}
	const canPrevLevel = $derived(visitIndex > 0);

	/** Adjust the depth target. Always available — never disabled mid-load.
	 *  Changing it re-streams the current focus at the new depth: `runLoader`
	 *  closes the prior stream, bumps the generation, and opens a fresh one. */
	function setDepth(d: number) {
		const clamped = Math.max(1, Math.min(MAX_DEPTH, d));
		if (clamped === treeDepth) return;
		treeDepth = clamped;
		if (depthCoord) rememberDepth(depthCoord, clamped);
		if (!parsedAddr || parsedAddr.kind !== 30040) return;
		// Lowering the depth, or any target within what's already loaded, is
		// a no-op: the deeper tree stays in place, ready if depth is raised
		// again. Only a target beyond `loadedDepth` needs a fresh stream.
		if (treeDepth > loadedDepth) runLoader();
	}

	// A short-form event opened by id (kind 1 note, 1111 comment, 9802
	// highlight, 1621 issue, …) — anything that isn't a document kind —
	// renders as its own NoteView card instead of being wrapped as a
	// one-section publication (which dressed a note in the section
	// template: "Section 1", pager, Edit §).
	let note = $state<NostrEvent | null>(null);
	const DOCUMENT_KINDS = new Set([30040, 30041, 30023, 30818, 30817]);
	function isDocumentKind(kind: number): boolean {
		return DOCUMENT_KINDS.has(kind);
	}

	// Standalone-event reader: a `reader:event:<id>` buffer renders one
	// section, no TOC walk, and defaults to paginated view so the user
	// reads exactly the event they searched for.
	//
	// Two-phase load (same shape as DiscussionViewBuffer.pullThread):
	// phase 1 reads the local cache only; a miss falls through to a
	// relay round-trip with `bypassOffline` so the engine runs its
	// Confirm-mode intent flow (modal approval) instead of silently
	// failing. A declined modal degrades to the local miss.
	async function loadEvent(eventId: string) {
		loading = true;
		loadingStatus = null;
		note = null;
		try {
			let resp = await api.getEvent(eventId, { policy: 'local_only' });
			if (!resp.event) {
				loadingStatus = 'Not in local cache — fetching from relays…';
				resp = await api.getEvent(eventId, { policy: 'fetch_always', bypassOffline: true });
			}
			const ev = resp.event as
				| { kind?: number; pubkey?: string; tags?: string[][]; content?: string; created_at?: number; relays?: string[] }
				| null;
			if (!ev) {
				error = 'Event not found locally or on your relays.';
				return;
			}
			if (!isDocumentKind(ev.kind ?? 0)) {
				note = ev as NostrEvent;
				publication = null;
				pristineSections = [];
				return;
			}
			const tags = ev.tags ?? [];
			const dTag = tags.find((t) => t[0] === 'd')?.[1] ?? '';
			const titleTag = tags.find((t) => t[0] === 'title')?.[1] ?? null;
			const summaryTag = tags.find((t) => t[0] === 'summary')?.[1] ?? null;
			const addr = {
				kind: ev.kind ?? 0,
				pubkey: ev.pubkey ?? '',
				d_tag: dTag
			};
			publication = {
				addr,
				title: titleTag,
				summary: summaryTag,
				image: null,
				author_pubkey: ev.pubkey ?? '',
				version: null,
				created_at: ev.created_at ?? 0,
				index: ev,
				relays: ev.relays ?? [],
				signed: true
			};
			pristineSections = [
				{
					addr,
					title: titleTag,
					content: ev.content ?? '',
					position: 0,
					status: 'loaded' as const,
					relays: ev.relays ?? [],
					effective_format: resp.effective_format ?? null,
					format_source: resp.format_source ?? 'none'
				}
			];
		} catch (e) {
			error = api.errorMessage(e);
		} finally {
			loading = false;
			loadingStatus = null;
		}
	}

	// Addressable reader: fetch a 30023 (long-form article) / 30818 (wiki)
	// / other addressable event by its kind+pubkey+d-tag triple, then
	// render it as a single-section view. Reuses the same publication
	// shape as loadEvent so the downstream rendering paths (paginated,
	// continuous, discussion overlay) don't have to special-case kinds.
	// Same two-phase local→relay load as loadEvent.
	async function loadAddressable(kind: number, pubkey: string, dTag: string) {
		loading = true;
		loadingStatus = null;
		try {
			let resp = await api.getAddressable(kind, pubkey, dTag, 'local_only');
			if (!resp.event) {
				loadingStatus = 'Not in local cache — fetching from relays…';
				resp = await api.getAddressable(kind, pubkey, dTag, 'fetch_always', {
					bypassOffline: true
				});
			}
			const ev = resp.event as
				| { id?: string; kind?: number; pubkey?: string; tags?: string[][]; content?: string; created_at?: number; relays?: string[] }
				| null;
			if (!ev) {
				error = `${kind === 30023 ? 'Article' : kind === 30818 ? 'Wiki' : 'Addressable event'} not found locally or on your relays.`;
				return;
			}
			const tags = ev.tags ?? [];
			const titleTag = tags.find((t) => t[0] === 'title')?.[1] ?? null;
			const summaryTag = tags.find((t) => t[0] === 'summary')?.[1] ?? null;
			const imageTag = tags.find((t) => t[0] === 'image')?.[1] ?? null;
			const addr = { kind, pubkey, d_tag: dTag };
			publication = {
				addr,
				title: titleTag ?? (kind === 30818 ? dTag : null),
				summary: summaryTag,
				image: imageTag,
				author_pubkey: ev.pubkey ?? pubkey,
				version: null,
				created_at: ev.created_at ?? 0,
				index: ev,
				relays: ev.relays ?? [],
				signed: true
			};
			pristineSections = [
				{
					addr,
					title: titleTag ?? (kind === 30818 ? dTag : null),
					content: ev.content ?? '',
					position: 0,
					status: 'loaded' as const,
					relays: ev.relays ?? [],
					// Engine-derived: own m tag, else the kind's spec (30818 →
					// AsciiDoc, 30023 → Markdown), else none.
					effective_format: resp.effective_format ?? null,
					format_source: resp.format_source ?? 'none'
				}
			];
		} catch (e) {
			error = api.errorMessage(e);
		} finally {
			loading = false;
			loadingStatus = null;
		}
	}

	// Plain (non-reactive) guard: load() reads and writes `focusStack`, and
	// because load() is async its reactive reads can't be fully suppressed by
	// untrack — without this guard the effect would re-trigger itself in a
	// loop. Comparing against a non-$state variable means a spurious re-run
	// early-returns instead of reloading.
	let lastLoadedBufferId: string | null = null;
	$effect(() => {
		const id = buffer.id;
		if (id === lastLoadedBufferId) return;
		const mounting = lastLoadedBufferId === null;
		lastLoadedBufferId = id;
		// Switching the buffer to a different publication drops the refocus
		// stack; load() re-seeds it from the new buffer address. The mounting
		// run keeps a restored stack so load() lands on the saved focus.
		untrack(() => {
			if (!(mounting && focusStack.length > 0)) {
				focusStack = [];
				focusMarker = 0;
				visitLog = [];
				visitIndex = 0;
			}
			focusGraph = {};
			graphOpen = false;
			load();
		});
	});

	// Once a restored place has loaded: the saved section index may exceed
	// the tree (the tree is re-streamed; a depth change or a relay miss can
	// shrink it) — clamp it. In scroll mode, put the reading position back:
	// the parked pixel offsets when there are any (the sections are cached
	// as loaded, so the layout reproduces), else the saved section. The
	// offsets are applied once the DOM has settled and again shortly after
	// — embeds and resolved refs can still shift the layout — unless the
	// user has scrolled in the meantime.
	let restorePending = !!savedView;
	$effect(() => {
		if (!restorePending) return;
		const settled =
			!loaderRunning && !loading && !!publication && pristineSections.length > 0;
		if (!settled) return;
		restorePending = false;
		untrack(() => {
			if (currentSection >= pristineSections.length) currentSection = 0;
			if (viewMode !== 'continuous') return;
			const saved = savedView?.scroll;
			if (saved && (saved.content > 0 || saved.continuous > 0)) {
				let userScrolled = false;
				const apply = () => {
					if (userScrolled) return;
					if (contentWrap) contentWrap.scrollTop = saved.content;
					continuousView?.scrollTo(saved.continuous);
					// Our own restore fires scroll events; note the position and
					// treat any later divergence as the user's.
					scrollTops.content = saved.content;
					scrollTops.continuous = saved.continuous;
				};
				tick().then(() => {
					requestAnimationFrame(apply);
					setTimeout(() => {
						const moved =
							Math.abs(scrollTops.content - saved.content) > 2 ||
							Math.abs(scrollTops.continuous - saved.continuous) > 2;
						if (moved) userScrolled = true;
						apply();
					}, 350);
				});
			} else {
				const idx = currentSection;
				setTimeout(() => continuousView?.scrollToSection(idx), 60);
			}
		});
	});

	// Hydrate discussion counts each time the progressive loader settles at
	// a new depth — so badges fill in as the tree deepens, not just once on
	// first load. `loadDiscussionCounts` POSTs the address set, so a deep
	// level carrying hundreds of section addresses is fine. Phase A is
	// local_only for instant rendering; phase B is fetch_always when online.
	let discussionLoadedKey = $state<string | null>(null);
	$effect(() => {
		const settled =
			!loaderRunning && !loading && !!publication && pristineSections.length > 0;
		if (!settled) return;
		// Key on the current focus address (not buffer.id — refocus keeps the
		// same buffer) and the loaded depth, so each focus + actual load
		// hydrates discussions once (a no-op depth-down doesn't re-fetch).
		const key = `${addrKey(publication!.addr)}@${loadedDepth}`;
		if (discussionLoadedKey === key) return;
		discussionLoadedKey = key;
		untrack(async () => {
			await loadDiscussionCounts('local_only');
			if (insBook.loaded && insertions.length === 0) {
				await loadInsertionsNow('local_only');
			}
			await loadRequests();
			if (app.networkStatus?.mode === 'auto') {
				refreshDiscussions();
			}
		});
	});

	// Reset discussion state when the buffer changes so a different
	// publication triggers a fresh fetch.
	$effect(() => {
		buffer.id;
		untrack(() => {
			discussionLoadedKey = null;
			discussionCounts = {};
			discussionRefreshedAt = null;
		});
	});

	// Lazy fallback for a section that came back without content (a load
	// failure inside the depth horizon). Loads by the section's own address
	// rather than by index — the flattened list spans nested publications,
	// so a root-relative section index is meaningless here. Nested 30040
	// indexes are refocus targets, not readable sections, and are skipped.
	function handleLoadSection(index: number) {
		if (isDraftMode) return; // draft sections are already loaded
		if (index < 0 || index >= pristineSections.length) return;
		const cur = pristineSections[index];
		if (cur.addr.kind === 30040) return; // nested index — refocus, not load
		if (!isProseKind(cur.addr.kind)) return; // a card — only the stream builds it
		if (cur.status === 'loaded' || cur.status === 'loading') return;
		if (loadingPromises.has(index)) return;
		pristineSections[index] = { ...cur, status: 'loading' };
		const promise = (async () => {
			try {
				const resp = await api.getAddressable(
					cur.addr.kind,
					cur.addr.pubkey,
					cur.addr.d_tag
				);
				const ev = resp.event as
					| { content?: string; tags?: string[][] }
					| null;
				if (!ev) throw new Error('Section event not found');
				const titleTag = ev.tags?.find((t) => t[0] === 'title')?.[1];
				pristineSections[index] = {
					...pristineSections[index],
					title: titleTag ?? pristineSections[index].title,
					content: ev.content ?? '',
					status: 'loaded'
				};
			} catch (e) {
				pristineSections[index] = {
					...pristineSections[index],
					status: 'error',
					error: String(e)
				};
			} finally {
				loadingPromises.delete(index);
			}
		})();
		loadingPromises.set(index, promise);
	}

	function handleNavigate(index: number) {
		currentSection = index;
	}

	// Place-history helpers (docs/zettel/idea-place-routing.org phase 1):
	// teleports (view-mode switch, TOC jump, outline drill) PUSH an entry so
	// Back returns to the previous place; page turns REPLACE so Back exits
	// the document instead of unwinding every turn. Both no-op on desktop.
	function gotoSection(i: number, how: 'traverse' | 'teleport') {
		handleNavigate(i);
		if (how === 'teleport') mobileNav.pushViewChange(buffer.id);
		else mobileNav.replaceViewChange(buffer.id);
	}
	function setView(m: ViewMode) {
		if (viewMode === m) return;
		viewMode = m;
		mobileNav.pushViewChange(buffer.id);
	}

	// The reader's place: {mode, section}. Section index is session-local
	// (stable enough for in-memory history); the URL form (phase 2) will
	// carry title-slugs instead. Applying is best-effort — on a cross-buffer
	// Back the document may still be loading; indices land once it does.
	$effect(() => {
		const id = buffer.id;
		mobileNav.registerViewProvider(id, {
			capture: () => ({ mode: viewMode, section: String(currentSection) }),
			apply: (v) => {
				const m = v.mode;
				if (m === 'paginated' || m === 'continuous') viewMode = m;
				const idx = Number(v.section);
				if (Number.isInteger(idx) && idx >= 0) {
					handleNavigate(idx);
					if (m === 'paginated' && !isDraftMode) handleLoadSection(idx);
					if (m === 'continuous') setTimeout(() => continuousView?.scrollToSection(idx), 60);
				}
			}
		});
		return () => mobileNav.unregisterViewProvider(id);
	});

	// Per-section / per-nested-index "fetch from relays" affordance.
	// Forces `fetch_always` so the engine runs through the relay path
	// (and confirm mode pops a single-event modal). After the event
	// lands, we patch the section in place for a leaf, or re-stream
	// the tree for a nested index so its children become discoverable.
	let backfillingAll = $state(false);
	const refetchingSection = $state<Record<number, boolean>>({});

	async function refetchSection(index: number) {
		const cur = pristineSections[index];
		if (!cur) return;
		if (refetchingSection[index]) return;
		refetchingSection[index] = true;
		const wasIndex = cur.addr.kind === 30040;
		try {
			if (isSlotAddr(cur.addr)) {
				await api.getEvent(cur.addr.d_tag, { policy: 'fetch_always' });
				runLoader();
				return;
			}
			const resp = await api.getAddressable(
				cur.addr.kind,
				cur.addr.pubkey,
				cur.addr.d_tag,
				'fetch_always'
			);
			const ev = resp.event as
				| { content?: string; tags?: string[][] }
				| null;
			if (wasIndex || !isProseKind(cur.addr.kind)) {
				// Nested 30040 stub got pulled — re-run the loader so its
				// children stream in under this focus.
				if (publication?.addr.pubkey === parsedAddr?.pubkey) runLoader();
			} else if (ev) {
				const titleTag = ev.tags?.find((t) => t[0] === 'title')?.[1];
				pristineSections[index] = {
					...pristineSections[index],
					title: titleTag ?? pristineSections[index].title,
					content: ev.content ?? '',
					status: 'loaded'
				};
			}
		} catch (e) {
			pristineSections[index] = {
				...pristineSections[index],
				status: 'error',
				error: String(e)
			};
		} finally {
			refetchingSection[index] = false;
		}
	}

	async function backfillAll() {
		if (!parsedAddr || parsedAddr.kind !== 30040) return;
		if (backfillingAll) return;
		backfillingAll = true;
		try {
			const resp = await api.backfillPublication(parsedAddr.pubkey, parsedAddr.dTag);
			if (resp.fetched > 0) runLoader();
			// Pulling the book pulls its recordings (own Confirm intent).
			void nar.refresh(parsedAddr.pubkey, parsedAddr.dTag, 'fetch_always');
		} catch (e) {
			console.warn('[ReaderBuffer] backfill failed', e);
		} finally {
			backfillingAll = false;
			// The same pull brings the attached notes: the #A pass over relays
			// (Confirm-gated in Confirm mode), then a local re-read shows them.
			void loadInsertionsNow('fetch_always');
		}
	}

	// JSON-viewer affordances. The publication-level button opens the
	// kind-30040 index event; the per-section kebab + pager's "§ json"
	// link opens the corresponding section event. All three resolve via
	// the addressable coordinate, so they handle replaceable updates the
	// same way (newest event for that (kind, pubkey, d) wins).
	// The event menu's Annotate needs to know which publication it was
	// opened from — a section can sit in several indexes.
	function hintModalRoot() {
		app.eventModalRoot = publication
			? { coord: addrKey(publication.addr), title: publication.title }
			: null;
	}

	function openPublicationJson() {
		if (!publication) return;
		hintModalRoot();
		app.openAddressableInModal(publication.addr);
	}

	function openSectionJsonByIndex(index: number) {
		const s = pristineSections[index];
		if (!s) return;
		openSectionJsonBySection(s);
	}

	function openSectionJsonBySection(s: { addr: { kind: number; pubkey: string; d_tag: string }; event_id?: string | null }) {
		hintModalRoot();
		// Kind 0 is the slot of an event listed by id — it has no coordinate.
		if (s.addr.kind === 0) app.getEventForModal(s.event_id ?? s.addr.d_tag);
		else app.openAddressableInModal(s.addr);
	}

	function extractPublicationTags(pub: PublicationDetail | null): TagEntry[] {
		if (!pub) return [];
		const skip = new Set(['d', 'a', 'alt', 'e', 'p']);
		const rawTags =
			(pub.index as { data?: { tags?: string[][] } } | null)?.data?.tags ?? [];
		return rawTags
			.filter((t) => !skip.has(t[0]))
			.map(tagFromEvent);
	}

	async function ensureAllSectionsLoaded() {
		for (let i = 0; i < pristineSections.length; i++) {
			if (pristineSections[i].status === 'pending') handleLoadSection(i);
		}
		const inflight = Array.from(loadingPromises.values());
		if (inflight.length) await Promise.all(inflight);
	}

	function publicationEventId(pub: PublicationDetail | null): string | null {
		if (!pub) return null;
		const ev = pub.index as { id?: unknown } | null;
		return typeof ev?.id === 'string' ? ev.id : null;
	}

	// Seed compose state from the loaded publication so subsequent lock/
	// unlock/reorder actions write into a real draft. Idempotent — calling
	// it when isDraftMode is already true is a no-op. If there's an
	// existing draft for a different publication, prompt before clobbering
	// it (only one in-progress draft at a time for now).
	async function seedDraftFromPublication(): Promise<boolean> {
		if (isDraftMode) return true;
		const existingSrc = app.compose.source_publication_addr;
		// A draft for THIS publication is already in progress: continue it as-is.
		// Re-seeding here would clearComposePool + re-import pristine sections,
		// silently wiping the user's edits — "Continue editing this draft" must
		// actually continue.
		const sameDraft =
			!!existingSrc &&
			!!parsedAddr &&
			existingSrc.pubkey.toLowerCase() === parsedAddr.pubkey.toLowerCase() &&
			existingSrc.d_tag === parsedAddr.dTag;
		if (sameDraft) return true;
		// Clobber guard: a draft seeded from a *different* publication, or a
		// from-scratch draft with actual content, both die in clearComposePool
		// below. (A pristine empty composer — one blank section — doesn't count.)
		const hasOtherDraft =
			(!!existingSrc && !!parsedAddr) ||
			(!existingSrc &&
				(app.compose.title.trim().length > 0 ||
					app.compose.sections.some(
						(s) => s.title.trim().length > 0 || s.content.trim().length > 0
					)));
		if (hasOtherDraft) {
			const label = existingSrc ? `for "${existingSrc.d_tag}"` : '(unsaved)';
			const ok = confirm(
				`A draft is already in progress ${label}. Discard it and start a new draft for this publication?`
			);
			if (!ok) return false;
		}
		await ensureAllSectionsLoaded();
		app.clearComposePool();
		app.seedDraftMetadata(
			publication?.title ?? null,
			extractPublicationTags(publication),
			{
				pub_addr: publication?.addr ?? null,
				pub_event_id: publicationEventId(publication),
				section_order: pristineSections.filter((s) => !isSlotAddr(s.addr)).map((s) => s.addr)
			}
		);
		for (const s of pristineSections) {
			if (s.status !== 'loaded' || s.content == null) continue;
			app.importSectionToCompose(s.addr, s.title, s.content);
		}
		// The composer writes text: say what it leaves out rather than let a
		// republish drop it unnoticed.
		const cards = pristineSections.filter((s) => s.card).length;
		if (cards > 0) {
			app.pushToast(
				`${cards} video / other event${cards === 1 ? ' is' : 's are'} not in this draft — the composer edits text only`,
				'info'
			);
		}
		return true;
	}

	async function editInComposer() {
		const ok = await seedDraftFromPublication();
		if (!ok) return;
		app.navigateToCompose();
	}

	async function editFocusedSection() {
		const s = pristineSections[currentSection];
		if (!s) return;
		if (s.status !== 'loaded' || s.content == null) {
			handleLoadSection(currentSection);
			const inflight = Array.from(loadingPromises.values());
			if (inflight.length) await Promise.all(inflight);
		}
		const reloaded = pristineSections[currentSection];
		if (
			!reloaded ||
			reloaded.status !== 'loaded' ||
			reloaded.content == null
		)
			return;
		app.clearComposePool();
		app.seedDraftMetadata(null, []);
		app.importSectionToCompose(reloaded.addr, reloaded.title, reloaded.content);
		app.navigateToCompose();
	}

	function itemAt(index: number): ContextItem | null {
		return app.compose.sections[index] ?? null;
	}

	function stateAt(index: number) {
		const item = itemAt(index);
		return item ? sectionState(item) : 'original';
	}

	async function ensureDraftThenToggle(index: number) {
		// Click on a lock from pristine view: implicitly enter draft mode
		// (seed compose from the publication), then toggle the clicked
		// section. After this returns, isDraftMode is true and subsequent
		// lock clicks operate directly on compose state.
		if (!isDraftMode) {
			const ok = await seedDraftFromPublication();
			if (!ok) return;
		}
		const item = app.compose.sections[index];
		if (!item) return;
		app.handleToggleReadonly(item.id);
	}

	function toggleLockDraft(index: number) {
		const item = itemAt(index);
		if (item) app.handleToggleReadonly(item.id);
	}

	function moveSection(index: number, direction: 'up' | 'down') {
		const item = itemAt(index);
		if (!item) return;
		app.reorderComposeSection(item.id, direction);
	}

	function removeAt(index: number) {
		const item = itemAt(index);
		if (!item) return;
		app.handleDeleteFromCompose([item]);
	}

	const anyUnlocked = $derived(
		isDraftMode &&
			app.compose.sections.some((s) => s.source_addr && !s.readonly)
	);
	const anyLockable = $derived(
		isDraftMode && app.compose.sections.some((s) => s.source_addr && s.readonly)
	);

	function unlockAllImported() {
		for (const s of app.compose.sections) {
			if (s.source_addr && s.readonly) app.handleToggleReadonly(s.id);
		}
	}

	function lockAllUnlocked() {
		for (const s of app.compose.sections) {
			if (s.source_addr && !s.readonly && s.content === s.original_content) {
				app.handleToggleReadonly(s.id);
			}
		}
	}


	// View-mode order — left/right (h/l) toggles between the two.
	const VIEW_ORDER: ViewMode[] = ['paginated', 'continuous'];

	function cycleView(dir: 1 | -1) {
		const i = VIEW_ORDER.indexOf(viewMode);
		const n = VIEW_ORDER.length;
		setView(VIEW_ORDER[(i + dir + n) % n]);
	}

	function handleNav(action: NavAction): boolean {
		if (sections.length === 0) return false;
		if (viewMode === 'paginated') {
			if (action === 'down') {
				if (currentSection < sections.length - 1) gotoSection(currentSection + 1, 'traverse');
				return true;
			}
			if (action === 'up') {
				if (currentSection > 0) gotoSection(currentSection - 1, 'traverse');
				return true;
			}
			if (action === 'top') {
				gotoSection(0, 'traverse');
				return true;
			}
			if (action === 'bottom') {
				gotoSection(sections.length - 1, 'traverse');
				return true;
			}
			if (action === 'left' || action === 'right') {
				cycleView(action === 'right' ? 1 : -1);
				return true;
			}
			if (action === 'select') return true;
			if (action === 'menu') {
				openSectionJsonByIndex(currentSection);
				return true;
			}
			return false;
		}
		// continuous: j/k page-scroll by viewport; h/l cycles modes;
		// gg / G snap to top / bottom of the document.
		if (viewMode === 'continuous') {
			if (action === 'left' || action === 'right') {
				cycleView(action === 'right' ? 1 : -1);
				return true;
			}
			if (action === 'menu') {
				// In continuous view there's no per-row cursor — the menu
				// opens on whichever section the pager last advanced to.
				openSectionJsonByIndex(currentSection);
				return true;
			}
			if (contentWrap) {
				if (action === 'top') {
					contentWrap.scrollTop = 0;
					return true;
				}
				if (action === 'bottom') {
					contentWrap.scrollTop = contentWrap.scrollHeight;
					return true;
				}
				const step = Math.max(80, contentWrap.clientHeight - 60);
				if (action === 'down') {
					contentWrap.scrollTop += step;
					return true;
				}
				if (action === 'up') {
					contentWrap.scrollTop -= step;
					return true;
				}
			}
		}
		return false;
	}

	$effect(() => {
		const id = buffer.id;
		const handler = handleNav;
		untrack(() => store.registerNavHandler(id, handler));
		return () => untrack(() => store.unregisterNavHandler(id));
	});

	// The scrollable content column (keyboard top/bottom in scroll view).
	let contentWrap: HTMLDivElement | undefined = $state();

	// --- Annotations table ↔ this reader (docs/annotations-table-contract.org) ---
	// The root the table is keyed on is the publication this reader shows —
	// the same coordinate its notes are loaded against (`A:<root>`), so a
	// refocus into a nested index tables that index.
	const tableRoot = $derived(publication ? addrKey(publication.addr) : null);
	// M → annotate → the window: open the request window (notes · kasten ·
	// vocabulary — the same one annotate mode's capture card and the section
	// menu's `n` open) on the current section, or on the publication itself
	// when there is none yet. The window fetches the section's content when
	// the tree row has none.
	function annotateCurrent() {
		if (!publication || !tableRoot) return;
		const s = pristineSections[currentSection];
		const parent = s?.addr && s.addr.kind === 30041 ? addrKey(s.addr) : undefined;
		app.annotationRequest = {
			root: tableRoot,
			rootTitle: publication.title ?? null,
			parent,
			parentTitle: parent ? (s?.title ?? null) : null,
			content: parent && s?.content ? s.content : undefined
		};
	}
	// A section title's "n annotate" (both views): the same window, on that
	// section rather than the current one.
	function annotateSection(s: LazySection) {
		if (!publication || !tableRoot) return;
		const parent = s.addr && s.addr.kind === 30041 ? addrKey(s.addr) : undefined;
		app.annotationRequest = {
			root: tableRoot,
			rootTitle: publication.title ?? null,
			parent,
			parentTitle: parent ? (s.title ?? null) : null,
			content: parent && s.content ? s.content : undefined
		};
	}
	const tableNoteCount = $derived(insertionsLoaded ? pendingInsertionCount : null);

	type TreeNode = { type: 'leaf'; buffer: Buffer } | { type: 'split'; children: TreeNode[] };
	function leafPathOf(tree: TreeNode, id: string, prefix: number[] = []): number[] | null {
		if (tree.type === 'leaf') return tree.buffer.id === id ? prefix : null;
		for (let i = 0; i < tree.children.length; i++) {
			const p = leafPathOf(tree.children[i], id, [...prefix, i]);
			if (p) return p;
		}
		return null;
	}
	// Desktop: split THIS reader's window (reader | table) — or focus the
	// table when it is already a window in the same slot. Mobile: the table
	// is the focused work buffer, listed in the drawer. The buffer is
	// registered in `openBuffers` either way so the switcher and kill paths
	// see it (splitFocused only edits the tree).
	function openTable() {
		const root = tableRoot;
		if (!root) {
			app.pushToast('Open a publication in a reader first', 'info');
			return;
		}
		const buf: Buffer = {
			id: annotationsBufferId(root),
			kind: 'annotations',
			label: 'annotations',
			kicker: publication?.title || buffer.kicker || 'table'
		};
		if (shell.mode === 'mobile') {
			store.openBuffer({ className: 'work', buffer: buf });
			return;
		}
		if (!store.openBuffers.some((b) => b.buffer.id === buf.id)) {
			store.openBuffers = [...store.openBuffers, { className: 'work', buffer: buf }];
		}
		// Put focus on this reader's own window first so the split lands
		// beside it, not beside whatever pane happened to be focused.
		for (const pos of Object.keys(store.slotTrees) as (keyof typeof store.slotTrees)[]) {
			const tree = store.slotTrees[pos] as TreeNode | undefined;
			if (!tree) continue;
			const here = leafPathOf(tree, buffer.id);
			if (!here) continue;
			const there = leafPathOf(tree, buf.id);
			store.focusedLeafPath = { ...store.focusedLeafPath, [pos]: there ?? here };
			store.focusSlot(pos);
			if (there) {
				store.flash(pos);
				return;
			}
			break;
		}
		// 'v' is the side-by-side split in this WM (`.split--v` = row; 'h'
		// stacks): reader | table. The split remounts this reader — park its
		// view first so it comes back in the same mode with its notes shown.
		saveView();
		store.splitFocused(buf, 'v');
	}

	// A table card's `§n` chip asked this reader to show its anchor. The
	// effect tracks the jump and the section count (a jump can arrive
	// before the tree has streamed — on mobile the reader remounts on the
	// switch); everything else is read untracked, and nothing here starts a
	// loader. The root coordinate means the top of the document.
	$effect(() => {
		const jump = app.readerJump;
		const ready = sections.length > 0;
		untrack(() => {
			if (!jump || !ready || jump.nonce <= appliedJumpNonce) return;
			if (!tableRoot || jump.root !== tableRoot) return;
			appliedJumpNonce = jump.nonce;
			const i = jump.addr === tableRoot ? 0 : sections.findIndex((s) => addrKey(s.addr) === jump.addr);
			if (i < 0) return;
			gotoSection(i, 'teleport');
			if (viewMode === 'continuous') {
				tick().then(() => {
					if (jump.addr === tableRoot) continuousView?.scrollTo(0);
					else continuousView?.scrollToSection(i);
				});
			} else if (contentWrap) {
				contentWrap.scrollTop = 0;
			}
		});
	});

	// Hovering a table card lights its anchor section here.
	const hotAddr = $derived(
		app.hoverAnchor && tableRoot && app.hoverAnchor.root === tableRoot ? app.hoverAnchor : null
	);

</script>

<!-- Swipe is supplementary — the § toc button is the accessible path. -->
<!-- svelte-ignore a11y_no_static_element_interactions -->
<!-- svelte-ignore a11y_click_events_have_key_events, a11y_no_static_element_interactions -->
<div
	class="reader-wrap"
	ontouchstart={onReaderTouchStart}
	ontouchend={onReaderTouchEnd}
	onclick={onReaderClick}
	data-hl-click="drawer"
>
	<div class="toolbar" data-tour="reader-toolbar" style:display={note ? 'none' : undefined}>
		{#if showTocButton}
			<button
				class="tb-icon toc-btn"
				class:active={tocOpen}
				onclick={() => (tocOpen = !tocOpen)}
				title="Table of contents (or swipe in from the left edge)"
				aria-label="Open the table of contents"
			>§</button>
		{/if}
		<!-- Two modes; h/l (←/→) toggles. -->
		<span class="seg" role="group" aria-label="View mode">
			<button
				class:active={viewMode === 'paginated'}
				onclick={() => setView('paginated')}
				title="Paged — one section per page">paged</button
			>
			<button
				class:active={viewMode === 'continuous'}
				onclick={() => setView('continuous')}
				title="Scroll — every section in one continuous column">scroll</button
			>
		</span>
		<!-- Markup in force: the base's short label (md / adoc / org), or `off`.
		     Opens the tools sheet, whose "markup" row is the selector. -->
		<button
			class="tb-icon tb-layer"
			class:active={!!layerDecision.layerId}
			onclick={() => (toolsOpen = !toolsOpen)}
			title="Markup: {layerHint}"
			aria-label="Markup layer: {layerHint}"
			data-tour="reader-render"
		>{layerById(layerDecision.layerId)?.short ?? 'off'}</button>
		{#if resolution.resolving}
			<span
				class="nd-resolving"
				title="Resolving nostrdown references — {resolution.resolved} of {resolution.total} done (not-local embeds fetch from relays)"
				style="--nd-frac: {resolution.fraction}"
			>
				<span class="nd-resolving__track"><span class="nd-resolving__fill"></span></span>
				<span class="nd-resolving__label">{resolution.resolved}/{resolution.total} refs</span>
			</span>
		{/if}
		<span class="sp"></span>
		{#if parsedAddr?.kind === 30040 && narrationSummary.narrated > 0}
			<button
				class="tb-icon"
				class:active={narrationOpen}
				onclick={() => {
					if (parsedAddr && !nar.resumeOrPlay(parsedAddr.pubkey, parsedAddr.dTag, publication?.title ?? null)) narrationOpen = true;
				}}
				title="Listen — play this publication's narration ({narrationSummary.narrated} of {narrationSummary.sections} sections recorded)"
				aria-label="Listen to the narration"
			>▶ listen</button>
		{/if}
		{#if parsedAddr?.kind === 30040 && rootLoaded && hasGraph}
			<!-- Only nested publications have a tree to tune; a single-level
			     one loads in one shot and shows no button. -->
			<button
				class="tb-icon"
				class:active={treeOpen}
				onclick={() => (treeOpen = !treeOpen)}
				aria-expanded={treeOpen}
				title="Tree — load depth, expand or collapse nested indexes, reference graph"
			>tree</button>
		{/if}
		<button
			class="tb-icon tb-letter"
			class:active={toolsOpen}
			data-tour="reader-tools"
			onclick={() => (toolsOpen = !toolsOpen)}
			aria-expanded={toolsOpen}
			title="Tools — highlight mode, comments, edit, fetch, pool, reading typography"
		>T</button>
		<button
			class="tb-icon tb-letter json-btn"
			data-tour="reader-menu"
			onclick={openPublicationJson}
			disabled={!publication}
			title="Open this publication's event menu (m)"
		>M</button>
	</div>
	{#if treeOpen && hasGraph}
		<div class="tree-row">
			<span class="tree-row__cap">tree</span>
			<span
				class="depth-knob"
				title="Load depth — levels of nested 30040 indexes the loader walks. Live during loading; past depth {MAX_DEPTH} you refocus into a sub-publication."
			>
				<button
					class="depth-knob__step"
					onclick={() => setDepth(treeDepth - 1)}
					disabled={treeDepth <= 1}
					aria-label="Decrease load depth"
				>−</button>
				<span class="depth-knob__val">depth {treeDepth}</span>
				<button
					class="depth-knob__step"
					onclick={() => setDepth(treeDepth + 1)}
					disabled={treeDepth >= MAX_DEPTH}
					aria-label="Increase load depth"
				>+</button>
			</span>
			{#if outlineIndexCount > 0}
				<button
					class="tree-all tree-all--long"
					onclick={() => {
						expandAllOutline();
						continuousView?.expandAll();
					}}
					title="Expand all {outlineIndexCount} nested indexes — in the toc and the scroll view"
				>expand<span class="long"> all</span></button>
				<button
					class="tree-all"
					onclick={() => {
						collapseAllOutline();
						continuousView?.collapseAll();
					}}
					title="Collapse all nested indexes"
				>collapse</button>
			{/if}
			<span class="sp"></span>
			<button
				class="tree-all"
				class:active={graphOpen}
				onclick={() => (graphOpen = !graphOpen)}
				title="Toggle the publication reference graph"
			>⊞ graph</button>
		</div>
	{/if}
	{#if toolsOpen}
		<!-- Tools panel: Actions · Pool · Reading. Nothing here is reached
		     for mid-read, so it lives behind `T`. -->
		<div class="tools-sheet" role="region" aria-label="Reader tools">
			<div class="tools-sheet__sec">
				<button
					class="tools-sheet__head"
					onclick={() => toggleToolsSec('actions')}
					aria-expanded={!!toolsSecs.actions}
				>
					<span class="chev" aria-hidden="true">{toolsSecs.actions ? '▾' : '▸'}</span>
					<span class="cap">actions</span>
					<span class="hint">change or refresh this publication</span>
				</button>
				{#if toolsSecs.actions}
				<div class="tools-sheet__row">
					<button
						class="hl-mode-pill"
						class:hl-mode-pill--on={app.highlightMode}
						disabled={!canSignNow}
						onclick={() => app.toggleHighlightMode()}
						title={canSignNow
							? app.highlightMode
								? 'Highlight mode is ON — select text to publish a highlight. Click to turn off.'
								: 'Turn on highlight mode: select text in a section to publish a NIP-84 highlight'
							: 'Sign in to highlight'}
					>highlight mode{app.highlightMode ? ' ●' : ''}</button>
					<button
						class="hl-mode-pill"
						class:hl-mode-pill--on={app.annotateMode}
						onclick={() => app.toggleAnnotateMode()}
						title={app.annotateMode
							? 'Annotate mode is ON — select a passage to ask for notes about it. Click to turn off.'
							: 'Turn on annotate mode: select a passage to ask your agent for notes about it (a local request; no identity needed)'}
					>annotate mode{app.annotateMode ? ' ●' : ''}</button>
					<button
						class="ins-annotate"
						onclick={annotateCurrent}
						disabled={!publication}
						title={pristineSections[currentSection]?.addr?.kind === 30041
							? `Annotate §${currentSection + 1}: ask for notes, a kasten, or vocabulary definitions on this section (the section menu's n)`
							: 'Annotate the publication itself: front matter, an appendix, or a note on the whole'}
					>annotate {pristineSections[currentSection]?.addr?.kind === 30041 ? `§${currentSection + 1}` : 'the publication'} <span class="tools-key">n</span></button>
					<button
						class:active={publicationThreadsOpen}
						onclick={() => (publicationThreadsOpen = !publicationThreadsOpen)}
						aria-expanded={publicationThreadsOpen}
						disabled={!publication}
						title="Comments on this publication — across the index and all sections"
					>comments {discussionLoading ? '…' : totalDiscussion.comments}</button>
					<button
						class:active={drawerOpen}
						onclick={() => (drawerOpen = !drawerOpen)}
						aria-expanded={drawerOpen}
						disabled={!publication}
						title="Highlights drawer — grouped by author, click to scroll"
					>highlights {discussionLoading ? '…' : totalDiscussion.highlights}</button>
					<button
						class:active={insertionsLoaded}
						onclick={() => loadInsertionsNow('local_only')}
						disabled={!publication || insertionsLoading}
						title={insertionsLoaded
							? `Showing ${pendingInsertionCount} attached note(s) from the local store — click to re-read${insertionsQuery ? ` (${insertionsQuery})` : ''}. "fetch from relays" pulls new ones.`
							: 'Show annotations — notes and inserted pages attached to this publication by ' +
								(insertionsScope === 'mine' ? 'you and your assistant' : 'anyone') +
								', from the local store. "fetch from relays" pulls new ones; never part of the index.'}
					>{insertionsLoading ? '…' : insertionsLoaded ? `annotations ${pendingInsertionCount}` : 'show annotations'}</button>
					<button
						class="ins-table"
						onclick={openTable}
						disabled={!publication}
						title={shell.mode === 'mobile'
							? 'Open the annotations table for this publication — by section, by author, timeline, collective'
							: 'Open the annotations table beside this reader — by section, by author, timeline, free, collective'}
					>{tableNoteCount === null ? 'table' : `table ${tableNoteCount}`}</button>
					<button
						class="ins-scope"
						onclick={() => (insertionsScope = insertionsScope === 'mine' ? 'anyone' : 'mine')}
						disabled={insertionsLoading}
						title="Whose annotations the next load asks for: yours + your assistant's, or anyone's"
					>{insertionsScope === 'mine' ? 'mine' : 'anyone'}</button>
					{#if insertionsLoaded}
						<button
							class="ins-scope"
							onclick={hideInsertions}
							title="Hide the loaded annotations (they stay in the local store)"
						>hide</button>
					{/if}
					{#if parsedAddr?.kind === 30040}
						<button
							class:active={narrationOpen}
							onclick={() => (narrationOpen = !narrationOpen)}
							aria-expanded={narrationOpen}
							disabled={!publication}
							title="Recordings — narrations of this publication (play, mirror, narrate)"
						>recordings {narrationSummary.recordings}</button>
						<button
							class="narrate"
							disabled={!publication || !canSignNow}
							onclick={() =>
								parsedAddr &&
								(app.narrateModal = { pubkey: parsedAddr.pubkey, d_tag: parsedAddr.dTag, title: publication?.title ?? null })}
							title={canSignNow
								? 'Narrate — read this publication aloud with ppq.ai TTS, store the audio on Blossom, publish one kind-32176 recording per section'
								: 'Sign in to narrate'}
						>narrate</button>
					{/if}
					{#if publication?.summary || publication?.image}
						<button
							class:active={summaryOpen}
							onclick={() => (summaryOpen = !summaryOpen)}
							aria-expanded={summaryOpen}
							title={summaryOpen ? 'Hide the summary' : 'Show the summary'}
						>summary</button>
					{/if}
				</div>
				<div class="tools-sheet__row">
					{#if isDraftMode}
						<span class="draft-pill" title="A draft of this publication is in progress">DRAFT</span>
						<button
							class="bulk"
							onclick={unlockAllImported}
							disabled={!anyLockable}
							title="Unlock all imported sections (yellow — claimed for reorder/edit)"
						>Unlock all</button>
						<button
							class="bulk"
							onclick={lockAllUnlocked}
							disabled={!anyUnlocked}
							title="Re-lock unlocked sections that haven't been modified"
						>Lock all</button>
					{/if}
					<button
						class="edit"
						data-tour="reader-edit"
						onclick={editInComposer}
						disabled={!publication}
						title={isDraftMode ? 'Continue editing this draft' : 'Open this publication in the composer'}
					>edit</button>
					{#if viewMode === 'paginated'}
						<button
							class="edit"
							onclick={editFocusedSection}
							disabled={!publication}
							title="Send the focused section to the composer">edit §</button
						>
					{/if}
					{#if publication?.addr.kind === 30040}
						<button
							class="title-fetch"
							onclick={backfillAll}
							disabled={backfillingAll}
							title="Fetch this publication's index + backfill all missing sections from relays, then pull its annotations ({insertionsScope}) and comments"
						><RefreshIcon spinning={backfillingAll} /> fetch from relays</button>
					{/if}
					<button
						class="discussions-refresh"
						onclick={refreshDiscussions}
						disabled={discussionLoading || !publication}
						title={app.networkStatus?.mode === 'auto'
							? 'Pull new comments and highlights from relays'
							: 'Confirm mode — pulling comments and highlights raises the fetch modal'}
					>{discussionLoading ? '…' : 'refresh threads'}</button>
					{#if publication}
						<button
							class="title-fetch"
							onclick={() =>
								publication &&
								(app.broadcastModal = {
									coord: `${publication.addr.kind}:${publication.addr.pubkey}:${publication.addr.d_tag}`,
									title: publication.title ?? null
								})}
							title="Broadcast — re-send this publication's signed events (index, sections, highlights, comments, narrations…) to relays you pick. Nothing is re-signed. Works in local mode."
						>⇡ broadcast</button>
					{/if}
				</div>
				{/if}
			</div>
			{#if publication}
				{@const pubAddr = publication.addr}
				<div class="tools-sheet__sec">
					<button
						class="tools-sheet__head"
						onclick={() => toggleToolsSec('pool')}
						aria-expanded={!!toolsSecs.pool}
					>
						<span class="chev" aria-hidden="true">{toolsSecs.pool ? '▾' : '▸'}</span>
						<span class="cap">pool</span>
						<span class="hint">where this publication sits in your working set — and where it was found</span>
					</button>
					{#if toolsSecs.pool}
					<div class="tools-sheet__row">
						<PoolStateBadges
							item={app.findPoolItemByAddr(pubAddr)}
							onpillctx={() => app.pillActionByAddr(pubAddr, 'context')}
							onpillcmp={() => app.pillActionByAddr(pubAddr, 'compose')}
							onpilldrop={() => app.pillActionByAddr(pubAddr, 'drop')}
							signed={publication.signed}
							relays={publication.relays}
							forked={publication.forked}
							containedIn={containedIn.length}
							onpartof={findContainers}
							orientation="horizontal"
						/>
					</div>
					{/if}
				</div>
			{/if}
			<div class="tools-sheet__sec">
				<button
					class="tools-sheet__head"
					onclick={() => toggleToolsSec('markup')}
					aria-expanded={!!toolsSecs.markup}
				>
					<span class="chev" aria-hidden="true">{toolsSecs.markup ? '▾' : '▸'}</span>
					<span class="cap">markup</span>
					<span class="hint">{layerHint}</span>
				</button>
				{#if toolsSecs.markup}
				<div class="tools-sheet__row">
					<button
						class:active={layerDecision.layerId === null}
						disabled={layerForce}
						onclick={() => {
							layerPick = null;
							layerArm = null;
						}}
						title="Off — the text exactly as stored, no markup styling"
					>off</button>
					{#each LAYERS.filter((l) => layers.enabled.includes(l.id)) as l (l.id)}
						<button
							class:active={layerDecision.layerId === l.id}
							disabled={layerForce}
							onclick={() => {
								layerPick = l.id;
								layerArm = null;
							}}
							title="{l.label} — styles the stored text in place; nothing is rewritten"
						>{l.short}</button>
					{/each}
					{#if layers.enabled.length === 0}
						<span class="layer-none">all layers off — Settings → Layers</span>
					{/if}
				</div>
				<div class="tools-sheet__row">
					<!-- The composer's Rendered / Show markers, for reading:
					     per-device, applies to every reader. -->
					<span class="layer-none">syntax</span>
					<button
						class:active={layers.hideMarkers}
						disabled={layerDecision.layerId === null}
						onclick={() => setHideMarkers(true)}
						title="Rendered — hide the markup characters (**, ##, [[ ]], …)"
					>rendered</button>
					<button
						class:active={!layers.hideMarkers}
						disabled={layerDecision.layerId === null}
						onclick={() => setHideMarkers(false)}
						title="Show markers — keep the markup characters, dimmed"
					>show markers</button>
				</div>
				{#if layerPick !== undefined && !layerForce}
					<div class="tools-sheet__row">
						{#if layerProbe?.effective_format && layers.byMimetype[layerProbe.effective_format] !== (layerPick ?? SOURCE_ID)}
							<button
								class:armed={layerArm === 'mimetype'}
								onclick={() => promoteLayer('mimetype')}
								title="Remember this choice for every {formatLabel(layerProbe.effective_format)} section (click twice)"
							>{layerArm === 'mimetype' ? 'confirm — ' : ''}always for {layerProbe.effective_format}</button>
						{/if}
						{#if pubCoord && layers.byPublication[pubCoord] !== (layerPick ?? SOURCE_ID)}
							<button
								class:armed={layerArm === 'publication'}
								onclick={() => promoteLayer('publication')}
								title="Remember this choice for this publication (click twice)"
							>{layerArm === 'publication' ? 'confirm — ' : ''}always for this book</button>
						{/if}
					</div>
				{/if}
				{/if}
			</div>
			<div class="tools-sheet__sec">
				<button
					class="tools-sheet__head"
					onclick={() => toggleToolsSec('reading')}
					aria-expanded={!!toolsSecs.reading}
				>
					<span class="chev" aria-hidden="true">{toolsSecs.reading ? '▾' : '▸'}</span>
					<span class="cap">reading</span>
					<span class="hint">faces &amp; measure — persists per device</span>
				</button>
				{#if toolsSecs.reading}
				<ReadingControls compact />
				{/if}
			</div>
		</div>
	{/if}
	{#if loading}
		<div class="empty">
			<p>Loading…</p>
			{#if loadingStatus}
				<p class="loading-status">{loadingStatus}</p>
			{/if}
		</div>
	{:else if error}
		<div class="empty"><p>Error: {error}</p></div>
	{:else if note}
		<div class="note-surface">
			<NoteView event={note} onviewprofile={app.handleViewProfile} />
		</div>
	{:else if !publication}
		<div class="empty"><p>No publication loaded</p></div>
	{:else}
		{#if focusStack.length > 1}
			<!-- Cross-publication navigation. The breadcrumb is the trail of
			     focused 30040 indexes; the marker (crumb--current) is where
			     the reader is. Crumbs past the marker are the loop tail —
			     reachable ahead of the current focus, e.g. after cycling
			     back into an ancestor. `Prev Level` steps back along the
			     temporal visit axis; the graph button opens the full
			     reference graph. -->
			<nav class="crumbs" aria-label="Publication navigation">
				{#if focusStack.length > 1}
					<button
						class="crumb-prev"
						onclick={prevLevel}
						disabled={!canPrevLevel}
						title="Prev Level — step back to the previously focused publication"
					>‹ Prev Level</button>
					<span class="crumb-sep" aria-hidden="true">·</span>
					{#each focusStack as crumb, ci (ci + ':' + crumb.pubkey + ':' + crumb.d_tag)}
						{#if ci > 0}<span class="crumb-sep" aria-hidden="true">›</span>{/if}
						{#if ci === focusMarker}
							<span class="crumb crumb--current" aria-current="page"
								>{crumb.title || publication.title || 'Publication'}</span>
						{:else}
							<button
								class="crumb"
								class:crumb--ahead={ci > focusMarker}
								onclick={() => breadcrumbTo(ci)}
								title={ci > focusMarker
									? `Loop ahead — jump forward to ${crumb.title || 'this publication'}`
									: `Back up to ${crumb.title || 'this publication'}`}
							>{ci > focusMarker ? '↻ ' : ''}{crumb.title || 'Publication'}</button>
						{/if}
					{/each}
				{/if}
			</nav>
		{/if}
		{#if graphOpen && hasGraph}
			<FocusGraph
				nodes={focusGraph}
				rootKey={graphRootKey}
				currentKey={graphCurrentKey}
				pathKeys={graphPathKeys}
				onnavigate={navigateGraph}
				onclose={() => (graphOpen = false)}
			/>
		{/if}
		{#if publication && (publication.summary || publication.image)}
			<!-- Title card: the cover (its `image` tag, host-gated) beside the
			     summary, folded to one chip with ▴ (the tools sheet's
			     `summary` toggle drives the same state). -->
			{#if summaryOpen}
				<!-- The whole card folds on click (not when the click ends a text
				     selection; the cover's show / always stop their own clicks). -->
				<div
					class="title-card"
					role="button"
					tabindex="0"
					aria-expanded="true"
					title="Fold the cover and summary"
					onclick={() => {
						const sel = window.getSelection();
						if (sel && !sel.isCollapsed) return;
						summaryOpen = false;
					}}
					onkeydown={(e) => {
						if (e.target !== e.currentTarget || (e.key !== 'Enter' && e.key !== ' ')) return;
						e.preventDefault();
						summaryOpen = false;
					}}
				>
					{#if publication.image}<CoverImage url={publication.image} variant="cover" />{/if}
					{#if publication.summary}<p class="title-summary">{publication.summary}</p>{/if}
					<span class="title-card__fold" aria-hidden="true">▴</span>
				</div>
			{:else}
				<button
					class="title-card__unfold"
					onclick={() => (summaryOpen = true)}
					aria-expanded="false"
					title="Show the cover and summary"
					>▾ {[publication.image ? 'cover' : '', publication.summary ? 'summary' : ''].filter(Boolean).join(' · ')}</button
				>
			{/if}
		{/if}
		{#if highlightText !== null}
			<div class="hl-banner">
				<span class="hl-banner__label">Viewing highlight</span>
				<span class="hl-banner__sample" title={highlightText}>
					“{highlightText.length > 120 ? highlightText.slice(0, 120) + '…' : highlightText}”
				</span>
				{#if highlightMeta}
					<span class="hl-banner__meta">
						by <ProfileName pubkey={highlightMeta.author} onviewprofile={app.handleViewProfile} />
					</span>
				{/if}
			</div>
		{/if}
		<HighlightCapture
			getContent={highlightContentFor}
			onposted={refreshDiscussionsLocal}
			root={publication ? addrKey(publication.addr) : undefined}
		/>
		{#if publication && publicationThreadsOpen}
			<!-- Discussion body — opened by the title row's chip; everything
			     (scan summary, threads, reply box) lives behind that caret. -->
			<div class="pub-threads">
				{#if publicationThreadsOpen}
					{#if discussionRefreshedAt !== null || discussionLoading}
						<div class="discussion-summary" title="Across the publication index and all sections">
							{#if discussionLoading}
								<span class="ds-badge">Fetching discussions…</span>
							{:else if totalDiscussion.comments === 0 && totalDiscussion.highlights === 0}
								<span class="ds-badge ds-badge--empty">No comments or highlights found</span>
								{#if discussionSource}
									<span class="ds-sep">·</span>
									<span class="ds-source" title="Engine returned this many events from local DB and relays for the underlying query">
										scanned {discussionSource.local_count} local / {discussionSource.relay_count} relay events
									</span>
								{/if}
							{:else}
								<span
									class="ds-badge ds-badge--comments"
									title="{totalDiscussion.comments} comment{totalDiscussion.comments === 1 ? '' : 's'} across the publication and its sections"
								>
									cmt {totalDiscussion.comments}
								</span>
								<button
									class="ds-badge ds-badge--highlights ds-badge--button"
									onclick={() => (drawerOpen = !drawerOpen)}
									title="{totalDiscussion.highlights} highlight{totalDiscussion.highlights === 1 ? '' : 's'} — {drawerOpen ? 'hide highlights drawer' : 'open highlights drawer (grouped by author, click to scroll)'}"
								>
									hl {totalDiscussion.highlights}
								</button>
								{#if publicationDiscussion.comments > 0 || publicationDiscussion.highlights > 0}
									<span class="ds-sep">·</span>
									<span class="ds-on-index" title="Comments/highlights on the publication index itself (kind 30040)">
										index: cmt {publicationDiscussion.comments} · hl {publicationDiscussion.highlights}
									</span>
								{/if}
								{#if discussionSource}
									<span class="ds-sep">·</span>
									<span class="ds-source" title="local DB matches + relay-fetched events for this query">
										{discussionSource.local_count}L / {discussionSource.relay_count}R
									</span>
								{/if}
							{/if}
						</div>
					{/if}
					{#if publicationThreads.length > 0}
						<CommentThread
							nodes={publicationThreads}
							focusedEventId={parsedFocusCommentId}
							replyable
							onposted={refreshDiscussionsLocal}
						/>
					{/if}
					<ReplyBox
						root={{ address: addrKey(publication.addr) }}
						placeholder="Comment on this publication…"
						onposted={refreshDiscussionsLocal}
					/>
				{/if}
			</div>
		{/if}
		{#if playerHere}
			<div class="reader-player" role="region" aria-label="Narration player">
				<NarrationControls variant="inline" />
			</div>
		{/if}
		<div
			class="content rd-content"
			class:content--paged={viewMode !== 'continuous'}
			bind:this={contentWrap}
			onscroll={() => (scrollTops.content = contentWrap?.scrollTop ?? 0)}
		>
			{#if viewMode === 'continuous'}
				<ContinuousView
					bind:this={continuousView}
					bind:expanded={continuousExpanded}
					onscroll={(top) => (scrollTops.continuous = top)}
					{sections}
					onrefocus={refocus}
					publication={{
						title: publication.title,
						summary: publication.summary
					}}
					publicationAtag={`${publication.addr.kind}:${publication.addr.pubkey}:${publication.addr.d_tag}`}
					onload={isDraftMode ? undefined : handleLoadSection}
					onviewjson={openSectionJsonBySection}
					onopenrecordings={parsedAddr?.kind === 30040 ? () => (narrationOpen = true) : undefined}
					highlightsFor={highlightsForSection}
					focusedHighlightId={parsedHighlightId}
					{layerPick}
					forceSource={layerForce}
					threadsFor={threadsForSection}
					focusedCommentId={parsedFocusCommentId}
					insertionsFor={insertionsLoaded ? insertionsForSection : null}
					rootInsertions={insertionsLoaded ? rootInsertions : null}
					onopeninsertion={openInsertionReader}
					oninsertionpromoted={onInsertionPromoted}
					requestsFor={requestsForSection}
					{rootRequests}
					onrequestschanged={loadRequests}
					{hotAddr}
					onannotate={isDraftMode ? undefined : annotateSection}
					{resolution}
				/>
			{:else}
				<PaginatedView
					{sections}
					{currentSection}
					onnavigate={(i: number) => gotoSection(i, 'traverse')}
					onrefocus={refocus}
					onload={isDraftMode ? undefined : handleLoadSection}
					onsectionjson={openSectionJsonByIndex}
					pubTitle={publication?.title ?? null}
					onopenrecordings={parsedAddr?.kind === 30040 ? () => (narrationOpen = true) : undefined}
					highlightsFor={highlightsForSection}
					focusedHighlightId={parsedHighlightId}
					{layerPick}
					forceSource={layerForce}
					threadsFor={threadsForSection}
					focusedCommentId={parsedFocusCommentId}
					insertionsFor={insertionsLoaded ? insertionsForSection : null}
					rootInsertions={insertionsLoaded ? rootInsertions : null}
					onopeninsertion={openInsertionReader}
					oninsertionpromoted={onInsertionPromoted}
					requestsFor={requestsForSection}
					{rootRequests}
					onrequestschanged={loadRequests}
					{hotAddr}
					onannotate={isDraftMode ? undefined : annotateSection}
					publicationAtag={`${publication.addr.kind}:${publication.addr.pubkey}:${publication.addr.d_tag}`}
					{resolution}
				/>
			{/if}
		</div>
	{/if}
	{#if tocOpen}
		<!-- svelte-ignore a11y_click_events_have_key_events -->
		<!-- svelte-ignore a11y_no_static_element_interactions -->
		<div class="rtoc-scrim" onclick={() => (tocOpen = false)}></div>
		<nav class="rtoc" aria-label="Table of contents">
			<div class="rtoc__head">
				<span class="rtoc__title">{publication?.title || 'Contents'}</span>
			</div>
			{#each outlineVisible as row (`${row.index}:${row.section.addr.pubkey}:${row.section.addr.d_tag}`)}
				{@const section = row.section}
				{@const i = row.index}
				{#if section.addr.kind === 30040}
					{@const loadable = (outlineChildInfo.get(i)?.descendants ?? 0) > 0}
					{@const open = outlineExpanded[nestedAddrKey(section.addr)] ?? false}
					<button
						class="rtoc__row rtoc__row--index"
						style="--depth:{section.depth ?? 0}"
						onclick={() => loadable && toggleOutlineIndex(section.addr)}
						disabled={!loadable}
						aria-expanded={loadable ? open : undefined}
					>
						<span class="rtoc__caret">{loadable ? (open ? '▾' : '▸') : '·'}</span>
						<span class="rtoc__name">{section.title || 'Nested publication'}</span>
					</button>
				{:else if !isCompanionSection(section)}
					<button
						class="rtoc__row"
						class:rtoc__row--on={viewMode === 'paginated' && i === currentSection}
						style="--depth:{section.depth ?? 0}"
						onclick={() => tocJump(i)}
					>
						<span class="rtoc__name">{section.title || 'Untitled section'}</span>
						{#if nar.activeRecording(addrKey(section.addr))}
							<span class="rtoc__speaker" title="Narrated — a recording is bound to this section" aria-label="narrated">🔈</span>
						{/if}
					</button>
				{/if}
			{/each}
		</nav>
	{/if}
	{#if parsedAddr?.kind === 30040}
		<NarrationDrawer
			pubkey={parsedAddr.pubkey}
			d_tag={parsedAddr.dTag}
			pubTitle={publication?.title ?? null}
			open={narrationOpen}
			onclose={() => (narrationOpen = false)}
			onnavigate={goToSectionCoord}
		/>
	{/if}
	<HighlightsDrawer
		highlights={drawerScoped}
		scope={pageAddr === null ? null : 'this page'}
		open={drawerOpen && !app.eventModalData}
		onclose={() => (drawerOpen = false)}
		onnavigate={scrollToHighlight}
		mypubkey={app.identityStatus?.pubkey ?? null}
		bind:this={drawerRef}
		bind:labelFilter={hlLabelFilter}
		bind:hiddenAuthors={hlHiddenAuthors}
		bind:showOld={hlShowOld}
		bind:expanded={hlExpanded}
		bind:cursor={hlCursor}
		onrestyle={canSignNow ? restyleHighlight : null}
		onadopt={adoptHighlighter}
		ondelete={canSignNow ? deleteHighlight : null}
		attached={hlAttached}
		canSign={canSignNow}
		oncomment={commentOnHighlight}
		onannotate={annotateHighlight}
		onmenu={(id) => void app.handleViewJson({ event_id: id } as SearchResult)}
		onprofile={(pk) => app.handleViewProfile(pk)}
		onrefresh={async () => {
			const authors = new Set<string>(drawerHighlights.map((h) => h.pubkey));
			if (authors.size > 0) await refreshAuthors([...authors]);
		}}
	/>
</div>

<style>
	.tools-sheet__row .narrate {
		color: var(--id-yours);
	}
	.reader-wrap {
		display: flex;
		flex-direction: column;
		height: 100%;
		min-height: 0;
	}
	.toolbar {
		display: flex;
		gap: 4px;
		padding: 6px var(--s-3);
		border-bottom: 1px solid var(--panel-border);
		background: var(--panel-bg-soft);
		flex-shrink: 0;
		align-items: center;
	}
	/* Narrow (mobile) widths: wrap the toolbar instead of clipping the
	   trailing actions off the right edge, and give its buttons a real
	   touch box (§ toc measured 54×22 on a phone). */
	@media (max-width: 768px) {
		.toolbar {
			flex-wrap: wrap;
			row-gap: 4px;
		}
		.toolbar button {
			min-height: 38px;
		}
	}


	/* Mobile TOC drawer — same surface language as the shell's work-buffer
	   drawer (fixed left panel + scrim) but one layer beneath it. */
	.toolbar .toc-btn {
		color: var(--id-yours);
		border-color: color-mix(in srgb, var(--id-yours) 40%, transparent);
	}
	.rtoc-scrim {
		position: fixed;
		inset: 0;
		background: rgba(0, 0, 0, 0.45);
		z-index: 45;
	}
	.rtoc {
		position: fixed;
		top: 0;
		bottom: 0;
		left: 0;
		width: min(78vw, 320px);
		display: flex;
		flex-direction: column;
		background: var(--panel-bg);
		border-right: 1px solid var(--panel-border-strong);
		z-index: 46;
		padding: var(--s-2) 0 calc(var(--s-2) + env(safe-area-inset-bottom));
		overflow-y: auto;
		animation: rtoc-in 160ms ease-out;
	}
	@keyframes rtoc-in {
		from {
			transform: translateX(-100%);
		}
		to {
			transform: translateX(0);
		}
	}
	.rtoc__head {
		padding: var(--s-2) var(--s-3);
		border-bottom: 1px solid var(--panel-border);
		margin-bottom: var(--s-1);
	}
	.rtoc__title {
		font-family: var(--font-mono);
		font-size: var(--t-xs);
		font-weight: 600;
	}
	.rtoc__row {
		display: flex;
		align-items: center;
		gap: var(--s-2);
		width: 100%;
		border: none;
		border-left: 2px solid transparent;
		background: none;
		color: var(--fg);
		text-align: left;
		font-family: var(--font-mono);
		font-size: var(--t-xs);
		padding: var(--s-2) var(--s-3);
		padding-left: calc(var(--s-3) + var(--depth, 0) * 14px);
		min-height: 44px;
		cursor: pointer;
	}
	.rtoc__row--on {
		border-left-color: var(--accent);
		background: var(--panel-bg-soft);
		color: var(--accent);
	}
	.rtoc__row--index {
		color: var(--fg-alt);
		font-weight: 600;
	}
	.rtoc__row:disabled {
		cursor: default;
		opacity: 0.6;
	}
	.rtoc__caret {
		flex-shrink: 0;
	}
	.rtoc__name {
		overflow: hidden;
		text-overflow: ellipsis;
		white-space: nowrap;
	}
	.rtoc__speaker {
		margin-left: auto;
		padding-left: 6px;
		font-size: var(--t-3xs);
		opacity: 0.7;
		flex-shrink: 0;
	}
	.reader-player {
		margin: 0 8px 6px;
		padding: 4px 8px;
		border: 1px solid var(--panel-border, var(--border));
		border-radius: var(--r-md);
		background: var(--panel-bg, var(--bg-panel, var(--bg-surface)));
	}
	.toolbar button {
		font-family: var(--font-mono);
		font-size: var(--t-xs);
		padding: 2px 8px;
		background: transparent;
		border: 1px solid var(--base3);
		border-radius: var(--r-sm);
		color: var(--base6);
		cursor: pointer;
	}
	.toolbar button.active {
		background: var(--id-yours);
		color: var(--bg);
		border-color: var(--id-yours);
	}
	.toolbar .sp { flex: 1; }
	/* JSON action — distinct from view-mode toggles so it doesn't read
	   as a fourth view mode. Tinted with --id-yours like other modal /
	   nav affordances. */
	.toolbar .json-btn {
		color: var(--id-yours);
		border-color: color-mix(in srgb, var(--id-yours) 40%, transparent);
		margin-left: 4px;
	}
	.toolbar .json-btn:hover:not(:disabled) {
		background: color-mix(in srgb, var(--id-yours) 14%, transparent);
		border-color: var(--id-yours);
	}
	.toolbar .json-btn:disabled { opacity: 0.5; cursor: not-allowed; }

	/* Reference-resolution progress: a slim bar + count, shown only while
	   references are still resolving (fetching not-local embeds, etc.). */
	.nd-resolving {
		display: inline-flex;
		align-items: center;
		gap: 6px;
		margin-left: 6px;
		font-family: var(--font-mono);
		font-size: var(--t-xs);
		color: var(--fg-muted);
	}
	.nd-resolving__track {
		display: inline-block;
		width: 48px;
		height: 4px;
		border-radius: 2px;
		background: var(--border, rgba(127, 127, 127, 0.25));
		overflow: hidden;
	}
	.nd-resolving__fill {
		display: block;
		height: 100%;
		width: calc(var(--nd-frac, 0) * 100%);
		background: var(--accent, var(--id-yours));
		transition: width 0.2s ease;
	}
	.nd-resolving__label { white-space: nowrap; }
	@media (prefers-reduced-motion: reduce) {
		.nd-resolving__fill { transition: none; }
	}

	.discussion-summary {
		display: flex;
		align-items: center;
		gap: 6px;
		padding: 4px var(--s-3);
		font-family: var(--font-mono);
		font-size: var(--t-xs);
		color: var(--base5);
		border-bottom: 1px solid var(--panel-border);
		flex-shrink: 0;
	}
	/* Publication-level discussion counts — same quiet pill family as the
	   outline's per-section `hl n` / `cmt n` chips (and PoolStateBadges),
	   so counts read the same at every level. */
	.ds-badge {
		color: var(--base6);
		font-family: var(--font-mono);
		font-size: var(--t-3xs);
		font-weight: 600;
		padding: 0 6px;
		border-radius: 3px;
		line-height: 1.6;
		white-space: nowrap;
	}
	.ds-badge--comments {
		background: color-mix(in srgb, var(--id-yours) 12%, transparent);
		color: var(--id-yours, var(--base7));
	}
	.ds-badge--highlights {
		background: color-mix(in srgb, var(--state-online) 12%, transparent);
		color: var(--state-online, var(--base6));
	}
	.ds-badge--empty { color: var(--base5); font-style: italic; padding: 0; }
	.ds-sep { color: var(--base4); }
	.ds-on-index { color: var(--base5); }
	.ds-source { color: var(--base4); font-size: calc(var(--t-xs) - 1px); }

	/* The highlights badge is interactive — toggles the drawer. */
	.ds-badge--button {
		border: none;
		cursor: pointer;
		font: inherit;
		font-family: var(--font-mono);
		font-size: var(--t-3xs);
		font-weight: 600;
	}
	.ds-badge--button:hover {
		background: color-mix(in srgb, var(--state-online) 28%, transparent);
	}

	.pub-threads {
		padding: 10px var(--s-3);
		border-bottom: 1px solid var(--panel-border);
		flex-shrink: 0;
		max-height: 40%;
		overflow-y: auto;
	}
	/* The scan summary lives inside the expanded block now — drop the
	   standalone-row chrome it used to carry. */
	.pub-threads .discussion-summary {
		border-bottom: none;
		padding: 2px 0 6px;
	}

	.hl-banner {
		display: flex;
		gap: 8px;
		align-items: baseline;
		padding: 6px var(--s-3);
		border-bottom: 1px solid var(--panel-border);
		background: color-mix(in srgb, var(--state-online) 8%, transparent);
		font-size: var(--t-xs);
		flex-shrink: 0;
		flex-wrap: wrap;
	}
	.hl-banner__label {
		font-family: var(--font-mono);
		text-transform: uppercase;
		letter-spacing: 0.06em;
		color: var(--state-online);
	}
	.hl-banner__sample {
		color: var(--fg);
		font-style: italic;
		flex: 1;
		overflow: hidden;
		text-overflow: ellipsis;
		white-space: nowrap;
	}
	.hl-banner__meta {
		font-family: var(--font-mono);
		color: var(--base5);
	}
	.title-card {
		cursor: pointer;
		display: flex;
		align-items: flex-start;
		gap: 12px;
		padding: 4px var(--s-3) 8px;
		border-bottom: 1px solid var(--panel-border);
		flex-shrink: 0;
	}
	.title-card__fold,
	.title-card__unfold {
		font-family: var(--font-mono);
		font-size: var(--t-xs);
		color: var(--base5);
		background: transparent;
		border: 1px solid transparent;
		border-radius: var(--r-sm);
		cursor: pointer;
	}
	.title-card__fold {
		margin-left: auto;
		padding: 0 6px;
		flex-shrink: 0;
	}
	.title-card:focus-visible {
		outline: 1px solid var(--base5);
		outline-offset: -1px;
	}
	.title-card__unfold {
		align-self: stretch;
		text-align: left;
		margin: 2px var(--s-3) 4px;
		/* ~⅓ taller than the 1px-padded chip it was. */
		padding: 4px 8px;
		border-color: var(--panel-border);
	}
	.title-card:hover .title-card__fold,
	.title-card__unfold:hover {
		color: var(--fg);
		border-color: var(--base5);
	}
	.title-summary {
		flex: 1;
		min-width: 0;
		margin: 0;
		font-size: var(--t-xs);
		font-style: italic;
		color: var(--fg-muted, var(--base5));
		line-height: 1.5;
		white-space: pre-wrap;
	}
	.content { flex: 1; overflow: auto; min-height: 0; position: relative; }
	/* Paged: the page scrolls inside PaginatedView, so its Prev/Next bar
	   stays pinned instead of scrolling away with the text. */
	.content.content--paged {
		display: flex;
		flex-direction: column;
		overflow: hidden;
	}
	.empty {
		flex: 1;
		display: flex;
		flex-direction: column;
		gap: 6px;
		align-items: center;
		justify-content: center;
		color: var(--base5);
		font-size: var(--t-sm);
	}
	.loading-status {
		font-family: var(--font-mono);
		font-size: var(--t-xs);
		color: var(--base5);
	}

	/* Fetch-from-relays. The RefreshIcon inside spins while loading — the
	 * button itself never rotates. */
	.title-fetch {
		background: none;
		border: 1px solid var(--base3);
		border-radius: var(--r-sm);
		color: var(--id-yours);
		font-family: var(--font-mono);
		font-size: var(--t-xs);
		padding: 0 6px;
		min-width: 22px;
		height: 22px;
		line-height: 20px;
		cursor: pointer;
		text-align: center;
		display: inline-flex;
		align-items: center;
		justify-content: center;
		gap: 5px;
	}
	.title-fetch {
		margin-left: 6px;
		font-size: var(--t-sm);
	}
	.title-fetch:hover:not(:disabled) {
		border-color: var(--id-yours);
		background: color-mix(in srgb, var(--id-yours) 13%, transparent);
	}
	.title-fetch:disabled {
		opacity: 0.6;
		cursor: progress;
	}

	/* Cross-publication breadcrumb trail. */
	.crumbs {
		display: flex;
		align-items: center;
		flex-wrap: wrap;
		gap: 4px;
		padding: 6px var(--s-3);
		border-bottom: 1px solid var(--panel-border);
		background: var(--panel-bg-soft);
		flex-shrink: 0;
	}
	.crumb {
		font-family: var(--font-mono);
		font-size: var(--t-xs);
		padding: 1px 6px;
		background: transparent;
		border: 1px solid transparent;
		border-radius: var(--r-sm);
		color: var(--id-yours);
		cursor: pointer;
		max-width: 36ch;
		overflow: hidden;
		text-overflow: ellipsis;
		white-space: nowrap;
	}
	.crumb:hover { border-color: var(--id-yours); }
	.crumb--current {
		color: var(--base6);
		cursor: default;
		font-weight: 700;
	}
	/* Loop tail — crumbs ahead of the marker, reachable by cycling back. */
	.crumb--ahead {
		color: var(--base5);
		font-style: italic;
	}
	.crumb--ahead:hover { border-color: var(--base5); }
	.crumb-sep { color: var(--base5); font-size: var(--t-xs); }
	.crumb-prev {
		font-family: var(--font-mono);
		font-size: var(--t-xs);
		padding: 1px 8px;
		background: transparent;
		border: 1px solid var(--panel-border);
		border-radius: var(--r-sm);
		color: var(--id-yours);
		cursor: pointer;
	}
	.crumb-prev:hover:not(:disabled) { border-color: var(--id-yours); }
	.crumb-prev:disabled { color: var(--base5); cursor: default; opacity: 0.5; }

	/* Depth stepper in the tree row. */
	.depth-knob {
		display: inline-flex;
		align-items: center;
		gap: 3px;
		margin-left: 4px;
		font-family: var(--font-mono);
		font-size: var(--t-xs);
		color: var(--base5);
	}
	.depth-knob__val { min-width: 1ch; text-align: center; color: var(--base6); }
	.depth-knob__step {
		font-family: var(--font-mono);
		font-size: var(--t-xs);
		line-height: 1;
		padding: 1px 5px;
		background: transparent;
		border: 1px solid var(--base3);
		border-radius: var(--r-sm);
		color: var(--base6);
		cursor: pointer;
	}
	.depth-knob__step:disabled { opacity: 0.4; cursor: not-allowed; }
	.depth-knob__step:hover:not(:disabled) { border-color: var(--id-yours); }

	.hint {
		padding: 12px;
		font-size: var(--t-xs);
		color: var(--base5);
		font-style: italic;
		text-align: center;
		margin: 0;
	}
	/* ── Strip chrome (2026-09-11): § · paged|scroll · tree · T · M ── */
	.toolbar .seg {
		display: inline-flex;
		border: 1px solid var(--base3);
		border-radius: var(--r-sm);
		overflow: hidden;
	}
	.toolbar .seg button {
		border: 0;
		border-radius: 0;
		border-right: 1px solid var(--base3);
		min-width: 56px;
	}
	.toolbar .seg button:last-child { border-right: 0; }
	.toolbar .tb-icon {
		min-width: 40px;
		padding: 2px 6px;
		display: inline-flex;
		align-items: center;
		justify-content: center;
	}
	.toolbar .tb-layer {
		font-family: var(--font-mono);
		font-size: var(--t-xs);
		min-width: 34px;
	}
	.toolbar .tb-letter {
		font-weight: 700;
		font-size: var(--t-sm);
		color: var(--base7);
	}
	.tree-row {
		display: flex;
		align-items: center;
		gap: 6px;
		padding: 4px var(--s-3) 6px;
		border-bottom: 1px solid var(--panel-border);
		background: var(--panel-bg);
		flex-shrink: 0;
	}
	.tree-row__cap {
		font-family: var(--font-mono);
		font-size: 9px;
		letter-spacing: 0.1em;
		text-transform: uppercase;
		color: var(--base5);
		min-width: 34px;
	}
	.tree-row .tree-all {
		font-family: var(--font-mono);
		font-size: var(--t-xs);
		padding: 2px 8px;
		min-height: 34px;
		background: transparent;
		border: 1px solid var(--base3);
		border-radius: var(--r-sm);
		color: var(--base6);
		cursor: pointer;
	}
	.tree-row .tree-all.active {
		background: var(--id-yours);
		color: var(--bg);
		border-color: var(--id-yours);
	}
	.tree-row .sp { flex: 1; }
	.tools-sheet {
		display: flex;
		flex-direction: column;
		border-bottom: 1px solid var(--panel-border);
		background: var(--panel-bg);
		/* Capped: the sheet scrolls inside itself so the page below keeps
		   its room (and the pager its place). */
		max-height: min(45vh, 420px);
		overflow: auto;
		overscroll-behavior: contain;
		flex-shrink: 0;
	}
	.tools-sheet__sec {
		display: flex;
		flex-direction: column;
		gap: 6px;
		padding: 8px var(--s-3) 10px;
		border-bottom: 1px solid var(--panel-border);
	}
	.tools-sheet__sec:last-child { border-bottom: 0; }
	.tools-sheet__head {
		display: flex;
		align-items: baseline;
		gap: 8px;
		flex-wrap: wrap;
		width: 100%;
		padding: 2px 0;
		background: transparent;
		border: 0;
		color: inherit;
		text-align: left;
		cursor: pointer;
	}
	.tools-sheet__head:hover .cap,
	.tools-sheet__head:hover .chev { color: var(--fg); }
	.tools-sheet__head .chev {
		font-family: var(--font-mono);
		font-size: var(--t-2xs);
		min-width: 1ch;
		color: var(--base5);
	}
	.tools-sheet__head .cap {
		font-family: var(--font-mono);
		font-size: 9px;
		letter-spacing: 0.1em;
		text-transform: uppercase;
		color: var(--base5);
	}
	.tools-sheet__head .hint {
		font-family: var(--font-sans);
		font-size: var(--t-xs);
		color: var(--base5);
	}
	.tools-sheet__row {
		display: flex;
		flex-wrap: wrap;
		gap: 6px;
		align-items: center;
	}
	.tools-sheet__row button {
		font-family: var(--font-mono);
		font-size: var(--t-xs);
		padding: 2px 8px;
		min-height: 32px;
		background: transparent;
		border: 1px solid var(--base3);
		border-radius: var(--r-sm);
		color: var(--base6);
		cursor: pointer;
	}
	.tools-sheet__row button:disabled { opacity: 0.5; cursor: not-allowed; }
	.tools-sheet__row .tools-key {
		margin-left: 6px;
		font: 600 var(--t-3xs) / 1.2 var(--font-mono);
		color: var(--base5);
		border: 1px solid var(--panel-border);
		border-radius: 3px;
		padding: 0 4px;
	}
	.tools-sheet__row button.active,
	.tools-sheet__row button.hl-mode-pill--on {
		background: var(--id-yours);
		color: var(--bg);
		border-color: var(--id-yours);
	}
	.tools-sheet__row button.edit { color: var(--red); border-color: var(--red); }
	.tools-sheet__row button.armed { color: var(--id-forked); border-color: var(--id-forked); }
	.tools-sheet__row .layer-none { font-size: var(--t-xs); color: var(--fg-muted); }
	.tree-row .depth-knob__val { white-space: nowrap; }
	@media (max-width: 480px) {
		.tools-sheet__row button,
		.tree-row .tree-all,
		.tree-row .depth-knob__step { min-height: 40px; }
		/* 390 px: caption goes, "expand all" → "expand" (see .tree-all--long). */
		.tree-row__cap { display: none; }
		.tree-row .tree-all--long .long { display: none; }
	}
	.ins-scope {
		font-size: calc(var(--t-xs) - 2px);
		opacity: 0.8;
	}
</style>
