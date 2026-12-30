export interface Fragment {
	id: number;
	role: string;
	content: string;
	/** Optional structured blocks from Claude Code sessions */
	blocks?: ClaudeSessionBlock[];
}

export interface ChatResponse {
	fragments: Fragment[];
	fragment_count: number;
	edit_mode: boolean;
	edit_buffer: string | null;
	system_prompt: string | null;
	context_count: number;
	generating: boolean;
}

export interface SendMessageRequest {
	content: string;
}

export interface EditBufferRequest {
	buffer: string;
}

export interface SystemPromptRequest {
	prompt: string;
}

export interface NoteRequest {
	title: string;
	content: string;
}

// ---- Engine-owned context set (src/context.rs) ----
// The set is the source of truth for what the model reads; the pool's
// `in_context` flag mirrors it. Decision: decision-context-set-engine-owned.

export type ContextSource =
	| { type: 'event'; id: string }
	| { type: 'addr'; kind: number; pubkey: string; d_tag: string; event_id?: string }
	| { type: 'literal' };

export type ContextOrigin = 'user' | 'assistant' | 'chat' | 'import';

export interface ContextEntry {
	id: string;
	source: ContextSource;
	title: string;
	/** What the model sees — editable in place. */
	content: string;
	/** Snapshot at capture time; `content !== original` is "modified". */
	original: string;
	/** Raw event tags when sourced from an event. */
	tags: string[][];
	origin: ContextOrigin;
	added_at: number;
}

export interface ContextSet {
	id: string;
	name?: string;
	entries: ContextEntry[];
	updated_at: number;
}

export interface ContextSetSummary {
	id: string;
	name: string;
	entry_count: number;
	updated_at: number;
}

export interface AddContextEntryRequest {
	id?: string;
	addr?: string;
	title?: string;
	content?: string;
	origin?: ContextOrigin;
}

export interface PatchContextEntryRequest {
	title?: string;
	content?: string;
	reset?: boolean;
}

export interface NAddr {
	kind: number;
	pubkey: string;
	d_tag: string;
}

export interface PublicationSummary {
	addr: NAddr;
	title: string | null;
	summary: string | null;
	image: string | null;
	author_pubkey: string;
	version: string | null;
	created_at: number;
	section_count: number;
	/** Relays the index event has been seen on. Empty = written locally, not published. */
	relays: string[];
	/** False = unsigned draft (placeholder signature). With the signed-snapshot
	 *  model this is effectively always true for publications. */
	signed: boolean;
	/** True = a signed snapshot the user created that hasn't been broadcast to
	 *  any relay yet (engine LocalPublicationTracker). Drives the "local" pill;
	 *  flips false once a relay accepts it. Optional on older payloads. */
	local?: boolean;
	/** True when the index event carries a NIP-54 `a`/`e` tag with the
	 *  `fork` marker — drives the `fork` provenance pill. Optional on the
	 *  type so older payloads (engine didn't emit it) don't trip
	 *  destructuring; PoolStateBadges treats `undefined` as "not forked". */
	forked?: boolean;
	/** Publications (kind 30040) that reference this one as a child via an `a`
	 *  tag — i.e. the works this publication is part of. Computed engine-side
	 *  (reverse a-tag lookup, local store). Empty/absent = contained in nothing;
	 *  drives the "part of N" badge, which searches for the containers on click. */
	contained_in?: NAddr[];
}

export interface PublicationDetail {
	addr: NAddr;
	title: string | null;
	summary: string | null;
	image: string | null;
	author_pubkey: string;
	version: string | null;
	created_at: number;
	index: unknown;
	/** Relays the index event has been seen on. Empty = local-only.
	 *  Populated by ReaderBuffer's stream consumer from the root
	 *  PubLoadEvent::Index. */
	relays?: string[];
	signed?: boolean;
	/** True when the publication's index event carries a NIP-54 fork
	 *  marker — see PublicationSummary.forked. */
	forked?: boolean;
}

export interface TocEntry {
	title: string | null;
	addr: NAddr;
	depth: number;
	position: number;
	loaded: boolean;
	/** True for a nested 30040 index, false for a 30041 section leaf. */
	is_publication: boolean;
	/** Section body, when this is a resolved 30041 within the depth horizon.
	 *  Null for nested indexes and for sections not yet loaded. */
	content: string | null;
	children: TocEntry[];
}

/** A child reference inside a streamed `index` event — mirrors the Rust
 *  `PubChildRef`. `in_horizon` = this child's own events will be streamed and
 *  it counts toward the load total `N`; a non-in_horizon nested index is a
 *  frontier stub: rendered and refocus-able, but not counted. */
