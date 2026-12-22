<script lang="ts">
	// Renders a section's plain-text content with two overlay layers merged onto
	// one pass: NIP-84 highlights (engine-resolved spans) and nostrdown
	// `{{ref|wiki|embed:…}}` references (engine-resolved refs). Both arrive as
	// UTF-16 offsets into the same `content`; `buildSegments` slices them into
	// renderable runs. Purely presentational — resolution happens in the parent
	// (which calls `api.resolveHighlights` / `api.resolveNostrdown`).
	import { getAppState } from '$lib/state.svelte';
	import EmbedCard from './EmbedCard.svelte';
	import { highlightFill, highlightStroke } from '$lib/discussions/colors';
	import { marksOf } from '$lib/discussions/highlights';
	import { highlightPreview } from '$lib/discussions/highlight-preview.svelte';
	import { highlighterChoice } from '$lib/discussions/highlighter-choice.svelte';
	import { getAuthorDisplayName, hasAuthorName } from '$lib/discussions/authors.svelte';
	import { highlightDisplay } from '$lib/discussions/highlight-display.svelte';
	import { countsLabel, wantHighlightCounts } from '$lib/discussions/highlight-counts.svelte';
	import type { HighlightSpan } from '$lib/discussions/highlights';
	import {
		buildSegments,
		coordMatchesAddr,
		splitCoord,
		type ContentSegment,
		type ResolvedRef,
		type ParsedToken
	} from '$lib/nostr/nostrdown';
	import type { ResolutionTracker } from '$lib/nostr/resolution-progress.svelte';
	import type { StyleSpan } from '$lib/layers/registry';
	import { applyStyles, styleClass } from '$lib/layers/style-segments';
	import { hiddenMarkerSpans } from '$lib/layers/hide-markers';
	import { fenceLayout, layoutSegments, tableLayout } from '$lib/layers/table-layout';
	import { layers } from '$lib/layers/store.svelte';
	import {
		anchorIdsIn,
		anchorsFromStyles,
		anchorsToUtf16,
		footnoteBody,
		footnoteMarks,
		gridSlots,
		cellStyle,
		readerHiddenSpans,
		revealAnchor,
		xrefAt,
		type AnchorEntry,
		type Footnote
	} from '$lib/reader/xref';
	import Self from './RichContent.svelte';
	import { hostOf, linkAt, linkTargets, type LinkTarget } from '$lib/layers/links';
	import { mediaPrefs } from '$lib/media-prefs.svelte';
	import { untrack } from 'svelte';

	const app = getAppState();

	let {
		content,
		spans = [],
		refs = [],
		tokens = [],
		styles = [],
		resolution = undefined,
		focusedHighlightId = null,
		muted = false,
		backfilling = false,
		onopenlocal = undefined,
		anchors = undefined
	}: {
		content: string;
		spans?: HighlightSpan[];
		refs?: ResolvedRef[];
		/** Engine-parsed token spans for the pre-resolution "resolving" chips
		 *  (from `api.parseNostrdown`); superseded by `refs` once `/resolve` lands. */
		tokens?: ParsedToken[];
		/** Rendering-layer style spans (a decorated-source base's output —
		 *  see lib/layers). Pure decoration over the unchanged text: applied
		 *  after the atom/highlight merge, so they survive any overlap. */
		styles?: StyleSpan[];
		/** The enclosing reader's resolution tracker (threaded as a prop, not
		 *  context — see resolution-progress). Absent → inert. */
		resolution?: ResolutionTracker;
		focusedHighlightId?: string | null;
		muted?: boolean;
		/** True while the background relay pass is still in flight: an
		 *  unresolved wiki link shows a spinner on hover (it may yet flip to
		 *  found) instead of the search glyph it gets once the pass settles. */
		backfilling?: boolean;
		/** In-document navigation hand-off: a ref that resolved to a sibling
		 *  section of the same document but isn't on screen (e.g. the paginated
		 *  view renders one section at a time). Return true when handled. */
		onopenlocal?: ((coord: string) => boolean) | undefined;
		/** The engine's explicit AsciiDoc anchors for this content (UTF-8
		 *  byte offsets, from the publication stream). Absent → read off the
		 *  base's `anchor` spans instead. */
		anchors?: AnchorEntry[] | undefined;
	} = $props();

	let rootEl = $state<HTMLElement | undefined>();

	// The highlight being captured, painted live in the style being picked
	// (plain = your identity hue), only in the section it was selected in.
	const liveSpans = $derived.by<HighlightSpan[]>(() => {
		const t = highlightPreview.target;
		if (!t || t.content !== content) return spans;
		return [
			...spans,
			{
				start: t.start,
				end: t.end,
				id: 'capture-preview',
				pubkey: app.identityStatus?.pubkey ?? '',
				highlighter: highlighterChoice.current ?? undefined
			}
		];
	});
	// Links a base found (lib/layers/links): their runs render as anchors,
	// an image shows after its last run (host-gated, see media-prefs).
	const links = $derived(styles.length ? linkTargets(content, styles) : []);
	const imageAt = $derived(new Map(links.filter((l) => l.image).map((l) => [l.end, l])));
	// Rendered view: an image stands in for its markup (`![alt](url)`, a bare
	// image URL, …) — the source run is hidden, never removed (offsets hold).
	const imageSourceHidden = $derived(
		links.filter((l) => l.image).map((l) => ({ start: l.start, end: l.end, cls: 'hide' }))
	);
	const segmentsFlat = $derived(
		applyStyles(
			buildSegments(content, liveSpans, refs, tokens, focusedHighlightId),
			layers.hideMarkers && styles.length
				? [...styles, ...hiddenMarkerSpans(content, styles), ...readerHiddenSpans(styles), ...imageSourceHidden]
				: styles
		)
	);

	// AsciiDoc footnotes (lib/reader/xref): each `fn` run shows as one
	// superscript number, keyed by the macro's start; the macro text stays
	// in the DOM (hidden in the rendered view) so capture offsets hold.
	const footnotes = $derived(styles.length ? footnoteMarks(content, styles) : []);
	const fnAt = $derived(new Map(footnotes.map((f) => [f.start, f])));
	// Anchors in UTF-16, for `data-anchor-id` stamps and same-section xrefs.
	const localAnchors = $derived.by<AnchorEntry[]>(() => {
		if (anchors && anchors.length) return anchorsToUtf16(content, anchors).sort((a, b) => a.start - b.start);
		return styles.length ? anchorsFromStyles(content, styles) : [];
	});
	// Tables a base recognised render as a real grid (lib/layers/table-layout):
	// cells hold the source runs of their range, separators are not drawn.
	const blocks = $derived(
		styles.length
			? layoutSegments(segmentsFlat, tableLayout(content, styles), fenceLayout(content, styles))
			: layoutSegments(segmentsFlat, [])
	);

	$effect(() => {
		if (imageAt.size) untrack(() => mediaPrefs.ensureLoaded());
	});
	async function alwaysShow(url: string) {
		try {
			await mediaPrefs.update({ add: [url] });
			app.pushToast(`Images from ${hostOf(url)} now load automatically`, 'success');
		} catch (e) {
			app.pushToast(`Couldn't add ${hostOf(url)}`, 'error');
		}
	}

	// Progress is reported by the embed/quote/slot cards themselves (each knows
	// when it's still fetching a not-local event from relays — the actually-slow
	// step), so the tracker is passed straight through to EmbedCard below. Inline
	// ref/wiki/mention links resolve instantly and aren't counted.

	// A mark paints every highlight covering its run, each in its own ink
	// (highlighter colour, else the author hue), at the one display alpha:
	// fills stack as flat gradient layers, underlines as 2px lines (offset
	// so stacked underlines stay distinct), `color` inks the letters (the
	// topmost such layer wins), bold/italic change the letters and tint them
	// when no fill sits under them. CSS lists layers top-first.
	function styleFor(h: HighlightSegmentInfo): string {
		const a = highlightDisplay.alpha / 100;
		const topFirst = [...h.layers].reverse();
		const unders: string[] = [];
		const fills: string[] = [];
		let bold = false;
		let italic = false;
		let ink: string | null = null;
		for (const l of topFirst) {
			const marks = l.highlighter ? marksOf(l.highlighter) : ['fill'];
			const color = highlightStroke(l);
			if (marks.includes('underline'))
				unders.push(
					`linear-gradient(${color}, ${color}) 0 calc(100% - ${unders.length * 3}px) / 100% 2px no-repeat`
				);
			if (marks.includes('fill')) {
				const c = highlightFill(l, a);
				fills.push(`linear-gradient(${c}, ${c})`);
			}
			const shape = marks.includes('bold') || marks.includes('italic');
			if (marks.includes('bold')) bold = true;
			if (marks.includes('italic')) italic = true;
			if (ink === null && (marks.includes('color') || (shape && !marks.includes('fill'))))
				ink = color;
		}
		const layers = [...unders, ...fills];
		let css = layers.length ? `background: ${layers.join(', ')};` : 'background: none;';
		if (bold) css += ' font-weight: 700;';
		if (italic) css += ' font-style: italic;';
		if (ink) css += ` color: ${ink};`;
		const top = h.layers[h.layers.length - 1];
		const stripe = (top.highlighter ? marksOf(top.highlighter) : ['fill']).includes('fill')
			? `inset 3px 0 0 ${highlightStroke(top)}`
			: '';
		const ring = h.focused ? '0 0 0 2px var(--state-online)' : '';
		const shadow = [stripe, ring].filter(Boolean).join(', ');
		return shadow ? `${css} box-shadow: ${shadow};` : css;
	}

	// Attribution: a highlight is someone's mark on the page — hovering it
	// shows a tiny tooltip at the pointer naming who published it and what
	// hangs off it (every layer, top first: "Lens · proposal — 1 annotation,
	// 3 comments"); clicking it opens the topmost highlight's event menu —
	// except inside a view with a highlights drawer (`data-hl-click="drawer"`,
	// the reader), where the click opens the drawer on it instead.
	let tip = $state<{ x: number; y: number; layers: HighlightSegmentInfo['layers'] } | null>(null);
	function showTip(e: MouseEvent, h: HighlightSegmentInfo) {
		tip = { x: e.clientX + 12, y: e.clientY + 14, layers: h.layers };
	}
	const tipLines = $derived(
		tip
			? [...tip.layers].reverse().map((l) => {
					const who = `${getAuthorDisplayName(l.pubkey)}${l.highlighter?.label ? ` · ${l.highlighter.label}` : ''}`;
					const n = countsLabel(l.id);
					return n ? `${who} — ${n}` : who;
				})
			: []
	);
	$effect(() => {
		if (spans.length) untrack(() => wantHighlightCounts(spans.map((s) => s.id)));
	});
	function markClick(e: MouseEvent, h: HighlightSegmentInfo) {
		if ((e.target as HTMLElement).closest('a, button')) return; // a link under a highlight
		const sel = window.getSelection();
		if (sel && !sel.isCollapsed) return; // selecting, not clicking
		if (app.highlightMode) return; // capturing — clicks belong to selection
		if ((e.currentTarget as HTMLElement).closest('[data-hl-click="drawer"]')) return;
		const id = h.layers[h.layers.length - 1]?.id;
		if (!id || !/^[0-9a-f]{64}$/i.test(id)) return; // the live capture preview
		tip = null;
		app.getEventForModal(id);
	}

	type HighlightSegmentInfo = Extract<ContentSegment, { type: 'highlight' }>['highlight'];



	// A ref that resolved to a sibling section rendered in the same enclosing
	// view (the continuous reader / draft preview stamps `data-section-addr` on
	// every section) is an internal link — scroll to it in place. Matching
	// tolerates a missing pubkey on either side: a draft sibling's synthetic
	// coordinate is `"30041::<id>"` while an imported section's anchor carries
	// its source pubkey.
	function scrollToLocalSection(coord: string): boolean {
		const container = rootEl?.closest('[data-section-addr]')?.parentElement;
		if (!container) return false;
		for (const el of container.querySelectorAll<HTMLElement>('[data-section-addr]')) {
			const addr = splitCoord(el.dataset.sectionAddr ?? '');
			if (addr && coordMatchesAddr(coord, { ...addr, kind: Number(addr.kind) })) {
				el.scrollIntoView({ behavior: 'smooth', block: 'start' });
				return true;
			}
		}
		return false;
	}

	// Open a resolved reference: a sibling of the same document scrolls/pages
	// in place — unless Ctrl/⌘ is held, which always pops the target out into
	// its own buffer. Any other addressable opens in the reader (publication /
	// section / article / wiki); a user (npub embed) opens the profile view.
	// nevent/note embeds have no addressable coordinate — preview only, for now.
	function openRef(ref: ResolvedRef, e?: MouseEvent) {
		const popOut = !!e && (e.ctrlKey || e.metaKey);
		if (ref.coord) {
			if (!popOut && scrollToLocalSection(ref.coord)) return;
			if (!popOut && onopenlocal?.(ref.coord)) return;
			// A draft sibling's coordinate has no pubkey — there is no published
			// event to open, and the in-view paths above are the only navigation.
			if (splitCoord(ref.coord)?.pubkey) app.openCoord(ref.coord);
			else app.pushToast(`"${ref.label}" is a section of this draft`, 'info');
		} else if (ref.event_kind === 0 && ref.author_pubkey) {
			app.navigateToProfile(ref.author_pubkey);
		} else if (ref.event_id) {
			// An nevent/note target has no addressable coordinate — open the
			// event in the structured JSON modal.
			app.getEventForModal(ref.event_id);
		}
		// An unresolved wiki link doesn't dead-end — open the search frame seeded
		// with the topic (Auto auto-fetches, Confirm searches local + offers
		// relays). Topic form only — a bech32 entity target isn't a d-tag.
		else if (ref.kind === 'wiki' && !/^(naddr1|nevent1|note1)/i.test(ref.target))
			app.openSearchFor(`k:30818 d:${ref.target}`, ref.target);
	}

	// A mention whose profile wasn't local when it resolved carries the
	// truncated entity as its label; the profile cache fills the name in
	// once the kind 0 lands (an explicit `|display` is never replaced).
	function mentionLabel(ref: ResolvedRef): string {
		const pk = ref.author_pubkey;
		if (pk && /^(npub1|nprofile1)/i.test(ref.label) && hasAuthorName(pk))
			return getAuthorDisplayName(pk);
		return ref.label;
	}

	function refTitle(ref: ResolvedRef): string {
		if (!ref.found)
			return ref.kind === 'wiki'
				? backfilling
					? `Fetching “${ref.target}” from relays… — click to search now`
					: `Not local — search for “${ref.target}”`
				: `Unresolved ${ref.kind}: ${ref.target}`;
		const kind = ref.event_kind ? ` (kind ${ref.event_kind})` : '';
		return `${ref.kind}: ${ref.target}${kind}`;
	}

	// Portal the hover popover to <body> so a scrolling (continuous) view or a
	// transformed ancestor can't clip the fixed-position card.
	function portal(node: HTMLElement) {
		document.body.appendChild(node);
		return { destroy: () => node.remove() };
	}

	// Hover preview for ref/wiki links — the same EmbedCard the reader renders
	// inline, floated beside the link. Click still navigates; hover just peeks.
	let preview = $state<{ ref: ResolvedRef; x: number; y: number } | null>(null);
	let previewTimer: ReturnType<typeof setTimeout> | undefined;
	function showPreview(e: MouseEvent | FocusEvent, ref: ResolvedRef) {
		if (!ref.found) return;
		const r = (e.currentTarget as HTMLElement).getBoundingClientRect();
		clearTimeout(previewTimer);
		preview = { ref, x: Math.max(8, Math.min(r.left, window.innerWidth - 348)), y: r.bottom + 4 };
	}
	function cancelHide() {
		clearTimeout(previewTimer);
	}
	function hidePreview() {
		clearTimeout(previewTimer);
		previewTimer = setTimeout(() => (preview = null), 120);
	}

	// Footnote popover: the note's text, rendered on its own (same base
	// styles, re-based), floated under the number like the ref preview.
	// Esc or a click outside closes it; Esc hands focus back to the number.
	let fnOpen = $state<{ fn: Footnote; x: number; y: number; from: HTMLElement } | null>(null);
	let fnPopEl = $state<HTMLElement | undefined>();
	const fnBody = $derived(fnOpen ? footnoteBody(content, styles, fnOpen.fn) : null);
	function toggleFootnote(e: MouseEvent, fn: Footnote) {
		e.preventDefault();
		e.stopPropagation();
		if (fnOpen?.fn.start === fn.start) {
			fnOpen = null;
			return;
		}
		const from = e.currentTarget as HTMLElement;
		const r = from.getBoundingClientRect();
		fnOpen = { fn, x: Math.max(8, Math.min(r.left - 12, window.innerWidth - 368)), y: r.bottom + 6, from };
	}
	function fnKeydown(e: KeyboardEvent) {
		if (!fnOpen || e.key !== 'Escape') return;
		const from = fnOpen.from;
		fnOpen = null;
		from.focus();
		e.stopPropagation();
	}
	function fnPointerdown(e: PointerEvent) {
		if (!fnOpen) return;
		const t = e.target as Node | null;
		if (t && (fnPopEl?.contains(t) || fnOpen.from.contains(t))) return;
		fnOpen = null;
	}

	// Cross-references (`<<id,text>>`): one delegated handler on the body.
	// The id comes from the base's `xref-id` span under the clicked run. An
	// anchor in this section scrolls here; any other is handed up as a
	// bubbling `reader-xref` event (the reader looks it up across the
	// publication's sections and sets `detail.handled`); unknown → toast.
	function followXref(target: EventTarget | null): boolean {
		const el = (target as Element | null)?.closest?.('.ly-xref');
		if (!el || !rootEl?.contains(el)) return false;
		const stamp = el.closest<HTMLElement>('[data-src-start]');
		const at = Number(stamp?.dataset.srcStart);
		if (!Number.isFinite(at)) return false;
		const x = xrefAt(content, styles, at);
		if (!x) return false;
		const local = localAnchors.find((a) => a.id === x.id);
		if (local && revealAnchor(rootEl, x.id, local.start)) return true;
		const detail = { id: x.id, handled: false };
		rootEl.dispatchEvent(new CustomEvent('reader-xref', { bubbles: true, detail }));
		if (!detail.handled) app.pushToast(`No anchor “${x.id}” in this publication`, 'info');
		return true;
	}
	function bodyClick(e: MouseEvent) {
		if (followXref(e.target)) e.preventDefault();
	}
	function bodyKeydown(e: KeyboardEvent) {
		if (e.key !== 'Enter' && e.key !== ' ') return;
		if (followXref(e.target)) e.preventDefault();
	}
