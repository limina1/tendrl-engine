<script lang="ts">
	import CoverImage from '$lib/components/CoverImage.svelte';
	import { untrack } from 'svelte';
	import { getAppState } from '$lib/state.svelte';
	import ProfileName from '$lib/components/ProfileName.svelte';
	import PoolStateBadges from '$lib/components/PoolStateBadges.svelte';
	import { getActiveStore, type NavAction } from '../buffer-store.svelte';
	import type { Buffer } from '../types';
	import type { PublicationSummary } from '$lib/types';
	import { promptText } from '$lib/wm/text-prompt.svelte';
	import * as history from '$lib/history.svelte';
	import * as nar from '$lib/narration.svelte';
	import { feedKinds, loadFeedKinds } from '$lib/feed-kinds.svelte';
	import {
		discovery,
		trigger as triggerTip,
		setTipVars,
		completeTip
	} from '$lib/wm/discovery.svelte';

	let { buffer }: { buffer: Buffer } = $props();

	const app = getAppState();
	const store = getActiveStore();

	/** The feed's two modes: per-relay timelines (one relay's publications
	 *  at a time, picked from the relays the local store has provenance
	 *  from) and the bookshelf (the user's saved-books list event — the
	 *  data source lands later; the mode is here so the switch exists). */
	type FeedMode = 'relays' | 'bookshelf' | 'history';
	type FeedViewState = { mode: FeedMode; cursor: number };

	// View state (mode + cursor) is per-buffer and survives a buffer switch
	// via store.bufferState; the selected timeline lives in AppState because
	// every listPublications call has to carry it.
	// svelte-ignore state_referenced_locally
	const savedView = store.bufferState.get(buffer.id) as FeedViewState | undefined;

	let mode = $state<FeedMode>(savedView?.mode ?? 'relays');
	let cursor = $state(savedView?.cursor ?? 0);
	let listEl: HTMLDivElement | undefined = $state();

	// The feed kind registry (engine-owned, `src/feed_kinds.rs`) as a
	// checkable list: any subset of kinds, with all / none / invert (the
	// FetchConfirmModal idiom), plus the kind-0 presence check. Clicks edit
	// a draft; the draft is written once, a beat after the last click, and
	// the feed reloads — so all/none/invert or a run of ticks is one read.
	$effect(() => {
		void loadFeedKinds();
	});
	let kindBusy = $state(false);
	let kindsOpen = $state(false);
	/** The checked set being edited; null = mirror the engine's view. */
	let kindDraft = $state<Set<number> | null>(null);
	const checkedKinds = $derived(kindDraft ?? new Set(feedKinds.enabledKinds()));
	let kindTimer: ReturnType<typeof setTimeout> | null = null;
	function editKinds(next: Set<number>) {
		kindDraft = next;
		if (kindTimer) clearTimeout(kindTimer);
		kindTimer = setTimeout(() => {
			kindTimer = null;
			void applyKinds();
		}, 450);
	}
	async function applyKinds() {
		const draft = kindDraft;
		if (!draft) return;
		kindBusy = true;
		try {
			await feedKinds.setOnly([...draft]);
			// a click that landed while the write was in flight stays a draft
			if (kindDraft === draft) kindDraft = null;
			await app.loadFeed();
		} catch (e) {
			kindDraft = null;
			app.pushToast(e instanceof Error ? e.message : String(e), 'error');
		} finally {
			kindBusy = false;
		}
	}
	function toggleKind(kind: number) {
		const next = new Set(checkedKinds);
		if (next.has(kind)) next.delete(kind);
		else next.add(kind);
		editKinds(next);
	}
	const allKindNums = $derived(feedKinds.view.kinds.map((k) => k.kind));
	const kindsAll = () => editKinds(new Set(allKindNums));
	const kindsNone = () => editKinds(new Set());
	const kindsInvert = () => editKinds(new Set(allKindNums.filter((k) => !checkedKinds.has(k))));
	async function toggleRequireProfile() {
		if (kindBusy) return;
		kindBusy = true;
		try {
			await feedKinds.setRequireProfile(!feedKinds.view.require_profile);
			await app.loadFeed();
		} catch (e) {
			app.pushToast(e instanceof Error ? e.message : String(e), 'error');
		} finally {
			kindBusy = false;
		}
	}

	$effect(() => {
		return () => {
			store.bufferState.set(buffer.id, { mode, cursor } satisfies FeedViewState);
		};
	});

	$effect(() => {
		untrack(() => {
			app.loadFeed();
			void app.loadFeedRelays();
		});
	});

	// Bookshelf loads when the mode flips to it (and on a remount into it).
	// `mode` is local view state that loadBookshelf never writes, so this
	// can't self-trigger; the async fn's own reads are plain latches.
	$effect(() => {
		if (mode !== 'bookshelf') return;
		untrack(() => void app.loadBookshelf());
	});

	// History (local, engine-side): where you were in each publication.
	$effect(() => {
		if (mode !== 'history') return;
		untrack(() => void history.ensureLoaded());
	});
	function openHistory(h: { coord: string; title?: string | null }) {
		const c = history.parseCoord(h.coord);
		if (!c) return;
		openPub({ addr: c, title: h.title ?? null, section_count: 0 });
	}
	async function listenHistory(h: { coord: string; title?: string | null }) {
		const c = history.parseCoord(h.coord);
		if (!c) return;
		openHistory(h);
		// The playlist comes from the cached recordings of the publication.
		await nar.refresh(c.pubkey, c.d_tag, 'local_only');
		if (!nar.resumeOrPlay(c.pubkey, c.d_tag, h.title ?? null)) app.pushToast('No recordings known locally for this publication', 'info');
	}

	const DEFAULT_SHELF = 'my-book-collection';
	/** Shelf picker rows: every 30045 the pubkey publishes, default first.
	 *  The default shelf is always offered (even before any event is held)
	 *  and the selected one is never dropped, so the select can't go blank. */
	const shelfRows = $derived.by(() => {
		const rows: { value: string; label: string }[] = [];
		const seen = new Set<string>();
		const add = (d: string, title?: string, count?: number) => {
			if (seen.has(d)) return;
			seen.add(d);
			const name = d === DEFAULT_SHELF ? 'my books' : (title ?? d);
			rows.push({ value: d, label: count === undefined ? name : `${name} (${count})` });
		};
		add(DEFAULT_SHELF, undefined, app.bookshelf?.shelves.find((s) => s.d_tag === DEFAULT_SHELF)?.count);
		for (const sh of app.bookshelf?.shelves ?? []) add(sh.d_tag, sh.title, sh.count);
		const cur = app.bookshelfShelf ?? DEFAULT_SHELF;
		add(cur);
		if (app.identityStatus?.pubkey) rows.push({ value: '__new__', label: '+ new shelf…' });
		return rows;
	});

	async function onPickShelf(e: Event) {
		const sel = e.currentTarget as HTMLSelectElement;
		const v = sel.value;
		cursor = 0;
		if (v === '__new__') {
			// Snap the select back; the new shelf is selected once it exists.
			sel.value = app.bookshelfShelf ?? DEFAULT_SHELF;
			const title = await promptText({
				title: 'New bookshelf',
				placeholder: 'Shelf name',
				hint: 'A named kind-30045 shelf; the d-tag is derived from the name. Signed locally, broadcast when ready.',
				confirmLabel: 'Create'
			});
			if (!title) return;
			const d = await app.createShelf(title);
			if (d) void app.selectBookshelfShelf(d === DEFAULT_SHELF ? null : d);
			return;
		}
		void app.selectBookshelfShelf(v === DEFAULT_SHELF ? null : v);
	}

	const isMyShelf = $derived(
		!!app.identityStatus?.pubkey && app.bookshelf?.pubkey === app.identityStatus.pubkey
	);

	async function unshelve(pub_item: PublicationSummary) {
		await app.unshelveBook(
			`${pub_item.addr.kind}:${pub_item.addr.pubkey}:${pub_item.addr.d_tag}`,
			app.bookshelfShelf
		);
	}

	/** Bookshelf rows the store holds, in shelf order — the navigable list. */
	const shelfPubs = $derived(
		(app.bookshelf?.books ?? []).filter((b): b is PublicationSummary & { missing: false } => !b.missing)
	);
	const shelfMissing = $derived((app.bookshelf?.books ?? []).filter((b) => b.missing));
	/** The list j/k/Enter act on in the current mode. */
	const activeList = $derived(mode === 'relays' ? app.feed : shelfPubs);

	/** Picker value ↔ timeline: the composite is the empty string (a
	 *  `<select>` can't hold null), everything else passes through. */
	const ALL = '';
	const pickerValue = $derived(app.feedTimeline ?? ALL);

	/** Rows for the picker, in the engine's order (most-indexed relay
	 *  first). Labels carry no counts: the engine tallies every index a
	 *  relay holds, nested and empty ones included, while the feed lists
	 *  roots — the header's count is the honest number. The selected
	 *  timeline is always present even when the scan no longer lists it
	 *  (e.g. its last publication was ignored) so the select never goes
	 *  blank. */
	const pickerRows = $derived.by(() => {
		const rows: { value: string; label: string }[] = [];
		const rel = app.feedRelays;
		rows.push({ value: ALL, label: 'all relays' });
		if (rel && rel.local > 0) rows.push({ value: 'local', label: 'local only' });
		for (const r of rel?.relays ?? []) {
			rows.push({ value: r.relay, label: relayHost(r.relay) });
		}
		const cur = app.feedTimeline;
		if (cur && !rows.some((r) => r.value === cur)) {
			rows.push({ value: cur, label: cur === 'local' ? 'local only' : relayHost(cur) });
		}
		return rows;
	});

	/** `wss://relay.damus.io` → `relay.damus.io` for labels. */
	function relayHost(url: string): string {
		return url.replace(/^wss?:\/\//, '').replace(/\/$/, '');
	}

	const timelineLabel = $derived(
		app.feedTimeline === null
			? 'all relays'
			: app.feedTimeline === 'local'
				? 'local only'
				: relayHost(app.feedTimeline)
	);

	/** On a relay timeline the provenance pill should name THAT relay, not
	 *  whichever the engine listed first — so lead with it. Pure ordering
	 *  for display; the set is unchanged. */
	function relaysForPill(relays: string[]): string[] {
		const cur = app.feedTimeline;
		if (!cur || cur === 'local') return relays;
		const host = relayHost(cur);
		const i = relays.findIndex((r) => relayHost(r) === host);
		if (i <= 0) return relays;
		return [relays[i], ...relays.slice(0, i), ...relays.slice(i + 1)];
	}

	function onPickTimeline(e: Event) {
		const v = (e.currentTarget as HTMLSelectElement).value;
		cursor = 0;
		void app.selectFeedTimeline(v === ALL ? null : v);
	}

	function setMode(m: FeedMode) {
		if (m === mode) return;
		mode = m;
		cursor = 0;
	}

	$effect(() => {
		// Clamp cursor when the active list's length changes.
		if (cursor >= activeList.length) cursor = Math.max(0, activeList.length - 1);
	});

	// Walkthrough: once the feed has events, introduce the top publication +
	// its provenance pills — the first beats of the walk in either network mode
	// (after the approved first pull in Confirm, the silent one in Auto).
	// `discovery.epoch` is a dependency so a replay re-fires them with fresh
	// vars. trigger() itself no-ops when the walk is off or the tip is seen /
	// queued; `walk-done` seen means an established user — never nag.
	$effect(() => {
		const top = app.feed[0];
		void discovery.epoch;
		if (!top) return;
		untrack(() => {
			if (!discovery.enabled || discovery.seen.includes('walk-done')) return;
			const s = top.section_count;
			const r = top.relays.length;
			// Pre-stash the chained badges tip's relay count (it surfaces via `next`).
			setTipVars('feed-first-badges', {
				relays: r === 0 ? 'no relays yet' : `${r} relay${r === 1 ? '' : 's'}`
			});
			triggerTip('feed-first-pub', {
				title: top.title ?? '[Untitled]',
				sections: `${s} section${s === 1 ? '' : 's'}`
			});
		});
	});

	// Walkthrough: arriving on the feed is what `go-home` asked for — complete
	// that card and surface the resync beat on the Sync button. Mount-once.
	$effect(() => {
		untrack(() => {
			completeTip('go-home');
			if (discovery.seen.includes('go-home')) triggerTip('feed-resync');
		});
	});

	function formatTime(ts: number): string {
		return new Date(ts * 1000).toLocaleDateString();
	}

	function openPub(pub: { addr: { kind: number; pubkey: string; d_tag: string }; title: string | null; section_count: number }) {
		const id = `reader:${pub.addr.kind}:${pub.addr.pubkey}:${pub.addr.d_tag}`;
		store.openBuffer({
			className: 'work',
			buffer: {
				id,
				kind: 'reader',
				label: 'reader',
				kicker: pub.title ?? '[Untitled]'
			}
		});
	}

	/** "part of N" badge → find the publications that contain this one. Reveals
	 *  the search buffer and runs a reverse a-tag query (`k:30040 a:<coord>`),
	 *  which lists every 30040 index referencing this publication as a child. */
	function findContainers(addr: { kind: number; pubkey: string; d_tag: string }) {
		store.openBuffer({
			className: 'research',
			buffer: { id: 'search', kind: 'search', label: 'search', kicker: 'containing' }
		});
		app.searchFor(`k:30040 a:${addr.kind}:${addr.pubkey}:${addr.d_tag}`);
	}

	function scrollCursorIntoView() {
		if (!listEl) return;
		const row = listEl.querySelector<HTMLDivElement>(`.row[data-cursor="${cursor}"]`);
		if (!row) return;
		// Bounds-check rather than scrollIntoView({block:'nearest'}) — that
		// API tends to nudge the viewport on every keystroke. Here the
		// scrollbar only moves when the cursor would actually leave the
		// visible area, so j/k moves the selection within the visible
		// list and only scrolls at the edges.
		const listRect = listEl.getBoundingClientRect();
		const rowRect = row.getBoundingClientRect();
		if (rowRect.top < listRect.top) {
			listEl.scrollTop -= listRect.top - rowRect.top;
		} else if (rowRect.bottom > listRect.bottom) {
			listEl.scrollTop += rowRect.bottom - listRect.bottom;
		}
	}

	function handleNav(action: NavAction): boolean {
		const list = activeList;
		const total = list.length;
		if (total === 0) return false;
		if (action === 'down') {
			cursor = Math.min(total - 1, cursor + 1);
			queueMicrotask(scrollCursorIntoView);
			return true;
		}
		if (action === 'up') {
			cursor = Math.max(0, cursor - 1);
			queueMicrotask(scrollCursorIntoView);
			return true;
		}
		if (action === 'top') {
			cursor = 0;
			queueMicrotask(scrollCursorIntoView);
			return true;
		}
		if (action === 'bottom') {
			cursor = total - 1;
			queueMicrotask(scrollCursorIntoView);
			return true;
		}
		if (action === 'select' || action === 'right') {
			openPub(list[cursor]);
			return true;
		}
		if (action === 'menu') {
			const cur = list[cursor];
			if (cur) app.openAddressableInModal(cur.addr);
			return true;
		}
		return false;
	}

	// $effect rather than onMount: with our `{#key buffer.id}{#if kind}`
	// dispatch in BufferRenderer, onMount didn't fire reliably. $effect
	// always fires during reactive setup. _navHandlers is non-reactive
	// so this can't loop.
	$effect(() => {
		const id = buffer.id;
		const handler = handleNav;
		untrack(() => store.registerNavHandler(id, handler));
		return () => untrack(() => store.unregisterNavHandler(id));
	});
</script>

{#snippet pubRow(pub_item: PublicationSummary, i: number, onremove?: () => void)}
	<!-- svelte-ignore a11y_no_static_element_interactions -->
	<div
		class="row"
		class:row--cursor={i === cursor}
		data-cursor={i}
		data-tour={i === 0 ? 'feed-first-pub' : undefined}
		onclick={() => { cursor = i; openPub(pub_item); }}
		onkeydown={(e) => {
			if (e.key === 'Enter') openPub(pub_item);
		}}
		role="button"
		tabindex="0"
	>
		<span class="cursor-marker" aria-hidden="true">{i === cursor ? '›' : ' '}</span>
		<div class="row-body">
		<!-- Two columns: text (title/summary/footer, truncating) on
		     the left, the controls rail on the right. The rail is a
		     fixed-width column so preview text can never run under
		     the pills/menu, whatever the pane width. -->
		{#if pub_item.image}<CoverImage url={pub_item.image} variant="thumb" />{/if}
		<div class="row-main">
			<span class="title">{pub_item.title ?? '[Untitled]'}</span>
			{#if pub_item.summary}
				<p class="summary">{pub_item.summary}</p>
			{/if}
			<div class="row-foot">
				<span class="author"><ProfileName pubkey={pub_item.author_pubkey} onviewprofile={app.handleViewProfile} /></span>
				<span class="time">{formatTime(pub_item.created_at)}</span>
			</div>
		</div>
		<!-- Rail reads in one fixed order everywhere (feed + reader
		     outline): provenance/pool pills, counts, menu last — so
		     the menu pill lines up row to row. -->
		<div class="row-rail">
			{#if pub_item.local}
				<button
					class="pill pill--broadcast"
					onclick={(e) => {
						e.stopPropagation();
						app.broadcastModal = {
							coord: `${pub_item.addr.kind}:${pub_item.addr.pubkey}:${pub_item.addr.d_tag}`,
							title: pub_item.title ?? null
						};
					}}
					title="Broadcast this signed local snapshot — pick events and relays"
				>broadcast</button>
			{/if}
			<!-- Provenance (local / relay / remote) lives inside the
			     unified pool-state stack so the row reads in one column.
			     "local" = signed but not broadcast (LocalPublicationTracker). -->
			<PoolStateBadges
				anchor={i === 0 ? 'feed-first-badges' : undefined}
				item={app.findPoolItemByAddr(pub_item.addr)}
				onpillctx={() => app.pillActionByAddr(pub_item.addr, 'context')}
				onpillcmp={() => app.pillActionByAddr(pub_item.addr, 'compose')}
				onpilldrop={() => app.pillActionByAddr(pub_item.addr, 'drop')}
				signed={pub_item.signed}
				relays={relaysForPill(pub_item.relays)}
				local={pub_item.local}
				forked={pub_item.forked}
				containedIn={pub_item.contained_in?.length ?? 0}
				onpartof={() => findContainers(pub_item.addr)}
			/>
			{#if feedKinds.entry(pub_item.addr.kind)?.has_sections ?? pub_item.addr.kind === 30040}
				<span class="meta">{pub_item.section_count} sections</span>
			{:else}
				<span class="meta meta--kind" title={`kind ${pub_item.addr.kind}`}>{feedKinds.entry(pub_item.addr.kind)?.label ?? `kind ${pub_item.addr.kind}`}</span>
			{/if}
			{#if onremove}
				<button
					class="pill pill--remove"
					onclick={(e) => { e.stopPropagation(); onremove(); }}
					title="Take this book off the shelf (signs a new shelf version; broadcast when ready)"
				>remove</button>
			{/if}
			<button
				class="pill pill--menu"
				data-tour={i === 0 ? 'menu-pill' : undefined}
				onclick={(e) => {
					e.stopPropagation();
					app.openAddressableInModal(pub_item.addr);
				}}
				title="Open the event menu (m)"
			>menu</button>
		</div>
		</div>
	</div>
{/snippet}

<div class="feed-wrap" data-tour="feed">
	<div class="feed-header">
		<div class="modes" role="tablist" aria-label="Feed mode">
			<button
				class="mode"
				class:mode--active={mode === 'relays'}
				role="tab"
				aria-selected={mode === 'relays'}
				onclick={() => setMode('relays')}
			>relays</button>
			<button
				class="mode"
				class:mode--active={mode === 'bookshelf'}
				role="tab"
				aria-selected={mode === 'bookshelf'}
				onclick={() => setMode('bookshelf')}
			>bookshelf</button>
			<button
				class="mode"
				class:mode--active={mode === 'history'}
				role="tab"
				aria-selected={mode === 'history'}
				onclick={() => setMode('history')}
			>history</button>
		</div>
		{#if mode === 'relays'}
			<!-- One timeline per relay the local store has provenance from.
			     Native select: the rows are data, not actions, and it keeps
			     the keyboard/mobile picker for free (see feat-ui-patterns,
			     menu idioms — this is a listbox, not a fifth menu). -->
			<select
				class="timeline-select"
				value={pickerValue}
				onchange={onPickTimeline}
				aria-label="Relay timeline"
				title="Which relay's publications to list"
			>
				{#each pickerRows as row (row.value)}
					<option value={row.value}>{row.label}</option>
				{/each}
			</select>
			{#if feedKinds.loaded}
				<button
					class="sync kinds-btn"
					class:kinds-btn--open={kindsOpen}
					aria-expanded={kindsOpen}
					onclick={() => (kindsOpen = !kindsOpen)}
					title={`Which kinds the feed lists — ${feedKinds.view.kinds.filter((k) => checkedKinds.has(k.kind)).map((k) => k.plural).join(', ') || 'none'}${feedKinds.view.require_profile ? ' · authors with a profile only' : ''}`}
				>kinds {checkedKinds.size}/{allKindNums.length}{feedKinds.view.require_profile ? ' · ✓profile' : ''} {kindsOpen ? '▴' : '▾'}</button>
			{/if}
			<span class="count">{app.feed.length}</span>
			<button
				class="sync"
				data-tour="feed-sync-button"
				onclick={() => {
					// Walkthrough: pressing Sync is what the fetch / resync cards asked for.
					completeTip('feed-fetch');
					completeTip('feed-resync');
					app.handleFeedSync();
				}}
				disabled={app.feedSyncing}
				title={app.feedTimeline && app.feedTimeline !== 'local'
					? `Fetch this timeline from ${relayHost(app.feedTimeline)}`
					: 'Fetch publications from your read relays'}
			>
				{app.feedSyncing ? 'Syncing…' : 'Sync'}
			</button>
		{:else if mode === 'bookshelf'}
			<!-- Same listbox idiom as the relay picker: one 30045 shelf per row. -->
			<select
				class="timeline-select"
				value={app.bookshelfShelf ?? DEFAULT_SHELF}
				onchange={onPickShelf}
				aria-label="Bookshelf"
				disabled={app.bookshelfError === 'none'}
				title={app.bookshelf?.bookshelf ? `kind 30045 · d ${app.bookshelf.bookshelf.d_tag} · ${app.bookshelf.bookshelf.event_id.slice(0, 12)}…` : 'Which shelf (kind 30045 d-tag) to list'}
			>
				{#each shelfRows as row (row.value)}
					<option value={row.value}>{row.label}</option>
				{/each}
			</select>
			<span class="count">{shelfPubs.length}{shelfMissing.length ? ` +${shelfMissing.length} missing` : ''}</span>
			{#if isMyShelf && app.bookshelf?.local && app.bookshelf.event}
				<button
					class="sync sync--broadcast"
					onclick={() => app.broadcastShelf(app.bookshelf?.event)}
					title="This shelf is signed locally and no relay has accepted it yet — push it to your publish relays"
				>broadcast</button>
			{/if}
			<button
				class="sync"
				onclick={app.handleBookshelfSync}
				disabled={app.bookshelfSyncing || app.bookshelfError === 'none'}
				title="Fetch your bookshelf from your read relays and backfill the books it lists"
			>
				{app.bookshelfSyncing ? 'Syncing…' : 'Sync'}
			</button>
		{/if}
	</div>
	{#if mode === 'relays' && feedKinds.loaded && kindsOpen}
		<!-- What the feed lists: the engine's kind registry as a checkable
		     list (any subset), plus the presence check — authors with no
		     kind-0 profile are likelier spam; the engine pulls missing
		     profiles on its own. -->
		<div class="kind-panel" role="group" aria-label="Kinds in the feed">
			<div class="kind-head">
				<span class="kind-head__t">kinds in the feed</span>
				<span class="kind-tools">
					<button class="kind-tool" onclick={kindsAll} disabled={checkedKinds.size === allKindNums.length} title="Check every kind">all</button>
					<button class="kind-tool" onclick={kindsNone} disabled={checkedKinds.size === 0} title="Uncheck every kind (an empty feed)">none</button>
					<button class="kind-tool" onclick={kindsInvert} title="Invert the selection: checked kinds become unchecked and the other way round">invert</button>
				</span>
			</div>
			<ul class="kind-list">
				{#each feedKinds.view.kinds as k (k.kind)}
					<li>
						<label class="kind-row">
							<input type="checkbox" checked={checkedKinds.has(k.kind)} onchange={() => toggleKind(k.kind)} />
							<span class="kind-name">{k.plural}</span>
							<code class="kind-num">{k.kind}</code>
							<span class="kind-desc">{k.description}</span>
						</label>
					</li>
				{/each}
			</ul>
			<label class="kind-row kind-row--profile">
				<input type="checkbox" checked={feedKinds.view.require_profile} disabled={kindBusy} onchange={toggleRequireProfile} />
				<span class="kind-name">has profile</span>
				<span class="kind-desc">only authors with a kind-0 profile (your own work always shows) — profile-less keys are far likelier spam; missing profiles are pulled automatically (Auto mode, or with a Sync you approve)</span>
			</label>
		</div>
	{/if}
	{#if mode === 'history'}
		{#if !history.isLoaded()}
			<div class="empty"><p>Loading history…</p></div>
		{:else if history.all().length === 0}
			<div class="empty">
				<p>Nothing read or listened to yet.</p>
				<p class="hint">Opening a publication or playing a narration records where you were, on this device only.</p>
			</div>
		{:else}
			<div class="feed-list" bind:this={listEl}>
				{#each history.all() as h, i (h.coord)}
					<!-- svelte-ignore a11y_no_static_element_interactions -->
					<div
						class="row"
						class:row--cursor={i === cursor}
						data-cursor={i}
						onclick={() => { cursor = i; openHistory(h); }}
						onkeydown={(e) => { if (e.key === 'Enter') openHistory(h); }}
						role="button"
						tabindex="0"
					>
						<span class="cursor-marker" aria-hidden="true">{i === cursor ? '›' : ' '}</span>
						<div class="row-body">
							<div class="row-main">
								<span class="title">{h.title ?? history.parseCoord(h.coord)?.d_tag ?? h.coord}</span>
								<div class="hist-places">
									<span class="hist-kind">{history.kindLabel(h.coord)}</span>
									{#if h.section}
										<span class="hist-place" title={h.section.coord}>📖 {h.section.title ?? 'section'}</span>
									{/if}
									{#if h.audio}
										<span class="hist-place" title={h.audio.coord}>
											🎧 {h.audio.title ?? 'section'} · {nar.fmtTime(h.audio.position_secs)}{#if h.audio.duration_secs} / {nar.fmtTime(h.audio.duration_secs)}{/if}
										</span>
									{/if}
								</div>
								<div class="row-foot">
									<span class="author"><ProfileName pubkey={h.author} onviewprofile={app.handleViewProfile} /></span>
									<span class="time">{history.fmtWhen(h.updated_at)}</span>
								</div>
							</div>
							<div class="hist-actions">
								{#if h.audio}
									<button class="hist-btn" title="Resume listening" onclick={(e) => { e.stopPropagation(); void listenHistory(h); }}>▶ listen</button>
								{/if}
								<button class="hist-btn" title="Forget this entry" onclick={(e) => { e.stopPropagation(); void history.remove(h.coord); }}>×</button>
							</div>
						</div>
					</div>
				{/each}
				<div class="more">
					<button onclick={() => void history.remove('*')}>Clear history</button>
				</div>
			</div>
		{/if}
	{:else if mode === 'bookshelf'}
		{#if app.bookshelfLoading && !app.bookshelf}
			<div class="empty"><p>Loading bookshelf…</p></div>
		{:else if app.bookshelfError === 'none'}
			<div class="empty">
				<p>No identity.</p>
				<p class="hint">Sign in to see the books saved on your bookshelf (kind 30045).</p>
			</div>
		{:else if !app.bookshelf?.bookshelf}
			<div class="empty">
				<p>No {app.bookshelfShelf ? `“${app.bookshelfShelf}” shelf` : 'bookshelf'} found locally.</p>
				<button onclick={app.handleBookshelfSync} disabled={app.bookshelfSyncing}>
					{app.bookshelfSyncing ? 'Syncing…' : 'Fetch from relays'}
				</button>
			</div>
		{:else if shelfPubs.length === 0 && shelfMissing.length === 0}
			<div class="empty">
				<p>Your bookshelf is empty.</p>
				<p class="hint">Books saved with the Bookshelf app will list here.</p>
			</div>
		{:else}
			<div class="feed-list" bind:this={listEl}>
				{#each shelfPubs as pub_item, i (`${pub_item.addr.pubkey}:${pub_item.addr.d_tag}`)}
					{@render pubRow(pub_item, i, isMyShelf ? () => unshelve(pub_item) : undefined)}
				{/each}
				{#if shelfMissing.length}
					<div class="missing">
						<div class="missing-head">
							<span>{shelfMissing.length} not in your library</span>
							<button class="sync" onclick={app.handleBookshelfSync} disabled={app.bookshelfSyncing}>
								{app.bookshelfSyncing ? 'Fetching…' : 'Fetch'}
							</button>
						</div>
						{#each shelfMissing as m (`${m.addr.pubkey}:${m.addr.d_tag}`)}
							<div class="missing-row" title={`30040:${m.addr.pubkey}:${m.addr.d_tag}`}>
								<span class="missing-d">{m.addr.d_tag}</span>
								<span class="missing-by"><ProfileName pubkey={m.addr.pubkey} onviewprofile={app.handleViewProfile} /></span>
								{#if m.relay_hint}<span class="missing-hint">{relayHost(m.relay_hint)}</span>{/if}
							</div>
						{/each}
					</div>
				{/if}
			</div>
		{/if}
	{:else if app.feedLoading && app.feed.length === 0}
		<div class="empty"><p>Loading publications…</p></div>
	{:else if app.feed.length > 0}
		<!-- While a (local) read is pending the previous rows stay up,
		     dimmed, rather than blanking to "Loading…". -->
		<div class="feed-list" class:feed-list--pending={app.feedLoading} bind:this={listEl}>
			{#each app.feed as pub_item, i (`${pub_item.addr.kind}:${pub_item.addr.pubkey}:${pub_item.addr.d_tag}`)}
				{@render pubRow(pub_item, i)}
			{/each}
			{#if app.feedHasMore}
				<div class="more">
					<button onclick={app.handleFeedLoadMore} disabled={app.feedLoadingMore}>
						{app.feedLoadingMore ? 'Loading…' : 'Load more'}
					</button>
				</div>
			{/if}
		</div>
	{:else if feedKinds.loaded && feedKinds.enabledKinds().length === 0}
		<div class="empty">
			<p>No kinds checked — the feed lists nothing.</p>
			<button onclick={() => (kindsOpen = true)}>choose kinds</button>
		</div>
	{:else}
		<div class="empty">
			<p>No publications from {timelineLabel} locally.</p>
			{#if app.feedTimeline === 'local'}
				<p class="hint">Signed snapshots that no relay has accepted yet list here.</p>
			{:else}
				<button onclick={app.handleFeedSync} disabled={app.feedSyncing}>
					{app.feedSyncing ? 'Syncing…' : app.feedTimeline ? `Fetch from ${timelineLabel}` : 'Fetch from relays'}
				</button>
				{#if feedKinds.view.require_profile}
					<p class="hint">Authors without a profile are hidden.</p>
					<button onclick={toggleRequireProfile} disabled={kindBusy}>show them too</button>
				{/if}
			{/if}
		</div>
	{/if}
</div>

<style>
	.feed-wrap { display: flex; flex-direction: column; height: 100%; min-height: 0; }
	.hist-places { display: flex; flex-wrap: wrap; gap: 4px 12px; font-size: var(--t-xs); color: var(--fg-muted); margin: 2px 0; }
	.hist-kind { text-transform: uppercase; letter-spacing: 0.04em; opacity: 0.8; }
	.hist-place { white-space: nowrap; overflow: hidden; text-overflow: ellipsis; max-width: 100%; }
	.hist-actions { display: flex; flex-direction: column; gap: 4px; align-items: flex-end; flex-shrink: 0; }
	.hist-btn { background: none; border: 1px solid var(--panel-border); border-radius: var(--r-sm); color: var(--fg-muted); font: inherit; font-size: var(--t-xs); padding: 1px 6px; cursor: pointer; }
	.hist-btn:hover { color: var(--fg); }
	.feed-list { flex: 1; overflow-y: auto; }
	.feed-list--pending { opacity: 0.55; }
	.feed-header {
		flex-shrink: 0;
		background: var(--panel-bg);
		padding: 6px 12px;
		font-size: var(--t-xs);
		color: var(--base6);
		border-bottom: 1px solid var(--panel-border);
		display: flex;
		align-items: center;
		gap: 8px;
		flex-wrap: wrap;
	}
	/* relays | bookshelf — a two-tab segment in the mode-line pill idiom. */
	.modes { display: inline-flex; border: 1px solid var(--base3); border-radius: var(--r-sm); overflow: hidden; }
	.mode {
		font-family: var(--font-mono);
		font-size: var(--t-xs);
		font-weight: 600;
		text-transform: uppercase;
		letter-spacing: 0.05em;
		padding: 2px 8px;
		background: transparent;
		border: 0;
		color: var(--base6);
		cursor: pointer;
	}
	.mode + .mode { border-left: 1px solid var(--base3); }
	.mode:hover { color: var(--fg); }
	.mode--active { background: color-mix(in srgb, var(--id-yours) 22%, transparent); color: var(--fg); }
	.timeline-select {
		flex: 1;
		min-width: 12ch;
		max-width: 36ch;
		font-family: var(--font-mono);
		font-size: var(--t-xs);
		padding: 2px 6px;
		background: var(--panel-bg-soft);
		border: 1px solid var(--base3);
		border-radius: var(--r-sm);
		color: var(--fg);
		cursor: pointer;
	}
	.sync--broadcast { border-color: var(--id-yours); color: var(--fg); }
	.pill--remove { cursor: pointer; }
	.count { font-variant-numeric: tabular-nums; color: var(--base5); margin-left: auto; white-space: nowrap; }
	/* Books the shelf lists but the store doesn't hold — bare coordinates
	   until a fetch lands them, kept below the real rows. */
	.missing { border-top: 1px dashed var(--panel-border); padding: 8px 12px; }
	.missing-head {
		display: flex; align-items: center; justify-content: space-between;
		font-size: var(--t-xs); color: var(--base5); text-transform: uppercase; letter-spacing: 0.05em;
		margin-bottom: 4px;
	}
	.missing-row { display: flex; gap: 8px; align-items: baseline; font-size: var(--t-xs); color: var(--base6); padding: 2px 0; min-width: 0; }
	.missing-d { font-family: var(--font-mono); color: var(--fg); overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
	.missing-by { color: var(--base5); white-space: nowrap; }
	.missing-hint { margin-left: auto; color: var(--base5); font-family: var(--font-mono); white-space: nowrap; }
	.hint { font-size: var(--t-xs); color: var(--base5); margin: 0; max-width: 40ch; text-align: center; }
	.sync {
		font-family: var(--font-mono);
		font-size: var(--t-xs);
		padding: 2px 8px;
		background: transparent;
		border: 1px solid var(--base3);
		border-radius: var(--r-sm);
		color: var(--base6);
		cursor: pointer;
	}
	.sync:hover:not(:disabled) { color: var(--fg); border-color: var(--base4); }
	.row {
		padding: 8px 12px;
		border-bottom: 1px solid var(--panel-border);
		cursor: pointer;
		border-left: 3px solid var(--id-remote);
		display: flex;
		align-items: flex-start;
		gap: 6px;
	}
	.row:hover { background: var(--panel-bg-soft); }
	.row-body { flex: 1; min-width: 0; display: flex; align-items: flex-start; gap: 8px; }
	.row-main { flex: 1; min-width: 0; }
	/* Controls rail — pills, counts, menu. Fixed (non-shrinking) column,
	   right-aligned, bounded so a long relay label can't widen it. */
	.row-rail {
		flex-shrink: 0;
		display: flex;
		flex-direction: column;
		align-items: flex-end;
		gap: 3px;
		max-width: 22ch;
	}
	/* ranger-style selection: high-contrast bar + leading caret. The
	   highlight is bright enough to read from a glance even with the
	   list scrolling. */
	.row--cursor {
		background: color-mix(in srgb, var(--id-yours) 28%, transparent);
		border-left-color: var(--id-yours);
		border-left-width: 5px;
		padding-left: 10px;
	}
	.row--cursor .title { color: var(--fg); font-weight: 700; }
	.cursor-marker {
		font-family: var(--font-mono);
		font-weight: 700;
		color: var(--id-yours);
		min-width: 10px;
		line-height: 1.2;
		font-size: var(--t-sm);
	}
	.row:not(.row--cursor) .cursor-marker { color: transparent; }
	.title { display: block; font-size: var(--t-sm); font-weight: 600; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; margin-bottom: 2px; }
	/* Fixed-width, right-aligned count so "N sections" forms a column
	   across rows regardless of how many pills precede it. */
	.kinds-btn--open {
		color: var(--fg);
		border-color: var(--base5);
	}
	.kind-panel {
		padding: 6px var(--s-3, 12px) 8px;
		border-bottom: 1px solid var(--panel-border);
		background: var(--panel-bg-soft, transparent);
		font-size: var(--t-xs);
	}
	.kind-head {
		display: flex;
		align-items: center;
		gap: 8px;
		margin-bottom: 4px;
	}
	.kind-head__t {
		font: 600 var(--t-3xs) / 1.2 var(--font-mono);
		letter-spacing: 0.08em;
		text-transform: uppercase;
		color: var(--base5);
	}
	.kind-tools {
		margin-left: auto;
		display: flex;
		gap: 4px;
	}
	.kind-tool {
		appearance: none;
		background: none;
		border: 1px solid var(--panel-border);
		border-radius: var(--r-sm);
		color: var(--base5);
		font: inherit;
		font-size: calc(var(--t-xs) - 1px);
		padding: 1px 6px;
		min-height: 22px;
		cursor: pointer;
	}
	.kind-tool:hover:not(:disabled) {
		color: var(--fg);
	}
	.kind-tool:disabled {
		opacity: 0.45;
		cursor: default;
	}
	.kind-list {
		list-style: none;
		margin: 0;
		padding: 0;
	}
	.kind-row {
		display: flex;
		align-items: baseline;
		gap: 8px;
		min-height: 28px;
		padding: 2px 0;
		cursor: pointer;
	}
	.kind-row input {
		align-self: center;
	}
	.kind-name {
		color: var(--fg);
		white-space: nowrap;
	}
	.kind-num {
		font-family: var(--font-mono);
		font-size: var(--t-2xs);
		color: var(--base5);
	}
	.kind-desc {
		color: var(--base5);
		font-size: var(--t-2xs);
		min-width: 0;
	}
	.kind-row--profile {
		margin-top: 4px;
		padding-top: 6px;
		border-top: 1px dashed var(--panel-border);
	}
	.meta--kind {
		text-transform: uppercase;
		letter-spacing: 0.04em;
	}
	.meta {
		font-size: var(--t-xs);
		color: var(--base5);
		white-space: nowrap;
		min-width: 9ch;
		text-align: right;
		font-variant-numeric: tabular-nums;
	}
	.summary {
		font-size: var(--t-xs);
		color: var(--base6);
		line-height: var(--lh-snug);
		margin: 2px 0;
		overflow: hidden;
		display: -webkit-box;
		-webkit-line-clamp: 2;
		line-clamp: 2;
		-webkit-box-orient: vertical;
		/* Unbroken runs (URLs, naddrs) wrap instead of clipping wide. */
		overflow-wrap: anywhere;
	}
	.row-foot {
		display: flex;
		gap: 8px;
		font-size: var(--t-xs);
		color: var(--base5);
		margin-top: 4px;
	}
	.empty {
		flex: 1;
		display: flex;
		flex-direction: column;
		align-items: center;
		justify-content: center;
		color: var(--base5);
		font-size: var(--t-sm);
		gap: 8px;
	}
	.empty button {
		font-family: var(--font-mono);
		font-size: var(--t-xs);
		padding: 4px 12px;
		background: transparent;
		border: 1px solid var(--base3);
		border-radius: var(--r-sm);
		color: var(--fg);
		cursor: pointer;
	}
	.more { padding: 12px; text-align: center; }
	.more button {
		font-family: var(--font-mono);
		font-size: var(--t-xs);
		padding: 4px 16px;
		background: transparent;
		border: 1px solid var(--base3);
		border-radius: var(--r-sm);
		color: var(--fg);
		cursor: pointer;
	}
</style>