export interface PubChildRef {
	addr: NAddr;
	is_index: boolean;
	in_horizon: boolean;
}

/** One progress event from the streaming publication loader
 *  (`GET /api/v1/publications/:pubkey/:d_tag/stream`). Mirrors the Rust
 *  `PubLoadEvent` — the `type` tag and field names are its serde output. */
export type PubLoadEvent =
	| {
			type: 'index';
			addr: NAddr;
			depth: number;
			title: string | null;
			/** The index event's summary/description tag — the reader's
			 *  collapsible summary drawer shows the root's. Optional so the
			 *  parser tolerates older engines that don't emit it. */
			summary?: string | null;
			/** The index event's cover (`image` / `thumb` tag). */
			image?: string | null;
			is_root: boolean;
			children: PubChildRef[];
			/** Provenance from the index event itself — drives the reader
			 *  publication header's draft / relay-label pill. Optional on
			 *  the type so the parser tolerates older engines that don't
			 *  emit them; engines that don't ship them default `signed` to
			 *  true (vast majority) and `relays` to []. */
			relays?: string[];
			signed?: boolean;
			/** NIP-54 fork marker on the index event. Drives the `fork`
			 *  provenance pill. Older engines that don't emit this leave
			 *  it undefined → renders as "not forked". */
			forked?: boolean;
			/** Declared content format (engine-canonical `m` mimetype), the
			 *  format the reader should use (own, else inherited from the nearest
			 *  enclosing 30040 that declares one), and where it came from. Tag-only
			 *  — the engine never sniffs. Optional for older engines. */
			format?: string | null;
			effective_format?: string | null;
			format_source?: 'own' | 'kind' | 'inherited' | 'none';
			format_from?: NAddr | null;
	  }
	| {
			type: 'leaf';
			addr: NAddr;
			depth: number;
			title: string | null;
			content: string | null;
			/** Same provenance as the index variant — drives the per-section
			 *  pill in the reader outline + paginated/continuous header. */
			relays?: string[];
			signed?: boolean;
			/** Outward web links — the leaf's `r` tags that are http(s) URLs,
			 *  derived engine-side. */
			links?: string[];
			/** Declared content format (engine-canonical `m` mimetype), the
			 *  format the reader should use (own, else inherited from the nearest
			 *  enclosing 30040 that declares one), and where it came from. Tag-only
			 *  — the engine never sniffs. Optional for older engines. */
			format?: string | null;
			effective_format?: string | null;
			format_source?: 'own' | 'kind' | 'inherited' | 'none';
			format_from?: NAddr | null;
			/** Explicit AsciiDoc anchors in `content` (`[#id]`, `[id=…]`,
			 *  `anchor:id[]`) with UTF-8 byte offsets — for following a
			 *  `<<id>>` across sections. Empty unless the format is AsciiDoc. */
			anchors?: { id: string; start: number }[];
			/** The event shown — how to reach a leaf an index lists by `e` tag,
			 *  whose `addr` is only a slot (kind 0, the id as `d_tag`). */
			event_id?: string | null;
			/** Set when the leaf is not prose; `content` is then null. */
			card?: EventCard | null;
	  }
	| { type: 'error'; addr: NAddr; depth: number; message: string }
	| { type: 'done'; total: number };

export interface Section {
	addr: NAddr;
	title: string | null;
	content: string | null;
	position: number;
	loaded: boolean;
	/** The section's own declared content format (canonical `m` mimetype). */
	format?: string | null;
}

export type SectionStatus = 'pending' | 'loading' | 'loaded' | 'error';

export interface LazySection {
	addr: NAddr;
	title: string | null;
	content: string | null;
	position: number;
	status: SectionStatus;
	error?: string;
	/** Nesting depth in the publication tree (0 = top level). Drives the
	 *  indented render. A 30040 entry (`addr.kind === 30040`) is a nested
	 *  index the reader can refocus into rather than a readable section. */
	depth?: number;
	/** Relay provenance for this leaf/index event — populated from the
	 *  matching PubLoadEvent so the reader outline + paginated/continuous
	 *  header pills can render. Empty / missing = local-only. */
	relays?: string[];
	/** False = unsigned draft (placeholder all-zero signature). Optional so
	 *  callers that don't have the info yet (e.g. before the leaf streams)
	 *  can leave it undefined; PoolStateBadges suppresses the pill on
	 *  undefined. */
	signed?: boolean;
	/** Outward web links (the event's http(s) `r` tags), rendered as a
	 *  link row under the section. */
	links?: string[];
	event_id?: string | null;
	/** A video, picture, poll or unknown kind — rendered by EventCard. */
	card?: EventCard | null;
	/** Explicit AsciiDoc anchors in `content` (UTF-8 byte offsets), from the
	 *  leaf stream event — how a `<<id>>` finds its section. */
	anchors?: { id: string; start: number }[];
	/** NIP-54 fork marker — only meaningful for nested 30040 entries
	 *  (sections never carry it). Drives the `fork` pill on the
	 *  outline's nested-publication rows. */
	forked?: boolean;
	/** Content format the reader should use for this node: its own `m` tag,
	 *  else the one inherited from the nearest enclosing index that declares
	 *  one, else null. Drives the rendering-layer decision (lib/layers). */
	effective_format?: string | null;
	format_source?: 'own' | 'kind' | 'inherited' | 'none';
}