</script>

<svelte:window onkeydown={fnKeydown} onpointerdown={fnPointerdown} />

<!-- Every segment element carries its source position (`data-src-start`, plus
     `data-src-end` on atomic chips/cards whose DOM text differs from the
     source span) so selection capture can map DOM positions back to UTF-16
     content offsets. Text runs get a style-free wrapper span for the same
     reason — inline and inert inside the pre-wrap. -->
{#snippet atom(seg: ContentSegment)}{#if seg.type === 'ref'}{#if seg.ref.kind === 'embed' || seg.ref.kind === 'quote' || seg.ref.kind === 'slot'}<span data-src-start={seg.srcStart} data-src-end={seg.srcEnd}><EmbedCard ref={seg.ref} onopen={openRef} {resolution} /></span>{:else}<button class="nd-ref nd-ref--{seg.ref.kind} {styleClass(seg.styles) ?? ''}" class:nd-unresolved={!seg.ref.found} class:nd-backfilling={backfilling && !seg.ref.found} data-src-start={seg.srcStart} data-src-end={seg.srcEnd} onclick={(e) => openRef(seg.ref, e)} onmouseenter={(e) => showPreview(e, seg.ref)} onmouseleave={hidePreview} onfocus={(e) => showPreview(e, seg.ref)} onblur={hidePreview} disabled={!seg.ref.coord && !(seg.ref.event_kind === 0 && seg.ref.author_pubkey) && !seg.ref.event_id && seg.ref.kind !== 'wiki'} title={refTitle(seg.ref)}>{seg.ref.kind === 'mention' ? '@' + mentionLabel(seg.ref) : seg.ref.label}</button>{/if}{:else if seg.type === 'token'}{#if seg.kind === 'wiki'}<button class="nd-token nd-token--wiki nd-token--live {styleClass(seg.styles) ?? ''}" data-src-start={seg.srcStart} data-src-end={seg.srcEnd} title="wiki: {seg.target} — resolving… click to search" onclick={() => app.openSearchFor(`k:30818 d:${seg.target}`, seg.target)}>{seg.display || seg.target}</button>{:else}<span class="nd-token nd-token--{seg.kind} {styleClass(seg.styles) ?? ''}" data-src-start={seg.srcStart} data-src-end={seg.srcEnd} title="{seg.kind}: {seg.target} — resolving…">{seg.display || seg.target}</span>{/if}{:else if seg.type === 'text'}{@const fn = fnAt.get(seg.srcStart)}{#if fn}<button class="rd-fn" data-src-start={fn.start} data-src-end={fn.end} aria-label="Footnote {fn.n}" aria-expanded={fnOpen?.fn.start === fn.start} onclick={(e) => toggleFootnote(e, fn)}>{fn.n}</button>{/if}{@const lk = links.length ? linkAt(links, seg.srcStart) : undefined}{#if lk}<a class={styleClass(seg.styles)} data-src-start={seg.srcStart} href={lk.href} target="_blank" rel="noopener noreferrer" title={lk.href}>{seg.text}</a>{:else}<!-- svelte-ignore a11y_no_noninteractive_tabindex --><span class={styleClass(seg.styles)} data-src-start={seg.srcStart} data-anchor-id={localAnchors.length ? anchorIdsIn(localAnchors, seg.srcStart, seg.srcEnd) : undefined} role={seg.styles?.includes('xref') ? 'link' : undefined} tabindex={seg.styles?.includes('xref') ? 0 : undefined}>{seg.text}</span>{/if}{@const im = imageAt.get(seg.srcEnd)}{#if im}{@render image(im)}{/if}{/if}{/snippet}
<!-- An image after its source run: inline when its host is on the auto-load
     list (or it was shown once this session), else a show / always control.
     A zero-width atomic stamp, so selection capture never counts it. -->
{#snippet image(im: LinkTarget)}<span class="ly-img" data-src-start={im.end} data-src-end={im.end} contenteditable="false">{#if mediaPrefs.allows(im.href)}<a href={im.href} target="_blank" rel="noopener noreferrer" title={im.href}><img src={im.href} alt="" loading="lazy" referrerpolicy="no-referrer" /></a>{:else if mediaPrefs.loaded}<span class="ly-img__ask"><span class="ly-img__host">image · {hostOf(im.href)}</span><button class="ly-img__btn" onclick={() => mediaPrefs.showOnce(im.href)} title="Load this image once">show</button><button class="ly-img__btn" onclick={() => alwaysShow(im.href)} title="Add {hostOf(im.href)} to the hosts images load from automatically (Settings › Media)">always show from {hostOf(im.href)}</button></span>{/if}</span>{/snippet}
<!-- A highlight is a <mark> AROUND its parts (text runs + any ref/token it
     spans), so a wikilink under a highlight stays a live link. The mark
     carries no data-src-end: selection capture resolves the innermost stamped
     element, which is always one of the parts. -->
{#snippet run(seg: ContentSegment)}{#if seg.type === 'highlight'}<!-- svelte-ignore a11y_click_events_have_key_events, a11y_no_noninteractive_element_interactions --><mark class="hl-overlay" data-hl-ids={seg.highlight.layers.map((l) => l.id).join(' ')} data-src-start={seg.srcStart} style={styleFor(seg.highlight)} onmousemove={(e) => showTip(e, seg.highlight)} onmouseleave={() => (tip = null)} onclick={(e) => markClick(e, seg.highlight)}>{#each seg.parts as part, j (j)}{@render atom(part)}{/each}</mark>{:else}{@render atom(seg)}{/if}{/snippet}
<!-- A table is a scrollable grid inside the pre: each cell renders the
     source runs of its range (stamped), the pipes and rule row are not
     drawn. Header rows (th) go in thead. -->
<!-- svelte-ignore a11y_no_noninteractive_element_interactions -->
<pre class="section-content" class:muted bind:this={rootEl} onclick={bodyClick} onkeydown={bodyKeydown}>{#each blocks as b, bi (bi)}{#if b.kind === 'flow'}{#each b.segs as seg, i (i)}{@render run(seg)}{/each}{:else if b.kind === 'fence'}<span class="ly-fencewrap">{#each b.segs as seg, i (i)}{@render run(seg)}{/each}</span>{:else}{@const slots = gridSlots(b.table.rows, b.table.cols)}<span class="ly-tablewrap"><table class="ly-grid"><tbody>{#each b.table.rows as row, ri (ri)}<tr class:ly-grid__head={row.header}>{#each slots[ri] as slot, si (si)}{@const cell = slot.cell >= 0 ? b.cells[ri][slot.cell] ?? [] : []}{@const cs = slot.cell >= 0 ? cellStyle(row.cells[slot.cell]) : undefined}{#if row.header}<th colspan={slot.colspan > 1 ? slot.colspan : undefined} rowspan={slot.rowspan > 1 ? slot.rowspan : undefined} style={cs}><span class="ly-cell">{#each cell as seg, k (k)}{@render run(seg)}{/each}</span></th>{:else}<td colspan={slot.colspan > 1 ? slot.colspan : undefined} rowspan={slot.rowspan > 1 ? slot.rowspan : undefined} style={cs}><span class="ly-cell">{#each cell as seg, k (k)}{@render run(seg)}{/each}</span></td>{/if}{/each}</tr>{/each}</tbody></table></span>{/if}{/each}</pre>
{#if tip}<div class="hl-tip" use:portal style="left: {tip.x}px; top: {tip.y}px" role="tooltip">{#each tipLines as line, i (i)}<div>{line}</div>{/each}</div>{/if}
{#if fnOpen && fnBody}
	<div
		class="nd-preview rd-fnpop"
		style="left:{fnOpen.x}px; top:{fnOpen.y}px"
		use:portal
		bind:this={fnPopEl}
		role="note"
		aria-label="Footnote {fnOpen.fn.n}"
	><span class="rd-fnpop__n">{fnOpen.fn.n}</span>{#if fnBody.text}<Self content={fnBody.text} styles={fnBody.styles} />{:else}<span class="rd-fnpop__empty">(no text)</span>{/if}</div>
{/if}
{#if preview}
	<!-- svelte-ignore a11y_no_static_element_interactions -->
	<div
		class="nd-preview"
		style="left:{preview.x}px; top:{preview.y}px"
		use:portal
		onmouseenter={cancelHide}
		onmouseleave={hidePreview}
		role="tooltip"
	><EmbedCard ref={preview.ref} onopen={openRef} /></div>
{/if}

<style>
	.ly-img {
		display: block;
		margin: 0.4em 0;
		white-space: normal;
	}
	.ly-img img {
		display: block;
		max-width: 100%;
		max-height: 70vh;
		border-radius: var(--r-sm);
	}
	.ly-img__ask {
		display: inline-flex;
		flex-wrap: wrap;
		align-items: center;
		gap: 6px;
		padding: 4px 8px;
		font-family: var(--font-mono);
		font-size: var(--t-3xs, 11px);
		color: var(--base5);
		border: 1px dashed var(--panel-border);
		border-radius: var(--r-sm);
	}
	.ly-img__btn {
		font: inherit;
		padding: 1px 6px;
		color: var(--fg-muted, var(--fg));
		background: transparent;
		border: 1px solid var(--panel-border);
		border-radius: var(--r-sm);
		cursor: pointer;
	}
	.ly-img__btn:hover {
		color: var(--fg);
		border-color: var(--base5);
	}
	a.ly {
		cursor: pointer;
	}
	/* Body text. The `--rd-*` custom properties come from the enclosing reading
	   container (see theme/reading.svelte.ts); every fallback is the old UI-chrome
	   value, so a body rendered OUTSIDE a reading surface (compose preview,
	   outline peek, hover card) looks exactly as it did before.

	   Everything here is presentation only — the content stays one `pre-wrap`
	   run, because highlight capture and nostrdown overlays map DOM offsets 1:1
	   onto the event's UTF-16 content. */
	.section-content {
		white-space: pre-wrap;
		font-family: var(--rd-font, var(--font-sans));
		font-size: var(--rd-size, var(--t-xs));
		line-height: var(--rd-leading, 1.5);
		color: var(--fg);
		margin: 0;
		/* `text-wrap` after `white-space` keeps pre-wrap's collapse behaviour
		   (it only re-states wrap mode) while asking for even ragged edges and
		   no one-word last lines — the single biggest legibility win available
		   to unstyled text. */
		text-wrap: pretty;
		text-align: var(--rd-align, start);
		hyphens: var(--rd-hyphens, manual);
		/* Bare URLs and long identifiers (npubs, naddrs, hashes) are common in
		   this corpus and would otherwise push a horizontal scrollbar. */
		overflow-wrap: break-word;
		font-kerning: normal;
		font-variant-ligatures: common-ligatures contextual;
		hanging-punctuation: first allow-end last;
	}
	.section-content.muted {
		color: var(--fg-muted);
	}

	/* Rendering-layer decoration (lib/layers). Class names are built at runtime
	   so they escape Svelte scoping — hence :global under .section-content.
	   Inline-only, never display/visibility: every source character stays in
	   flow at its true offset. Sigils are dimmed, not hidden. */
	.section-content :global(.ly-h1) { font-size: 1.6em; font-weight: 650; line-height: 1.25; }
	.section-content :global(.ly-h2) { font-size: 1.4em; font-weight: 650; line-height: 1.3; }
	.section-content :global(.ly-h3) { font-size: 1.2em; font-weight: 600; }
	.section-content :global(.ly-h4) { font-size: 1.08em; font-weight: 600; }
	.section-content :global(.ly-h5),
	.section-content :global(.ly-h6) { font-weight: 600; }
	.section-content :global(.ly-em) { font-style: italic; }
	.section-content :global(.ly-strong) { font-weight: 700; }
	.section-content :global(.ly-strike) { text-decoration: line-through; }
	.section-content :global(.ly-code),
	.section-content :global(.ly-fence) {
		font-family: var(--font-mono);
		font-size: 0.92em;
		background: color-mix(in srgb, var(--fg) 7%, transparent);
		border-radius: 3px;
		box-decoration-break: clone;
		-webkit-box-decoration-break: clone;
	}
	.section-content :global(.ly-lang) { color: var(--fg-muted); font-size: 0.85em; }
	.section-content :global(.ly-link) { color: var(--accent); text-decoration: underline; text-underline-offset: 0.15em; }
	.section-content :global(.ly-url) { color: var(--fg-muted); }
	.section-content :global(.ly-quote) { color: var(--fg-muted); font-style: italic; }
	.section-content :global(.ly-hr) { color: var(--fg-muted); letter-spacing: 0.2em; }
	.section-content :global(.ly-th) { font-weight: 650; }
	.section-content :global(.ly-underline) { text-decoration: underline; text-underline-offset: 0.15em; }
	.section-content :global(.ly-hl) { background: color-mix(in srgb, var(--accent) 22%, transparent); }
	.section-content :global(.ly-kw) { color: var(--fg-muted); font-family: var(--font-mono); font-size: 0.9em; }
	.section-content :global(.ly-comment) { color: var(--fg-muted); opacity: 0.7; }
	.section-content :global(.ly-todo) { color: var(--id-forked); font-weight: 700; font-family: var(--font-mono); font-size: 0.85em; }
	.section-content :global(.ly-tag) { color: var(--fg-muted); font-family: var(--font-mono); font-size: 0.8em; font-weight: 400; }
	.section-content :global(.ly-admon) { color: var(--accent); font-weight: 700; font-family: var(--font-mono); font-size: 0.85em; }
	.section-content :global(.ly-mark) { opacity: 0.45; font-weight: 400; font-style: normal; }
	/* Hidden markers (lib/layers/hide-markers): the sigil text stays in the
	   DOM — offsets intact — it just isn't drawn. */
	.section-content :global(.ly-hide) { display: none; }
	/* Code fence block: lines stay whole (diagrams, wide code) and the
	   block scrolls sideways inside the measure. The tint moves from the
	   runs to the block. */
	.ly-fencewrap {
		display: block;
		max-width: 100%;
		overflow-x: auto;
		white-space: pre;
		overflow-wrap: normal;
		text-wrap: nowrap;
		text-align: start;
		hyphens: manual;
		margin: 0.2em 0;
		padding: 0.4em 0.6em;
		border-radius: 4px;
		background: color-mix(in srgb, var(--fg) 7%, transparent);
		font-family: var(--font-mono);
		/* Tight enough that box-drawing verticals (║ │) join up. */
		line-height: 1.2;
	}
	.ly-fencewrap :global(.ly-fence) { background: none; }
	/* Table grid: scrolls sideways inside the measure instead of wrapping
	   columns into each other; a cell wraps only past ~28em. */
	.ly-tablewrap {
		display: block;
		max-width: 100%;
		overflow-x: auto;
		margin: 0.4em 0;
		white-space: normal;
		text-align: start;
	}
	.ly-grid {
		border-collapse: collapse;
		width: max-content;
		max-width: none;
		font-size: 0.95em;
		line-height: 1.4;
	}
	.ly-grid th,
	.ly-grid td {
		border: 1px solid var(--panel-border, var(--border));
		padding: 0.25em 0.7em;
		vertical-align: top;
		text-align: start;
	}
	.ly-grid th { font-weight: 650; background: var(--panel-bg-soft, transparent); }
	.ly-grid .ly-cell {
		display: block;
		max-width: 28em;
		white-space: pre-wrap;
		overflow-wrap: break-word;
	}
	.section-content :global(.ly-mark.ly-listnum) { opacity: 1; }
	.section-content :global(.ly-mark.ly-bullet) { opacity: 1; color: transparent; position: relative; }
	.section-content :global(.ly-bullet::before) {
		content: '•';
		position: absolute;
		left: 0;
		color: var(--fg-muted);
	}
	/* A soft line break: the newline character stays in the DOM (offsets,
	   capture, selection all intact) but is rendered as collapsible
	   whitespace, so a hard-wrapped paragraph flows the way AsciiDoc /
	   Markdown / Org define it. Never applied to blank lines, fences,
	   tables, headings or hard breaks — the base decides. */
	.section-content :global(.ly-soft) { white-space: normal; }

	/* AsciiDoc reader classes (docs/epub-import-contract.org). */
	.section-content :global(.ly-sup) { vertical-align: super; font-size: 0.75em; line-height: 0; }
	.section-content :global(.ly-sub) { vertical-align: sub; font-size: 0.75em; line-height: 0; }
	.section-content :global(.ly-smallcaps) { font-variant-caps: all-small-caps; letter-spacing: 0.03em; }
	.section-content :global(.ly-role) { font-style: inherit; }
	.section-content :global(.ly-sidebar) {
		background: color-mix(in srgb, var(--fg) 4%, transparent);
		box-shadow: inset 2px 0 0 color-mix(in srgb, var(--fg) 18%, transparent);
		box-decoration-break: clone;
		-webkit-box-decoration-break: clone;
	}
	.section-content :global(.ly-example) {
		box-shadow: inset 2px 0 0 color-mix(in srgb, var(--accent) 40%, transparent);
		box-decoration-break: clone;
		-webkit-box-decoration-break: clone;
	}
	/* Verse keeps its line breaks: the body is already pre-wrap, and a
	   soft-break span inside a verse must not collapse them. */
	.section-content :global(.ly-verse) { font-style: italic; }
	.section-content :global(.ly-verse.ly-soft) { white-space: pre-wrap; }
	.section-content :global(.ly-xref) {
		color: var(--accent);
		cursor: pointer;
		text-decoration: underline;
		text-decoration-style: dotted;
		text-underline-offset: 0.15em;
	}
	.section-content :global(.ly-xref:focus-visible) { outline: 1px solid var(--accent); outline-offset: 1px; }
	.section-content :global(.ly-anchor.ly-mark) { opacity: 0.35; }
	/* The footnote number standing in for a footnote:[…] macro. */
	.rd-fn {
		all: unset;
		vertical-align: super;
		font-size: 0.72em;
		line-height: 0;
		padding: 0 0.12em;
		color: var(--accent);
		font-family: var(--font-sans);
		font-variant-numeric: lining-nums;
		cursor: pointer;
		border-radius: 2px;
	}
	.rd-fn:hover { text-decoration: underline; }
	.rd-fn:focus-visible { outline: 1px solid var(--accent); outline-offset: 1px; }
	.rd-fn[aria-expanded='true'] { background: color-mix(in srgb, var(--accent) 18%, transparent); }
	/* Flash on an anchor an xref just landed on (added by lib/reader/xref). */
	.section-content :global(.rd-flash) { animation: rd-flash 1.5s ease-out; border-radius: 2px; }
	@keyframes rd-flash {
		0%,
		30% { background-color: color-mix(in srgb, var(--accent) 35%, transparent); }
		100% { background-color: transparent; }
	}
	@media (prefers-reduced-motion: reduce) {
		.section-content :global(.rd-flash) {
			animation: none;
			background-color: color-mix(in srgb, var(--accent) 25%, transparent);
		}
	}

	:global(.hl-tip) {
		position: fixed;
		z-index: 400;
		pointer-events: none;
		padding: 1px 5px;
		font-family: var(--font-sans);
		font-size: 10px;
		line-height: 1.4;
		color: var(--fg);
		background: var(--bg);
		border: 1px solid var(--panel-border);
		border-radius: 2px;
		box-shadow: 0 2px 6px rgba(0, 0, 0, 0.35);
		white-space: nowrap;
	}
	.hl-overlay {
		color: inherit;
		cursor: pointer;
		padding: 1px 2px;
		border-radius: 2px;
	}
	@keyframes hl-flash {
		0%, 100% { filter: brightness(1) saturate(1); }
		30%      { filter: brightness(1.5) saturate(1.6); }
	}
	:global(.hl-overlay.hl-flash) {
		animation: hl-flash 1.2s ease-in-out;
	}

	/* Nostrdown inline ref / wiki link. Rendered in place of the `{{…}}` token;
	   resolved targets are clickable, unresolved ones read as muted dotted text. */
	.nd-ref {
		font: inherit;
		color: var(--id-yours);
		background: color-mix(in srgb, var(--id-yours) 8%, transparent);
		border: none;
		border-radius: var(--r-sm, 3px);
		padding: 0 3px;
		cursor: pointer;
	}
	.nd-ref--wiki {
		color: var(--accent, var(--id-yours));
		background: color-mix(in srgb, var(--accent, var(--id-yours)) 8%, transparent);
	}
	.nd-ref:hover:not(:disabled) {
		background: color-mix(in srgb, var(--id-yours) 18%, transparent);
		text-decoration: underline;
	}
	.nd-ref.nd-unresolved {
		color: var(--fg-muted);
		background: none;
		border-bottom: 1px dotted var(--fg-muted);
		cursor: default;
	}
	/* An unresolved WIKI link is still a live link — click searches the topic
	   (and the background relay pass may yet flip it to found) — so it must
	   read as one, in the shared "not yet resolved" hue (--nd-unresolved,
	   theme-overridable; falls back to the forked identity color) so it is
	   color-distinct from the resolved accent AND matches the modeline
	   resolution bar's unresolved track. */
	.nd-ref--wiki.nd-unresolved {
		color: color-mix(in srgb, var(--nd-unresolved, var(--id-forked)) 80%, var(--fg));
		background: none;
		border-bottom: 1px dashed color-mix(in srgb, var(--nd-unresolved, var(--id-forked)) 55%, transparent);
		cursor: pointer;
	}
	.nd-ref--wiki.nd-unresolved:hover {
		background: color-mix(in srgb, var(--nd-unresolved, var(--id-forked)) 12%, transparent);
		text-decoration: none;
	}
	/* Hover affordance: while the relay backfill is in flight a spinner says
	   "this may resolve any moment"; once settled, a search glyph says "click
	   to search". Both sit after the label so the text itself never shifts. */
	.nd-ref--wiki.nd-unresolved:hover::after {
		content: '⌕';
		display: inline-block;
		margin-left: 3px;
		font-size: 0.85em;
		opacity: 0.7;
	}
	.nd-ref--wiki.nd-unresolved.nd-backfilling:hover::after {
		content: '';
		width: 0.65em;
		height: 0.65em;
		vertical-align: -0.05em;
		border: 1.5px solid currentColor;
		border-top-color: transparent;
		border-radius: 50%;
		animation: nd-spin 0.7s linear infinite;
	}
	@keyframes nd-spin {
		to {
			transform: rotate(360deg);
		}
	}
	@media (prefers-reduced-motion: reduce) {
		.nd-ref--wiki.nd-unresolved.nd-backfilling:hover::after {
			animation: none;
			border-top-color: currentColor;
			opacity: 0.5;
		}
	}

	/* A `{{ }}` token before the engine resolves it: reads as a reference (not
	   plain text) with a faint pulse to signal "resolving", so the syntax never
	   flashes as raw prose. Replaced in place once the resolved ref lands. */
	.nd-token {
		font: inherit;
		color: var(--id-yours);
		background: color-mix(in srgb, var(--id-yours) 7%, transparent);
		border-radius: var(--r-sm, 3px);
		padding: 0 3px;
		border-bottom: 1px dotted color-mix(in srgb, var(--id-yours) 55%, transparent);
		animation: nd-token-pulse 1.4s ease-in-out infinite;
	}
	/* A wiki token is already a live link (click searches the topic) even
	   before resolution replaces it — a button, so reset chrome accordingly. */
	.nd-token--live {
		border: none;
		border-bottom: 1px dotted color-mix(in srgb, var(--id-yours) 55%, transparent);
		cursor: pointer;
	}
	.nd-token::before {
		content: '⧉ ';
		opacity: 0.6;
		font-size: 0.85em;
	}
	.nd-token--ref::before,
	.nd-token--wiki::before {
		content: '↗ ';
	}
	.nd-token--quote::before {
		content: '❝ ';
	}
	@keyframes nd-token-pulse {
		0%,
		100% {
			opacity: 0.62;
		}
		50% {
			opacity: 1;
		}
	}
	@media (prefers-reduced-motion: reduce) {
		.nd-token {
			animation: none;
			opacity: 0.78;
		}
	}

	/* Floating wrapper for the ref/wiki hover preview (portaled to <body>). The
	   card itself is EmbedCard; this just positions + lifts it. */
	.nd-preview {
		position: fixed;
		z-index: 200;
		width: min(340px, 90vw);
		background: var(--bg);
		border: 1px solid var(--panel-border-strong, var(--panel-border));
		border-radius: var(--r-sm, 3px);
		box-shadow: var(--shadow-lg, 0 8px 30px rgba(0, 0, 0, 0.4));
		overflow: hidden;
	}
	/* Footnote popover: the note body as its own small RichContent. */
	.rd-fnpop {
		display: flex;
		gap: 0.5em;
		align-items: baseline;
		padding: 0.5em 0.75em;
		max-height: 40vh;
		overflow-y: auto;
		width: min(360px, 90vw);
	}
	.rd-fnpop__n {
		font-family: var(--font-mono);
		font-size: var(--t-xs, 11px);
		color: var(--accent);
		flex: none;
	}
	.rd-fnpop__empty { color: var(--fg-muted); font-style: italic; }
	/* Neutralize EmbedCard's own block margin inside the popover. */
	.nd-preview :global(.nd-embed) {
		margin: 0;
	}
</style>