/** What the reader shows for a leaf that is not prose (`contents.rs`). */
export interface EventCard {
	kind: number;
	kind_name: string | null;
	text: string | null;
	media: {
		role: 'video' | 'audio' | 'image';
		/** Primary address first, then fallbacks. */
		urls: string[];
		mime: string | null;
		poster: string | null;
		alt: string | null;
		dim: string | null;
		duration: number | null;
	}[];
	tracks: { url: string; kind: string; lang: string | null }[];
	options: string[];
}

/** Kind 0 is the slot of an event an index lists by id (`e` tag): it has no
 *  coordinate, so nothing may cite, pin or import it by `addr`. */
export const isSlotAddr = (a: { kind: number } | null | undefined): boolean => a?.kind === 0;

/** Kinds whose content is text the reader renders and the composer edits. */
export const isProseKind = (kind: number): boolean =>
	kind === 30041 || kind === 30023 || kind === 30818 || kind === 30817;

export interface SectionMeta {
	addr: NAddr;
	title: string | null;
	position: number;
	loaded: boolean;
}

export interface SearchResult {
	addr: NAddr | null;
	event_id: string;
	title: string | null;
	preview: string;
	author: string;
	kind: number;
	tags: string[][];
	created_at: number;
	semantic_score: number | null;
}

/** A profile (kind-0) hit — an author match. Search returns these as a
 *  category distinct from content `results` (see search-architecture). */
export interface ProfileResult {
	pubkey: string;
	name?: string;
	display_name?: string;
	nip05?: string;
	picture?: string;
	about?: string;
	/** Match strength — 0 strongest (name prefix), higher = weaker. */
	score: number;
	source: 'local' | 'relay';
}

export interface DocPageResult {
	filename: string;
	page_num: number;
	title: string | null;
	content: string;
	semantic_score: number;
}

/** One bucket of a `count:NAME` histogram. */
export interface TagValueCount {
	value: string;
	count: number;
	event_ids: string[];
	/** Human rendering of an opaque `value`: the kind name for
	 *  `count:kind`, the kind-0 display name for `count:by`. Absent for tag
	 *  histograms, whose values are already readable. */
	label?: string;
}

/** One row of the local-DB kind histogram (`/api/v1/stats/inventory`). */
export interface KindCount {
	kind: number;
	count: number;
	/** Well-known kind name; absent for kinds the engine has no label for. */
	label?: string;
}

/** One row of the author histogram — pubkey is the key, name is kind-0. */
export interface AuthorCount {
	pubkey: string;
	count: number;
	name?: string;
}

export interface RelayCount {
	relay: string;
	count: number;
}

/** Relay provenance of the local publication indexes (kind 30040), from
 *  `GET /api/v1/publications/relays`. Each row is one relay timeline the
 *  feed can show; counts are distinct publication coordinates. `local` is
 *  the number of coordinates with no relay provenance at all. */
export interface FeedRelays {
	kind: number;
	relays: RelayCount[];
	local: number;
	total: number;
}

/** The user's bookshelf event (kind 30045, d-tag `my-book-collection`),
 *  parsed engine-side (`bookshelf.rs`). */
export interface Bookshelf {
	pubkey: string;
	d_tag: string;
	event_id: string;
	created_at: number;
	title?: string;
	client?: string;
	books: { addr: NAddr; relay_hint?: string; event_hint?: string }[];
	events: { id: string; relay_hint?: string; pubkey_hint?: string }[];
	relays: string[];
}

/** One bookshelf row: a feed summary when the store holds the index, else
 *  the bare reference with `missing: true`. */
export type BookshelfRow =
	| (PublicationSummary & { missing: false; relay_hint?: string | null })
	| { addr: NAddr; relay_hint?: string | null; event_hint?: string | null; missing: true };

/** One row of the shelf picker — every kind-30045 the pubkey publishes,
 *  the default `my-book-collection` first. */
export interface ShelfSummary {
	d_tag: string;
	title?: string;
	created_at: number;
	count: number;
}

export interface BookshelfResponse {
	pubkey: string;
	/** The shelf (d-tag) this response resolved. */
	shelf: string;
	shelves: ShelfSummary[];
	/** Null = no event known for that shelf. */
	bookshelf: Bookshelf | null;
	/** Raw newest 30045 of the resolved shelf — what a re-broadcast sends. */
	event?: NostrEvent | null;
	/** Signed here, not yet accepted by any relay (LocalPublicationTracker). */
	local?: boolean;
	books: BookshelfRow[];
}

/** One shelf with its books resolved (`GET /api/v1/bookshelf/all`). */
export interface ShelfView {
	bookshelf: Bookshelf;
	event: NostrEvent;
	local: boolean;
	books: BookshelfRow[];
}

/** Which timeline the feed lists. `null` = every root regardless of
 *  provenance; `'local'` = unpublished only; otherwise a relay URL. */
export type FeedTimeline = string | null;

/** Aggregate picture of the local nostrdb — what's actually stored, by
 *  kind, by author, by relay, plus span and disk cost. Every tally is
 *  derived engine-side. */
export interface Inventory {
	total_events: number;
	kinds: KindCount[];
	distinct_kinds: number;
	authors: AuthorCount[];
	distinct_authors: number;
	known_profiles: number;
	relays: RelayCount[];
	distinct_relays: number;
	relays_included: boolean;
	oldest?: number;
	newest?: number;
	db_bytes: number;
	embedded_events?: number;
	scan_ms: number;
	generated_at: number;
	truncated: boolean;
}

export interface SearchResponse {
	results: SearchResult[];
	/** Profile (kind-0) hits — an author match, distinct from `results`.
	 *  Omitted from the JSON when empty. */
	profiles?: ProfileResult[];
	count: number;
	local_count: number;
	relay_count: number;
	/** True when the engine actually queried relays for this search —
	 *  false for local-only scans and declined confirm-mode fetches. */
	relays_queried: boolean;
	doc_results?: DocPageResult[];
	/** Histograms from `count:NAME` operators. Keyed by tag name; each list
	 *  is sorted by count desc. Omitted from the JSON when empty. */
	tag_counts?: Record<string, TagValueCount[]>;
}

export interface TagEntry {
	name: string;
	/** The first value (the whole value for a plain pair). */
	value: string;
	/** Every value, for a multi-value tag set in the tags panel — sent as
	 *  `{name, values}` and emitted verbatim as `[name, values…]` (no comma
	 *  split, no `tags` → `t` expansion). Absent = a plain `[name, value]`
	 *  pair with the legacy inline-syntax rules. */
	values?: string[];
}

/** A compose tag on the wire: the legacy pair, or `{name, values}`. */
export type WireTag = [string, string] | { name: string; values: string[] };

/** A stored tag (draft / engine) → the composer's TagEntry. */
export function tagFromStored(t: { name: string; value: string; extra?: string[]; verbatim?: boolean }): TagEntry {
	return t.verbatim
		? { name: t.name, value: t.value, values: [t.value, ...(t.extra ?? [])] }
		: { name: t.name, value: t.value };
}

/** An event's tag row → the composer's TagEntry, every value kept as its
 *  own string: a comma inside a summary is text, never a separator. */
export function tagFromEvent(t: string[]): TagEntry {
	return { name: t[0] ?? '', value: t[1] ?? '', values: t.slice(1) };
}

/** A tag the composer offers as its own labelled field; left empty, the
 *  event simply doesn't carry it. */
export interface OptionalTag {
	name: string;
	hint: string;
	multiline?: boolean;
	/** Several one-value tags of this name, edited as a comma list. */
	multi?: boolean;
	/** Suggested values (any other may be typed). */
	options?: string[];
	/** Rarely filled: folded under "more fields" while empty. */
	more?: boolean;
}

const SUMMARY: OptionalTag = { name: 'summary', hint: 'What it is about, in a sentence or two', multiline: true };
const IMAGE: OptionalTag = { name: 'image', hint: 'Picture shown with the title — a URL' };
const TOPICS: OptionalTag = { name: 't', hint: 'Topics, comma-separated', multi: true };

/** The optional tags each kind is given: what its spec names (NIP-23
 *  articles, NIP-54 wiki, NKBIP-01 publications), plus topics. */
export const OPTIONAL_TAGS: Record<number, OptionalTag[]> = {
	30023: [IMAGE, SUMMARY, TOPICS],
	30818: [SUMMARY, TOPICS],
	30817: [SUMMARY, { name: 'k', hint: 'Event kinds it defines, comma-separated', multi: true }, TOPICS],
	30040: [
		{ name: 'author', hint: 'Who wrote the work, when not you' },
		SUMMARY,
		IMAGE,
		TOPICS,
		{
			name: 'type',
			hint: 'book when empty',
			options: ['book', 'illustrated', 'magazine', 'documentation', 'academic', 'blog'],
			more: true
		},
		{ name: 'published_on', hint: 'When the work first appeared, e.g. 2003-05-13', more: true },
		{ name: 'published_by', hint: 'Publisher', more: true },
		{ name: 'version', hint: 'Edition, e.g. 3rd edition', more: true },
		{ name: 'source', hint: 'Where the original text is — a URL', more: true },
		{ name: 'i', hint: 'Identifier, e.g. isbn:9780765382030', more: true }
	]
};

const valuesOf = (t: TagEntry) => t.values ?? [t.value];

/** Whether a field can show every tag of its name without losing any part
 *  of one. When it can't (two authors, a topic with a comma), those tags
 *  stay ordinary rows. */
export function fieldFits(tags: TagEntry[], o: OptionalTag): boolean {
	if (o.name === 'summary') return true; // one string, always: a split one is rejoined
	const own = tags.filter((t) => t.name === o.name);
	if (o.multi) return own.every((t) => valuesOf(t).length <= 1 && !t.value.includes(','));
	return own.length === 0 || (own.length === 1 && valuesOf(own[0]).length <= 1);
}

/** Replace every tag of `name` with one per comma-separated value, where
 *  the first of them stood. */
export function setMultiTag(tags: TagEntry[], name: string, list: string): TagEntry[] {
	const values = [...new Set(list.split(',').map((v) => v.trim()).filter(Boolean))];
	const next = values.map((value) => ({ name, value, values: [value] }));
	const at = tags.findIndex((t) => t.name === name);
	const rest = tags.filter((t) => t.name !== name);
	const before = at < 0 ? rest.length : tags.slice(0, at).length;
	return [...rest.slice(0, before), ...next, ...rest.slice(before)];
}

/** Override a tag the engine generates. Unlike `setSingleTag` an empty value
 *  keeps the entry — the field is still open; the engine reads it as unset. */
export function overrideTag(tags: TagEntry[], name: string, value: string): TagEntry[] {
	return [...tags.filter((t) => t.name !== name), { name, value, values: [value] }];
}

/** Set (or, with an empty value, drop) a single-value tag, leaving every
 *  other tag where it is. Extra rows of the same name go with it. */
export function setSingleTag(tags: TagEntry[], name: string, value: string): TagEntry[] {
	const at = tags.findIndex((t) => t.name === name);
	const rest = tags.filter((t, i) => t.name !== name || i === at);
	if (!value.trim()) return rest.filter((t) => t.name !== name);
	const next: TagEntry = { name, value, values: [value] };
	return at < 0 ? [...rest, next] : rest.map((t) => (t.name === name ? next : t));
}

export function wireTag(t: TagEntry): WireTag {
	return t.values ? { name: t.name, values: t.values } : [t.name, t.value];
}

export interface ContextItem {
	id: string;
	title: string;
	content: string;
	context_content: string;
	tags: TagEntry[];
	source_event_id?: string;
	source_addr?: NAddr | null;
	source_fragment_id?: number;
	original_content: string;
	/** Snapshot of title/tags at pool-entry time, for divergence detection
	 *  on sourced items (content is covered by original_content). Editing
	 *  any of the three forks the section. Absent on legacy/draft items —
	 *  those axes then can't diverge. */
	original_title?: string;
	original_tags?: TagEntry[];
	modified: boolean;
	in_context: boolean;
	in_compose: boolean;
	/** Held in the reference pool without an active routing intent — a
	 *  bookmark/staging state. Items can be held in addition to (not instead
	 *  of) `in_context` / `in_compose`; gc() keeps anything with any of the
	 *  three flags set. SearchPanel's Refs tab is the held-filtered view. */
	held: boolean;
	origin: 'chat' | 'search' | 'compose' | 'import';
	readonly: boolean;
	/** Heading depth in the compose outline. 2 = top-level section
	 *  (current default), 3+ = nested under the previous shallower
	 *  sibling. Drives the engine's nested-30040 emission at publish
	 *  time. Optional/legacy items default to 2 when absent. */
	level?: number;
	/** When set, this item is a block-level transclude *slot*: the
	 *  naddr/coordinate of an existing 30040/30041 to reference as a child of
	 *  the index, rather than authored content. Carried to the publish request
	 *  as `slot`; the engine emits an `a`-tag and mints no 30041. */
	slot?: string;
	/** Id of the engine context entry this item mirrors, when it is in
	 *  context. Set by refreshContext(); the bridge for literal items (chat
	 *  fragments, profiles, import pages) that have no event source to
	 *  match on. */
	context_entry_id?: string;
	/** Pinned d-tag for the 30041 this section emits. Set when a draft is
	 *  resumed (or seeded by an importer that pre-mints coordinates) so
	 *  save/publish replace the same addressable event instead of minting a
	 *  fresh nanoid — {{ref:d-tag}} references stay valid across publishes. */
	d_tag?: string;
	/** Per-section content-format override (canonical mimetype). Absent =
	 *  inherit the compose-level `format`. Resolved at publish: the engine
	 *  stamps the result as the section's `m` tag. */
	format?: string;
}

export type SyncMode = 'reactive' | 'explicit';
export type ButtonLabels = 'icon' | 'text';
export type EditorInsertMode = 'cursor' | 'append';
export type ComposeDefaultMode = 'full' | 'plain';

export interface ComposeState {
	title: string;
	/** Default content format for every section (canonical mimetype, e.g.
	 *  `text/markdown`). Required by the publish API; sections may override. */
	format: string;
	tags: TagEntry[];
	sections: ContextItem[];
	/** When the draft was seeded from an existing publication, this is the
	 * source 30040 NAddr. Used to (a) detect structural change at publish
	 * time and (b) emit a fork-marker tag on the new 30040. */
	source_publication_addr?: NAddr | null;
	/** The 30040 event id we forked from — emitted as the `e` tag with
	 * `fork` marker when republished. */
	source_publication_event_id?: string | null;
	/** Original section order (list of source NAddrs) for structural-change
	 * detection. Indexes line up with the order of `sections` at seed time. */
	source_section_order?: NAddr[];
}

/** Per-section authorship/provenance state, derived from ContextItem.
 * Drives border color in DraftReader and ComposeView, and decides what
 * each section emits on publish. */
export type SectionState = 'imported' | 'claimed' | 'forked' | 'original';

export type ViewMode = 'outline' | 'continuous' | 'paginated';
export type DocMode = 'empty' | 'reading' | 'compose' | 'ignored' | 'claude-sessions' | 'profile';

export interface NostrEvent {
	id: string;
	pubkey: string;
	kind: number;
	created_at: number;
	content: string;
	tags: string[][];
	/** Schnorr signature, hex-encoded. The engine emits this on every event
	 *  returned from `/api/v1/query` and friends. Optional in the type because
	 *  callers that build NostrEvent literals (e.g. compose previews) don't
	 *  always populate it; a missing/empty sig signals "unsigned draft". */
	sig?: string;
	/** Relays the engine has seen this event on. Empty / missing = local-only
	 *  (written or not yet broadcast). Used by `<PoolStateBadges>` for the
	 *  draft / remote / relay-label provenance pill. */
	relays?: string[];
}

/** Treat a hex `sig` as signed iff it's non-empty and not the all-zeros
 *  placeholder the engine uses for unsigned drafts. Mirrors `publication.rs`
 *  `signed` derivation so the same rule lights up frontend pills. */
export function isEventSigned(sig: string | undefined | null): boolean {
	if (!sig) return false;
	return sig.length > 0 && !sig.split('').every((c) => c === '0');
}

export interface ClaudeSessionSummary {
	id: string;
	date: string;
	message_count: number;
	first_prompt: string;
	last_message: string;
	modified: number;
}

export interface ClaudeSessionBlock {
	type: 'text' | 'thinking' | 'tool_use' | 'tool_result';
	text?: string;
	thinking?: string;
	name?: string;
	input?: unknown;
	content?: string;
}

export interface ClaudeSessionMessage {
	role: string;
	blocks: ClaudeSessionBlock[];
	timestamp: string;
}

export interface DocumentFile {
	name: string;
	format: string;
	size: number;
	modified: number;
}

export interface EmbeddingStatusResponse {
	enabled: boolean;
	indexed_count: number;
	total_events: number;
	stale_count: number;
	missing_sections: number;
	embedding_available: boolean;
	model: string | null;
	/** Whether an embed can run WITHOUT first downloading the model
	 *  (~90 MB, one-time). Distinct from `embedding_available`, which says
	 *  nothing about download state — this gates the download notice. */
	model_ready: boolean;
	/** Kinds currently eligible for embedding (engine-persisted selection). */
	embed_kinds: number[];
	/** Full menu of embeddable kinds the UI offers as checkboxes. */
	available_kinds: number[];
	/** Whether retrieval + publishing auto-embed the configured kinds. */
	auto_embed: boolean;
	/** On-disk size of the downloaded model (0 = not downloaded). */
	model_bytes?: number;
	/** On-disk size of the vector index files. */
	index_bytes?: number;
	/** Set only on a delete-index / delete-model response. */
	freed_bytes?: number;
}

/** GET /health — engine liveness + the running build's version. */
export interface HealthResponse {
	status: string;
	version: string;
	/** Git branch of the checkout the engine runs from; absent outside a repo. */
	branch?: string;
}

export type NetworkMode = 'auto' | 'confirm' | 'local';

/** Pattern of a user-initiated fetch operation (mirrors the engine). */
export type FetchPattern = 'event' | 'publication' | 'thread' | 'search' | 'profile' | 'custom';

/** Which relay class a fetch/publish member targets. `search` marks the
 *  search relays that joined a fetch because they serve its kinds. */
export type Phase = 'read' | 'write' | 'publish' | 'broadcast' | 'search';

/** Per-relay lifecycle status — drives the dots in the expanded toast. */
export type RelayStatusValue =
	| { kind: 'connecting' }
	| { kind: 'eose'; event_count: number }
	| { kind: 'error'; msg: string }
	| { kind: 'timeout' }
	| { kind: 'accepted' }
	| { kind: 'rejected'; msg: string }
	/** Relay demanded NIP-42 auth and the engine did not authenticate
	 *  (relay not in the auth set / no signer / AUTH refused). Passive:
	 *  the decision is the auth toggle on the relays screen. */
	| { kind: 'auth_required'; msg: string }
	/** This relay's socket authenticated (NIP-42) for the operation. */
	| { kind: 'authenticated' };

/** Structural NIP-01 filter (subset; all fields optional). */
export interface NipFilter {
	kinds?: number[];
	authors?: string[];
	ids?: string[];
	since?: number;
	until?: number;
	limit?: number;
	search?: string;
	tags?: Record<string, string[]>;
}

/** One execution stage — members fire concurrently; stages run in order. */
export interface PhaseStage {
	label: string;
	members: Array<[Phase, string[]]>;
	start_delay_ms: number;
}

export interface CompositionShape {
	phases: PhaseStage[];
}

/** Structured summary of a relay request — the formal-language form. */
export interface RequestSummary {
	filters: NipFilter[];
	composition: CompositionShape;
	dsl: string;
}

/** One event row in a {@link PublishManifest} — what the publish confirm
 *  modal lists (collapsed by default). */
export interface PublishEntry {
	event_id: string;
	kind: number;
	title?: string;
	d_tag?: string;
}

/** Plain-language description of what a publish replicates — the
 *  "function / procedure" the publish confirm modal renders instead of
 *  the raw event JSON. Travels on a `publish_intent`. */
export interface PublishManifest {
	/** `[kind, count]` pairs, ascending by kind. */
	kind_counts: [number, number][];
	total: number;
	/** kind-30040 count (publication indices). */
	index_count: number;
	/** kind-30041 count (publication sections). */
	section_count: number;
	/** True when >1 index is present — a nested tree. */
	nested: boolean;
	entries: PublishEntry[];
	/** Set when `entries` are deletion targets: how many kind-5 requests
	 *  name them, and the tag limit that sized the batches. */
	deletion?: {
		requests: number;
		targets: number;
		max_tags: number;
		/** Where max_tags came from ("… reports max N tags" / "default 100 — … report no limit"). */
		limit_note: string;
	};
}

/** Events streamed from the engine over /api/v1/network/fetch-events. */
export type FetchEvent =
	| {
			type: 'intent';
			operation_id: string;
			pattern: FetchPattern;
			label: string;
			steps: string[];
			relays: string[];
			/** The subset of `relays` turned off earlier this session —
			 *  listed unchecked. Absent when there are none. */
			session_off?: string[];
			needs_confirmation: boolean;
			summary?: RequestSummary;
	  }
	| {
			type: 'publish_intent';
			operation_id: string;
			label: string;
			relays: string[];
			event_ids: string[];
			needs_confirmation: boolean;
			/** More than the engine's bulk threshold (50) — asked in every
			 *  network mode; confirm wants a click, not Enter. */
			bulk?: boolean;
			summary?: RequestSummary;
			manifest?: PublishManifest;
	  }
	| { type: 'progress'; operation_id: string; label: string; done: number; total: number | null }
	| {
			type: 'relay_status';
			operation_id: string;
			relay: string;
			phase: Phase;
			status: RelayStatusValue;
	  }
	| { type: 'completed'; operation_id: string; event_count: number }
	/** Events landed in the local store (relay fetch or local save).
	 *  Views re-read their local query when a kind they show appears. */
	| { type: 'ingested'; kinds: number[]; count: number; profiles?: string[] }
	| { type: 'failed'; operation_id: string; error: string };

export interface FetchRecord {
	id: number;
	relay: string;
	filter_summary: string;
	event_count: number;
	duration_ms: number;
	trigger: string;
	timestamp: number;
	success: boolean;
	error: string | null;
	/** The human cause of the fetch ("Search", "Resolving references", …),
	 *  attributed engine-side from the request that ran it. */
	reason?: string;
}

/** An in-flight relay fetch — live counterpart of FetchRecord, individually
 *  killable via POST /network/fetch-kill. */
export interface ActiveFetch {
	id: number;
	relay: string;
	filter_summary: string;
	trigger: string;
	started_at: number;
	reason?: string;
}

export interface NetworkStatus {
	mode: NetworkMode;
	/** False until the user makes an explicit first-run mode choice. Drives
	 *  the one-time "choose your default network mode" modal. */
	mode_chosen: boolean;
	active_fetches: number;
	total_events_fetched: number;
	last_fetch_timestamp: number;
	active: ActiveFetch[];
	recent: FetchRecord[];
	/** This session's relay overrides. */
	session: SessionRelays;
}

/** Fetch-modal relay choices that stick for the session (one engine
 *  run): `off` relays are left out of every fetch, `on` relays join
 *  every user-initiated fetch. Durable configuration lives in relay
 *  management. */
export interface SessionRelays {
	off: string[];
	on: string[];
}

/** `watching` = npub (read-only) login: a pubkey with no key material —
 *  feed scoping / `by:me` / profile work, signing does not. */
export type IdentityState = 'none' | 'watching' | 'locked' | 'unlocked';

export type IdentitySourceKind = 'engine' | 'nip07' | 'nip46' | 'nip55';

/** Status of the NIP-46 bunker behind the active `nip46` source (engine as
 *  the remote signer's client — src/bunker.rs). */
export interface BunkerStatus {
	remote_pubkey: string;
	relays: string[];
	connected: boolean;
	user_pubkey: string | null;
	/** The signer wants the user to approve in a browser first. */
	auth_url: string | null;
}

export interface BunkerConnectResponse {
	signer_id: string;
	source: 'nip46';
	pubkey: string | null;
	status: BunkerStatus;
}

export interface IdentityStatus {
	state: IdentityState;
	pubkey: string | null;
	npub: string | null;
	seconds_remaining: number | null;
	unsigned_count: number;
	lock_timeout_minutes: number;
	/** Active signing source. Always present (defaults to "engine"). */
	source: IdentitySourceKind;
	/** Set when source is nip07 / nip46 / nip55. */
	signer_id?: string;
	/** Only present on the assistant identity status: whether the OS keyring
	 *  is usable for persistence. `false` ⇒ the key won't survive a restart. */
	keyring_available?: boolean;
}

/** One row in the multi-event JSON inspector (EventsJsonModal). */
export interface EventsModalItem {
	label: string;
	kind?: number;
	id?: string;
	json: unknown;
	/** Provenance banner for compose previews: forked vs linked original.
	 *  `addr` is the original's `kind:pubkey:d_tag` coordinate. */
	banner?: { status: 'forked' | 'linked'; text: string; addr?: string };
}

/** A section in the republish diff, matched/added/removed by `T` (title slug). */
export interface RepublishDiffSection {
	title: string;
	/** Title slug — the match key. */
	t: string;
	/** Existing d-tag (matched/removed only). */
	dTag?: string;
	/** Matched only: content differs from the published version. */
	contentChanged?: boolean;
}

/** Result of detecting that a same-title publication already exists. Drives
 *  ComparePublishModal. `matched` = same `T` (reuse d-tag → replace),
 *  `added` = new only, `removed` = existing only. */
export interface RepublishDiff {
	existingAddr: NAddr;
	existingTitle: string;
	/** Existing index d-tag to reuse so the 30040 replaces. */
	pubDTag: string;
	matched: RepublishDiffSection[];
	added: RepublishDiffSection[];
	removed: RepublishDiffSection[];
	/** Title-slug → existing d-tag, for reusing section identifiers. */
	sectionDTagByT: Record<string, string>;
}
