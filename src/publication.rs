//! Publication Engine - Interface-agnostic handling of composed articles
//!
//! Provides high-level abstractions for working with NKBIP-01 publications:
//! - Kind 30040: Publication indexes
//! - Kind 30041: Publication sections
//!
//! Features:
//! - Hierarchical loading (index → sections → nested indexes)
//! - Section forking and versioning
//! - Slot-in support for alternate/older content
//! - Tree diffing for version comparison

use crate::engine::{Engine, FetchPolicy};
use crate::error::{EngineError, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub mod article;
pub mod compose;
pub mod insertion;
pub mod relink;
pub mod merge_request;
pub mod tree_emit;
pub mod event_util;
pub mod section_edit;

/// Kind constants for NKBIP-01 publications
pub const KIND_PUBLICATION_INDEX: u64 = 30040;
pub const KIND_PUBLICATION_SECTION: u64 = 30041;

/// Max section (30041 leaf) loads in flight at once — the leaf-axis twin of
/// `MAX_CONCURRENT_INDEX_FETCHES` (the index axis was bounded-concurrent
/// from the start; leaves were serial).
const MAX_CONCURRENT_SECTION_LOADS: usize = 8;

/// Fill a [`Section`] from its loaded event: content, `title` tag, and the
/// `Loaded` status. One home for the extraction all load paths share.
fn fill_section(section: &mut Section, event: Value) {
    section.content = event.get("content").and_then(|v| v.as_str()).map(String::from);
    if let Some(tags) = event.get("tags").and_then(|v| v.as_array()) {
        for tag in tags {
            if let Some(arr) = tag.as_array() {
                if arr.first().and_then(|v| v.as_str()) == Some("title") {
                    section.title = arr.get(1).and_then(|v| v.as_str()).map(String::from);
                }
            }
        }
    }
    section.event = LoadStatus::Loaded { data: event };
}

/// NIP-01 filters covering `addrs`: grouped per (author, kind), d-tags
/// chunked at 50 per filter — the same shape `backfill_publication_sections`
/// established. Filters in one REQ are ORed, so the whole set rides one
/// subscription per relay.
/// Build the SSE `Leaf` event for a loaded section event. Mirrors the
/// publication-index path: sig + relay provenance ride along so the section
/// row renders the same draft / relay-label pill the root publication does.
/// A content format inherited down the publication tree: the nearest
/// enclosing 30040 that declares a `text/*` `m` tag, and which one it was.
#[derive(Debug, Clone)]
pub struct FormatInherit {
    pub mimetype: String,
    pub from: NAddr,
}

/// `format_source` values on `PubLoadEvent::Index` / `Leaf` (shared with the
/// single-event endpoints via `crate::mimetype`).
pub const FORMAT_SOURCE_OWN: &str = crate::mimetype::SOURCE_OWN;
pub const FORMAT_SOURCE_KIND: &str = crate::mimetype::SOURCE_KIND;
pub const FORMAT_SOURCE_INHERITED: &str = crate::mimetype::SOURCE_INHERITED;
pub const FORMAT_SOURCE_NONE: &str = crate::mimetype::SOURCE_NONE;

/// Resolve a node's `(format, effective_format, format_source, format_from)`
/// from its own declaration, what its kind defines by spec, and whatever its
/// ancestors declared — in that order (a spec beats an ancestor's
/// declaration). Tag-or-spec only — there is deliberately no content
/// sniffing (decision-mimetype-tag.org). In a 30040/30041 tree the kind
/// rule never fires (NKBIP-01 fixes no format), but the order is principled.
fn format_fields(
    own: Option<&'static str>,
    by_kind: Option<&'static str>,
    inherited: Option<&FormatInherit>,
) -> (Option<String>, Option<String>, &'static str, Option<NAddr>) {
    match (own, by_kind, inherited) {
        (Some(m), _, _) => (Some(m.into()), Some(m.into()), FORMAT_SOURCE_OWN, None),
        (None, Some(m), _) => (None, Some(m.into()), FORMAT_SOURCE_KIND, None),
        (None, None, Some(inh)) => (
            None,
            Some(inh.mimetype.clone()),
            FORMAT_SOURCE_INHERITED,
            Some(inh.from.clone()),
        ),
        (None, None, None) => (None, None, FORMAT_SOURCE_NONE, None),
    }
}

fn leaf_pub_event(
    addr: NAddr,
    depth: usize,
    leaf: &Value,
    inherited: Option<&FormatInherit>,
) -> PubLoadEvent {
    let leaf_kind = leaf.get("kind").and_then(|k| k.as_u64()).unwrap_or(addr.kind);
    // A leaf that is not prose travels as a card; its raw content is not
    // text to render, highlight or resolve references in.
    let card = (!is_zettel_kind(leaf_kind)).then(|| crate::contents::card_of(leaf));
    let (format, effective_format, format_source, format_from) = if card.is_some() {
        format_fields(None, Some(crate::mimetype::PLAIN), None)
    } else {
        format_fields(
            crate::mimetype::from_event(leaf),
            crate::mimetype::for_kind(leaf_kind),
            inherited,
        )
    };
    let content = leaf
        .get("content")
        .and_then(|v| v.as_str())
        .filter(|_| card.is_none())
        .map(String::from);
    let event_id = leaf.get("id").and_then(|v| v.as_str()).map(String::from);
    let title = leaf.get("tags").and_then(|v| v.as_array()).and_then(|tags| {
        tags.iter().find_map(|t| {
            let t = t.as_array()?;
            if t.first()?.as_str()? == "title" {
                t.get(1)?.as_str().map(String::from)
            } else {
                None
            }
        })
    });
    let relays: Vec<String> = leaf
        .get("relays")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect())
        .unwrap_or_default();
    let signed = leaf
        .get("sig")
        .and_then(|v| v.as_str())
        .map(|s| !s.is_empty() && !s.chars().all(|c| c == '0'))
        .unwrap_or(false);
    // A poll or a note has no title; its first words name it in the TOC.
    let title = title.or_else(|| {
        let c = card.as_ref()?;
        let words = c.text.as_deref().or(c.kind_name.as_deref())?;
        let line = words.lines().next().unwrap_or(words);
        Some(if line.chars().count() > 80 {
            line.chars().take(79).chain(['…']).collect()
        } else {
            line.to_string()
        })
    });
    let links = event_web_links(leaf);
    let anchors = match (effective_format.as_deref(), content.as_deref()) {
        (Some(crate::mimetype::ASCIIDOC), Some(text)) => {
            crate::epub_import::anchors::adoc_anchors(text)
        }
        _ => Vec::new(),
    };
    PubLoadEvent::Leaf {
        addr,
        depth,
        title,
        content,
        relays,
        signed,
        links,
        format,
        effective_format,
        format_source,
        format_from,
        anchors,
        event_id,
        card,
    }
}

/// The `r` tags of an event that are web URLs, in order, deduplicated.
pub fn event_web_links(event: &Value) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    if let Some(tags) = event.get("tags").and_then(|v| v.as_array()) {
        for t in tags {
            let Some(t) = t.as_array() else { continue };
            if t.first().and_then(|v| v.as_str()) != Some("r") {
                continue;
            }
            let Some(url) = t.get(1).and_then(|v| v.as_str()) else { continue };
            let lower = url.to_ascii_lowercase();
            if (lower.starts_with("https://") || lower.starts_with("http://"))
                && !out.iter().any(|u| u == url)
            {
                out.push(url.to_string());
            }
        }
    }
    out
}

pub(crate) fn addr_filters(addrs: &[NAddr]) -> Vec<Value> {
    use std::collections::HashMap;
    let mut grouped: HashMap<(String, u64), Vec<String>> = HashMap::new();
    for addr in addrs {
        grouped
            .entry((addr.pubkey.clone(), addr.kind))
            .or_default()
            .push(addr.d_tag.clone());
    }
    let mut filters = Vec::new();
    for ((pubkey, kind), d_tags) in grouped {
        // A plain replaceable kind has no `d`: author + kind is the address.
        if (10_000..20_000).contains(&kind) {
            filters.push(serde_json::json!({"kinds": [kind], "authors": [pubkey], "limit": 2}));
            continue;
        }
        for chunk in d_tags.chunks(50) {
            filters.push(serde_json::json!({
                "kinds": [kind],
                "authors": [pubkey],
                "#d": chunk,
                "limit": chunk.len() * 2,
            }));
        }
    }
    filters
}

/// Mint an opaque d-tag — 21-character URL-safe random string, same shape as
/// the JS nanoid package (alphabet `A-Za-z0-9_-`). NKBIP-01 publications use
/// stable nanoid d-tags so titles can be edited without breaking addressable
/// identity, and so the same author can publish e.g. "virus" in different
/// contexts without slug collisions. Every site that needs a fresh
/// publication or section d-tag should funnel through here.
pub fn mint_d_tag() -> String {
    nanoid::nanoid!()
}

/// Kinds an NKBIP-01 index (30040) may reference as a *content leaf* — a
/// readable terminal node, as opposed to a nested 30040 index or a leaf that
/// is not prose (a video, an app — see [`is_leaf_kind`]). 30041 is the
/// canonical publication section; 30023 (NIP-23 long-form) and 30818/30817
/// (NKBIP-02 wiki) are addressable content events an index can curate
/// directly as "zettels". Extend here to admit more leaf kinds.
pub const ZETTEL_KINDS: &[u64] = &[
    KIND_PUBLICATION_SECTION, // 30041
    30023,                    // NIP-23 long-form article
    30818,                    // NKBIP-02 wiki article
    30817,                    // NKBIP-02 wiki (alt)
];

/// Whether `kind` is *prose* an index lists — text the reader renders,
/// narration reads aloud and the composer edits.
pub fn is_zettel_kind(kind: u64) -> bool {
    ZETTEL_KINDS.contains(&kind)
}

/// Whether an index's `a` tag to `kind` is content: any replaceable or
/// addressable kind except a nested 30040. What an index lists is its
/// author's call — a kind tendrl can't render is shown as a card
/// ([`crate::contents::EventCard`]), never dropped.
pub fn is_leaf_kind(kind: u64) -> bool {
    kind != KIND_PUBLICATION_INDEX
        && ((10_000..20_000).contains(&kind) || (30_000..40_000).contains(&kind))
}

/// Address identifier for replaceable events (kind:pubkey:d-tag)
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct NAddr {
    pub kind: u64,
    pub pubkey: String,
    pub d_tag: String,
}

impl NAddr {
    pub fn new(kind: u64, pubkey: &str, d_tag: &str) -> Self {
        Self {
            kind,
            pubkey: pubkey.to_string(),
            d_tag: d_tag.to_string(),
        }
    }

    /// Parse from "kind:pubkey:d-tag" format
    pub fn from_a_tag(a_tag: &str) -> Option<Self> {
        let parts: Vec<&str> = a_tag.split(':').collect();
        if parts.len() >= 3 {
            let kind = parts[0].parse().ok()?;
            Some(Self {
                kind,
                pubkey: parts[1].to_string(),
                d_tag: parts[2..].join(":"), // d-tag may contain colons
            })
        } else {
            None
        }
    }

    /// Convert to "kind:pubkey:d-tag" format
    pub fn to_a_tag(&self) -> String {
        format!("{}:{}:{}", self.kind, self.pubkey, self.d_tag)
    }

    /// Short display format: "kind:abcd...wxyz:d-tag"
    /// Shows first 4 and last 4 characters of pubkey for readability
    pub fn short_format(&self) -> String {
        let short_pubkey = if self.pubkey.len() > 8 {
            format!(
                "{}...{}",
                &self.pubkey[..4],
                &self.pubkey[self.pubkey.len() - 4..]
            )
        } else {
            self.pubkey.clone()
        };
        format!("{}:{}:{}", self.kind, short_pubkey, self.d_tag)
    }
}

/// Load status for lazy-loadable content
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "status")]
pub enum LoadStatus<T> {
    /// Not yet attempted to load
    Pending,
    /// Currently loading
    Loading,
    /// Successfully loaded
    Loaded { data: T },
    /// Load failed
    Failed { error: String },
}

impl<T> LoadStatus<T> {
    pub fn is_loaded(&self) -> bool {
        matches!(self, LoadStatus::Loaded { .. })
    }

    pub fn data(&self) -> Option<&T> {
        match self {
            LoadStatus::Loaded { data } => Some(data),
            _ => None,
        }
    }
}

/// A section within a publication
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Section {
    /// The section's address
    pub addr: NAddr,
    /// The raw event (if loaded)
    pub event: LoadStatus<Value>,
    /// Extracted title from tags
    pub title: Option<String>,
    /// Content (markdown/asciidoc)
    pub content: Option<String>,
    /// Position in parent's ordering
    pub position: usize,
    /// Alternative versions of this section (for forking/versioning)
    #[serde(default)]
    pub alternates: Vec<SectionVersion>,
}

/// An alternate version of a section (for forking/slotting)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SectionVersion {
    /// The event for this version
    pub event: Value,
    /// When this version was created
    pub created_at: u64,
    /// Author of this version
    pub author: String,
    /// Version label if present
    pub version: Option<String>,
}

/// A complete publication with its sections
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Publication {
    /// The publication's address
    pub addr: NAddr,
    /// The index event (kind 30040)
    pub index: LoadStatus<Value>,
    /// Extracted metadata
    pub title: Option<String>,
    pub summary: Option<String>,
    pub image: Option<String>,
    pub author_pubkey: String,
    pub author_name: Option<String>,
    pub version: Option<String>,
    pub created_at: u64,
    /// Ordered list of sections
    pub sections: Vec<Section>,
    /// Nested publications (kind 30040 referenced in a-tags)
    pub nested: Vec<Publication>,
    /// Whether this is a root publication or nested
    pub is_root: bool,
    /// Relays the index event (kind 30040) has been seen on. Empty means the
    /// publication was written locally and has not been published/fetched.
    pub relays: Vec<String>,
    /// Whether the index event carries a real signature. `false` = an
    /// unsigned draft (placeholder all-zero signature).
    pub signed: bool,
    /// True when the index event carries a NIP-54 fork-marker tag — an
    /// `a` tag pointing at another kind-30040 publication or an `e` tag
    /// pointing at another 30040 event, with the 4th element equal to
    /// `"fork"`. Drives the `fork` provenance pill on every surface that
    /// renders this publication.
    pub forked: bool,
    /// The index's children in `a`-tag order — the reading order NKBIP-01
    /// prescribes. `sections` and `nested` hold the two kinds apart; this
    /// interleaves them again. Empty on a stub that hasn't loaded (then
    /// [`Publication::children`] falls back to sections-then-nested).
    #[serde(default)]
    pub order: Vec<ChildSlot>,
}

/// One child of an index, by position in `sections` or `nested`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ChildSlot {
    Section(usize),
    Nested(usize),
}

/// A borrowed child of an index, in reading order.
#[derive(Debug, Clone, Copy)]
pub enum Child<'a> {
    Section(&'a Section),
    Nested(&'a Publication),
}

impl Publication {
    /// The index's children in reading order (`a`-tag order), leaves and
    /// nested indexes interleaved. Every TOC / stream / flatten walk goes
    /// through here — splitting by kind first is what put every nested
    /// index after every leaf.
    pub fn children(&self) -> Vec<Child<'_>> {
        let complete = self.order.len() == self.sections.len() + self.nested.len()
            && self.order.iter().all(|slot| match *slot {
                ChildSlot::Section(i) => i < self.sections.len(),
                ChildSlot::Nested(i) => i < self.nested.len(),
            });
        if complete {
            return self
                .order
                .iter()
                .map(|slot| match *slot {
                    ChildSlot::Section(i) => Child::Section(&self.sections[i]),
                    ChildSlot::Nested(i) => Child::Nested(&self.nested[i]),
                })
                .collect();
        }
        self.sections
            .iter()
            .map(Child::Section)
            .chain(self.nested.iter().map(Child::Nested))
            .collect()
    }

    /// Extract metadata from a publication index event
    ///
    /// Note: Publication index events (kind 30040) should not have content per NKBIP-01,
    /// but in practice many events do. We accept them and ignore the content field.
    pub fn from_event(event: &Value, is_root: bool) -> Result<Self> {

        let id = event.get("id").and_then(|v| v.as_str()).unwrap_or("");
        let pubkey = event
            .get("pubkey")
            .and_then(|v| v.as_str())
            .ok_or_else(|| EngineError::InvalidFilter("Missing pubkey".into()))?;
        let created_at = event.get("created_at").and_then(|v| v.as_u64()).unwrap_or(0);

        let tags = event.get("tags").and_then(|v| v.as_array());

        let mut d_tag = id.to_string(); // fallback to id
        let mut title = None;
        let mut summary = None;
        let mut image = None;
        let mut version = None;
        let mut section_addrs = Vec::new();
        // NIP-54 fork marker: an `a` or `e` tag whose 4th element is the
        // literal "fork". The `a` variant points at the parent 30040
        // address (kind:pubkey:d-tag), the `e` variant at its event id.
        // Both signal lineage; either presence is enough.
        let mut forked = false;

        if let Some(tags) = tags {
            for tag in tags {
                if let Some(arr) = tag.as_array() {
                    let tag_name = arr.first().and_then(|v| v.as_str());
                    let tag_value = arr.get(1).and_then(|v| v.as_str());
                    let tag_marker = arr.get(3).and_then(|v| v.as_str());

                    match tag_name {
                        Some("d") => d_tag = tag_value.unwrap_or(&d_tag).to_string(),
                        Some("title") | Some("name") => title = tag_value.map(String::from),
                        Some("summary") | Some("description") => summary = tag_value.map(String::from),
                        Some("image") | Some("thumb") => image = tag_value.map(String::from),
                        Some("version") => version = tag_value.map(String::from),
                        Some("a") => {
                            // Fork-marker `a` tag points at the parent 30040
                            // — recognised before the section-collection
                            // path so it isn't mis-parsed as a content ref.
                            if tag_marker == Some("fork") {
                                forked = true;
                            } else if let Some(addr_str) = tag_value {
                                if let Some(addr) = NAddr::from_a_tag(addr_str) {
                                    section_addrs.push(addr);
                                }
                            }
                        }
                        Some("e") => {
                            // Fork-marker `e` tag — points at the parent
                            // 30040's event id. Non-fork `e` tags on a
                            // 30040 are uncommon but we ignore them.
                            if tag_marker == Some("fork") {
                                forked = true;
                            }
                        }
                        _ => {}
                    }
                }
            }
        }

        let addr = NAddr::new(KIND_PUBLICATION_INDEX, pubkey, &d_tag);

        // Separate a-tags: 30041 → sections, 30040 → nested publication stubs
        let mut sections = Vec::new();
        let mut nested = Vec::new();
        let mut order = Vec::new();
        let mut sec_pos = 0;

        for a in section_addrs {
            // Any other addressable kind is a content leaf; 30040 is a
            // nested index; a coordinate of a regular kind is malformed.
            if is_leaf_kind(a.kind) {
                order.push(ChildSlot::Section(sections.len()));
                sections.push(Section {
                    addr: a,
                    event: LoadStatus::Pending,
                    title: None,
                    content: None,
                    position: sec_pos,
                    alternates: Vec::new(),
                });
                sec_pos += 1;
            } else if a.kind == KIND_PUBLICATION_INDEX {
                order.push(ChildSlot::Nested(nested.len()));
                nested.push(Publication {
                    addr: a.clone(),
                    index: LoadStatus::Pending,
                    title: None,
                    summary: None,
                    image: None,
                    author_pubkey: a.pubkey.clone(),
                    author_name: None,
                    version: None,
                    created_at: 0,
                    sections: Vec::new(),
                    nested: Vec::new(),
                    is_root: false,
                    // Unknown until the nested index is actually loaded.
                    relays: Vec::new(),
                    signed: true,
                    forked: false,
                    order: Vec::new(),
                });
            }
        }

        // Relay provenance + signature state, threaded through from
        // `note_to_json` (relays) and the raw event (sig).
        let relays: Vec<String> = event
            .get("relays")
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default();
        let signed = event
            .get("sig")
            .and_then(|v| v.as_str())
            .map(|s| !s.is_empty() && !s.chars().all(|c| c == '0'))
            .unwrap_or(false);

        Ok(Publication {
            addr,
            index: LoadStatus::Loaded {
                data: event.clone(),
            },
            title,
            summary,
            image,
            author_pubkey: pubkey.to_string(),
            author_name: None,
            version,
            created_at,
            sections,
            nested,
            is_root,
            relays,
            signed,
            forked,
            order,
        })
    }

    /// Get total child count (sections + nested sub-publications)
    /// Matches notedeck behavior: counts all a-tag references
    pub fn section_count(&self) -> usize {
        self.sections.len() + self.nested.len()
    }

    /// Get all loaded section contents as a flat list
    pub fn all_content(&self) -> Vec<&str> {
        let mut contents = Vec::new();
        for child in self.children() {
            match child {
                Child::Section(section) => {
                    if let Some(content) = &section.content {
                        contents.push(content.as_str());
                    }
                }
                Child::Nested(nested) => contents.extend(nested.all_content()),
            }
        }
        contents
    }
}

/// Table of contents entry for navigation
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TocEntry {
    /// The address of this entry
    pub addr: NAddr,
    /// Display title
    pub title: String,
    /// Nesting depth (0 = top level)
    pub depth: usize,
    /// Whether content is loaded
    pub loaded: bool,
    /// Whether this is a nested publication (30040) vs section (30041)
    pub is_publication: bool,
    /// Section body, when this is a resolved 30041 leaf. `None` for nested
    /// indexes and for sections whose content has not been loaded. A depth-N
    /// tree load fills this for every section inside the depth horizon, so the
    /// reader can render the whole tree without per-section round trips.
    pub content: Option<String>,
    /// The node's own declared content format (canonical `m` mimetype), if any.
    pub format: Option<String>,
    /// Children entries (for tree view)
    pub children: Vec<TocEntry>,
}

/// One section in a republish diff, matched / added / removed by `T` — the
/// title slug (`ComposeState::generate_d_tag`). Serialized camelCase to match
/// the web's `RepublishDiffSection`.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RepublishDiffSection {
    pub title: String,
    /// Title slug — the match key.
    pub t: String,
    /// Existing d-tag (matched / removed only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub d_tag: Option<String>,
    /// Matched only: the new content differs from the published version.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content_changed: Option<bool>,
}

/// Result of detecting that a same-title publication of the user's already
/// exists, so a republish can reuse identifiers (replace) instead of forking
/// with fresh d-tags. `matched` = same `T` (reuse d-tag), `added` = new only,
/// `removed` = existing only. Serialized camelCase to match the web's
/// `RepublishDiff` (drives `ComparePublishModal`).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RepublishDiff {
    pub existing_addr: NAddr,
    pub existing_title: String,
    /// Existing index d-tag to reuse so the 30040 replaces rather than forks.
    pub pub_d_tag: String,
    pub matched: Vec<RepublishDiffSection>,
    pub added: Vec<RepublishDiffSection>,
    pub removed: Vec<RepublishDiffSection>,
    /// Title-slug → existing d-tag, for reusing section identifiers.
    pub section_d_tag_by_t: std::collections::HashMap<String, String>,
}

/// One incoming section to diff against an existing publication.
#[derive(Debug, Clone)]
pub struct RepublishSectionInput {
    pub title: String,
    pub content: String,
}

/// A leaf section borrowed out of a flattened TOC tree.
struct FlatSection<'a> {
    title: &'a str,
    d_tag: &'a str,
    content: &'a str,
}

/// Flatten a TOC tree to its leaf sections (non-index entries), depth-first.
/// Recurses into every node (nested 30040 indexes carry section children) but
/// only collects the 30041 leaves — the inverse of `is_publication`.
fn flatten_toc_sections(toc: &[TocEntry]) -> Vec<FlatSection<'_>> {
    fn walk<'a>(entries: &'a [TocEntry], out: &mut Vec<FlatSection<'a>>) {
        for e in entries {
            if !e.is_publication {
                out.push(FlatSection {
                    title: &e.title,
                    d_tag: &e.addr.d_tag,
                    content: e.content.as_deref().unwrap_or(""),
                });
            }
            if !e.children.is_empty() {
                walk(&e.children, out);
            }
        }
    }
    let mut out = Vec::new();
    walk(toc, &mut out);
    out
}

/// Pure section diff: match incoming `sections` against the flattened existing
/// sections by `T` (title slug). Split out from `detect_republish_diff` so the
/// matched/added/removed logic is unit-testable without engine I/O. Mirrors the
/// web's former `detectRepublish` body exactly.
fn compute_republish_diff(
    existing_addr: NAddr,
    existing_title: String,
    existing_secs: &[FlatSection<'_>],
    sections: &[RepublishSectionInput],
) -> RepublishDiff {
    use crate::publication::compose::ComposeState;
    use std::collections::{HashMap, HashSet};

    // slug(title) → (d_tag, content) for the existing sections.
    let existing_by_t: HashMap<String, (&str, &str)> = existing_secs
        .iter()
        .map(|e| (ComposeState::generate_d_tag(e.title), (e.d_tag, e.content)))
        .collect();

    let new_ts: HashSet<String> = sections
        .iter()
        .map(|s| ComposeState::generate_d_tag(&s.title))
        .collect();

    let mut matched = Vec::new();
    let mut added = Vec::new();
    let mut section_d_tag_by_t: HashMap<String, String> = HashMap::new();

    for s in sections {
        let t = ComposeState::generate_d_tag(&s.title);
        if let Some((d_tag, content)) = existing_by_t.get(t.as_str()) {
            matched.push(RepublishDiffSection {
                title: s.title.clone(),
                t: t.clone(),
                d_tag: Some((*d_tag).to_string()),
                content_changed: Some(content.trim() != s.content.trim()),
            });
            section_d_tag_by_t.insert(t, (*d_tag).to_string());
        } else {
            added.push(RepublishDiffSection {
                title: s.title.clone(),
                t,
                d_tag: None,
                content_changed: None,
            });
        }
    }

    let removed = existing_secs
        .iter()
        .filter_map(|e| {
            let t = ComposeState::generate_d_tag(e.title);
            (!new_ts.contains(&t)).then(|| RepublishDiffSection {
                title: if e.title.is_empty() {
                    "[untitled]".to_string()
                } else {
                    e.title.to_string()
                },
                t,
                d_tag: Some(e.d_tag.to_string()),
                content_changed: None,
            })
        })
        .collect();

    let pub_d_tag = existing_addr.d_tag.clone();
    RepublishDiff {
        existing_addr,
        existing_title,
        pub_d_tag,
        matched,
        added,
        removed,
        section_d_tag_by_t,
    }
}

/// CPU-heavy publication dedup/filter/sort — runs in spawn_blocking
/// Which timeline a feed listing is scoped to.
///
/// The feed is not one composite stream but one timeline per relay the
/// local store has provenance from (plus the unpublished `local` one).
/// Parsed once per request from the `relay` query parameter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RelayTimeline {
    /// No scoping — every root regardless of provenance.
    All,
    /// Roots with no relay provenance (`relay=local`).
    Local,
    /// Roots seen on this relay (normalized URL).
    Relay(String),
}

impl RelayTimeline {
    /// `None` / blank → `All`; the literal `local` → `Local`; anything else
    /// is a relay URL, normalized (bare host → `wss://`, case-folded, default
    /// port and trailing slash dropped) so it compares equal to provenance.
    pub fn parse(relay: Option<&str>) -> Self {
        match relay.map(str::trim) {
            None | Some("") => Self::All,
            Some("local") => Self::Local,
            Some(url) => Self::Relay(crate::relay_url::normalize_relay_url(url)),
        }
    }

    /// Does a publication with this provenance belong on the timeline?
    pub fn admits(&self, relays: &[String]) -> bool {
        match self {
            Self::All => true,
            Self::Local => relays.is_empty(),
            Self::Relay(url) => relays
                .iter()
                .any(|r| crate::relay_url::normalize_relay_url(r) == *url),
        }
    }
}

fn process_root_publications(
    events: Vec<serde_json::Value>,
    ignore_list: crate::engine::IgnoreList,
    limit: usize,
    timeline: &RelayTimeline,
    skip_authors: &std::collections::HashSet<String>,
    contained: &std::collections::HashSet<String>,
) -> Vec<Publication> {
    use std::collections::{HashMap, HashSet};

    // Build set of all addresses an index references as children: a nested
    // index, or a feed-kind document (an article / wiki page) that is a
    // chapter of a listed publication — the publication is the root.
    // Seeded with documents the caller found inside a local index outside
    // this window (a section whose publication isn't in the page).
    let mut child_addrs: HashSet<String> = contained.clone();
    for event in &events {
        if event.get("kind").and_then(|k| k.as_u64()) != Some(KIND_PUBLICATION_INDEX) {
            continue;
        }
        if let Some(tags) = event.get("tags").and_then(|v| v.as_array()) {
            for tag in tags {
                if let Some(arr) = tag.as_array() {
                    if arr.first().and_then(|v| v.as_str()) == Some("a") {
                        if let Some(addr_str) = arr.get(1).and_then(|v| v.as_str()) {
                            if let Some(addr) = NAddr::from_a_tag(addr_str) {
                                if addr.kind == KIND_PUBLICATION_INDEX
                                    || crate::feed_kinds::feed_kind(addr.kind as u16).is_some()
                                {
                                    child_addrs.insert(addr.to_a_tag());
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    let mut by_addr: HashMap<String, Publication> = HashMap::new();
    let mut skipped_child = 0usize;
    let mut skipped_empty = 0usize;
    let mut skipped_dupe = 0usize;
    let mut skipped_err = 0usize;
    let mut skipped_ignored = 0usize;
    let mut skipped_unprofiled = 0usize;

    for event in events {
        let event_id = event.get("id").and_then(|v| v.as_str()).unwrap_or("");
        let pubkey = event.get("pubkey").and_then(|v| v.as_str()).unwrap_or("");
        let kind = event.get("kind").and_then(|v| v.as_u64()).unwrap_or(KIND_PUBLICATION_INDEX);
        if ignore_list.is_ignored(event_id, pubkey) {
            skipped_ignored += 1;
            continue;
        }
        if skip_authors.contains(pubkey) {
            skipped_unprofiled += 1;
            continue;
        }
        let d_tag = event.get("tags").and_then(|t| t.as_array()).and_then(|tags| {
            tags.iter().find_map(|tag| {
                let arr = tag.as_array()?;
                if arr.first()?.as_str()? == "d" { arr.get(1)?.as_str() } else { None }
            })
        }).unwrap_or("");
        let a_tag = format!("{}:{}:{}", kind, pubkey, d_tag);
        if ignore_list.is_coordinate_ignored(&a_tag) {
            skipped_ignored += 1;
            continue;
        }
        let has_sections = crate::feed_kinds::feed_kind(kind as u16).map(|k| k.has_sections).unwrap_or(true);

        match Publication::from_event(&event, true) {
            Ok(mut pub_) => {
                if !has_sections {
                    // A single document (article / wiki / spec): its own
                    // kind, no children — `a` tags on it are citations.
                    pub_.addr.kind = kind;
                    pub_.sections.clear();
                    pub_.nested.clear();
                    pub_.order.clear();
                }
                let own_addr = pub_.addr.to_a_tag();
                if child_addrs.contains(&own_addr) {
                    skipped_child += 1;
                    continue;
                }
                if has_sections && pub_.sections.is_empty() && pub_.nested.is_empty() {
                    skipped_empty += 1;
                    continue;
                }
                match by_addr.get(&own_addr) {
                    Some(existing) if pub_.created_at <= existing.created_at => {
                        skipped_dupe += 1;
                    }
                    _ => {
                        by_addr.insert(own_addr, pub_);
                    }
                }
            }
            Err(e) => {
                skipped_err += 1;
                tracing::debug!("Skipping invalid publication: {}", e);
            }
        }
    }

    tracing::info!(
        "list_root_publications: {} unique roots (skipped: {} child, {} empty, {} dupe, {} err, {} ignored, {} without a profile)",
        by_addr.len(), skipped_child, skipped_empty, skipped_dupe, skipped_err, skipped_ignored, skipped_unprofiled
    );

    // Timeline scoping happens after dedup so the version the feed shows
    // (the newest) is the one whose provenance decides, and before the
    // truncation so a sparse relay still fills its page — the caller's
    // continuation loop keeps paging the local store until it does.
    let mut roots: Vec<Publication> = by_addr
        .into_values()
        .filter(|p| timeline.admits(&p.relays))
        .collect();
    roots.sort_by(|a, b| b.created_at.cmp(&a.created_at).then_with(|| a.addr.d_tag.cmp(&b.addr.d_tag)));
    roots.truncate(limit);
    roots
}

/// Build the child-coordinate → containing-publications map from a set of
/// candidate kind-30040 events (those carrying an `a` tag for one of `wanted`).
///
/// Pure so it can be tested without an `Engine`/nostrdb; [`PublicationEngine::
/// containing_publications`] is just this over a local `#a` query. Parents are
/// deduped across the replaceable versions nostrdb keeps, and a publication is
/// never reported as containing itself.
fn map_containing_parents(
    events: &[serde_json::Value],
    wanted: &std::collections::HashSet<String>,
) -> std::collections::HashMap<String, Vec<NAddr>> {
    use std::collections::{HashMap, HashSet};

    let mut map: HashMap<String, Vec<NAddr>> = HashMap::new();
    let mut seen: HashMap<String, HashSet<String>> = HashMap::new();
    for event in events {
        let pubkey = event.get("pubkey").and_then(|v| v.as_str()).unwrap_or("");
        let tags = match event.get("tags").and_then(|v| v.as_array()) {
            Some(t) => t,
            None => continue,
        };
        let d_tag = tags
            .iter()
            .find_map(|tag| {
                let arr = tag.as_array()?;
                if arr.first()?.as_str()? == "d" {
                    arr.get(1)?.as_str()
                } else {
                    None
                }
            })
            .unwrap_or("");
        let parent = NAddr::new(KIND_PUBLICATION_INDEX, pubkey, d_tag);
        let parent_key = parent.to_a_tag();
        for tag in tags {
            let arr = match tag.as_array() {
                Some(a) => a,
                None => continue,
            };
            if arr.first().and_then(|v| v.as_str()) != Some("a") {
                continue;
            }
            let val = match arr.get(1).and_then(|v| v.as_str()) {
                Some(v) => v,
                None => continue,
            };
            // Only the coordinates we asked about, and never self-containment.
            if !wanted.contains(val) || val == parent_key {
                continue;
            }
            if seen.entry(val.to_string()).or_default().insert(parent_key.clone()) {
                map.entry(val.to_string()).or_default().push(parent.clone());
            }
        }
    }
    map
}

/// A child reference inside a streamed [`PubLoadEvent::Index`] — enough for the
/// client to allocate a tree slot and decide whether the child counts toward
/// the load total `N`.
#[derive(Debug, Clone, Serialize)]
pub struct PubChildRef {
    pub addr: NAddr,
    /// True for a nested 30040 index, false for a content leaf.
    pub is_index: bool,
    /// True if this child's own event(s) will be streamed (within the depth
    /// horizon and not a cycle). `false` = a frontier stub: rendered and
    /// refocus-able, but it emits no events and does not count toward `N`.
    pub in_horizon: bool,
}

/// Serde default for the `signed` field on stream events. Referenced via
/// `#[serde(default = ...)]` attributes; the compiler can't see those uses
/// statically because we never deserialize PubLoadEvent in the engine
/// (only the web client does). Kept anyway so the schema round-trips
/// cleanly if a tool ever decodes the stream.
#[allow(dead_code)]
fn default_true() -> bool {
    true
}

/// One progress event in a streaming publication load (see
/// [`PublicationEngine::stream_publication_tree`]). Serialized to SSE as a
/// `{"type": ...}`-tagged JSON object.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PubLoadEvent {
    /// A 30040 index resolved. Always arrives before its children's events,
    /// so the client can allocate child slots immediately.
    Index {
        addr: NAddr,
        depth: usize,
        title: Option<String>,
        /// The index event's `summary`/`description` tag — the reader shows
        /// the root's summary in its collapsible summary drawer.
        #[serde(default)]
        summary: Option<String>,
        /// The index event's cover (`image`, else `thumb`) — the reader's
        /// title card shows the root's.
        #[serde(default)]
        image: Option<String>,
        is_root: bool,
        children: Vec<PubChildRef>,
        /// Relays this index event has been seen on. Empty = local-only.
        /// Powers the reader's draft / relay-label provenance pill.
        #[serde(default)]
        relays: Vec<String>,
        /// False = unsigned draft (placeholder all-zero signature).
        #[serde(default = "default_true")]
        signed: bool,
        /// True when the index event carries a NIP-54 fork-marker tag —
        /// powers the `fork` provenance pill.
        #[serde(default)]
        forked: bool,
        /// The node's own content format: its canonical `m` mimetype (legacy
        /// `format` tag accepted), `None` when it declares nothing.
        format: Option<String>,
        /// Format the reader should use: own, else inherited from the nearest
        /// enclosing 30040 that declares a `text/*` `m` tag, else `None`.
        /// Tag-only — never sniffed from content.
        effective_format: Option<String>,
        /// `"own"` | `"inherited"` | `"none"`.
        format_source: &'static str,
        /// The index whose declaration was inherited (when `inherited`).
        format_from: Option<NAddr>,
    },
    /// A content leaf (30041 or another `ZETTEL_KINDS` kind) resolved.
    Leaf {
        addr: NAddr,
        depth: usize,
        title: Option<String>,
        content: Option<String>,
        /// Same provenance fields as Index — surfaced on the reader outline
        /// row + the paginated/continuous section title.
        #[serde(default)]
        relays: Vec<String>,
        #[serde(default = "default_true")]
        signed: bool,
        /// The leaf's outward web links: every `r` tag holding an http(s)
        /// URL, in tag order, deduplicated. Derived here so the reader
        /// renders a link row without reading tags.
        #[serde(default)]
        links: Vec<String>,
        /// The node's own content format: its canonical `m` mimetype (legacy
        /// `format` tag accepted), `None` when it declares nothing.
        format: Option<String>,
        /// Format the reader should use: own, else inherited from the nearest
        /// enclosing 30040 that declares a `text/*` `m` tag, else `None`.
        /// Tag-only — never sniffed from content.
        effective_format: Option<String>,
        /// `"own"` | `"inherited"` | `"none"`.
        format_source: &'static str,
        /// The index whose declaration was inherited (when `inherited`).
        format_from: Option<NAddr>,
        /// Explicit AsciiDoc anchors in `content` (`[#id]`, `[id=…]`,
        /// `anchor:id[]`) with byte offsets, so the reader can follow a
        /// `<<id>>` into another section. Empty unless the effective
        /// format is AsciiDoc.
        #[serde(default)]
        anchors: Vec<crate::epub_import::anchors::Anchor>,
        /// The event shown — the only way to reach a leaf listed by an `e`
        /// tag, whose `addr` is a slot, not a coordinate
        /// ([`crate::contents::slot_addr`]).
        event_id: Option<String>,
        /// Set when the leaf is not prose: a video, picture, poll, or a kind
        /// tendrl has no renderer for. `content` is then `None`.
        card: Option<crate::contents::EventCard>,
    },
    /// A node (index or leaf) failed to resolve. Counted toward `N` so the
    /// client's `i/N` still terminates cleanly.
    Error {
        addr: NAddr,
        depth: usize,
        message: String,
    },
    /// Terminal event — the in-horizon walk finished. `total` is the
    /// authoritative in-horizon node count (a checksum for the client's `N`).
    Done { total: usize },
}

/// Emit one stream event and bump the in-horizon counter. Returns `false` when
/// the receiver has been dropped (the client disconnected) — callers then
/// return, which unwinds the recursive load.
async fn emit_pub_event(
    tx: &tokio::sync::mpsc::Sender<PubLoadEvent>,
    counter: &std::sync::atomic::AtomicUsize,
    ev: PubLoadEvent,
) -> bool {
    counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    tx.send(ev).await.is_ok()
}

/// Publication engine extension for the main Engine
/// What the feed lists (`PublicationEngine::list_feed`).
#[derive(Debug, Clone)]
pub struct FeedListOptions {
    pub kinds: Vec<u16>,
    pub require_profile: bool,
}

/// A feed page plus the authors seen with no local kind 0.
#[derive(Debug, Clone)]
pub struct FeedListing {
    pub roots: Vec<Publication>,
    pub unprofiled: Vec<String>,
}

pub struct PublicationEngine<'a> {
    engine: &'a Engine,
}

impl<'a> PublicationEngine<'a> {
    pub fn new(engine: &'a Engine) -> Self {
        Self { engine }
    }

    /// Load a publication by its address
    pub async fn load_publication(
        &self,
        addr: &NAddr,
        policy: FetchPolicy,
    ) -> Result<Publication> {
        let event = self
            .engine
            .get_addressable(addr.kind, &addr.pubkey, &addr.d_tag, policy)
            .await?
            .ok_or_else(|| EngineError::Database("Publication not found".into()))?;

        Publication::from_event(&event, true)
    }

    /// Load all sections for a publication.
    ///
    /// Three phases instead of one serial per-section `get_addressable` loop
    /// (which under LocalFirst turned every *missing* section into its own
    /// full relay fanout — a 30-miss tree × 2 relays was 60 serial
    /// handshakes inside one handler):
    ///
    /// 1. Bounded-concurrent LOCAL pass over every unloaded section.
    /// 2. One batched relay pass for the misses — per-author 50-d-tag
    ///    chunked filters, one REQ per relay, relays concurrent, early exit
    ///    once a local re-check is satisfied. (`FetchAlways` sends every
    ///    section through this pass and drains all relays.)
    /// 3. Local re-read of the fetched set (latest-wins via
    ///    `get_addressable`); leftovers become `Failed` exactly as before.
    pub async fn load_sections(
        &self,
        pub_: &mut Publication,
        policy: FetchPolicy,
    ) -> Result<usize> {
        let targets: Vec<(usize, NAddr)> = pub_
            .sections
            .iter()
            .enumerate()
            .filter(|(_, s)| !s.event.is_loaded())
            .map(|(i, s)| (i, s.addr.clone()))
            .collect();
        if targets.is_empty() {
            return Ok(0);
        }
        for (i, _) in &targets {
            pub_.sections[*i].event = LoadStatus::Loading;
        }
        let fetch_always = matches!(policy, FetchPolicy::FetchAlways);

        // Phase 1: local pass.
        let addrs: Vec<NAddr> = targets.iter().map(|(_, a)| a.clone()).collect();
        let local = self.load_addrs_local(&addrs).await;

        let mut loaded = 0usize;
        let mut pending: Vec<(usize, NAddr)> = Vec::new();
        for ((i, addr), event) in targets.into_iter().zip(local) {
            match event {
                // FetchAlways refetches even locally-present sections.
                Some(event) if !fetch_always => {
                    fill_section(&mut pub_.sections[i], event);
                    loaded += 1;
                }
                _ => pending.push((i, addr)),
            }
        }
        if pending.is_empty() {
            return Ok(loaded);
        }

        // Phase 2: batched relay pass (skipped for LocalOnly; offline mode
        // gates inside the tracked fetch exactly as the old per-section
        // path's policy downgrade did).
        if !matches!(policy, FetchPolicy::LocalOnly) {
            let pending_addrs: Vec<NAddr> = pending.iter().map(|(_, a)| a.clone()).collect();
            let trigger = if fetch_always {
                crate::network::FetchTrigger::FetchAlways
            } else {
                crate::network::FetchTrigger::LocalFirst
            };
            self.fetch_addrs_batched(&pending_addrs, trigger, !fetch_always)
                .await;
        }

        // Phase 3: local re-read — fetched events were ingested inline.
        let pending_addrs: Vec<NAddr> = pending.iter().map(|(_, a)| a.clone()).collect();
        let reread = self.load_addrs_local(&pending_addrs).await;
        for ((i, _), event) in pending.into_iter().zip(reread) {
            match event {
                Some(event) => {
                    fill_section(&mut pub_.sections[i], event);
                    loaded += 1;
                }
                None => {
                    pub_.sections[i].event = LoadStatus::Failed {
                        error: "Section not found".into(),
                    };
                }
            }
        }

        Ok(loaded)
    }

    /// Bounded-concurrent LOCAL load of `addrs` — one `Option<Value>` per
    /// input address, positionally aligned. Latest-wins per addressable
    /// (`get_addressable` semantics).
    async fn load_addrs_local(&self, addrs: &[NAddr]) -> Vec<Option<Value>> {
        use futures::stream::StreamExt;
        if addrs.is_empty() {
            return Vec::new();
        }
        let results: Vec<(usize, Option<Value>)> =
            futures::stream::iter(addrs.iter().cloned().enumerate())
                .map(|(i, addr)| async move {
                    let ev = self
                        .engine
                        .get_addressable(
                            addr.kind,
                            &addr.pubkey,
                            &addr.d_tag,
                            FetchPolicy::LocalOnly,
                        )
                        .await
                        .ok()
                        .flatten();
                    (i, ev)
                })
                .buffer_unordered(MAX_CONCURRENT_SECTION_LOADS)
                .collect()
                .await;
        let mut out: Vec<Option<Value>> = vec![None; addrs.len()];
        for (i, ev) in results {
            out[i] = ev;
        }
        out
    }

    /// One batched relay pass for missing addressables: per-(author, kind)
    /// 50-d-tag chunked filters, the whole set as ONE REQ per relay, relays
    /// bounded-concurrent. With `early_exit`, results are drained as relays
    /// complete and the remaining in-flight fetches are dropped (their
    /// guards clean up) once a local re-check finds every address present.
    /// Fetched events ingest into nostrdb inline; the caller re-reads
    /// locally afterwards.
    async fn fetch_addrs_batched(
        &self,
        addrs: &[NAddr],
        trigger: crate::network::FetchTrigger,
        early_exit: bool,
    ) {
        use futures::stream::StreamExt;
        let filters = addr_filters(addrs);
        if filters.is_empty() {
            return;
        }
        let read_relays = self.engine.relays();
        // Addressable coordinates carry their kind, so `addr_filters`
        // yields single-kind filters: every filter goes to the read
        // relays, and each also goes to the search relays serving its
        // kind.
        let plan = self.engine.plan_resolve_fetch(&filters, &read_relays);
        if plan.is_empty() {
            return;
        }
        let mut stream = futures::stream::iter(plan.clone())
            .map(|(relay_url, relay_filters)| {
                let trigger = trigger.clone();
                async move {
                    self.engine
                        .tracked_fetch_with_options(&relay_url, &relay_filters, trigger, false)
                        .await
                }
            })
            .buffer_unordered(MAX_CONCURRENT_SECTION_LOADS);
        while let Some(result) = stream.next().await {
            let fetched_any = matches!(&result, Ok(events) if !events.is_empty());
            if early_exit && fetched_any && self.missing_addrs_local(addrs).await.is_empty() {
                break;
            }
        }
    }

    /// One REQ per planned relay for arbitrary filters, no early exit.
    async fn fetch_filters_batched(&self, filters: &[Value], trigger: crate::network::FetchTrigger) {
        use futures::stream::StreamExt;
        let plan = self.engine.plan_resolve_fetch(filters, &self.engine.relays());
        futures::stream::iter(plan)
            .map(|(relay_url, relay_filters)| {
                let trigger = trigger.clone();
                async move {
                    let _ = self
                        .engine
                        .tracked_fetch_with_options(&relay_url, &relay_filters, trigger, false)
                        .await;
                }
            })
            .buffer_unordered(MAX_CONCURRENT_SECTION_LOADS)
            .collect::<Vec<()>>()
            .await;
    }

    /// Which of `addrs` are still absent locally — one batched LocalOnly
    /// query over the same chunked filters, not a point query per address.
    async fn missing_addrs_local(&self, addrs: &[NAddr]) -> Vec<NAddr> {
        let filters = addr_filters(addrs);
        let found = self
            .engine
            .get_events(filters, FetchPolicy::LocalOnly, None)
            .await
            .map(|r| r.events)
            .unwrap_or_default();
        let have: std::collections::HashSet<(u64, String, String)> = found
            .iter()
            .filter_map(|e| {
                Some((
                    e.get("kind")?.as_u64()?,
                    e.get("pubkey")?.as_str()?.to_string(),
                    crate::engine::event_d_tag(e)?.to_string(),
                ))
            })
            .collect();
        addrs
            .iter()
            .filter(|a| !have.contains(&(a.kind, a.pubkey.clone(), a.d_tag.clone())))
            .cloned()
            .collect()
    }

    /// Load a single section by index
    pub async fn load_section(
        &self,
        pub_: &mut Publication,
        index: usize,
        policy: FetchPolicy,
    ) -> Result<bool> {
        let section = pub_
            .sections
            .get_mut(index)
            .ok_or_else(|| EngineError::InvalidFilter("Section index out of bounds".into()))?;

        if section.event.is_loaded() {
            return Ok(false);
        }

        section.event = LoadStatus::Loading;

        match self
            .engine
            .get_addressable(
                section.addr.kind,
                &section.addr.pubkey,
                &section.addr.d_tag,
                policy,
            )
            .await
        {
            Ok(Some(event)) => {
                fill_section(section, event);
                Ok(true)
            }
            Ok(None) => {
                section.event = LoadStatus::Failed {
                    error: "Section not found".into(),
                };
                Ok(false)
            }
            Err(e) => {
                section.event = LoadStatus::Failed {
                    error: e.to_string(),
                };
                Err(e)
            }
        }
    }

    /// Recursively load a publication and its nested sub-publications to a
    /// bounded depth.
    ///
    /// `max_depth` counts levels of *30040 nesting*: `0` loads this index and its
    /// own 30041 sections only (nested 30040s are left as `Pending` stubs); `1`
    /// additionally recurses one level into each nested index; and so on.
    /// Sections (30041) are leaves and never consume a level.
    ///
    /// Below `max_depth`, nested indexes remain `Pending` stubs — the caller can
    /// expand them later (lazily, or with another `load_publication_tree` call).
    ///
    /// Cycle-safe: a 30040 that references an ancestor (or itself) is not
    /// recursed into; its stub is left `Pending`. Sibling nested indexes at one
    /// level are fetched concurrently, bounded by `MAX_CONCURRENT_INDEX_FETCHES`.
    pub async fn load_publication_tree(
        &self,
        addr: &NAddr,
        max_depth: usize,
        policy: FetchPolicy,
    ) -> Result<Publication> {
        self.load_tree_inner(
            addr.clone(),
            max_depth,
            true,
            policy,
            std::collections::HashSet::new(),
        )
        .await
    }

    /// Fetch everything a publication lists that is not local — whatever its
    /// kind, however deep — under ONE operation, so Confirm mode asks once.
    ///
    /// An index only says what it lists once it is here, so this runs in
    /// rounds: walk the local tree, fetch what is missing, walk again, until
    /// nothing new turns up. The confirm modal shows the first round's
    /// filters; later rounds ask the same approved relays.
    ///
    /// Relays: read relays (+ search relays by kind) ∪ the publication's own
    /// provenance. Returns `(requested, fetched)`.
    pub async fn backfill_publication_sections(
        &self,
        addr: &NAddr,
        max_depth: usize,
    ) -> Result<(usize, usize)> {
        use serde_json::json;
        use std::collections::HashSet;

        let contents = crate::contents::ContentsEngine::new(self.engine);
        // The root itself may be what is missing (a coordinate opened from a
        // link): get it first, as before, through the ordinary loader.
        let root = self
            .engine
            .get_addressable(addr.kind, &addr.pubkey, &addr.d_tag, FetchPolicy::LocalOnly)
            .await?
            .ok_or_else(|| {
                EngineError::Database(format!("Publication index not found: {}", addr.to_a_tag()))
            })?;
        let mut nodes = contents.walk(&root, max_depth + 1).await;
        let total_needed = nodes.iter().filter(|n| n.event.is_none()).count();
        let mut filters = crate::contents::missing_filters(&nodes);

        // Every distinct author in the tree, so names don't render blank.
        // Only profiles still missing locally are fetched.
        let mut tree_authors: HashSet<String> = HashSet::from([addr.pubkey.clone()]);
        for n in &nodes {
            match &n.child {
                crate::contents::ChildRef::Addr(a) => tree_authors.insert(a.pubkey.clone()),
                crate::contents::ChildRef::Event { pubkey, .. } if !pubkey.is_empty() => {
                    tree_authors.insert(pubkey.clone())
                }
                _ => false,
            };
        }
        let tree_authors: Vec<String> = tree_authors.into_iter().collect();
        let missing_profiles: Vec<String> =
            crate::query::profiles_missing(self.engine.ndb(), &tree_authors);

        if total_needed == 0 && missing_profiles.is_empty() {
            return Ok((0, 0));
        }

        // Piggyback the kind-0 profiles into the same REQ so they ride one
        // confirm intent.
        if !missing_profiles.is_empty() {
            filters.push(json!({
                "kinds": [0],
                "authors": missing_profiles.clone(),
                "limit": missing_profiles.len(),
            }));
        }

        // 4. Open the operation with a structured summary so the
        //    confirm modal shows the DSL + filter list + composition.
        //    Every filter goes to the read relays; each also goes to the
        //    search relays serving its kind.
        let read_relays = crate::engine::union_relays(
            self.engine.relays(),
            &self.engine.provenance_for(&addr.to_a_tag()),
        );
        let plan = self.engine.plan_resolve_fetch(&filters, &read_relays);
        let relays: Vec<String> = plan.iter().map(|(r, _)| r.clone()).collect();
        let summary = crate::network::RequestSummary {
            filters: filters
                .iter()
                .map(crate::network::nip_filter_from_json)
                .collect(),
            composition: crate::network::CompositionShape {
                phases: vec![crate::network::PhaseStage {
                    label: "primary".into(),
                    members: vec![(crate::network::Phase::Read, relays.clone())],
                    start_delay_ms: 0,
                }],
            },
            dsl: String::new(),
        };
        let mut summary = summary;
        summary.dsl = summary.to_dsl();
        let label = {
            let d = addr.d_tag.chars().take(24).collect::<String>();
            let p = missing_profiles.len();
            let s = total_needed;
            let plural = |n: usize| if n == 1 { "" } else { "s" };
            match (s, p) {
                (0, p) => format!("Backfill {} profile{} for {}", p, plural(p), d),
                (s, 0) => format!("Backfill {} section{} for {}", s, plural(s), d),
                (s, p) => format!(
                    "Backfill {} section{} + {} profile{} for {}",
                    s,
                    plural(s),
                    p,
                    plural(p),
                    d
                ),
            }
        };

        let op = match self
            .engine
            .begin_fetch_operation_with_summary(
                crate::network::FetchPattern::Publication,
                label,
                vec!["then whatever the indexes found list in turn, from the same relays".into()],
                relays.clone(),
                Some(summary),
            )
            .await
        {
            Ok(o) => o,
            Err(_) => return Ok((total_needed, 0)),
        };
        let chosen = op.relays().to_vec();

        // 5. Fan out across the approved relays, bounded-concurrent, with
        //    the WHOLE filter set in one REQ per relay (NIP-01 ORs filters
        //    within a subscription) — the old shape was relays × filters
        //    serial WebSockets, and reported per-(relay, filter) statuses
        //    that overwrote each other anyway. Each relay ingests into
        //    nostrdb as it streams; we just count totals for the response.
        use futures::stream::StreamExt;
        let op_ref = &op;
        let first_plan = &relays;
        let mut plan = plan;
        let mut requested = total_needed;
        let mut total_fetched = 0usize;
        // What each round asked for; a node asked once and not served is not
        // asked again.
        let mut asked: HashSet<crate::contents::ChildRef> = HashSet::new();
        for _ in 0..=max_depth {
            asked.extend(nodes.iter().filter(|n| n.event.is_none()).map(|n| n.child.clone()));
            let filters_ref = &filters;
            let plan_ref = &plan;
            let got: Vec<String> = futures::stream::iter(chosen.iter().cloned())
            .map(|relay_url| async move {
                // Each relay gets the filters planned for it. A relay the
                // user *added* in the confirm modal isn't in the plan —
                // they asked for it explicitly, so it gets everything. One
                // planned in round one but not now serves none of these kinds.
                let for_relay = match plan_ref.iter().find(|(r, _)| r == &relay_url) {
                    Some((_, fs)) => fs.as_slice(),
                    None if first_plan.contains(&relay_url) => return Vec::new(),
                    None => filters_ref.as_slice(),
                };
                op_ref.relay_status(
                    relay_url.clone(),
                    crate::network::Phase::Read,
                    crate::network::RelayStatusValue::Connecting,
                );
                match self
                    .engine
                    .tracked_fetch_with_options(
                        &relay_url,
                        for_relay,
                        crate::network::FetchTrigger::UserAction,
                        true,
                    )
                    .await
                {
                    Ok(events) => {
                        op_ref.relay_status(
                            relay_url.clone(),
                            crate::network::Phase::Read,
                            crate::network::RelayStatusValue::Eose {
                                event_count: events.len(),
                            },
                        );
                        events
                            .iter()
                            .filter_map(|e| e.get("id")?.as_str().map(str::to_string))
                            .collect()
                    }
                    Err(e) => {
                        op_ref.relay_status(
                            relay_url,
                            crate::network::Phase::Read,
                            crate::network::RelayStatusValue::Error { msg: e.to_string() },
                        );
                        Vec::new()
                    }
                }
            })
            .buffer_unordered(8)
            .collect::<Vec<Vec<String>>>()
            .await
            .concat();
            total_fetched += got.len();
            if got.is_empty() {
                break;
            }
            contents.settle(got).await;
            nodes = contents.walk(&root, max_depth + 1).await;
            nodes.retain(|n| n.event.is_none() && !asked.contains(&n.child));
            if nodes.is_empty() {
                break;
            }
            requested += nodes.len();
            filters = crate::contents::missing_filters(&nodes);
            plan = self.engine.plan_resolve_fetch(&filters, &read_relays);
        }
        op.complete(total_fetched);

        Ok((requested, total_fetched))
    }

    /// Recursive worker for [`load_publication_tree`]. Returns a boxed future so
    /// the async recursion has a concrete (non-infinite) type.
    fn load_tree_inner<'s>(
        &'s self,
        addr: NAddr,
        max_depth: usize,
        is_root: bool,
        policy: FetchPolicy,
        ancestors: std::collections::HashSet<NAddr>,
    ) -> futures::future::BoxFuture<'s, Result<Publication>> {
        /// Max nested indexes fetched concurrently at a single tree level.
        const MAX_CONCURRENT_INDEX_FETCHES: usize = 8;

        Box::pin(async move {
            // 1. Fetch and parse this index event.
            let event = self
                .engine
                .get_addressable(addr.kind, &addr.pubkey, &addr.d_tag, policy)
                .await?
                .ok_or_else(|| {
                    EngineError::Database(format!(
                        "Publication index not found: {}",
                        addr.to_a_tag()
                    ))
                })?;
            let mut pub_ = Publication::from_event(&event, is_root)?;

            // 2. Resolve this level's 30041 leaf sections (full load).
            if let Err(e) = self.load_sections(&mut pub_, policy).await {
                tracing::warn!(
                    "load_publication_tree: section load failed for {}: {}",
                    addr.to_a_tag(),
                    e
                );
            }

            // 3. Recurse into nested 30040 indexes, depth-bounded and cycle-guarded.
            if max_depth > 0 && !pub_.nested.is_empty() {
                // This node joins the ancestor set seen by its children.
                let mut child_ancestors = ancestors;
                child_ancestors.insert(addr.clone());

                // Children to recurse into, skipping any that point back up the path.
                let to_load: Vec<(usize, NAddr)> = pub_
                    .nested
                    .iter()
                    .enumerate()
                    .filter(|(_, stub)| !child_ancestors.contains(&stub.addr))
                    .map(|(i, stub)| (i, stub.addr.clone()))
                    .collect();

                // Fetch sibling sub-publications concurrently, bounded.
                use futures::stream::StreamExt;
                let results: Vec<(usize, Result<Publication>)> = futures::stream::iter(to_load)
                    .map(|(i, child_addr)| {
                        let ancestors = child_ancestors.clone();
                        async move {
                            (
                                i,
                                self.load_tree_inner(
                                    child_addr,
                                    max_depth - 1,
                                    false,
                                    policy,
                                    ancestors,
                                )
                                .await,
                            )
                        }
                    })
                    .buffer_unordered(MAX_CONCURRENT_INDEX_FETCHES)
                    .collect()
                    .await;

                // Attach results, replacing stubs in place (preserves a-tag order).
                for (i, result) in results {
                    match result {
                        Ok(child) => pub_.nested[i] = child,
                        Err(e) => {
                            tracing::warn!(
                                "load_publication_tree: nested index {} failed: {}",
                                pub_.nested[i].addr.to_a_tag(),
                                e
                            );
                            pub_.nested[i].index = LoadStatus::Failed {
                                error: e.to_string(),
                            };
                        }
                    }
                }
            }

            // 4. Title backfill for nested indexes left unresolved (depth
            //    horizon, cycle skip, or a failed recurse). Look the index
            //    event up in the local store only — if it's there, surface
            //    its real title; if it isn't, leave `title` empty so the TOC
            //    falls back to the d-tag as a preview. No relay traffic here:
            //    this is a cheap display nicety, not a fetch.
            for stub in pub_.nested.iter_mut() {
                if stub.index.is_loaded() {
                    continue;
                }
                if let Ok(Some(ev)) = self
                    .engine
                    .get_addressable(
                        stub.addr.kind,
                        &stub.addr.pubkey,
                        &stub.addr.d_tag,
                        FetchPolicy::LocalOnly,
                    )
                    .await
                {
                    stub.title = Publication::from_event(&ev, false).ok().and_then(|p| p.title);
                }
            }

            Ok(pub_)
        })
    }

    /// Stream a publication tree: run the same depth-bounded, cycle-guarded
    /// recursive load as [`load_publication_tree`], but emit a [`PubLoadEvent`]
    /// for every node as it resolves rather than returning the assembled tree.
    /// An SSE handler forwards the events to the client, which builds the tree
    /// incrementally and shows a per-event `i/N` counter.
    ///
    /// Cancellation is implicit: when `tx`'s receiver is dropped (the client
    /// disconnected) every `send` fails and each recursive task returns. Sends
    /// a terminal [`PubLoadEvent::Done`] and returns the in-horizon node count.
    pub async fn stream_publication_tree(
        &self,
        addr: &NAddr,
        max_depth: usize,
        policy: FetchPolicy,
        tx: tokio::sync::mpsc::Sender<PubLoadEvent>,
    ) -> usize {
        let counter = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        // Accumulates every distinct author seen while walking the tree
        // (index + section authors), so once the tree is streamed we can
        // resolve their kind-0 profiles in one batched follow-up.
        let authors = std::sync::Arc::new(std::sync::Mutex::new(
            std::collections::HashSet::<String>::new(),
        ));
        self.stream_tree_inner(
            addr.clone(),
            0,
            max_depth,
            true,
            policy,
            std::collections::HashSet::new(),
            None,
            tx.clone(),
            counter.clone(),
            authors.clone(),
        )
        .await;
        let total = counter.load(std::sync::atomic::Ordering::Relaxed);
        let _ = tx.send(PubLoadEvent::Done { total }).await;

        // Kind-0 follow-up (Auto path). Resolve profiles for every author
        // in the tree so names don't render blank. `backfill_missing_profiles`
        // only fetches the ones missing locally, and its `is_auto()` gate
        // fetches in Auto mode and skips in Confirm — where the explicit
        // `backfill_publication_sections` path piggybacks the same profiles
        // under its confirm intent. A local-only stream never reaches relays,
        // so it skips the follow-up too. This keeps the follow-up uniform:
        // profiles resolve whenever the section data did, under one gate.
        if !matches!(policy, FetchPolicy::LocalOnly) {
            let authors_vec: Vec<String> =
                authors.lock().unwrap().iter().cloned().collect();
            if !authors_vec.is_empty() {
                self.engine.backfill_missing_profiles(authors_vec, false).await;
            }
        }
        total
    }

    /// Recursive worker for [`stream_publication_tree`]. `depth` is this node's
    /// level from the root (root = 0); `remaining_depth` is the 30040-nesting
    /// budget left (mirrors `max_depth` in `load_tree_inner`). Returns early on
    /// the first failed `send` — that is how a client disconnect aborts the load.
    fn stream_tree_inner<'s>(
        &'s self,
        addr: NAddr,
        depth: usize,
        remaining_depth: usize,
        is_root: bool,
        policy: FetchPolicy,
        ancestors: std::collections::HashSet<NAddr>,
        inherited: Option<FormatInherit>,
        tx: tokio::sync::mpsc::Sender<PubLoadEvent>,
        counter: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        authors: std::sync::Arc<std::sync::Mutex<std::collections::HashSet<String>>>,
    ) -> futures::future::BoxFuture<'s, ()> {
        /// Max nested indexes streamed concurrently at a single tree level.
        const MAX_CONCURRENT_INDEX_FETCHES: usize = 8;

        Box::pin(async move {
            // 1. Fetch and parse this index event.
            let event = match self
                .engine
                .get_addressable(addr.kind, &addr.pubkey, &addr.d_tag, policy)
                .await
            {
                Ok(Some(ev)) => ev,
                Ok(None) => {
                    emit_pub_event(
                        &tx,
                        &counter,
                        PubLoadEvent::Error {
                            addr: addr.clone(),
                            depth,
                            message: "Publication index not found".into(),
                        },
                    )
                    .await;
                    return;
                }
                Err(e) => {
                    emit_pub_event(
                        &tx,
                        &counter,
                        PubLoadEvent::Error {
                            addr: addr.clone(),
                            depth,
                            message: e.to_string(),
                        },
                    )
                    .await;
                    return;
                }
            };
            let pub_ = match Publication::from_event(&event, is_root) {
                Ok(p) => p,
                Err(e) => {
                    emit_pub_event(
                        &tx,
                        &counter,
                        PubLoadEvent::Error {
                            addr: addr.clone(),
                            depth,
                            message: e.to_string(),
                        },
                    )
                    .await;
                    return;
                }
            };

            // Record this index's author and its sections' authors for the
            // post-stream kind-0 follow-up. Nested-index authors are recorded
            // by their own recursive call below.
            {
                let mut seen = authors.lock().unwrap();
                seen.insert(addr.pubkey.clone());
                for section in &pub_.sections {
                    seen.insert(section.addr.pubkey.clone());
                }
            }

            // The current node joins the ancestor set for the cycle guard.
            let mut child_ancestors = ancestors;
            child_ancestors.insert(addr.clone());

            // 2. Ordered child list in `a`-tag order (leaves and nested
            //    indexes interleaved, matching `build_toc`). A nested index is
            //    in-horizon iff there is depth budget left and it doesn't
            //    point back up the path.
            //    Events the index lists by `e` tag (a video, a poll) sit
            //    between them, where the author put them.
            let mut listed: Vec<(NAddr, String)> = Vec::new();
            let children: Vec<PubChildRef> = crate::contents::child_refs(&event)
                .into_iter()
                .map(|child| match child {
                    crate::contents::ChildRef::Event { id, pubkey } => {
                        let addr = crate::contents::slot_addr(&id, &pubkey);
                        listed.push((addr.clone(), id));
                        PubChildRef { addr, is_index: false, in_horizon: true }
                    }
                    crate::contents::ChildRef::Addr(addr) => {
                        let is_index = addr.kind == KIND_PUBLICATION_INDEX;
                        PubChildRef {
                            in_horizon: !is_index
                                || (remaining_depth > 0 && !child_ancestors.contains(&addr)),
                            is_index,
                            addr,
                        }
                    }
                })
                .collect();

            // Content format: this index's own `text/*` declaration (if any)
            // becomes the default its children inherit; otherwise whatever
            // we inherited passes through unchanged. Tag-only, never sniffed.
            let own_format = crate::mimetype::from_event(&event);
            let (format, effective_format, format_source, format_from) =
                format_fields(own_format, None, inherited.as_ref());
            let child_inherit: Option<FormatInherit> = own_format
                .map(|m| FormatInherit {
                    mimetype: m.to_string(),
                    from: addr.clone(),
                })
                .or(inherited);

            // 3. Emit this index — before any of its children's events.
            //    `pub_` already carries the provenance fields off the
            //    index event (Publication::from_event derives them), so
            //    the stream just clones them through.
            if !emit_pub_event(
                &tx,
                &counter,
                PubLoadEvent::Index {
                    addr: addr.clone(),
                    depth,
                    title: pub_.title.clone(),
                    summary: pub_.summary.clone(),
                    image: pub_.image.clone(),
                    is_root,
                    children,
                    relays: pub_.relays.clone(),
                    signed: pub_.signed,
                    forked: pub_.forked,
                    format,
                    effective_format,
                    format_source,
                    format_from,
                },
            )
            .await
            {
                return; // receiver gone — abort
            }

            // 4. Resolve this index's content leaves: a concurrent LOCAL
            //    pass first — hits paint immediately, in section order —
            //    then ONE batched relay pass for the misses (per-author
            //    chunked filters, one REQ per relay) instead of a serial
            //    full relay fanout per missing section. Every section still
            //    emits exactly one event (Leaf or Error), so the client's
            //    i/N counter is unchanged; missing leaves just arrive after
            //    the local ones rather than interleaved.
            let fetch_always = matches!(policy, FetchPolicy::FetchAlways);
            let section_addrs: Vec<NAddr> =
                pub_.sections.iter().map(|s| s.addr.clone()).collect();
            let local = self.load_addrs_local(&section_addrs).await;
            let mut pending: Vec<NAddr> = Vec::new();
            for (addr, event) in section_addrs.iter().zip(local) {
                match event {
                    Some(leaf) if !fetch_always => {
                        if !emit_pub_event(
                            &tx,
                            &counter,
                            leaf_pub_event(addr.clone(), depth + 1, &leaf, child_inherit.as_ref()),
                        )
                        .await
                        {
                            return; // receiver gone — abort
                        }
                    }
                    _ => pending.push(addr.clone()),
                }
            }
            if !pending.is_empty() {
                if !matches!(policy, FetchPolicy::LocalOnly) {
                    let trigger = if fetch_always {
                        crate::network::FetchTrigger::FetchAlways
                    } else {
                        crate::network::FetchTrigger::LocalFirst
                    };
                    self.fetch_addrs_batched(&pending, trigger, !fetch_always)
                        .await;
                }
                let reread = self.load_addrs_local(&pending).await;
                for (addr, event) in pending.into_iter().zip(reread) {
                    let ev = match event {
                        Some(leaf) => leaf_pub_event(addr, depth + 1, &leaf, child_inherit.as_ref()),
                        None => PubLoadEvent::Error {
                            addr,
                            depth: depth + 1,
                            message: "Section not found".into(),
                        },
                    };
                    if !emit_pub_event(&tx, &counter, ev).await {
                        return; // receiver gone — abort
                    }
                }
            }

            // 4b. The events listed by id: same two passes, same one event
            //     (Leaf or Error) per child.
            if !listed.is_empty() {
                let contents = crate::contents::ContentsEngine::new(self.engine);
                let ids: Vec<String> = listed.iter().map(|(_, id)| id.clone()).collect();
                let mut found = contents.by_ids(&ids).await;
                let missing: Vec<String> =
                    ids.into_iter().filter(|id| !found.contains_key(id)).collect();
                if !missing.is_empty() && !matches!(policy, FetchPolicy::LocalOnly) {
                    let trigger = if fetch_always {
                        crate::network::FetchTrigger::FetchAlways
                    } else {
                        crate::network::FetchTrigger::LocalFirst
                    };
                    self.fetch_filters_batched(&crate::contents::id_filters(&missing), trigger)
                        .await;
                    found.extend(contents.by_ids(&missing).await);
                }
                for (addr, id) in listed {
                    let ev = match found.get(&id) {
                        Some(leaf) => leaf_pub_event(addr, depth + 1, leaf, None),
                        None => PubLoadEvent::Error {
                            addr,
                            depth: depth + 1,
                            message: "Event not found".into(),
                        },
                    };
                    if !emit_pub_event(&tx, &counter, ev).await {
                        return; // receiver gone — abort
                    }
                }
            }

            // 5. Recurse into in-horizon nested indexes, concurrency-bounded.
            if remaining_depth > 0 {
                let to_recurse: Vec<NAddr> = pub_
                    .nested
                    .iter()
                    .map(|n| n.addr.clone())
                    .filter(|a| !child_ancestors.contains(a))
                    .collect();
                if !to_recurse.is_empty() {
                    use futures::stream::StreamExt;
                    futures::stream::iter(to_recurse)
                        .map(|child_addr| {
                            let ancestors = child_ancestors.clone();
                            let tx = tx.clone();
                            let counter = counter.clone();
                            let authors = authors.clone();
                            let inherit = child_inherit.clone();
                            async move {
                                self.stream_tree_inner(
                                    child_addr,
                                    depth + 1,
                                    remaining_depth - 1,
                                    false,
                                    policy,
                                    ancestors,
                                    inherit,
                                    tx,
                                    counter,
                                    authors,
                                )
                                .await
                            }
                        })
                        .buffer_unordered(MAX_CONCURRENT_INDEX_FETCHES)
                        .collect::<Vec<()>>()
                        .await;
                }
            }
        })
    }

    /// Build table of contents for a publication
    pub fn build_toc(&self, pub_: &Publication, depth: usize) -> Vec<TocEntry> {
        let mut entries = Vec::new();

        for child in pub_.children() {
            let nested = match child {
                Child::Section(section) => {
                    entries.push(TocEntry {
                        addr: section.addr.clone(),
                        title: section
                            .title
                            .clone()
                            .unwrap_or_else(|| format!("Section {}", section.position + 1)),
                        depth,
                        loaded: section.event.is_loaded(),
                        is_publication: false,
                        content: section.content.clone(),
                        format: section
                            .event
                            .data()
                            .and_then(crate::mimetype::from_event)
                            .map(String::from),
                        children: Vec::new(),
                    });
                    continue;
                }
                Child::Nested(nested) => nested,
            };
            let children = self.build_toc(nested, depth + 1);
            entries.push(TocEntry {
                addr: nested.addr.clone(),
                // `title` is set whenever the index event is in the store
                // (resolved, or title-backfilled in `load_tree_inner` step 4).
                // It's empty only for an index genuinely absent from the DB —
                // there, preview with the `d` tag from the parent's `a` tag.
                title: nested
                    .title
                    .clone()
                    .filter(|t| !t.trim().is_empty())
                    .or_else(|| {
                        let d = nested.addr.d_tag.trim();
                        (!d.is_empty()).then(|| d.to_string())
                    })
                    .unwrap_or_else(|| "Nested Publication".into()),
                depth,
                loaded: nested.index.is_loaded(),
                is_publication: true,
                content: None,
                format: nested
                    .index
                    .data()
                    .and_then(crate::mimetype::from_event)
                    .map(String::from),
                children,
            });
        }

        entries
    }

    /// Detect that a publication of the user's with this title already exists
    /// and build a section-level diff so a republish can reuse identifiers
    /// (replace) instead of forking with fresh d-tags.
    ///
    /// Sections are matched by `T` — the title slug from `generate_d_tag`, the
    /// same normalization the publish path uses to mint d-tags. Returns `None`
    /// when there's no same-title publication of the user's (the normal first
    /// publish) or when the user has no identity. Fail-open by design: a lookup
    /// error must never block a publish, so the caller treats `Err` as "no diff".
    pub async fn detect_republish_diff(
        &self,
        my_pubkey: &str,
        title: &str,
        sections: &[RepublishSectionInput],
    ) -> Result<Option<RepublishDiff>> {
        use crate::publication::compose::ComposeState;

        if title.trim().is_empty() {
            return Ok(None);
        }
        let title_t = ComposeState::generate_d_tag(title);

        // Same-title publications of mine, newest 30040 wins.
        let publications = self
            .list_root_publications(FetchPolicy::LocalOnly, 50, None, false, None)
            .await?;
        let Some(matched_pub) = publications
            .into_iter()
            .filter(|p| {
                p.author_pubkey == my_pubkey
                    && p
                        .title
                        .as_deref()
                        .is_some_and(|t| ComposeState::generate_d_tag(t) == title_t)
            })
            .max_by_key(|p| p.created_at)
        else {
            return Ok(None);
        };

        // Load the existing tree and flatten to its leaf sections (non-indexes).
        let existing = self
            .load_publication_tree(&matched_pub.addr, 5, FetchPolicy::LocalFirst)
            .await?;
        let toc = self.build_toc(&existing, 0);
        let existing_secs = flatten_toc_sections(&toc);

        Ok(Some(compute_republish_diff(
            matched_pub.addr.clone(),
            matched_pub.title.clone().unwrap_or_default(),
            &existing_secs,
            sections,
        )))
    }

    /// Reverse `a`-tag lookup: for each child coordinate, which kind-30040
    /// publication indexes reference it as a child.
    ///
    /// This is the inverse of the child-filtering in [`process_root_publications`]:
    /// instead of "is this a child of anything in the window", it answers "what
    /// contains this", against the whole local store. A publication that leaks
    /// into the feed as a false root (its parent isn't in the same page) still
    /// gets an accurate containment count this way.
    ///
    /// Local-only by design — this enriches an already-fetched feed page and must
    /// never fan out to relays. Returns a map keyed by the child's `a`-tag string
    /// (`30040:pubkey:d_tag`); absent keys mean "contained in nothing".
    pub async fn containing_publications(
        &self,
        child_coords: &[NAddr],
    ) -> Result<std::collections::HashMap<String, Vec<NAddr>>> {
        use serde_json::json;
        use std::collections::{HashMap, HashSet};

        if child_coords.is_empty() {
            return Ok(HashMap::new());
        }
        let wanted: HashSet<String> = child_coords.iter().map(|a| a.to_a_tag()).collect();
        let filter = json!({
            "kinds": [KIND_PUBLICATION_INDEX],
            "#a": wanted.iter().cloned().collect::<Vec<_>>(),
            "limit": 1000,
        });
        let response = self
            .engine
            .get_events(vec![filter], FetchPolicy::LocalOnly, None)
            .await?;

        Ok(map_containing_parents(&response.events, &wanted))
    }

    /// Query all root publications (not referenced by other 30040s)
    ///
    /// Pass `before` timestamp for cursor-based pagination.
    pub async fn list_root_publications(
        &self,
        policy: FetchPolicy,
        limit: usize,
        before: Option<u64>,
        general: bool,
        relay: Option<&str>,
    ) -> Result<Vec<Publication>> {
        let opts = FeedListOptions { kinds: vec![KIND_PUBLICATION_INDEX as u16], require_profile: false };
        Ok(self.list_feed(policy, limit, before, general, relay, &opts).await?.roots)
    }

    /// The feed: root documents of every kind in `opts.kinds` (the feed
    /// kind registry, `crate::feed_kinds`) — 30040 indexes no other index
    /// lists, plus single documents (articles, wiki pages…) no index lists.
    /// With `require_profile`, authors with no local kind 0 are left out —
    /// never the user, the assistant or a configured author, and never on
    /// the `local` timeline (what was signed here);
    /// either way `unprofiled` names the authors seen without one, for the
    /// caller to pull.
    pub async fn list_feed(
        &self,
        policy: FetchPolicy,
        limit: usize,
        before: Option<u64>,
        general: bool,
        relay: Option<&str>,
        opts: &FeedListOptions,
    ) -> Result<FeedListing> {
        use serde_json::json;
        // Nothing checked: an empty feed, without touching the store or relays.
        if opts.kinds.is_empty() {
            return Ok(FeedListing { roots: Vec::new(), unprofiled: Vec::new() });
        }
        let kinds: Vec<u64> = opts.kinds.iter().map(|k| *k as u64).collect();

        // One relay timeline. `local` = no provenance; anything else is a
        // relay URL, normalized once here so provenance comparison and the
        // fetch target agree with what the picker was handed.
        let timeline = RelayTimeline::parse(relay);

        // Scope to known authors to avoid processing thousands of foreign events.
        // nostrdb stores all versions of replaceable events, so we over-fetch and dedup.
        let mut authors: Vec<String> = self.engine.relay_config().authors_hex();
        if let Some(me) = self.engine.my_pubkey() {
            if !authors.contains(&me.to_string()) {
                authors.push(me.to_string());
            }
        }
        if let Some(asst) = self.engine.assistant_pubkey() {
            if !authors.contains(&asst.to_string()) {
                authors.push(asst.to_string());
            }
        }

        // Two independent axes, kept separate so the feed/profile split holds:
        //   - SCOPED 30040 (the user's + configured authors) + their k:0
        //     profiles, piggybacked on the same fetch so confirm mode doesn't
        //     pop a second modal when `prefetchProfiles` flushes.
        //   - BROAD ("general feed") 30040 from ALL authors, when `general` is
        //     on, or always when there's no one to scope to (logged out).
        //     Profiles for these foreign authors backfill separately via the
        //     web's prefetchProfiles — that's the feed/profile separation.
        let mut filters_to_fetch: Vec<serde_json::Value> = Vec::new();
        // One filter per kind, each with its own window: kinds differ by
        // orders of magnitude in volume (articles vs publication indexes),
        // and a shared `limit` would hand a relay's whole answer to the
        // loudest kind.
        if !authors.is_empty() {
            for k in &kinds {
                let mut scoped = json!({
                    "kinds": [k],
                    "limit": limit * 10,
                    "authors": authors.clone(),
                });
                if let Some(ts) = before {
                    scoped["until"] = json!(ts - 1);
                }
                filters_to_fetch.push(scoped);
            }
            filters_to_fetch.push(json!({
                "kinds": [0],
                "authors": authors.clone(),
                "limit": authors.len(),
            }));
        }
        if general || authors.is_empty() {
            for k in &kinds {
                let mut broad = json!({
                    "kinds": [k],
                    "limit": limit * 5,
                });
                if let Some(ts) = before {
                    broad["until"] = json!(ts - 1);
                }
                filters_to_fetch.push(broad);
            }
        }

        // Honor the caller's policy. The web's loadFeed() retries
        // with FetchAlways when the local query returns zero (cold
        // cache after purge / fresh install) — that retry only does
        // anything if we actually fan out to relays here.
        //
        // For FetchAlways specifically, we route through
        // begin_fetch_operation first so confirm mode gets its modal
        // (and auto mode gets its activity toast). Passing
        // mode_confirm=true to get_events would BYPASS the confirm
        // step rather than trigger it; the modal flow lives in
        // begin_operation. If the user declines, we fall back to
        // LocalOnly (returns the empty result we already have).
        let response = match policy {
            FetchPolicy::FetchAlways => {
                // A relay timeline syncs from its own relay only; the
                // composite feed and the local timeline use the read set
                // plus the search relays serving publication indexes.
                let relays: Vec<String> = match &timeline {
                    RelayTimeline::Relay(url) => vec![url.clone()],
                    _ => self.engine.relays_for_kinds(Some(&kinds)),
                };
                let label = match &timeline {
                    RelayTimeline::Relay(url) => format!("Feed sync — {url}"),
                    _ => "Feed sync — list publications".to_string(),
                };
                // Build a RequestSummary so the FetchConfirmModal can
                // render the formal-language sentence + filters block +
                // composition block instead of just a flat URL list.
                let summary = crate::network::RequestSummary {
                    filters: filters_to_fetch
                        .iter()
                        .map(crate::network::nip_filter_from_json)
                        .collect(),
                    composition: crate::network::CompositionShape {
                        phases: vec![crate::network::PhaseStage {
                            label: "primary".into(),
                            members: vec![(crate::network::Phase::Read, relays.clone())],
                            start_delay_ms: 0,
                        }],
                    },
                    dsl: crate::network::dsl_for_composition(
                        &filters_to_fetch,
                        &crate::network::CompositionShape {
                            phases: vec![crate::network::PhaseStage {
                                label: "primary".into(),
                                members: vec![(crate::network::Phase::Read, relays.clone())],
                                start_delay_ms: 0,
                            }],
                        },
                    ),
                };
                match self
                    .engine
                    .begin_fetch_operation_with_summary(
                        crate::network::FetchPattern::Publication,
                        label,
                        Vec::new(),
                        relays,
                        Some(summary),
                    )
                    .await
                {
                    Ok(op) => {
                        // User approved (or auto mode let it through).
                        // Run the actual fan-out via get_events with
                        // mode_confirm=true so the engine doesn't
                        // silently downgrade now that the user has OK'd it.
                        let chosen_relays = op.relays().to_vec();
                        let res = self
                            .engine
                            .get_events_with_options(
                                filters_to_fetch,
                                FetchPolicy::FetchAlways,
                                Some(&chosen_relays),
                                true,
                            )
                            .await;
                        let count = res.as_ref().map(|r| r.events.len()).unwrap_or(0);
                        op.complete(count);
                        res?
                    }
                    Err(_) => {
                        // User declined / timeout. Return what's in
                        // the local cache (empty for the cold-cache
                        // case that motivated this branch).
                        self.engine
                            .get_events(filters_to_fetch, FetchPolicy::LocalOnly, None)
                            .await?
                    }
                }
            }
            _ => {
                self.engine
                    .get_events(filters_to_fetch, policy, None)
                    .await?
            }
        };
        tracing::debug!(
            "list_root_publications: got {} raw 30040 events from store (policy {:?})",
            response.events.len(),
            policy
        );

        // Read ignore list before entering blocking closure
        let ignore_list = self.engine.ignore_list().read().await.clone();
        let mut events = response.events;

        // Offload CPU-heavy dedup/filter/sort to blocking threadpool
        // so the async runtime stays responsive
        // Authors seen without a local kind 0 — re-derived as the window
        // grows (one indexed query over the distinct authors).
        let unprofiled_of = |ev: &[serde_json::Value]| -> std::collections::HashSet<String> {
            let mut authors: Vec<String> = ev
                .iter()
                .filter_map(|e| e.get("pubkey").and_then(|p| p.as_str()).map(String::from))
                .collect();
            authors.sort();
            authors.dedup();
            crate::query::profiles_missing(self.engine.ndb(), &authors).into_iter().collect()
        };
        let require_profile = opts.require_profile && !matches!(timeline, RelayTimeline::Local);
        let always_listed: std::collections::HashSet<String> = authors.iter().cloned().collect();
        // Standalone sections only: a 30041 that any local index lists is a
        // chapter, even when that index is outside this window.
        let contained_of = |ev: Vec<serde_json::Value>| async move {
            let coords: Vec<NAddr> = ev
                .iter()
                .filter(|e| e.get("kind").and_then(|k| k.as_u64()) == Some(30041))
                .filter_map(|e| {
                    let pk = e.get("pubkey")?.as_str()?;
                    let d = e.get("tags")?.as_array()?.iter().find_map(|t| {
                        let a = t.as_array()?;
                        (a.first()?.as_str()? == "d").then(|| a.get(1)?.as_str())?
                    })?;
                    Some(NAddr::new(30041, pk, d))
                })
                .collect();
            if coords.is_empty() {
                return std::collections::HashSet::new();
            }
            self.containing_publications(&coords)
                .await
                .map(|m| m.into_iter().filter(|(_, v)| !v.is_empty()).map(|(k, _)| k).collect())
                .unwrap_or_default()
        };
        let run_filter = |ev: Vec<serde_json::Value>,
                          ig: crate::engine::IgnoreList,
                          mut skip: std::collections::HashSet<String>,
                          contained: std::collections::HashSet<String>| {
            let timeline = timeline.clone();
            skip.retain(|pk| !always_listed.contains(pk));
            async move {
                tokio::task::spawn_blocking(move || {
                    let skip = if require_profile { skip } else { Default::default() };
                    process_root_publications(ev, ig, limit, &timeline, &skip, &contained)
                })
                .await
                .map_err(|e| crate::error::EngineError::Database(format!("spawn_blocking: {e}")))
            }
        };
        let mut unprofiled = unprofiled_of(&events);
        let contained = contained_of(events.clone()).await;
        let mut roots = run_filter(events.clone(), ignore_list.clone(), unprofiled.clone(), contained).await?;

        // A single query window can starve the feed: the broad filter samples
        // the most recent 30040s by created_at, and reference-less (skippable)
        // junk indexes can crowd out every real publication in that window —
        // seen on-device, where 83 of 100 sampled events were empty and the
        // real publications sat just past the cap, so a store holding hundreds
        // rendered a 3-item feed with no "Load more". Page the LOCAL store
        // backwards until the page fills or the store runs out (bounded
        // rounds). Each continuation reprocesses the accumulated set so
        // child-detection/dedup stay correct across windows; after a
        // FetchAlways sync this pages the freshly enlarged store.
        // Continuation cursor = the lower EDGE of the broad window's
        // contiguous coverage, NOT the global oldest 30040 — the scoped
        // (authors) filter reaches years back, and a global min would jump
        // the cursor past everything in between in one round (observed: a
        // store with ~100 real publications paged straight to nothing).
        // Round 1 approximates the edge as the min over the `limit*5` most
        // recent 30040s we hold (a superset's top-K min is never older than
        // the broad window's own edge, so this can only overlap, never
        // gap); after that each purely-broad continuation response defines
        // the edge exactly.
        let broad_window = limit * 5;
        let mut edge: Option<u64> = {
            let mut created: Vec<u64> = events
                .iter()
                .filter(|e| {
                    e.get("kind")
                        .and_then(|k| k.as_u64())
                        .is_some_and(|k| kinds.contains(&k))
                })
                .filter_map(|e| e.get("created_at").and_then(|c| c.as_u64()))
                .collect();
            created.sort_unstable_by(|a, b| b.cmp(a));
            if created.len() < broad_window {
                // The broad query itself came back short — store exhausted.
                None
            } else {
                created.get(broad_window - 1).copied()
            }
        };
        let mut rounds = 0usize;
        while roots.len() < limit && rounds < 10 {
            let Some(until) = edge.filter(|e| *e > 0) else { break };
            rounds += 1;
            let more = self
                .engine
                .get_events(
                    vec![json!({
                        "kinds": kinds.clone(),
                        "limit": broad_window,
                        "until": until - 1,
                    })],
                    FetchPolicy::LocalOnly,
                    None,
                )
                .await?;
            if more.events.is_empty() {
                break;
            }
            let response_min = more
                .events
                .iter()
                .filter_map(|e| e.get("created_at").and_then(|c| c.as_u64()))
                .min();
            let short_window = more.events.len() < broad_window;
            let known: std::collections::HashSet<String> = events
                .iter()
                .filter_map(|e| e.get("id").and_then(|i| i.as_str()).map(str::to_string))
                .collect();
            let before_len = events.len();
            events.extend(more.events.into_iter().filter(|e| {
                e.get("id")
                    .and_then(|i| i.as_str())
                    .map(|i| !known.contains(i))
                    .unwrap_or(false)
            }));
            if events.len() > before_len {
                unprofiled = unprofiled_of(&events);
                let contained = contained_of(events.clone()).await;
                roots = run_filter(events.clone(), ignore_list.clone(), unprofiled.clone(), contained).await?;
            }
            // A short window means the store has nothing older.
            edge = if short_window { None } else { response_min };
        }
        if rounds > 0 {
            tracing::debug!(
                "list_root_publications: {} roots after {} continuation round(s) ({} raw events)",
                roots.len(),
                rounds,
                events.len()
            );
        }

        let mut unprofiled: Vec<String> = unprofiled.into_iter().collect();
        unprofiled.sort();
        Ok(FeedListing { roots, unprofiled })
    }

    /// Find alternate versions of a section (for forking UI)
    pub async fn find_section_versions(
        &self,
        section_addr: &NAddr,
        policy: FetchPolicy,
    ) -> Result<Vec<SectionVersion>> {
        use serde_json::json;

        // Query all events with the same kind and d-tag (from any author)
        let filter = json!({
            "kinds": [section_addr.kind],
            "#d": [&section_addr.d_tag],
            "limit": 50
        });

        let response = self.engine.get_events(vec![filter], policy, None).await?;

        let versions: Vec<SectionVersion> = response
            .events
            .into_iter()
            .map(|event| {
                let created_at = event.get("created_at").and_then(|v| v.as_u64()).unwrap_or(0);
                let author = event
                    .get("pubkey")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();

                let version = event
                    .get("tags")
                    .and_then(|v| v.as_array())
                    .and_then(|tags| {
                        tags.iter().find_map(|tag| {
                            let arr = tag.as_array()?;
                            if arr.first()?.as_str()? == "version" {
                                arr.get(1)?.as_str().map(String::from)
                            } else {
                                None
                            }
                        })
                    });

                SectionVersion {
                    event,
                    created_at,
                    author,
                    version,
                }
            })
            .collect();

        Ok(versions)
    }

    /// Slot in an alternate section version
    pub fn slot_in_version(
        &self,
        pub_: &mut Publication,
        section_index: usize,
        version: SectionVersion,
    ) -> Result<()> {
        let section = pub_
            .sections
            .get_mut(section_index)
            .ok_or_else(|| EngineError::InvalidFilter("Section index out of bounds".into()))?;

        // Save current version to alternates if loaded
        if let LoadStatus::Loaded { data } = &section.event {
            let current_created_at = data.get("created_at").and_then(|v| v.as_u64()).unwrap_or(0);
            let current_author = data
                .get("pubkey")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();

            section.alternates.push(SectionVersion {
                event: data.clone(),
                created_at: current_created_at,
                author: current_author,
                version: None,
            });
        }

        // Replace with new version
        section.content = version
            .event
            .get("content")
            .and_then(|v| v.as_str())
            .map(String::from);
        section.event = LoadStatus::Loaded {
            data: version.event,
        };

        Ok(())
    }

    /// Resolve every nostrdown `{{ }}` reference found in `content`.
    ///
    /// `publication_atag` — the containing index coordinate (`"30040:pubkey:dtag"`);
    /// `ref:` and slug `embed:` targets are matched against that index's ordered
    /// sections and nested indexes. `author` (hex pubkey) is the preferred author
    /// for `wiki:` lookups. Each returned [`ResolvedRef`] carries UTF-16 span
    /// offsets for the web overlay; unresolved tokens come back with
    /// `found: false` so the renderer can still show their label. The engine half
    /// of the nostrdown split — the pure tokenizer lives in [`crate::nostrdown`],
    /// mirroring the NIP-84 highlight resolver.
    pub async fn resolve_refs(
        &self,
        content: &str,
        publication_atag: Option<&str>,
        author: Option<&str>,
        draft_siblings: &[DraftSibling],
        policy: FetchPolicy,
    ) -> Vec<crate::nostrdown::ResolvedRef> {
        self.resolve_refs_with_options(content, publication_atag, author, draft_siblings, policy, None, false)
            .await
    }

    /// [`Self::resolve_refs`] with the user-initiated fetch context: `relays`
    /// (a Confirm-modal-approved override set) and `mode_confirm` (the caller
    /// opened a fetch operation, so the relay lookup bypasses the offline
    /// downgrade) are threaded into the batched wiki-topic lookup.
    #[allow(clippy::too_many_arguments)]
    pub async fn resolve_refs_with_options(
        &self,
        content: &str,
        publication_atag: Option<&str>,
        author: Option<&str>,
        draft_siblings: &[DraftSibling],
        policy: FetchPolicy,
        relays: Option<&[String]>,
        mode_confirm: bool,
    ) -> Vec<crate::nostrdown::ResolvedRef> {
        let item = ResolveItem {
            key: String::new(),
            content: content.to_string(),
            publication: publication_atag.map(str::to_string),
            coord: None,
            author: author.map(str::to_string),
            siblings: draft_siblings.to_vec(),
            kind: None,
        };
        self.resolve_refs_batch(vec![item], policy, relays, mode_confirm)
            .await
            .remove("")
            .unwrap_or_default()
    }

    /// Resolve nostrdown refs for a whole batch of items in one pass — the
    /// engine side of `POST /nostrdown/resolve`.
    ///
    /// The per-item version paid the whole publication again for every item:
    /// an unconditional depth-4 tree load, a sibling index that *re-queried*
    /// every node the tree load had just fetched, and a wiki-topic flush per
    /// item. For M items over a T-node publication that was ≈ M×2T locked
    /// nostrdb queries per request — reproducing data the SSE stream had
    /// just delivered. Now, per request:
    ///
    /// - the depth-4 tree loads ONCE per distinct publication, and only when
    ///   some item in that group actually needs the sibling index;
    /// - the sibling index is built in-memory from the loaded tree
    ///   (`collect_sibling_entries`) — the re-query loop is gone;
    /// - unresolved wiki topics flush once per request (grouped by the
    ///   items' preferred author, which drives candidate ranking), with a
    ///   TTL'd negative memo so permanently-missing topics stop re-reaching
    ///   relays every pass.
    pub async fn resolve_refs_batch(
        &self,
        items: Vec<ResolveItem>,
        policy: FetchPolicy,
        relays: Option<&[String]>,
        mode_confirm: bool,
    ) -> std::collections::HashMap<String, Vec<crate::nostrdown::ResolvedRef>> {
        use crate::nostrdown::{self, RefKind};
        use std::collections::HashMap;

        let mut out: HashMap<String, Vec<nostrdown::ResolvedRef>> = HashMap::new();

        // Parse everything first — the tokenizer is pure; tokenless items
        // cost nothing and take no further part.
        struct ParsedItem {
            item: ResolveItem,
            refs: Vec<nostrdown::NostrdownRef>,
        }
        let mut parsed: Vec<ParsedItem> = Vec::new();
        for item in items {
            let kind = item.kind.or_else(|| {
                item.coord
                    .as_deref()
                    .and_then(|c| c.split(':').next())
                    .and_then(|k| k.parse().ok())
            });
            let refs = nostrdown::parse_with(&item.content, nostrdown::RefSyntax::for_kind(kind));
            if refs.is_empty() {
                out.insert(item.key.clone(), Vec::new());
            } else {
                parsed.push(ParsedItem { item, refs });
            }
        }
        if parsed.is_empty() {
            return out;
        }

        // Items without an explicit publication (isolated doc views) derive
        // their containing 30040 in ONE batched reverse a-tag lookup.
        let orphan_addrs: Vec<NAddr> = parsed
            .iter()
            .filter(|p| p.item.publication.is_none())
            .filter_map(|p| p.item.coord.as_deref().and_then(NAddr::from_a_tag))
            .collect();
        if !orphan_addrs.is_empty() {
            if let Ok(parents) = self.containing_publications(&orphan_addrs).await {
                for p in &mut parsed {
                    if p.item.publication.is_none() {
                        if let Some(addr) =
                            p.item.coord.as_deref().and_then(NAddr::from_a_tag)
                        {
                            p.item.publication = parents
                                .get(&addr.to_a_tag())
                                .and_then(|list| list.first())
                                .map(|a| a.to_a_tag());
                        }
                    }
                }
            }
        }

        // One sibling index per distinct publication — and only for
        // publications where some item's refs actually consult siblings
        // (entity-only items never trigger the depth-4 tree load at all;
        // the old code loaded it unconditionally). Depth 4 matches the
        // deepest structures we emit; the walker's cycle cap bounds
        // pathological trees. `collect_sibling_entries` reads the events
        // the tree load already holds — nothing is re-queried.
        let needs_siblings = |refs: &[nostrdown::NostrdownRef]| {
            refs.iter().any(|r| {
                matches!(r.kind, RefKind::Ref)
                    || (matches!(r.kind, RefKind::Wiki | RefKind::Embed) && !r.is_entity)
            })
        };
        let mut sibling_ctx: HashMap<String, Vec<SiblingEntry>> = HashMap::new();
        for p in &parsed {
            let Some(atag) = p.item.publication.as_deref() else {
                continue;
            };
            if sibling_ctx.contains_key(atag) || !needs_siblings(&p.refs) {
                continue;
            }
            let entries = match NAddr::from_a_tag(atag) {
                Some(addr) => match self.load_publication_tree(&addr, 4, policy).await {
                    Ok(pubn) => collect_sibling_entries(&pubn),
                    Err(_) => Vec::new(),
                },
                None => Vec::new(),
            };
            sibling_ctx.insert(atag.to_string(), entries);
        }

        // Per-item resolution; unresolved wiki topics defer into ONE
        // request-scoped list: (item key, index into that item's output,
        // topic, display_given, preferred author).
        let mut deferred_wiki: Vec<(String, usize, String, bool, Option<String>)> = Vec::new();
        for p in &parsed {
            let base: &[SiblingEntry] = p
                .item
                .publication
                .as_deref()
                .and_then(|atag| sibling_ctx.get(atag))
                .map(Vec::as_slice)
                .unwrap_or(&[]);

            // Draft siblings: an unsigned, in-composer publication has no
            // events in nostrdb, so its sections can't come from the tree.
            // The frontend passes them inline; appended after the published
            // siblings so a real event still wins when both exist.
            let draft: Vec<SiblingEntry> = if needs_siblings(&p.refs) {
                p.item
                    .siblings
                    .iter()
                    .map(|ds| {
                        let mut slugs = vec![ds.d_tag.clone()];
                        let nd = crate::nostrdown::normalize(&ds.d_tag);
                        if !nd.is_empty() && nd != ds.d_tag {
                            slugs.push(nd);
                        }
                        if let Some(t) = ds.title.as_deref().filter(|t| !t.is_empty()) {
                            push_title_slugs(&mut slugs, t);
                        }
                        SiblingEntry {
                            addr: NAddr::new(KIND_PUBLICATION_SECTION, "", &ds.d_tag),
                            event: None,
                            slugs,
                            title: ds.title.clone(),
                        }
                    })
                    .collect()
            } else {
                Vec::new()
            };

            let resolved = self
                .resolve_item_refs(
                    &p.item.content,
                    &p.refs,
                    base,
                    &draft,
                    &p.item.key,
                    p.item.author.as_deref(),
                    &mut deferred_wiki,
                )
                .await;
            out.insert(p.item.key.clone(), resolved);
        }

        // ONE wiki flush per request (per preferred author — ranking prefers
        // the item's author, and items of one publication share theirs).
        if !deferred_wiki.is_empty() {
            let mut by_author: HashMap<Option<String>, Vec<usize>> = HashMap::new();
            for (i, entry) in deferred_wiki.iter().enumerate() {
                by_author.entry(entry.4.clone()).or_default().push(i);
            }
            for (author, entry_idxs) in by_author {
                let mut topics: Vec<String> = entry_idxs
                    .iter()
                    .map(|&i| deferred_wiki[i].2.clone())
                    .collect();
                topics.sort();
                topics.dedup();
                let found = self
                    .find_wiki_events(&topics, author.as_deref(), policy, relays, mode_confirm)
                    .await;
                for i in entry_idxs {
                    let (key, out_idx, topic, display_given, _) = &deferred_wiki[i];
                    if let Some(ev) = found.get(topic) {
                        if let Some(refs) = out.get_mut(key) {
                            let resolved = &mut refs[*out_idx];
                            resolved.naddr = event_naddr(ev);
                            resolved.coord = event_coord(ev);
                            apply_event(resolved, ev, false, *display_given);
                        }
                    }
                }
            }
        }

        out
    }

    /// The per-ref resolution loop for one item. Sibling lookups run over
    /// `base` (the publication's shared, request-scoped index) chained with
    /// `draft` (this item's inline draft sections). Unresolved wiki topics
    /// are deferred into the request-scoped `deferred_wiki` instead of
    /// flushing per item.
    #[allow(clippy::too_many_arguments)]
    async fn resolve_item_refs(
        &self,
        content: &str,
        refs: &[crate::nostrdown::NostrdownRef],
        base: &[SiblingEntry],
        draft: &[SiblingEntry],
        item_key: &str,
        author: Option<&str>,
        deferred_wiki: &mut Vec<(String, usize, String, bool, Option<String>)>,
    ) -> Vec<crate::nostrdown::ResolvedRef> {
        use crate::nostrdown::{self, RefKind};

        let find_sibling = |pred: &dyn Fn(&&SiblingEntry) -> bool| {
            base.iter().chain(draft.iter()).find(pred)
        };

        let mut out = Vec::with_capacity(refs.len());
        for r in refs {
            let (start, end) = r.utf16_span(content);
            let display_given = r.display.is_some();
            let mut resolved = nostrdown::ResolvedRef {
                kind: r.kind,
                start,
                end,
                target: r.target.clone(),
                label: r.display.clone().unwrap_or_else(|| r.raw_target.clone()),
                found: false,
                pending: false,
                naddr: None,
                coord: None,
                event_id: None,
                event_kind: None,
                content: None,
                title: None,
                summary: None,
                image: None,
                author: None,
                author_pubkey: None,
                created_at: None,
            };

            match r.kind {
                RefKind::Ref if r.is_entity => {
                    // `{{ref:naddr…}}` / `{{ref:kind:pk:d}}` / `{{ref:nevent…}}`
                    // — the *target form* sets the scope (decided 2026-09-15):
                    // a slug is a handle inside the document, an entity is a
                    // pointer that may go anywhere. Resolve sibling-first — an
                    // naddr addressing a section or nested index of the
                    // containing document (or draft) is an internal link the
                    // reader navigates in place — else as a direct event link,
                    // exactly like an entity wikilink (LocalOnly: a not-local
                    // event comes back `pending`). Pubkey match is tolerant:
                    // draft siblings carry none.
                    let mut sibling = false;
                    if let Ok(crate::nip19::Decoded::Naddr {
                        kind_int,
                        pubkey,
                        d_tag,
                        ..
                    }) = crate::nip19::decode(&r.target)
                    {
                        if let Some(s) = find_sibling(&|s: &&SiblingEntry| {
                            s.addr.kind == kind_int as u64
                                && s.addr.d_tag == d_tag
                                && (s.addr.pubkey.is_empty()
                                    || pubkey.is_empty()
                                    || s.addr.pubkey == pubkey)
                        }) {
                            s.fill(&mut resolved, false, display_given);
                            sibling = true;
                        }
                    }
                    if !sibling {
                        self.fill_from_entity(
                            &r.target,
                            &mut resolved,
                            false,
                            display_given,
                            FetchPolicy::LocalOnly,
                        )
                        .await;
                    }
                    truncate_entity_label(&mut resolved, display_given);
                }
                RefKind::Ref => {
                    if let Some(s) = find_sibling(&|s: &&SiblingEntry| s.matches(&r.target)) {
                        // The TOC lists this sibling, so the link is valid even
                        // when its event isn't local.
                        s.fill(&mut resolved, false, display_given);
                    }
                }
                RefKind::Embed if !r.is_entity => {
                    if let Some(s) = find_sibling(&|s: &&SiblingEntry| s.matches(&r.target)) {
                        s.fill(&mut resolved, true, display_given);
                    }
                }
                RefKind::Embed => {
                    // Entity embeds resolve as a *local* read so resolve never
                    // blocks on relays; a not-local event comes back `pending` and
                    // the card fetches it (auto in Auto mode, click in Confirm).
                    self.fill_from_entity(
                        &r.target,
                        &mut resolved,
                        true,
                        display_given,
                        FetchPolicy::LocalOnly,
                    )
                    .await;
                }
                RefKind::Wiki if r.is_entity => {
                    // `[[naddr…][My Doc]]` / `{{wiki:nevent…}}` — a pasted
                    // NIP-19 entity resolves as a direct event link.
                    self.fill_from_entity(
                        &r.target,
                        &mut resolved,
                        false,
                        display_given,
                        FetchPolicy::LocalOnly,
                    )
                    .await;
                    truncate_entity_label(&mut resolved, display_given);
                }
                RefKind::Wiki => {
                    // Document-local first: a wikilink whose topic names a
                    // sibling section (of the draft or the containing
                    // publication) is an internal link — the author referencing
                    // their own section title beats a same-named global topic.
                    if let Some(s) = find_sibling(&|s: &&SiblingEntry| s.matches(&r.target)) {
                        s.fill(&mut resolved, false, display_given);
                    } else {
                        // Global topic lookup — deferred so every unresolved
                        // topic in the whole REQUEST goes out as one batched
                        // query after all items resolve, not per topic (a
                        // Wikipedia-derived article carries 100+ wikilinks;
                        // serial fetches stalled resolve for minutes) and not
                        // per item (a 20-section reader batch used to flush
                        // 20 times).
                        deferred_wiki.push((
                            item_key.to_string(),
                            out.len(),
                            r.target.clone(),
                            display_given,
                            author.map(str::to_string),
                        ));
                    }
                }
                RefKind::Slot => {
                    // Block-level transclude of a 30040/30041 — resolve only the
                    // *header* (title / summary / cover), not the body: a slot adds
                    // the whole work as a child node of the index (one a-tag emitted
                    // by the compose path), so the preview is a lightweight card, not
                    // a content transclusion. `want_content: false` keeps it cheap.
                    if r.is_entity {
                        self.fill_from_entity(
                            &r.target,
                            &mut resolved,
                            false,
                            display_given,
                            FetchPolicy::LocalOnly,
                        )
                        .await;
                    } else if let Some(s) =
                        find_sibling(&|s: &&SiblingEntry| s.matches(&r.target))
                    {
                        s.fill(&mut resolved, false, display_given);
                    }
                }
                RefKind::Mention => {
                    // Resolve the kind-0 profile for the handle; the entity is
                    // always valid so `found` is set even with no local profile.
                    // Renders inline as `@handle` (the web prepends the `@`); a
                    // click navigates to the profile via `event_kind == 0`.
                    self.fill_from_entity(
                        &r.target,
                        &mut resolved,
                        false,
                        display_given,
                        FetchPolicy::LocalOnly,
                    )
                    .await;
                    truncate_entity_label(&mut resolved, display_given);
                }
                RefKind::Quote => {
                    // Resolve the source for attribution only (title/author/coord);
                    // the quoted body is the inline `|text`, not the source content.
                    if r.is_entity {
                        self.fill_from_entity(
                            &r.target,
                            &mut resolved,
                            false,
                            true,
                            FetchPolicy::LocalOnly,
                        )
                        .await;
                    }
                    // Header falls back to a kind name (not the long excerpt) when
                    // the source has no title / isn't local.
                    resolved.label = r.raw_target.clone();
                    resolved.content = r.display.clone();
                }
            }

            out.push(resolved);
        }
        out
    }

    /// Force-fetch a single `embed` entity (naddr/nevent/note) and return its
    /// filled [`ResolvedRef`]. This is the card's "fetch from search relays"
    /// action: it resolves with `FetchAlways`, so in Confirm mode it routes
    /// through the network-intent flow (the confirm modal), and aims at the
    /// search relay set. On success `pending` clears and the card fills with the
    /// fetched event's title/content; if the relays had nothing it stays pending.
    pub async fn fetch_entity_ref(
        &self,
        entity: &str,
        want_content: bool,
    ) -> crate::nostrdown::ResolvedRef {
        use crate::nostrdown::RefKind;
        let mut resolved = crate::nostrdown::ResolvedRef {
            kind: RefKind::Embed,
            start: 0,
            end: 0,
            target: entity.to_string(),
            label: entity.to_string(),
            found: false,
            pending: false,
            naddr: None,
            coord: None,
            event_id: None,
            event_kind: None,
            content: None,
            title: None,
            summary: None,
            image: None,
            author: None,
            author_pubkey: None,
            created_at: None,
        };
        self.fill_from_entity(entity, &mut resolved, want_content, false, FetchPolicy::FetchAlways)
            .await;
        resolved
    }

    /// Resolve an `embed:` whose target is a bech32 NIP-19 entity.
    async fn fill_from_entity(
        &self,
        entity: &str,
        resolved: &mut crate::nostrdown::ResolvedRef,
        want_content: bool,
        display_given: bool,
        policy: FetchPolicy,
    ) {
        use crate::nip19::Decoded;
        let Ok(decoded) = crate::nip19::decode(entity) else {
            return;
        };
        match decoded {
            Decoded::Naddr {
                kind_int,
                pubkey,
                d_tag,
                relays,
            } => {
                resolved.naddr = crate::nip19::encode_naddr(kind_int, &pubkey, &d_tag, &relays)
                    .ok()
                    .or_else(|| Some(entity.to_string()));
                resolved.event_kind = Some(kind_int as u64);
                let addr = NAddr::new(kind_int as u64, &pubkey, &d_tag);
                resolved.coord = Some(addr.to_a_tag());
                // Route through `get_events` (not `get_addressable`) so a
                // FetchAlways fetch goes through the Confirm intent flow.
                // No override: the engine composes the set from the
                // filter's kind — the read relays plus the search relays
                // serving it (mercury for publication/wiki kinds by
                // default).
                let over: Option<&[String]> = None;
                let filter = serde_json::json!({
                    "kinds": [kind_int], "authors": [pubkey], "#d": [d_tag], "limit": 1,
                });
                let ev = self
                    .engine
                    .get_events(vec![filter], policy, over)
                    .await
                    .ok()
                    .and_then(|r| r.events.into_iter().next());
                if let Some(ev) = ev {
                    apply_event(resolved, &ev, want_content, display_given);
                } else {
                    // Address is valid; the event just isn't local yet — the card
                    // offers a relay fetch.
                    resolved.found = true;
                    resolved.pending = true;
                }
            }
            Decoded::Nevent { event_id, .. } | Decoded::Note { event_id } => {
                resolved.naddr = Some(entity.to_string());
                resolved.event_id = Some(event_id.clone());
                // An id lookup names no kind, so claims can't route it —
                // the read set is the right target (was: the mislabeled
                // `search` class).
                let over = None;
                let filter = serde_json::json!({ "ids": [event_id], "limit": 1 });
                let ev = self
                    .engine
                    .get_events(vec![filter], policy, over)
                    .await
                    .ok()
                    .and_then(|r| r.events.into_iter().next());
                if let Some(ev) = ev {
                    apply_event(resolved, &ev, want_content, display_given);
                } else {
                    // Valid event id, just not local yet.
                    resolved.found = true;
                    resolved.pending = true;
                }
            }
            // A user embed — resolve the kind-0 profile into a card (name +
            // picture + bio). The npub is valid even if the profile isn't local.
            Decoded::Npub { pubkey } | Decoded::Nprofile { pubkey, .. } => {
                resolved.naddr = Some(entity.to_string());
                resolved.event_kind = Some(0);
                resolved.author_pubkey = Some(pubkey.clone());
                resolved.found = true;
                let filter = serde_json::json!({ "kinds": [0], "authors": [pubkey], "limit": 1 });
                if let Ok(resp) = self.engine.get_events(vec![filter], policy, None).await {
                    if let Some(ev) = resp.events.into_iter().next() {
                        let content = ev.get("content").and_then(Value::as_str).unwrap_or("");
                        let created = ev.get("created_at").and_then(Value::as_u64).unwrap_or(0);
                        if let Some(meta) =
                            crate::user_data::Metadata::from_event_content(content, created)
                        {
                            if !display_given {
                                if let Some(name) = meta.display_name() {
                                    resolved.label = name.to_string();
                                }
                            }
                            resolved.title = meta.display_name().map(str::to_string);
                            resolved.summary = meta
                                .about
                                .filter(|a| !a.is_empty())
                                .map(|a| cap_chars(&a, 280));
                            resolved.image = meta.picture.filter(|p| !p.is_empty());
                        }
                    }
                }
            }
        }
    }

    /// Find the definitional events for a batch of `wiki:` topics, in ONE query
    /// per chunk (not one per topic — a Wikipedia-derived article carries 100+
    /// wikilinks, and serial relay REQs stalled resolve for minutes).
    ///
    /// Global wikilinks resolve to kind-30818 wiki articles ONLY, whose `d`
    /// tag *is* the topic name (decided 2026-08-12 —
    /// `docs/zettel/decision-wikilinks-30818-only.org`). The former fallback
    /// to 30040/30041 by `T` title-slug was dropped: section
    /// cross-referencing is `ref:`/sibling territory, and linking prose to
    /// arbitrary non-wiki events is embed/semantic territory — a global
    /// title-slug match made any same-titled section anywhere a link target.
    /// Per topic: prefers the given author, then the most recent.
    async fn find_wiki_events(
        &self,
        topics: &[String],
        author: Option<&str>,
        policy: FetchPolicy,
        relays: Option<&[String]>,
        mode_confirm: bool,
    ) -> std::collections::HashMap<String, Value> {
        use std::collections::hash_map::Entry;
        let score = |e: &Value| -> (u8, i64) {
            let author_match = author
                .map(|a| e.get("pubkey").and_then(Value::as_str) == Some(a))
                .unwrap_or(false);
            let created = e.get("created_at").and_then(Value::as_i64).unwrap_or(0);
            (author_match as u8, created)
        };
        // Wikilinks resolve to 30818 only. With no explicit `relays`
        // override the engine composes the set from that kind: the read
        // relays plus the search relays serving 30818. See
        // `docs/zettel/idea-relay-kind-routing.org`.
        let mut best: std::collections::HashMap<String, Value> = std::collections::HashMap::new();
        // Merge one query pass's events into `best`, scored per topic.
        // Chunked so a link-dense article can't mint a filter with hundreds
        // of tag values (relays commonly cap filter array sizes). The
        // generous limit keeps LocalFirst's local-hit short-circuit from
        // firing when only a few topics are known locally — it only skips
        // the relay when local results alone reach the limit.
        async fn pass(
            this: &PublicationEngine<'_>,
            topics: &[String],
            policy: FetchPolicy,
            relays: Option<&[String]>,
            mode_confirm: bool,
            score: &(dyn Fn(&Value) -> (u8, i64) + Sync),
            best: &mut std::collections::HashMap<String, Value>,
        ) {
            use futures::stream::StreamExt;
            // Chunks run bounded-concurrent: a 300-topic article is 6 chunks,
            // and a slow relay costs ~5 s per REQ — sequentially that was the
            // whole pass at 30 s wall; concurrent it's one relay-timeout.
            let chunk_results: Vec<(Vec<String>, Vec<Value>)> =
                futures::stream::iter(topics.chunks(50).map(<[String]>::to_vec))
                    .map(|chunk| {
                        let relays = relays.map(<[String]>::to_vec);
                        async move {
                            let filters = vec![serde_json::json!({
                                "kinds": [30818], "#d": &chunk, "limit": 500
                            })];
                            let events = this
                                .engine
                                .get_events_with_options(
                                    filters,
                                    policy,
                                    relays.as_deref(),
                                    mode_confirm,
                                )
                                .await
                                .map(|r| r.events)
                                .unwrap_or_default();
                            (chunk, events)
                        }
                    })
                    .buffer_unordered(4)
                    .collect()
                    .await;
            for (chunk, events) in chunk_results {
                for e in events {
                    // A 30818's `d` tag IS the topic (stored slug-normalized).
                    let handles: Vec<String> = e
                        .get("tags")
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                        .filter_map(|t| {
                            let t = t.as_array()?;
                            if t.first()?.as_str()? != "d" {
                                return None;
                            }
                            t.get(1)?.as_str().map(str::to_string)
                        })
                        .filter(|h| chunk.contains(h))
                        .collect();
                    for h in handles {
                        match best.entry(h) {
                            Entry::Vacant(v) => {
                                v.insert(e.clone());
                            }
                            Entry::Occupied(mut o) => {
                                if score(&e) > score(o.get()) {
                                    o.insert(e.clone());
                                }
                            }
                        }
                    }
                }
            }
        }

        // Pass 1: local, always — a topic ingested since a recorded miss
        // still resolves immediately.
        pass(
            self,
            topics,
            FetchPolicy::LocalOnly,
            None,
            false,
            &score,
            &mut best,
        )
        .await;
        if matches!(policy, FetchPolicy::LocalOnly) {
            return best;
        }

        // Pass 2: relay-reaching, only for topics the local pass left
        // unresolved — minus those under a fresh negative memo (unless the
        // user explicitly asked, mode_confirm). Mirrors the
        // unreachable-sections TTL: without this, every resolve pass
        // re-reached relays for the same permanently-missing topics.
        let unresolved: Vec<String> = topics
            .iter()
            .filter(|t| !best.contains_key(*t))
            .cloned()
            .collect();
        let to_fetch = if mode_confirm {
            unresolved
        } else {
            self.engine.filter_fresh_wiki_misses(unresolved)
        };
        if to_fetch.is_empty() {
            return best;
        }
        pass(self, &to_fetch, policy, relays, mode_confirm, &score, &mut best).await;

        // Record what the relays didn't have — but only when the pass could
        // actually reach them (offline mode downgrades to local silently).
        if mode_confirm || self.engine.is_auto() {
            let still_missing: Vec<String> = to_fetch
                .into_iter()
                .filter(|t| !best.contains_key(t))
                .collect();
            self.engine.record_wiki_misses(&still_missing);
        }
        best
    }
}

/// One section/index in a publication, loaded and indexed by the human handles
/// (title-slug + literal d-tag) a `{{ref:slug}}` might use to address it.
struct SiblingEntry {
    addr: NAddr,
    event: Option<Value>,
    slugs: Vec<String>,
    /// Human title for entries that have no loaded event (draft siblings) — so
    /// the preview can still render a titled, resolved card. `None` for db-loaded
    /// siblings, whose title comes from [`apply_event`].
    title: Option<String>,
}

impl SiblingEntry {
    /// Does `target` name this sibling (by any of its handles)?
    fn matches(&self, target: &str) -> bool {
        self.slugs.iter().any(|s| s == target)
    }

    /// Stamp this sibling onto a resolved ref: address, kind, and — if its event
    /// is loaded — title/content via [`apply_event`]. A draft sibling (no event)
    /// still resolves: it carries its title so the card isn't blank, but no real
    /// naddr/coord (the section isn't published yet).
    fn fill(&self, resolved: &mut crate::nostrdown::ResolvedRef, want_content: bool, display_given: bool) {
        resolved.found = true;
        resolved.naddr = crate::nip19::naddr_from_a_tag(&self.addr.to_a_tag(), &[]).ok();
        resolved.coord = Some(self.addr.to_a_tag());
        resolved.event_kind = Some(self.addr.kind);
        if let Some(ev) = &self.event {
            apply_event(resolved, ev, want_content, display_given);
        } else if let Some(t) = self.title.as_deref().filter(|t| !t.is_empty()) {
            resolved.title = Some(t.to_string());
            if !display_given {
                resolved.label = t.to_string();
            }
        }
    }
}

/// A section of an unsigned, in-composer draft, passed inline to
/// [`PublicationEngine::resolve_refs`] so `{{ref:slug}}` resolves in the
/// draft-reader preview before anything is published. `d_tag` is the section's
/// synthetic id; `title` supplies the human slug + the card label.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct DraftSibling {
    #[serde(default)]
    pub title: Option<String>,
    pub d_tag: String,
}

/// No local event → the label is still the raw bech32 entity; show a truncated
/// `naddr1abcd…wxyz` rather than the full 63+-char string. A resolved title or
/// explicit `|display` already replaced it and is left alone.
fn truncate_entity_label(resolved: &mut crate::nostrdown::ResolvedRef, display_given: bool) {
    if !display_given && resolved.title.is_none() && resolved.label.len() > 20 {
        let l = &resolved.label;
        resolved.label = format!("{}…{}", &l[..10], &l[l.len() - 4..]);
    }
}

/// Both slug forms of a human title, appended to a sibling's handle list.
/// Parsed `{{ref:}}`/`[[wiki]]` targets arrive NIP-54-normalized
/// ([`crate::nostrdown::normalize`], punctuation dropped: `aesops-fables`) while
/// d-tags/`T` tags are minted with [`ComposeState::generate_d_tag`] (punctuation
/// → `-`: `aesop-s-fables`) — the two diverge on punctuated titles, so a
/// sibling answers to either.
fn push_title_slugs(slugs: &mut Vec<String>, title: &str) {
    for slug in [
        crate::publication::compose::ComposeState::generate_d_tag(title),
        crate::nostrdown::normalize(title),
    ] {
        if !slug.is_empty() && !slugs.contains(&slug) {
            slugs.push(slug);
        }
    }
}

/// One item of a [`PublicationEngine::resolve_refs_batch`] request — a
/// section's content plus the context its refs resolve against. Mirrors the
/// API's `ResolveNostrdownItem`.
#[derive(Debug, Clone)]
pub struct ResolveItem {
    /// Echo key the response map is unpacked by (typically the section addr).
    pub key: String,
    pub content: String,
    /// Containing 30040 coordinate (`"30040:pubkey:dtag"`), if known.
    pub publication: Option<String>,
    /// This content's own coordinate — used to derive `publication` by
    /// reverse a-tag lookup when it isn't given.
    pub coord: Option<String>,
    /// Preferred author (hex) for `wiki:` candidate ranking.
    pub author: Option<String>,
    /// Inline draft sections (composer preview) — see [`DraftSibling`].
    pub siblings: Vec<DraftSibling>,
    /// The kind of the event this content belongs to — picks the reference
    /// syntax ([`crate::nostrdown::RefSyntax::for_kind`]). Absent → the
    /// kind of `coord`, else documents' (nostrdown + NIP-27).
    pub kind: Option<u32>,
}

/// Build the sibling index for a loaded publication tree — every section and
/// nested index, tagged with its human handles (title-slug plus literal
/// d-tag) so `{{ref:slug}}` / slug `{{embed:slug}}` can match. Pure: reads
/// the events the tree load already holds; nothing is re-queried. Sections
/// that failed to load still contribute their d-tag handle (the TOC lists
/// them, so the link is valid even when the event isn't local — the same
/// degradation the old per-node re-query produced).
fn collect_sibling_entries(pubn: &Publication) -> Vec<SiblingEntry> {
    fn entry_for(addr: &NAddr, event: Option<&Value>) -> SiblingEntry {
        let mut slugs = vec![addr.d_tag.clone()];
        // `{{ref:}}` targets arrive NIP-54-normalized (lowercased, `_` → `-`,
        // trailing `-` trimmed), so a mixed-case nanoid d-tag never matches
        // its literal form. Index the normalized d-tag as a handle too — the
        // kasten root (`{{ref:<root d-tag>|Index}}`) and dangling/collision
        // refs by d-tag depend on it.
        let nd = crate::nostrdown::normalize(&addr.d_tag);
        if !nd.is_empty() && nd != addr.d_tag {
            slugs.push(nd);
        }
        if let Some(ev) = event {
            if let Some(t) = first_tag_value(ev, "T").filter(|t| !t.is_empty()) {
                slugs.push(t);
            }
            if let Some(title) = first_tag_value(ev, "title") {
                push_title_slugs(&mut slugs, &title);
            }
        }
        SiblingEntry {
            addr: addr.clone(),
            event: event.cloned(),
            slugs,
            title: None,
        }
    }
    fn walk(pubn: &Publication, out: &mut Vec<SiblingEntry>) {
        for child in pubn.children() {
            match child {
                Child::Section(s) => out.push(entry_for(&s.addr, s.event.data())),
                Child::Nested(nested) => {
                    out.push(entry_for(&nested.addr, nested.index.data()));
                    walk(nested, out);
                }
            }
        }
    }
    // The publication's own address is a sibling too: a section may
    // reference its containing work ("see the index"), and self-contained
    // publications (e.g. a kasten) link the root from every Related list.
    let mut out = vec![entry_for(&pubn.addr, pubn.index.data())];
    walk(pubn, &mut out);
    out
}

/// First value of the `name` tag on `event`, if present.
fn first_tag_value(event: &Value, name: &str) -> Option<String> {
    event.get("tags")?.as_array()?.iter().find_map(|t| {
        let a = t.as_array()?;
        if a.first()?.as_str()? == name {
            a.get(1)?.as_str().map(str::to_string)
        } else {
            None
        }
    })
}

/// Build an `naddr` for an addressable `event` from its kind/pubkey/`d` tag.
fn event_naddr(event: &Value) -> Option<String> {
    let kind = event.get("kind")?.as_u64()? as u32;
    let pubkey = event.get("pubkey")?.as_str()?;
    let d_tag = first_tag_value(event, "d").unwrap_or_default();
    crate::nip19::encode_naddr(kind, pubkey, &d_tag, &[]).ok()
}

/// Build a `"kind:pubkey:dtag"` coordinate for an addressable `event`.
fn event_coord(event: &Value) -> Option<String> {
    let kind = event.get("kind")?.as_u64()?;
    let pubkey = event.get("pubkey")?.as_str()?;
    let d_tag = first_tag_value(event, "d").unwrap_or_default();
    Some(format!("{kind}:{pubkey}:{d_tag}"))
}

/// Stamp a resolved event onto `resolved`: mark found, capture kind, lift the
/// title into `label` (unless an explicit display was given), and — for embeds —
/// pull in the content to transclude.
fn apply_event(
    resolved: &mut crate::nostrdown::ResolvedRef,
    event: &Value,
    want_content: bool,
    display_given: bool,
) {
    resolved.found = true;
    if let Some(kind) = event.get("kind").and_then(Value::as_u64) {
        resolved.event_kind = Some(kind);
    }
    let title = first_tag_value(event, "title").filter(|t| !t.is_empty());
    if !display_given {
        if let Some(t) = &title {
            resolved.label = t.clone();
        }
    }
    // Preview metadata for the editor card.
    resolved.title = title;
    resolved.summary = first_tag_value(event, "summary")
        .or_else(|| first_tag_value(event, "description"))
        .filter(|s| !s.is_empty())
        .map(|s| cap_chars(&s, 280))
        // A definition (a `t: definition` 30041, the vocabulary answer)
        // carries no summary tag; its hover card wants the sense it gives,
        // so the first sentence of its content stands in.
        .or_else(|| {
            if crate::publication::insertion::is_definition(event) {
                event.get("content").and_then(Value::as_str).and_then(first_sentence)
            } else {
                None
            }
        });
    resolved.author = first_tag_value(event, "author").filter(|a| !a.is_empty());
    resolved.image = first_tag_value(event, "image")
        .or_else(|| first_tag_value(event, "thumb"))
        .filter(|s| !s.is_empty());
    resolved.author_pubkey = event
        .get("pubkey")
        .and_then(Value::as_str)
        .map(str::to_string);
    resolved.created_at = event.get("created_at").and_then(Value::as_u64);
    if want_content {
        resolved.content = event
            .get("content")
            .and_then(Value::as_str)
            .map(str::to_string);
    }
}

/// The first sentence of `content` (up to the first `.`, `!` or `?` that ends
/// a word, or the first blank line), whitespace collapsed, capped at 280
/// chars. `None` when there is no prose.
fn first_sentence(content: &str) -> Option<String> {
    let para = content.trim().split("\n\n").next().unwrap_or("").trim();
    if para.is_empty() {
        return None;
    }
    let mut end = para.len();
    let bytes = para.as_bytes();
    for (i, b) in bytes.iter().enumerate() {
        if matches!(b, b'.' | b'!' | b'?') && (i + 1 == bytes.len() || bytes[i + 1].is_ascii_whitespace()) {
            end = i + 1;
            break;
        }
    }
    let one: String = para[..end].split_whitespace().collect::<Vec<_>>().join(" ");
    if one.is_empty() {
        None
    } else {
        Some(cap_chars(&one, 280))
    }
}

/// Truncate `s` to at most `max` chars on a char boundary, appending `…`.
fn cap_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max).collect();
    out.push('…');
    out
}

// --- Event Building for Local Creation ---

use crate::publication::compose::{ComposeState, SectionCompose};
use sha2::{Sha256, Digest};

/// Build unsigned publication events from compose state
///
/// Returns (publication_event, section_events) as JSON values.
/// The events have proper structure with calculated IDs but placeholder signatures.
/// Use `build_signed_publication_events` for events that can be stored in nostrdb.
pub fn build_publication_events(
    compose: &mut ComposeState,
    pubkey: &str,
) -> (Value, Vec<Value>) {
    build_publication_events_internal(compose, pubkey, None)
}

/// Build a single *atomic* addressable event — NIP-23 long-form (`30023`),
/// NIP-54 wiki (`30818`), or any custom replaceable kind — from a
/// title/content/tags triple. Unlike the 30040/30041 publication graph this
/// emits ONE event whose `.content` is the whole body; the composer routes
/// here when the user picks a non-`30040` kind from the mode dropdown.
///
/// The `d` tag reuses a caller-supplied identifier (republish / resume) or,
/// failing that, a normalized title slug — matching NIP-54's `d`-tag rules so
/// a wiki article collates with others on the same subject. `secret_hex` signs
/// in-process (`Some`) or leaves a placeholder sig for preview (`None`).
#[allow(clippy::too_many_arguments)]
pub fn build_atomic_event(
    kind: u32,
    title: &str,
    content: &str,
    tags: &[crate::publication::compose::TagEntry],
    d_tag: Option<&str>,
    pubkey: &str,
    timestamp: u64,
    secret_hex: Option<&str>,
) -> Value {
    use serde_json::json;

    let d = article::atomic_identifier(kind, title, d_tag, tags);

    let mut ev_tags: Vec<Value> = vec![json!(["d", d])];
    if !title.is_empty() {
        ev_tags.push(json!(["title", title]));
    }
    for tag_vec in ComposeState::tags_to_nostr_format(tags) {
        if tag_vec[0] != "d" {
            ev_tags.push(serde_json::to_value(tag_vec).unwrap_or(json!([])));
        }
    }

    tree_emit::sign_event(kind as u64, pubkey, timestamp, &ev_tags, content, secret_hex)
}

/// Signer-routed counterpart to [`build_atomic_event`]: build the event
/// unsigned (placeholder sig), then re-sign it through the active `Signer` so
/// the atomic-publish path is source-agnostic (engine / NIP-07 / NIP-46), just
/// like the publication-graph path.
pub async fn build_signed_atomic_event_via_signer(
    kind: u32,
    title: &str,
    content: &str,
    tags: &[crate::publication::compose::TagEntry],
    d_tag: Option<&str>,
    pubkey: &str,
    signer: &dyn crate::signing::Signer,
) -> std::result::Result<Value, crate::signing::SigningError> {
    use std::time::{SystemTime, UNIX_EPOCH};

    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);

    let unsigned = build_atomic_event(kind, title, content, tags, d_tag, pubkey, timestamp, None);
    resign_value_through_signer(&unsigned, pubkey, timestamp as i64, signer).await
}

/// Build publication events with proper Schnorr signatures using the
/// engine's in-process key material directly. Kept for the synchronous / test
/// paths that don't need to route through the SigningController; live
/// HTTP publish goes through `build_signed_publication_events_via_signer`.
pub fn build_signed_publication_events(
    compose: &mut ComposeState,
    pubkey: &str,
    secret_hex: &str,
) -> (Value, Vec<Value>) {
    build_publication_events_internal(compose, pubkey, Some(secret_hex))
}

/// Build publication events through a `Signer`. Each section + the
/// 30040 index is constructed as an `EventTemplate` and signed via
/// `signer.sign(...)`. This is the path that supports external signers
/// (NIP-07 / NIP-46): every per-event sig round-trips through whatever
/// the active source is.
///
/// `pubkey` must match the signer's active source pubkey. The signer
/// re-checks via `template.pubkey` and refuses on mismatch.
pub async fn build_signed_publication_events_via_signer(
    compose: &mut ComposeState,
    pubkey: &str,
    signer: &dyn crate::signing::Signer,
) -> std::result::Result<(Value, Vec<Value>), crate::signing::SigningError> {
    use crate::signing::EventTemplate;
    use std::time::{SystemTime, UNIX_EPOCH};

    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);

    let pubkey = pubkey.to_string();
    let is_nested = compose.sections.iter().any(|s| s.level > 2);

    // Nested path: reuse the in-process emitter to build unsigned events
    // (placeholder sigs), then re-sign each through the external signer.
    // This keeps the recursive tag-graph logic in one place.
    if is_nested {
        let pub_d_tag = compose.publication_d_tag();
        let (root_unsigned, children_unsigned) = tree_emit::build_nested_publication_events(
            compose,
            &pub_d_tag,
            &pubkey,
            timestamp as u64,
            DEFAULT_PARSE_LEVEL,
            None, // placeholder sig — we re-sign below
        );

        // Re-sign each child event through the external signer (e.g.
        // NIP-07 / NIP-46). The Value already carries the correct tags
        // and content; we just need a fresh sig over the canonical hash.
        let mut signed_children = Vec::with_capacity(children_unsigned.len());
        for ev in children_unsigned {
            let signed = resign_value_through_signer(&ev, &pubkey, timestamp, signer).await?;
            signed_children.push(signed);
        }
        let pub_event =
            resign_value_through_signer(&root_unsigned, &pubkey, timestamp, signer).await?;

        return Ok((pub_event, signed_children));
    }

    // Flat path (unchanged): per-section template signed in sequence,
    // then the single 30040 index.
    let mut section_events = Vec::new();
    for i in 0..compose.sections.len() {
        let section_d_tag = compose.section_d_tag(i);
        let section = &compose.sections[i];
        let section_title = section.title.clone();
        let section_content = section.content.clone();
        let section_tags = section.tags.clone();

        let mut tags: Vec<Vec<String>> = vec![vec!["d".into(), section_d_tag.clone()]];
        if !section_title.is_empty() {
            // `title` = display; `T` = indexable title for search/discovery.
            tags.push(vec!["title".into(), section_title.clone()]);
            tags.push(vec!["T".into(), ComposeState::generate_d_tag(&section_title)]);
        }
        let custom_tags = ComposeState::tags_to_nostr_format(&section_tags);
        let n_tags = ComposeState::author_n_tags(&custom_tags);
        tags.extend(custom_tags);
        tags.extend(n_tags);
        // The `m` MIME tag, from `format` when the author set one (Markdown
        // otherwise) — a single-letter tag any client can filter on.
        if !tags.iter().any(|t| t.first().map(String::as_str) == Some("m")) {
            let mode = crate::tree::node::ContentMode::from_tags(&tags).unwrap_or_default();
            tags.push(vec!["m".to_string(), mode.mimetype().to_string()]);
        }
        // What the section references, as tags: `r` for every web URL in
        // the text, `w`/`ref`/`a`/`q`/`p` for nostrdown — the same emission
        // the in-process builders make (`build_section_event_internal`,
        // `tree_emit`). Author-supplied tags win on duplicates.
        for t in crate::nostrdown::reference_tags(&section_content) {
            if !tags.iter().any(|x| x[0] == t[0] && x.get(1) == t.get(1)) {
                tags.push(t);
            }
        }

        let template = EventTemplate {
            kind: KIND_PUBLICATION_SECTION as u32,
            created_at: timestamp,
            tags,
            content: section_content,
            pubkey: Some(pubkey.clone()),
        };
        let signed = signer.sign(template).await?;
        section_events.push(signed);
    }

    // Index event references each section by `a` tag.
    let pub_d_tag = compose.publication_d_tag();
    let mut tags: Vec<Vec<String>> = vec![vec!["d".into(), pub_d_tag]];
    if !compose.title.is_empty() {
        // `title` = display; `T` = indexable title for search/discovery.
        tags.push(vec!["title".into(), compose.title.clone()]);
        tags.push(vec!["T".into(), ComposeState::generate_d_tag(&compose.title)]);
    }
    let custom_tags = ComposeState::tags_to_nostr_format(&compose.tags);
    let n_tags = ComposeState::author_n_tags(&custom_tags);
    tags.extend(custom_tags);
    tags.extend(n_tags);
    for i in 0..compose.sections.len() {
        let section_d_tag = compose.section_d_tag(i);
        let a_tag_value = format!("{}:{}:{}", KIND_PUBLICATION_SECTION, pubkey, section_d_tag);
        tags.push(vec!["a".into(), a_tag_value, "".into()]);
    }
    tags.push(vec!["auto-update".into(), compose.auto_update.as_str().into()]);

    let template = EventTemplate {
        kind: KIND_PUBLICATION_INDEX as u32,
        created_at: timestamp,
        tags,
        content: String::new(),
        pubkey: Some(pubkey.clone()),
    };
    let pub_event = signer.sign(template).await?;

    Ok((pub_event, section_events))
}

/// Take an event `Value` built by `tree_emit` (which has a placeholder
/// signature) and re-sign it through the external `Signer`. Used by the
/// nested-graph path of the signer-routed publish so the recursive
/// tag-emission logic lives in one place.
async fn resign_value_through_signer(
    ev: &Value,
    expected_pubkey: &str,
    created_at: i64,
    signer: &dyn crate::signing::Signer,
) -> std::result::Result<Value, crate::signing::SigningError> {
    use crate::signing::EventTemplate;

    // The Value built by tree_emit has kind/tags/content shaped exactly
    // for hashing. Convert to a template the signer can consume.
    let kind = ev.get("kind").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    let content = ev
        .get("content")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let tags: Vec<Vec<String>> = ev
        .get("tags")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .map(|tag| {
                    tag.as_array()
                        .map(|inner| {
                            inner
                                .iter()
                                .map(|v| v.as_str().unwrap_or("").to_string())
                                .collect()
                        })
                        .unwrap_or_default()
                })
                .collect()
        })
        .unwrap_or_default();

    let template = EventTemplate {
        kind,
        created_at,
        tags,
        content,
        pubkey: Some(expected_pubkey.to_string()),
    };
    signer.sign(template).await
}

/// Block-composition counterpart to [`build_signed_publication_events_via_signer`].
///
/// Builds the full 30040/30041 block graph *unsigned* (placeholder sigs) via
/// [`build_block_publication_events`] — reusing the canonical fork/import tag
/// and coordinate logic in one place — then re-signs every event through the
/// external `Signer`. Like the flat/nested publish path, this makes the block
/// publish source-agnostic: engine in-process, NIP-07, or NIP-46 all work
/// through the same `SigningController`, instead of the old handler's
/// engine-host-only secret hunt (which silently produced unsigned events for
/// NIP-07 users).
///
/// Re-signing is reference-safe: `a` tags address sections by
/// `kind:pubkey:d_tag` coordinate (deterministic from the compose state), not
/// by event id or timestamp, so a fresh `created_at`/sig never breaks the
/// index→section links.
pub async fn build_signed_block_publication_events_via_signer(
    state: &mut ComposeBlockState,
    pubkey: &str,
    signer: &dyn crate::signing::Signer,
) -> std::result::Result<(Value, Vec<Value>), crate::signing::SigningError> {
    use std::time::{SystemTime, UNIX_EPOCH};

    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);

    // Build the unsigned graph (None secret → placeholder sigs), then re-sign
    // each event through the signer. All signed events share `timestamp`.
    let (pub_unsigned, sections_unsigned) = build_block_publication_events(state, pubkey, None);

    let mut signed_sections = Vec::with_capacity(sections_unsigned.len());
    for ev in &sections_unsigned {
        signed_sections.push(resign_value_through_signer(ev, pubkey, timestamp, signer).await?);
    }
    let pub_event = resign_value_through_signer(&pub_unsigned, pubkey, timestamp, signer).await?;

    Ok((pub_event, signed_sections))
}

/// Default parse-level ceiling for nested publication emission. Sections
/// deeper than this collapse into their nearest ancestor's a-tag chain
/// (see `tree_emit::build_nested_publication_events`). The value is a
/// compromise: high enough to handle the common 3-level outline (book →
/// chapter → section), low enough that adversarial inputs don't explode
/// the event count.
const DEFAULT_PARSE_LEVEL: u8 = 6;

/// Internal function to build publication events with optional signing.
///
/// Branches on section depth:
/// - Any section with `level > 2` → recursive nested 30040/30041 graph
///   via [`tree_emit::build_nested_publication_events`].
/// - All sections flat (`level <= 2`) → the original single-30040 path,
///   unchanged.
fn build_publication_events_internal(
    compose: &mut ComposeState,
    pubkey: &str,
    secret_hex: Option<&str>,
) -> (Value, Vec<Value>) {
    use std::time::{SystemTime, UNIX_EPOCH};

    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);

    // Nested-graph path: any section deeper than level 2 means the
    // publication is hierarchical and needs the recursive emitter.
    let is_nested = compose.sections.iter().any(|s| s.level > 2);
    if is_nested {
        let pub_d_tag = compose.publication_d_tag();
        return tree_emit::build_nested_publication_events(
            compose,
            &pub_d_tag,
            pubkey,
            timestamp,
            DEFAULT_PARSE_LEVEL,
            secret_hex,
        );
    }

    // Flat path: build section events first (need their d-tags for
    // references), then the single 30040 index. Transclude slots reference an
    // existing event — they mint no 30041 (the index just points at them).
    let mut section_events = Vec::new();
    for i in 0..compose.sections.len() {
        if compose.sections[i].slot_coord.is_some() {
            continue;
        }
        let section_d_tag = compose.section_d_tag(i);
        let section_event = build_section_event_internal(&compose.sections[i], &section_d_tag, pubkey, timestamp, secret_hex);
        section_events.push(section_event);
    }

    let pub_event = build_index_event_internal(compose, pubkey, timestamp, secret_hex);

    (pub_event, section_events)
}

/// Build a section (30041) event with optional signing
fn build_section_event_internal(
    section: &SectionCompose,
    d_tag: &str,
    pubkey: &str,
    timestamp: u64,
    secret_hex: Option<&str>,
) -> Value {
    use serde_json::json;

    // Build section tags
    let mut tags: Vec<Value> = vec![json!(["d", d_tag])];

    if !section.title.is_empty() {
        // `title` = display; `T` = indexable title for search/discovery.
        tags.push(json!(["title", &section.title]));
        tags.push(json!([
            "T",
            crate::publication::compose::ComposeState::generate_d_tag(&section.title)
        ]));
    }

    // Add section-specific tags, plus `N` twins for any `author` tags
    let custom_tags = ComposeState::tags_to_nostr_format(&section.tags);
    for tag_vec in &custom_tags {
        tags.push(serde_json::to_value(tag_vec).unwrap_or(json!([])));
    }
    for tag_vec in ComposeState::author_n_tags(&custom_tags) {
        tags.push(json!(tag_vec));
    }

    // Nostrdown `{{ }}` references → resolution tags (wikilink / ref / a / q / p).
    // Mirrors `tree_emit::build_section_content_event`; see `reference_tags`.
    for tag in crate::nostrdown::reference_tags(&section.content) {
        tags.push(json!(tag));
    }

    tree_emit::sign_event(
        KIND_PUBLICATION_SECTION,
        pubkey,
        timestamp,
        &tags,
        &section.content,
        secret_hex,
    )
}

/// Build a publication index (30040) event with optional signing
fn build_index_event_internal(
    compose: &mut ComposeState,
    pubkey: &str,
    timestamp: u64,
    secret_hex: Option<&str>,
) -> Value {
    use serde_json::json;

    let pub_d_tag = compose.publication_d_tag();

    // Build publication tags
    let mut tags: Vec<Value> = vec![json!(["d", &pub_d_tag])];

    if !compose.title.is_empty() {
        // `title` = display; `T` = indexable title for search/discovery.
        tags.push(json!(["title", &compose.title]));
        tags.push(json!([
            "T",
            crate::publication::compose::ComposeState::generate_d_tag(&compose.title)
        ]));
    }

    // Add custom tags, plus `N` twins for any `author` tags
    let custom_tags = ComposeState::tags_to_nostr_format(&compose.tags);
    for tag_vec in &custom_tags {
        tags.push(serde_json::to_value(tag_vec).unwrap_or(json!([])));
    }
    for tag_vec in ComposeState::author_n_tags(&custom_tags) {
        tags.push(json!(tag_vec));
    }

    // Add section references (a-tags). A transclude slot points at its existing
    // coordinate; a normal section points at its (minted) 30041.
    for i in 0..compose.sections.len() {
        let a_tag_value = if let Some(coord) = compose.sections[i].slot_coord.clone() {
            coord
        } else {
            let section_d_tag = compose.section_d_tag(i);
            format!("{}:{}:{}", KIND_PUBLICATION_SECTION, pubkey, section_d_tag)
        };
        tags.push(json!(["a", a_tag_value, ""]));
    }

    // Add auto-update tag
    tags.push(json!(["auto-update", compose.auto_update.as_str()]));

    // Note: 30040 events MUST have empty content
    tree_emit::sign_event(
        KIND_PUBLICATION_INDEX,
        pubkey,
        timestamp,
        &tags,
        "",
        secret_hex,
    )
}

/// Calculate the event ID per NIP-01
///
/// The ID is the SHA256 hash of the serialized event array:
/// [0, pubkey, created_at, kind, tags, content]
fn calculate_event_id(event_array: &Value) -> String {
    let serialized = serde_json::to_string(event_array).unwrap_or_default();
    let hash = Sha256::digest(serialized.as_bytes());
    hex::encode(hash)
}

// --- Block-aware event building ---

use crate::publication::compose::{BlockKind, ComposeBlock, ComposeBlockState};

/// Build publication events from a block-based compose state.
///
/// Returns (publication_30040_event, section_30041_events).
/// Imported blocks do NOT generate 30041 events — they reference the original.
pub fn build_block_publication_events(
    state: &mut ComposeBlockState,
    pubkey: &str,
    secret_hex: Option<&str>,
) -> (Value, Vec<Value>) {
    use std::time::{SystemTime, UNIX_EPOCH};

    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);

    let pub_d_tag = state.publication_d_tag();
    // Mint every block's nanoid up front (stored on the state) so the loop
    // below can borrow the blocks immutably.
    let block_d_tags: Vec<String> = (0..state.blocks.len())
        .map(|i| state.block_d_tag(i))
        .collect();
    let mut section_events = Vec::new();
    let mut a_tags: Vec<Value> = Vec::new();

    for (i, block) in state.blocks.iter().enumerate() {
        let block_d_tag = block_d_tags[i].clone();

        match &block.kind {
            BlockKind::Editable { content, .. } => {
                // Build a new 30041 event via existing internal builder
                let section = SectionCompose {
                    title: block.title.clone(),
                    content: content.clone(),
                    tags: block.tags.iter().map(|t| crate::publication::compose::TagEntry {
                        name: t.name.clone(),
                        value: t.value.clone(),
                        ..Default::default()
                    }).collect(),
                    ..Default::default()
                };
                let event = build_section_event_internal(
                    &section, &block_d_tag, pubkey, timestamp, secret_hex,
                );
                section_events.push(event);
                a_tags.push(serde_json::json!([
                    "a",
                    format!("{}:{}:{}", KIND_PUBLICATION_SECTION, pubkey, block_d_tag),
                    ""
                ]));
            }
            BlockKind::Imported { source_addr, .. } => {
                // No new event — reference the original directly, at its own
                // kind (30041 section, 30023 long-form, 30818 wiki, …).
                a_tags.push(serde_json::json!([
                    "a",
                    format!(
                        "{}:{}:{}",
                        source_addr.kind, source_addr.pubkey, source_addr.d_tag
                    ),
                    ""
                ]));
            }
            BlockKind::Forked { original_addr, content, .. } => {
                let event = build_forked_section_event(
                    block, &block_d_tag, original_addr, content, pubkey, timestamp, secret_hex,
                );
                section_events.push(event);
                a_tags.push(serde_json::json!([
                    "a",
                    format!("{}:{}:{}", KIND_PUBLICATION_SECTION, pubkey, block_d_tag),
                    ""
                ]));
            }
        }
    }

    // Build the 30040 publication index event
    let pub_event = build_block_index_event(state, &pub_d_tag, pubkey, timestamp, &a_tags, secret_hex);

    (pub_event, section_events)
}

/// Build a 30041 event for a forked section with lineage tags
fn build_forked_section_event(
    block: &ComposeBlock,
    d_tag: &str,
    original_addr: &NAddr,
    content: &str,
    pubkey: &str,
    timestamp: u64,
    secret_hex: Option<&str>,
) -> Value {
    use serde_json::json;

    let mut tags: Vec<Value> = vec![json!(["d", d_tag])];

    if !block.title.is_empty() {
        // `title` = display; `T` = indexable title for search/discovery.
        tags.push(json!(["title", &block.title]));
        tags.push(json!([
            "T",
            crate::publication::compose::ComposeState::generate_d_tag(&block.title)
        ]));
    }

    // Fork lineage tag — NIP-54 addressable fork marker, pointing at the
    // original at its own kind (the fork copy itself is always a 30041).
    tags.push(json!([
        "a",
        format!(
            "{}:{}:{}",
            original_addr.kind, original_addr.pubkey, original_addr.d_tag
        ),
        "",
        "fork"
    ]));

    // Custom tags from block, plus `N` twins for any `author` tags
    let custom_tags = ComposeState::tags_to_nostr_format(&block.tags);
    for tag_vec in &custom_tags {
        tags.push(serde_json::to_value(tag_vec).unwrap_or(json!([])));
    }
    for tag_vec in ComposeState::author_n_tags(&custom_tags) {
        tags.push(json!(tag_vec));
    }

    tree_emit::sign_event(
        KIND_PUBLICATION_SECTION,
        pubkey,
        timestamp,
        &tags,
        content,
        secret_hex,
    )
}

/// Build a 30040 publication index event for block-based composition
fn build_block_index_event(
    state: &ComposeBlockState,
    pub_d_tag: &str,
    pubkey: &str,
    timestamp: u64,
    a_tags: &[Value],
    secret_hex: Option<&str>,
) -> Value {
    use serde_json::json;

    let mut tags: Vec<Value> = vec![json!(["d", pub_d_tag])];

    if !state.title.is_empty() {
        // `title` = display; `T` = indexable title for search/discovery.
        tags.push(json!(["title", &state.title]));
        tags.push(json!(["T", ComposeState::generate_d_tag(&state.title)]));
    }

    // Custom tags, plus `N` twins for any `author` tags
    let custom_tags = ComposeState::tags_to_nostr_format(&state.tags);
    for tag_vec in &custom_tags {
        tags.push(serde_json::to_value(tag_vec).unwrap_or(json!([])));
    }
    for tag_vec in ComposeState::author_n_tags(&custom_tags) {
        tags.push(json!(tag_vec));
    }

    // Fork lineage (NIP-54): if this draft was seeded from an existing
    // 30040, emit `a` and `e` tags with `fork` marker pointing at the
    // source. This applies whenever any block is forked, the order
    // changed, or new blocks were added — the client decides whether to
    // populate `source_publication_addr` based on its own structural-
    // change check.
    if let Some(src) = &state.source_publication_addr {
        tags.push(json!([
            "a",
            format!("{}:{}:{}", KIND_PUBLICATION_INDEX, src.pubkey, src.d_tag),
            "",
            "fork"
        ]));
        if let Some(eid) = &state.source_publication_event_id {
            tags.push(json!(["e", eid, "", "fork"]));
        }
    }

    // Section references
    tags.extend(a_tags.iter().cloned());

    // Auto-update tag
    tags.push(json!(["auto-update", state.auto_update.as_str()]));

    // 30040 events MUST have empty content
    tree_emit::sign_event(
        KIND_PUBLICATION_INDEX,
        pubkey,
        timestamp,
        &tags,
        "",
        secret_hex,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::publication::compose::{ComposeBlockState, SectionCompose};

    /// A minimal signed-looking 30040 index with one section child and the
    /// given relay provenance, as `note_to_json` would emit it.
    fn index_with_relays(d_tag: &str, created_at: u64, relays: &[&str]) -> Value {
        serde_json::json!({
            "id": format!("{:0>64}", d_tag.len()),
            "pubkey": "a".repeat(64),
            "created_at": created_at,
            "kind": KIND_PUBLICATION_INDEX,
            "tags": [
                ["d", d_tag],
                ["title", d_tag],
                ["a", format!("30041:{}:sec-{}", "a".repeat(64), d_tag)]
            ],
            "content": "",
            "sig": "0".repeat(128),
            "relays": relays
        })
    }

    #[test]
    fn leaf_event_carries_adoc_anchors_only_for_asciidoc() {
        let addr = NAddr { kind: 30041, pubkey: "a".repeat(64), d_tag: "s".into() };
        let leaf = |m: &str| {
            serde_json::json!({
                "kind": 30041,
                "tags": [["d", "s"], ["m", m]],
                "content": "[#ch1-top]\nText anchor:ch1-x[]here\n",
            })
        };
        let anchors_of = |ev: PubLoadEvent| match ev {
            PubLoadEvent::Leaf { anchors, .. } => anchors,
            _ => panic!("not a leaf"),
        };
        let adoc = anchors_of(leaf_pub_event(addr.clone(), 1, &leaf("text/asciidoc"), None));
        let got: Vec<&str> = adoc.iter().map(|a| a.id.as_str()).collect();
        assert_eq!(got, vec!["ch1-top", "ch1-x"]);
        assert!(anchors_of(leaf_pub_event(addr.clone(), 1, &leaf("text/markdown"), None)).is_empty());
        // Inherited AsciiDoc counts too.
        let untagged = serde_json::json!({
            "kind": 30041, "tags": [["d", "s"]], "content": "[#a]\np\n",
        });
        let inh = FormatInherit { mimetype: "text/asciidoc".into(), from: addr.clone() };
        assert_eq!(anchors_of(leaf_pub_event(addr, 1, &untagged, Some(&inh))).len(), 1);
    }

    #[test]
    fn feed_roots_mix_kinds_and_honour_profile_skip() {
        let pk = "a".repeat(64);
        let doc = |kind: u64, d: &str, author: &str, t: u64| {
            serde_json::json!({
                "id": format!("{:0>64}", format!("{kind}{d}")),
                "pubkey": author, "created_at": t, "kind": kind,
                "tags": [["d", d], ["title", d], ["a", "30023:ffff:cited"]],
                "content": "body", "sig": "1".repeat(128)
            })
        };
        let index = serde_json::json!({
            "id": "f".repeat(64), "pubkey": pk, "created_at": 50, "kind": 30040,
            "tags": [["d", "book"], ["title", "Book"], ["a", format!("30023:{pk}:chapter")]],
            "content": "", "sig": "1".repeat(128)
        });
        let other = "b".repeat(64);
        let events = vec![
            index,
            doc(30023, "chapter", &pk, 40),   // a chapter of "book" — not a root
            doc(30023, "essay", &pk, 30),     // a root article
            doc(30818, "topic", &other, 20),  // a root wiki page by `other`
        ];
        let ig = crate::engine::IgnoreList::default();
        let all = process_root_publications(events.clone(), ig.clone(), 10, &RelayTimeline::All, &Default::default(), &Default::default());
        let got: Vec<(u64, &str, usize)> = all.iter().map(|p| (p.addr.kind, p.addr.d_tag.as_str(), p.section_count())).collect();
        assert_eq!(got, vec![(30040, "book", 1), (30023, "essay", 0), (30818, "topic", 0)], "single docs keep their kind, cite nothing as sections");
        let skip: std::collections::HashSet<String> = [other].into_iter().collect();
        let profiled = process_root_publications(events, ig, 10, &RelayTimeline::All, &skip, &Default::default());
        assert!(profiled.iter().all(|p| p.addr.kind != 30818), "an author without a kind 0 is left out");
        let inside: std::collections::HashSet<String> = [format!("30023:{pk}:essay")].into_iter().collect();
        let outside_window = process_root_publications(
            vec![doc(30023, "essay", &pk, 30)],
            crate::engine::IgnoreList::default(),
            10,
            &RelayTimeline::All,
            &Default::default(),
            &inside,
        );
        assert!(outside_window.is_empty(), "a document a local index lists (outside the window) is not a root");
    }

    #[test]
    fn relay_timeline_parse_normalizes_and_recognizes_local() {
        assert_eq!(RelayTimeline::parse(None), RelayTimeline::All);
        assert_eq!(RelayTimeline::parse(Some("  ")), RelayTimeline::All);
        assert_eq!(RelayTimeline::parse(Some("local")), RelayTimeline::Local);
        assert_eq!(
            RelayTimeline::parse(Some("Relay.Damus.io/")),
            RelayTimeline::Relay("wss://relay.damus.io".into())
        );
    }

    #[test]
    fn relay_timeline_scopes_roots_before_truncation() {
        let events = vec![
            index_with_relays("one", 30, &["wss://relay.damus.io"]),
            index_with_relays("two", 20, &["wss://nos.lol", "wss://relay.damus.io/"]),
            index_with_relays("three", 10, &[]),
        ];
        let ig = crate::engine::IgnoreList::default();

        let all = process_root_publications(events.clone(), ig.clone(), 10, &RelayTimeline::All, &Default::default(), &Default::default());
        assert_eq!(all.len(), 3);

        let damus = process_root_publications(
            events.clone(),
            ig.clone(),
            10,
            &RelayTimeline::parse(Some("relay.damus.io")),
            &Default::default(),
            &Default::default(),
        );
        let tags: Vec<&str> = damus.iter().map(|p| p.addr.d_tag.as_str()).collect();
        assert_eq!(tags, vec!["one", "two"]);

        // The limit applies AFTER scoping: a page of 1 on the nos.lol
        // timeline is "two", not an empty page because "one" won the slot.
        let nos = process_root_publications(
            events.clone(),
            ig.clone(),
            1,
            &RelayTimeline::parse(Some("wss://nos.lol")),
            &Default::default(),
            &Default::default(),
        );
        assert_eq!(nos.len(), 1);
        assert_eq!(nos[0].addr.d_tag, "two");

        let local = process_root_publications(events, ig, 10, &RelayTimeline::Local, &Default::default(), &Default::default());
        assert_eq!(local.len(), 1);
        assert_eq!(local[0].addr.d_tag, "three");
    }

    fn a_coords(index: &Value) -> Vec<String> {
        index["tags"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|t| t[0] == "a")
            .map(|t| t[1].as_str().unwrap().to_string())
            .collect()
    }

    #[test]
    fn flat_transclude_slot_emits_external_a_tag() {
        let pubkey = "ab".repeat(32);
        let ext = "12".repeat(32);
        let slot = format!("30041:{ext}:existing-section");
        let mut compose = ComposeState {
            title: "Doc".into(),
            sections: vec![
                SectionCompose {
                    title: "One".into(),
                    content: "first".into(),
                    level: 2,
                    ..Default::default()
                },
                SectionCompose {
                    slot_coord: Some(slot.clone()),
                    level: 2,
                    ..Default::default()
                },
                SectionCompose {
                    title: "Two".into(),
                    content: "second".into(),
                    level: 2,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let (index, sections) = build_publication_events(&mut compose, &pubkey);

        // The slot mints no 30041 — only the two authored sections do.
        assert_eq!(sections.len(), 2);
        // The index points at section-one, the EXTERNAL slot, section-two — in
        // that ordinal order.
        let coords = a_coords(&index);
        assert_eq!(coords.len(), 3);
        assert!(coords[0].starts_with(&format!("30041:{pubkey}:")));
        assert_eq!(coords[1], slot);
        assert!(coords[2].starts_with(&format!("30041:{pubkey}:")));
    }

    #[test]
    fn nested_transclude_slot_emits_external_a_tag() {
        let pubkey = "ab".repeat(32);
        let ext = "12".repeat(32);
        let slot = format!("30040:{ext}:existing-index");
        // A nested publication (a level-3 child forces the recursive emitter)
        // with a top-level slot among the sections.
        let mut compose = ComposeState {
            title: "Doc".into(),
            sections: vec![
                SectionCompose {
                    title: "Parent".into(),
                    level: 2,
                    ..Default::default()
                },
                SectionCompose {
                    title: "Child".into(),
                    content: "deep".into(),
                    level: 3,
                    ..Default::default()
                },
                SectionCompose {
                    slot_coord: Some(slot.clone()),
                    level: 2,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let (index, _children) = build_publication_events(&mut compose, &pubkey);
        // The root index references the slot's external coordinate verbatim.
        assert!(a_coords(&index).contains(&slot));
    }

    fn d_of(ev: &Value) -> String {
        ev["tags"]
            .as_array()
            .unwrap()
            .iter()
            .find_map(|t| {
                let a = t.as_array()?;
                if a.first()?.as_str()? == "d" {
                    Some(a.get(1)?.as_str()?.to_string())
                } else {
                    None
                }
            })
            .expect("event missing d tag")
    }

    fn t_of(ev: &Value, key: &str) -> Option<String> {
        ev["tags"].as_array()?.iter().find_map(|t| {
            let a = t.as_array()?;
            if a.first()?.as_str()? == key {
                Some(a.get(1)?.as_str()?.to_string())
            } else {
                None
            }
        })
    }

    /// End-to-end integration: a multi-level ComposeState routed through
    /// the public `build_publication_events` entry-point should branch
    /// into the nested emitter and produce a tree of 30040 + 30041
    /// events with stable nanoid d-tags and consistent T/title tagging.
    #[test]
    fn build_publication_events_nested_path() {
        use crate::publication::compose::ComposeState;

        // Outer (lvl 2) → Inner (lvl 3); presence of lvl 3 triggers the
        // nested branch in build_publication_events_internal.
        let mut compose = ComposeState {
            title: "Integration".to_string(),
            sections: vec![
                SectionCompose {
                    title: "Outer".to_string(),
                    content: "outer body".to_string(),
                    level: 2,
                    ..Default::default()
                },
                SectionCompose {
                    title: "Inner".to_string(),
                    content: "inner body".to_string(),
                    level: 3,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let pubkey = "feedface".repeat(8);

        let (root, children) = build_publication_events(&mut compose, &pubkey);

        // Root is a 30040 with empty content and matching T+title tags.
        assert_eq!(root["kind"], 30040);
        assert_eq!(root["content"], "");
        assert_eq!(t_of(&root, "T").as_deref(), Some("integration"));
        assert_eq!(t_of(&root, "title").as_deref(), Some("Integration"));

        // Three children: Outer-30040, Outer-30041, Inner-30041 (pre-order).
        assert_eq!(children.len(), 3);
        assert_eq!(children[0]["kind"], 30040);
        assert_eq!(children[0]["content"], "");
        assert_eq!(children[1]["kind"], 30041);
        assert_eq!(children[2]["kind"], 30041);

        // All d-tags are nanoid-shaped.
        let nanoid_shape = |s: &str| {
            s.len() == 21
                && s.chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        };
        assert!(nanoid_shape(&d_of(&root)));
        for ev in &children {
            assert!(nanoid_shape(&d_of(ev)));
        }

        // The Outer 30040 carries an `a` tag pointing at the Outer 30041
        // (own content), AND an `a` tag pointing at the Inner 30041.
        let outer_index_a_tags: Vec<String> = children[0]["tags"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| {
                let a = t.as_array()?;
                if a.first()?.as_str()? == "a" {
                    Some(a.get(1)?.as_str()?.to_string())
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(outer_index_a_tags.len(), 2);
        // First a-tag is own content (30041 → outer's d).
        assert!(outer_index_a_tags[0].starts_with("30041:"));
        assert!(outer_index_a_tags[0].ends_with(&d_of(&children[1])));
        // Second a-tag is the inner leaf.
        assert!(outer_index_a_tags[1].starts_with("30041:"));
        assert!(outer_index_a_tags[1].ends_with(&d_of(&children[2])));
    }

    /// Flat path (no section level > 2) keeps the original
    /// single-30040 + N-30041 shape — the branch in
    /// build_publication_events_internal must not regress this.
    fn m_tags(ev: &Value) -> Vec<String> {
        ev["tags"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|t| t[0] == "m")
            .map(|t| t[1].as_str().unwrap().to_string())
            .collect()
    }

    /// The publish contract: after `stamp_section_mimetypes`, every emitted
    /// 30041 carries exactly one `m` tag (own override, else the publication
    /// default) and the 30040 carries none — on the flat path.
    #[test]
    fn flat_publish_stamps_m_on_sections_not_index() {
        use crate::publication::compose::ComposeState;
        let mut compose = ComposeState {
            title: "Flat".to_string(),
            format: Some("markdown".to_string()),
            sections: vec![
                SectionCompose { title: "A".into(), content: "a".into(), ..Default::default() },
                SectionCompose {
                    title: "B".into(),
                    content: "b".into(),
                    format: Some("org".into()),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        compose.stamp_section_mimetypes().unwrap();
        let (root, children) = build_publication_events(&mut compose, &"feedface".repeat(8));
        assert!(m_tags(&root).is_empty(), "index carries no m");
        assert_eq!(m_tags(&children[0]), vec!["text/markdown"]);
        assert_eq!(m_tags(&children[1]), vec!["text/org"]);
    }

    /// Nested path: the interior 30040 minted for a level-3 parent must NOT
    /// inherit its section's `m` tag, while both 30041s carry theirs.
    #[test]
    fn nested_publish_keeps_m_off_interior_indexes() {
        use crate::publication::compose::ComposeState;
        let mut compose = ComposeState {
            title: "Nested".to_string(),
            format: Some("asciidoc".to_string()),
            sections: vec![
                SectionCompose { title: "Parent".into(), content: "p".into(), level: 2, ..Default::default() },
                SectionCompose { title: "Child".into(), content: "c".into(), level: 3, ..Default::default() },
            ],
            ..Default::default()
        };
        compose.stamp_section_mimetypes().unwrap();
        let (root, children) = build_publication_events(&mut compose, &"feedface".repeat(8));
        assert!(m_tags(&root).is_empty());
        for c in &children {
            if c["kind"] == 30040 {
                assert!(m_tags(c).is_empty(), "interior index must carry no m: {c}");
            } else {
                assert_eq!(c["kind"], 30041);
                assert_eq!(m_tags(c), vec!["text/asciidoc"]);
            }
        }
        assert!(children.iter().any(|c| c["kind"] == 30040), "nested path produced an interior index");
    }

    /// Block path: editable + forked blocks get the resolved `m`; the block
    /// index gets none.
    #[test]
    fn block_publish_stamps_m_on_editable_and_forked() {
        let mut state = ComposeBlockState::new();
        state.title = "Blocks".into();
        state.format = Some("markdown".into());
        state.add_editable();
        state.add_imported(NAddr::new(30041, "alice", "orig"), "o".into(), "alice".into(), "Orig".into());
        state.toggle_fork(1);
        state.stamp_block_mimetypes().unwrap();
        let (root, sections) = build_block_publication_events(&mut state, "pubkey1", None);
        assert!(m_tags(&root).is_empty());
        assert_eq!(sections.len(), 2);
        for s in &sections {
            assert_eq!(m_tags(s), vec!["text/markdown"], "{s}");
        }
    }

    #[test]
    fn build_publication_events_flat_path_unchanged() {
        use crate::publication::compose::ComposeState;

        let mut compose = ComposeState {
            title: "Flat".to_string(),
            sections: vec![
                SectionCompose {
                    title: "A".to_string(),
                    content: "a body".to_string(),
                    level: 2,
                    ..Default::default()
                },
                SectionCompose {
                    title: "B".to_string(),
                    content: "b body".to_string(),
                    level: 2,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let pubkey = "feedface".repeat(8);

        let (root, children) = build_publication_events(&mut compose, &pubkey);

        assert_eq!(root["kind"], 30040);
        assert_eq!(children.len(), 2);
        for c in &children {
            assert_eq!(c["kind"], 30041);
        }
    }

    #[test]
    fn atomic_event_is_single_addressable_event() {
        use crate::publication::compose::TagEntry;

        let pubkey = "feedface".repeat(8);
        let tags = vec![TagEntry {
            name: "tags".to_string(),
            value: "rust, nostr".to_string(),
            ..Default::default()
        }];
        let event = build_atomic_event(
            30023,
            "My First Post",
            "Hello **world**.",
            &tags,
            None,
            &pubkey,
            1_700_000_000,
            None,
        );

        assert_eq!(event["kind"], 30023);
        assert_eq!(event["content"], "Hello **world**.");

        let tag_arr = event["tags"].as_array().unwrap();
        // d-tag is a title slug when none is supplied (NIP-54 normalization).
        assert_eq!(tag_arr[0][0], "d");
        assert_eq!(tag_arr[0][1], "my-first-post");
        // title display tag present.
        assert!(tag_arr
            .iter()
            .any(|t| t[0] == "title" && t[1] == "My First Post"));
        // `tags` value expanded into individual `t` tags.
        let t_values: Vec<&str> = tag_arr
            .iter()
            .filter(|t| t[0] == "t")
            .map(|t| t[1].as_str().unwrap())
            .collect();
        assert_eq!(t_values, vec!["rust", "nostr"]);
    }

    #[test]
    fn atomic_event_reuses_supplied_d_tag() {
        let pubkey = "feedface".repeat(8);
        let event = build_atomic_event(
            30818,
            "Thin-shell Structure",
            "A wiki body.",
            &[],
            Some("existing-d"),
            &pubkey,
            1_700_000_000,
            None,
        );
        assert_eq!(event["kind"], 30818);
        assert_eq!(event["tags"][0][0], "d");
        assert_eq!(event["tags"][0][1], "existing-d");
    }

    /// Notes mode publishes the 30041 section events with no 30040 index over
    /// them, so each section must already be a self-contained, standalone
    /// event: its own `d` + `title` + content, and no `a` tag tying it to an
    /// index. (The index→section `a` tags live only on the 30040.)
    #[test]
    fn notes_section_events_are_standalone() {
        use crate::publication::compose::ComposeState;

        let mut compose = ComposeState {
            title: "Scratch".to_string(),
            sections: vec![
                SectionCompose {
                    title: "Idea one".to_string(),
                    content: "first".to_string(),
                    level: 2,
                    ..Default::default()
                },
                SectionCompose {
                    title: "Idea two".to_string(),
                    content: "second".to_string(),
                    level: 2,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let pubkey = "feedface".repeat(8);

        // Notes = the section events alone (the handler drops `_index`).
        let (_index, notes) = build_publication_events(&mut compose, &pubkey);

        assert_eq!(notes.len(), 2);
        for (note, expected) in notes.iter().zip(["Idea one", "Idea two"]) {
            assert_eq!(note["kind"], 30041);
            let tags = note["tags"].as_array().unwrap();
            assert_eq!(tags[0][0], "d");
            assert!(tags.iter().any(|t| t[0] == "title" && t[1] == expected));
            // No index linkage on a standalone note.
            assert!(!tags.iter().any(|t| t[0] == "a"));
            assert!(!note["content"].as_str().unwrap().is_empty());
        }
    }

    #[test]
    fn test_naddr_parsing() {
        let addr = NAddr::from_a_tag("30041:abc123:my-section").unwrap();
        assert_eq!(addr.kind, 30041);
        assert_eq!(addr.pubkey, "abc123");
        assert_eq!(addr.d_tag, "my-section");

        // D-tag with colons
        let addr = NAddr::from_a_tag("30041:abc123:my:section:with:colons").unwrap();
        assert_eq!(addr.d_tag, "my:section:with:colons");
    }

    #[test]
    fn test_naddr_roundtrip() {
        let addr = NAddr::new(30040, "pubkey123", "my-pub");
        let tag = addr.to_a_tag();
        let parsed = NAddr::from_a_tag(&tag).unwrap();
        assert_eq!(addr, parsed);
    }

    #[test]
    fn test_naddr_short_format() {
        // Long pubkey gets abbreviated
        let addr = NAddr::new(30041, "abcdefghijklmnopqrstuvwxyz", "my-section");
        assert_eq!(addr.short_format(), "30041:abcd...wxyz:my-section");

        // Short pubkey stays as-is
        let addr = NAddr::new(30040, "abcd1234", "doc");
        assert_eq!(addr.short_format(), "30040:abcd1234:doc");

        // Very short pubkey stays as-is
        let addr = NAddr::new(30040, "abc", "doc");
        assert_eq!(addr.short_format(), "30040:abc:doc");
    }

    // --- from_event tests ---

    #[test]
    fn test_from_event_with_sections() {
        let event = serde_json::json!({
            "id": "abc123",
            "pubkey": "deadbeef",
            "created_at": 1700000000u64,
            "kind": 30040,
            "content": "",
            "tags": [
                ["d", "my-pub"],
                ["title", "My Publication"],
                ["a", "30041:deadbeef:section-1"],
                ["a", "30041:deadbeef:section-2"]
            ]
        });

        let pub_ = Publication::from_event(&event, true).unwrap();
        assert_eq!(pub_.title, Some("My Publication".to_string()));
        assert_eq!(pub_.sections.len(), 2);
        assert_eq!(pub_.nested.len(), 0);
        assert_eq!(pub_.section_count(), 2);
        assert_eq!(pub_.sections[0].addr.d_tag, "section-1");
        assert_eq!(pub_.sections[1].addr.d_tag, "section-2");
    }

    #[test]
    fn test_map_containing_parents() {
        use std::collections::HashSet;

        let pk = "deadbeef";
        // Two parent 30040 indexes reference the child `30040:deadbeef:child`.
        // `outer-a` does so twice (two replaceable versions) — must dedup to one.
        let outer_a_v1 = serde_json::json!({
            "pubkey": pk, "kind": 30040,
            "tags": [["d", "outer-a"], ["a", "30040:deadbeef:child"]]
        });
        let outer_a_v2 = serde_json::json!({
            "pubkey": pk, "kind": 30040,
            "tags": [["d", "outer-a"], ["a", "30040:deadbeef:child"], ["a", "30041:deadbeef:s1"]]
        });
        let outer_b = serde_json::json!({
            "pubkey": pk, "kind": 30040,
            "tags": [["d", "outer-b"], ["a", "30040:deadbeef:child"]]
        });
        // References a different child we didn't ask about — must be ignored.
        let unrelated = serde_json::json!({
            "pubkey": pk, "kind": 30040,
            "tags": [["d", "outer-c"], ["a", "30040:deadbeef:other"]]
        });
        // Self-reference (a malformed index pointing at itself) — must not
        // report a publication as containing itself.
        let self_ref = serde_json::json!({
            "pubkey": pk, "kind": 30040,
            "tags": [["d", "self"], ["a", "30040:deadbeef:self"]]
        });

        let mut wanted = HashSet::new();
        wanted.insert("30040:deadbeef:child".to_string());
        wanted.insert("30040:deadbeef:self".to_string());

        let events = vec![outer_a_v1, outer_a_v2, outer_b, unrelated, self_ref];
        let map = map_containing_parents(&events, &wanted);

        // `child` is contained in outer-a and outer-b (deduped, two distinct).
        let mut parents: Vec<String> = map
            .get("30040:deadbeef:child")
            .unwrap()
            .iter()
            .map(|a| a.d_tag.clone())
            .collect();
        parents.sort();
        assert_eq!(parents, vec!["outer-a".to_string(), "outer-b".to_string()]);
        // The self-reference produced no entry.
        assert!(map.get("30040:deadbeef:self").is_none());
        // The unrelated child we never asked about isn't present either.
        assert!(map.get("30040:deadbeef:other").is_none());
    }

    #[test]
    fn test_from_event_with_nested() {
        let event = serde_json::json!({
            "id": "abc123",
            "pubkey": "deadbeef",
            "created_at": 1700000000u64,
            "kind": 30040,
            "content": "",
            "tags": [
                ["d", "my-pub"],
                ["a", "30040:alice:chapter-1"],
                ["a", "30040:alice:chapter-2"],
                ["a", "30041:deadbeef:intro"]
            ]
        });

        let pub_ = Publication::from_event(&event, true).unwrap();
        assert_eq!(pub_.sections.len(), 1); // only 30041
        assert_eq!(pub_.nested.len(), 2);   // 30040 sub-pubs
        assert_eq!(pub_.section_count(), 3); // total children
    }

    /// Children come back in `a`-tag order with leaves and nested indexes
    /// interleaved — splitting by kind first put every 30040 after every
    /// 30041 (a book's chapter-index children sank to the end of its TOC).
    #[test]
    fn test_children_keep_a_tag_order() {
        let event = serde_json::json!({
            "id": "abc123",
            "pubkey": "deadbeef",
            "created_at": 1700000000u64,
            "kind": 30040,
            "content": "",
            "tags": [
                ["d", "book"],
                ["a", "30040:other:original", "", "fork"],
                ["a", "30041:deadbeef:preface"],
                ["a", "30040:deadbeef:chapter-1"],
                ["a", "30041:deadbeef:chapter-2"],
                ["a", "30040:deadbeef:chapter-3"],
                ["a", "30041:deadbeef:index"]
            ]
        });
        let pub_ = Publication::from_event(&event, true).unwrap();
        let order: Vec<(bool, String)> = pub_
            .children()
            .into_iter()
            .map(|c| match c {
                Child::Section(s) => (false, s.addr.d_tag.clone()),
                Child::Nested(n) => (true, n.addr.d_tag.clone()),
            })
            .collect();
        assert_eq!(
            order,
            vec![
                (false, "preface".to_string()),
                (true, "chapter-1".to_string()),
                (false, "chapter-2".to_string()),
                (true, "chapter-3".to_string()),
                (false, "index".to_string()),
            ],
            "fork marker excluded, kinds interleaved in a-tag order"
        );

        // A stub with no recorded order falls back to sections-then-nested.
        let mut stub = pub_.clone();
        stub.order.clear();
        let kinds: Vec<bool> = stub
            .children()
            .into_iter()
            .map(|c| matches!(c, Child::Nested(_)))
            .collect();
        assert_eq!(kinds, vec![false, false, false, true, true]);
    }

    #[test]
    fn test_from_event_detects_fork_marker_a_tag() {
        // NIP-54: an `a` tag with "fork" in the 4th slot marks lineage.
        // The fork-marker `a` MUST NOT be folded into the section list —
        // it doesn't reference content.
        let event = serde_json::json!({
            "id": "abc123",
            "pubkey": "deadbeef",
            "created_at": 1700000000u64,
            "kind": 30040,
            "content": "",
            "tags": [
                ["d", "my-pub"],
                ["a", "30040:alice:original-pub", "", "fork"],
                ["a", "30041:deadbeef:s1"]
            ]
        });
        let pub_ = Publication::from_event(&event, true).unwrap();
        assert!(pub_.forked, "fork-marker a tag must set forked=true");
        assert_eq!(pub_.sections.len(), 1, "fork a-tag must not become a section");
        assert_eq!(pub_.nested.len(), 0, "fork a-tag must not become a nested pub");
    }

    #[test]
    fn test_from_event_detects_fork_marker_e_tag() {
        // The `e` variant (event-id form) of the fork marker is the
        // companion to the `a` variant — either alone is sufficient.
        let event = serde_json::json!({
            "id": "abc123",
            "pubkey": "deadbeef",
            "created_at": 1700000000u64,
            "kind": 30040,
            "content": "",
            "tags": [
                ["d", "my-pub"],
                ["e", "feedfeed", "", "fork"]
            ]
        });
        let pub_ = Publication::from_event(&event, true).unwrap();
        assert!(pub_.forked, "fork-marker e tag must set forked=true");
    }

    #[test]
    fn test_from_event_no_fork_marker() {
        // A plain publication with sections only — forked must be false.
        let event = serde_json::json!({
            "id": "abc123",
            "pubkey": "deadbeef",
            "created_at": 1700000000u64,
            "kind": 30040,
            "content": "",
            "tags": [
                ["d", "my-pub"],
                ["a", "30041:deadbeef:s1"]
            ]
        });
        let pub_ = Publication::from_event(&event, true).unwrap();
        assert!(!pub_.forked);
    }

    #[test]
    fn test_from_event_with_content_accepted() {
        // Events with content should be accepted (many real events have it)
        let event = serde_json::json!({
            "id": "abc123",
            "pubkey": "deadbeef",
            "created_at": 1700000000u64,
            "kind": 30040,
            "content": "some content that should be ignored",
            "tags": [
                ["d", "my-pub"],
                ["a", "30041:deadbeef:section-1"]
            ]
        });

        let pub_ = Publication::from_event(&event, true).unwrap();
        assert_eq!(pub_.sections.len(), 1);
    }

    #[test]
    fn test_from_event_empty_no_sections() {
        let event = serde_json::json!({
            "id": "abc123",
            "pubkey": "deadbeef",
            "created_at": 1700000000u64,
            "kind": 30040,
            "content": "",
            "tags": [["d", "empty-pub"]]
        });

        let pub_ = Publication::from_event(&event, true).unwrap();
        assert_eq!(pub_.sections.len(), 0);
        assert_eq!(pub_.nested.len(), 0);
        assert_eq!(pub_.section_count(), 0);
    }

    // --- Block publication event tests ---

    fn make_block_state_all_editable() -> ComposeBlockState {
        let mut state = ComposeBlockState::new();
        state.title = "Test Article".into();
        state.add_editable();
        if let crate::publication::compose::BlockKind::Editable { ref mut content, .. } = state.blocks[0].kind {
            *content = "Hello world".into();
        }
        state.blocks[0].title = "Intro".into();
        state
    }

    #[test]
    fn test_build_block_all_editable_regression() {
        let mut state = make_block_state_all_editable();
        let (pub_event, section_events) = build_block_publication_events(&mut state, "pubkey1", None);

        assert_eq!(pub_event["kind"], 30040);
        assert_eq!(pub_event["content"], "");
        assert_eq!(section_events.len(), 1);
        assert_eq!(section_events[0]["kind"], 30041);
        assert_eq!(section_events[0]["content"], "Hello world");
    }

    /// Every event the block path mints — the 30040 index and each
    /// editable/forked 30041 — must carry an opaque nanoid d-tag, stable
    /// across rebuilds of the same state. Imported originals are referenced
    /// at their own coordinate untouched (tendrl never mints d-tags for
    /// events it doesn't emit, whatever their kind: 30041, 30023, 30818, …).
    #[test]
    fn test_build_block_d_tags_are_stable_nanoids() {
        let d_of = |ev: &Value| -> String {
            ev["tags"]
                .as_array()
                .unwrap()
                .iter()
                .find(|t| t[0] == "d")
                .map(|t| t[1].as_str().unwrap().to_string())
                .expect("d tag present")
        };
        let is_nanoid = |s: &str| {
            s.len() == 21
                && s.chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        };

        let mut state = make_block_state_all_editable();
        state.add_imported(
            NAddr::new(30023, "bob", "my-article"),
            "article".into(),
            "bob".into(),
            "Article".into(),
        );
        state.add_imported(
            NAddr::new(30041, "alice", "orig"),
            "text".into(),
            "alice".into(),
            "Forked".into(),
        );
        state.toggle_fork(2);

        let (pub_event, section_events) =
            build_block_publication_events(&mut state, "pubkey1", None);

        let pub_d = d_of(&pub_event);
        assert!(is_nanoid(&pub_d), "index d-tag should be a nanoid: {pub_d:?}");
        assert_eq!(section_events.len(), 2, "editable + forked");
        for ev in &section_events {
            let d = d_of(ev);
            assert!(is_nanoid(&d), "section d-tag should be a nanoid: {d:?}");
        }

        // The imported 30023 is referenced at its original coordinate.
        let a_coords: Vec<String> = pub_event["tags"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|t| t[0] == "a")
            .map(|t| t[1].as_str().unwrap().to_string())
            .collect();
        assert!(a_coords.contains(&"30023:bob:my-article".to_string()));

        // Rebuilding from the same state reuses the stored d-tags.
        let (pub_event2, section_events2) =
            build_block_publication_events(&mut state, "pubkey1", None);
        assert_eq!(d_of(&pub_event2), pub_d);
        assert_eq!(
            section_events2.iter().map(&d_of).collect::<Vec<_>>(),
            section_events.iter().map(&d_of).collect::<Vec<_>>()
        );
    }

    #[test]
    fn test_build_block_imported_only() {
        let mut state = ComposeBlockState::new();
        state.title = "Curated".into();
        let addr = NAddr::new(30041, "alice", "ch1");
        state.add_imported(addr, "imported content".into(), "alice".into(), "Chapter 1".into());

        let (pub_event, section_events) = build_block_publication_events(&mut state, "pubkey1", None);

        // No section events for imported blocks
        assert!(section_events.is_empty());
        // But the 30040 should have an a-tag pointing to alice's section
        let tags = pub_event["tags"].as_array().unwrap();
        let a_tags: Vec<_> = tags.iter().filter(|t| t[0] == "a").collect();
        assert_eq!(a_tags.len(), 1);
        assert!(a_tags[0][1].as_str().unwrap().contains("alice"));
        assert!(a_tags[0][1].as_str().unwrap().contains("ch1"));
    }

    #[test]
    fn test_build_block_forked_creates_30041_with_fork_tags() {
        let mut state = ComposeBlockState::new();
        state.title = "My Fork".into();
        let addr = NAddr::new(30041, "alice", "original-section");
        state.add_imported(addr, "original text".into(), "alice".into(), "Original".into());
        state.toggle_fork(0);

        let (_, section_events) = build_block_publication_events(&mut state, "pubkey1", None);
        assert_eq!(section_events.len(), 1);
        assert_eq!(section_events[0]["kind"], 30041);

        // Should have fork lineage tag
        let tags = section_events[0]["tags"].as_array().unwrap();
        let fork_tags: Vec<_> = tags.iter().filter(|t| {
            t.as_array().map(|a| a.len() >= 4 && a[3] == "fork").unwrap_or(false)
        }).collect();
        assert_eq!(fork_tags.len(), 1);
        assert!(fork_tags[0][1].as_str().unwrap().contains("alice"));
    }

    // Regression: imported blocks must reference the original at its OWN
    // kind. The emitter used to hardcode 30041, so a locked 30818 wiki or
    // 30023 long-form article published a coordinate pointing at nothing.
    #[test]
    fn test_build_block_imported_wiki_and_longform_keep_their_kind() {
        let mut state = ComposeBlockState::new();
        state.title = "Nostr Info".into();
        state.add_imported(
            NAddr::new(30818, "alice", "nostr-relay"),
            "wiki text".into(),
            "alice".into(),
            "Nostr Relay".into(),
        );
        state.add_imported(
            NAddr::new(30023, "bob", "my-article"),
            "article text".into(),
            "bob".into(),
            "Article".into(),
        );

        let (pub_event, section_events) = build_block_publication_events(&mut state, "pubkey1", None);

        // Imported blocks never re-emit the original event.
        assert!(section_events.is_empty());

        let tags = pub_event["tags"].as_array().unwrap();
        let a_coords: Vec<&str> = tags
            .iter()
            .filter(|t| t[0] == "a")
            .map(|t| t[1].as_str().unwrap())
            .collect();
        assert_eq!(a_coords, vec!["30818:alice:nostr-relay", "30023:bob:my-article"]);
    }

    // Regression: a fork's lineage tag must point at the original at its own
    // kind too (the fork copy itself is still a 30041 authored by us).
    #[test]
    fn test_build_block_forked_wiki_lineage_keeps_original_kind() {
        let mut state = ComposeBlockState::new();
        state.title = "Forked Wiki".into();
        state.add_imported(
            NAddr::new(30818, "alice", "nostr-relay"),
            "wiki text".into(),
            "alice".into(),
            "Nostr Relay".into(),
        );
        state.toggle_fork(0);

        let (pub_event, section_events) = build_block_publication_events(&mut state, "pubkey1", None);

        // The fork copy is a new 30041 of ours…
        assert_eq!(section_events.len(), 1);
        assert_eq!(section_events[0]["kind"], 30041);
        let index_a_tags: Vec<&str> = pub_event["tags"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|t| t[0] == "a")
            .map(|t| t[1].as_str().unwrap())
            .collect();
        assert!(index_a_tags.iter().all(|c| c.starts_with("30041:pubkey1:")));

        // …but its lineage marker points at the 30818 original.
        let tags = section_events[0]["tags"].as_array().unwrap();
        let fork_coord = tags
            .iter()
            .filter(|t| t.as_array().map(|a| a.len() >= 4 && a[3] == "fork").unwrap_or(false))
            .map(|t| t[1].as_str().unwrap())
            .next()
            .expect("fork lineage tag present");
        assert_eq!(fork_coord, "30818:alice:nostr-relay");
    }

    // Regression: a NIP-07 user publishing blocks must get SIGNED events.
    // The old publish_blocks_handler hunted for an engine-host secret and, on
    // a miss (exactly the NIP-07 case), fell through to None → placeholder
    // "0".repeat(128) sigs that relays reject. The via-signer path routes
    // through the SigningController instead. We exercise it with InProcessSigner
    // (the engine-source Signer; the NIP-07/46 ExternalSigner satisfies the
    // same `Signer` trait), and the key assertion is: no placeholder sigs.
    #[tokio::test]
    async fn signer_routed_block_publish_is_actually_signed() {
        let secret = "0000000000000000000000000000000000000000000000000000000000000003".to_string();
        let pubkey = crate::identity::derive_pubkey_from_secret(&secret).expect("derive pubkey");
        let signer = crate::signing::InProcessSigner::new(pubkey.clone(), secret);

        // Mixed graph: an editable section + a forked section (both emit 30041s).
        let mut state = ComposeBlockState::new();
        state.title = "Signed Blocks".into();
        state.add_editable();
        state.blocks[0].title = "Intro".into();
        if let BlockKind::Editable {
            ref mut content, ..
        } = state.blocks[0].kind
        {
            *content = "body".into();
        }
        state.add_imported(
            NAddr::new(30041, "alice", "orig"),
            "original".into(),
            "alice".into(),
            "Forked".into(),
        );
        state.toggle_fork(1);

        let (pub_event, section_events) =
            build_signed_block_publication_events_via_signer(&mut state, &pubkey, &signer)
                .await
                .expect("signing should succeed");

        let placeholder = crate::identity::placeholder_sig();
        for ev in std::iter::once(&pub_event).chain(section_events.iter()) {
            let sig = ev["sig"].as_str().unwrap();
            assert_eq!(sig.len(), 128, "sig must be present");
            assert_ne!(
                sig, placeholder,
                "event must not carry the unsigned placeholder sig"
            );
            assert_eq!(
                ev["pubkey"].as_str().unwrap(),
                pubkey,
                "authored by the signer"
            );
            // id is a 32-byte hex hash, recomputed by the signer.
            assert_eq!(ev["id"].as_str().unwrap().len(), 64);
        }
        assert_eq!(pub_event["kind"], 30040);
        assert_eq!(section_events.len(), 2, "editable + forked → two 30041s");
        // Index still references a section by coordinate after re-signing.
        let a_tags: Vec<_> = pub_event["tags"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|t| t[0] == "a")
            .collect();
        assert!(!a_tags.is_empty(), "index must reference its sections");
    }

    #[test]
    fn test_build_block_mixed_event_count_and_a_tags() {
        let mut state = ComposeBlockState::new();
        state.title = "Mixed".into();

        // 1 editable
        state.add_editable();
        state.blocks[0].title = "My Section".into();
        if let crate::publication::compose::BlockKind::Editable { ref mut content, .. } = state.blocks[0].kind {
            *content = "editable text".into();
        }

        // 1 imported
        let addr = NAddr::new(30041, "alice", "ref-1");
        state.add_imported(addr, "imported".into(), "alice".into(), "Referenced".into());

        // 1 forked
        let addr2 = NAddr::new(30041, "bob", "forked-1");
        state.add_imported(addr2, "fork source".into(), "bob".into(), "Forked".into());
        state.toggle_fork(2);

        let (pub_event, section_events) = build_block_publication_events(&mut state, "pubkey1", None);

        // 2 section events (editable + forked), not 3
        assert_eq!(section_events.len(), 2);

        // 3 a-tags in the 30040
        let tags = pub_event["tags"].as_array().unwrap();
        let a_tags: Vec<_> = tags.iter().filter(|t| t[0] == "a").collect();
        assert_eq!(a_tags.len(), 3);
    }

    #[test]
    fn test_build_block_forked_has_fork_a_tag() {
        let mut state = ComposeBlockState::new();
        state.title = "Fork Test".into();
        let addr = NAddr::new(30041, "alice", "orig");
        state.add_imported(addr, "text".into(), "alice".into(), "T".into());
        state.toggle_fork(0);

        let (_, section_events) = build_block_publication_events(&mut state, "me", None);
        let tags = section_events[0]["tags"].as_array().unwrap();

        // Should have ["a", "30041:alice:orig", "", "fork"]
        let fork_a = tags.iter().find(|t| {
            t.as_array().map(|a| a.len() >= 4 && a[3] == "fork").unwrap_or(false)
        });
        assert!(fork_a.is_some());
        let fork_a = fork_a.unwrap();
        assert_eq!(fork_a[1].as_str().unwrap(), "30041:alice:orig");
    }

    #[test]
    fn test_build_block_imported_produces_no_event() {
        let mut state = ComposeBlockState::new();
        state.title = "Import Only".into();
        state.add_imported(
            NAddr::new(30041, "x", "y"),
            "content".into(),
            "x".into(),
            "T".into(),
        );
        let (_, section_events) = build_block_publication_events(&mut state, "me", None);
        assert!(section_events.is_empty());
    }

    #[test]
    fn test_build_block_signed_events_structure() {
        let mut state = make_block_state_all_editable();
        let (pub_event, section_events) = build_block_publication_events(&mut state, "pubkey1", None);

        // All events should have required fields
        for event in std::iter::once(&pub_event).chain(section_events.iter()) {
            assert!(event.get("id").is_some());
            assert!(event.get("pubkey").is_some());
            assert!(event.get("created_at").is_some());
            assert!(event.get("kind").is_some());
            assert!(event.get("tags").is_some());
            assert!(event.get("content").is_some());
            assert!(event.get("sig").is_some());
        }
    }

    #[test]
    fn test_is_zettel_kind() {
        assert!(is_zettel_kind(KIND_PUBLICATION_SECTION));
        assert!(is_zettel_kind(30023));
        assert!(is_zettel_kind(30818));
        assert!(is_zettel_kind(30817));
        assert!(!is_zettel_kind(KIND_PUBLICATION_INDEX)); // index, not a leaf
        assert!(!is_zettel_kind(1));
    }

    #[test]
    fn test_from_event_buckets_zettel_kinds() {
        let pk = test_pubkey();
        let s_30041 = NAddr::new(KIND_PUBLICATION_SECTION, &pk, "sec-41");
        let s_30023 = NAddr::new(30023, &pk, "longform");
        let s_30818 = NAddr::new(30818, &pk, "wiki");
        let nested = NAddr::new(KIND_PUBLICATION_INDEX, &pk, "nested-idx");
        let video = NAddr::new(34235, &pk, "clip");
        let junk = NAddr::new(1, &pk, "a-note");
        let index = fixture_index(
            &pk,
            "z-root",
            "Zettel Root",
            &[&s_30041, &s_30023, &s_30818, &video, &nested, &junk],
        );
        let publication = Publication::from_event(&index, true).expect("from_event");
        // All three zettel kinds become content-leaf sections.
        let section_kinds: Vec<u64> =
            publication.sections.iter().map(|s| s.addr.kind).collect();
        assert_eq!(publication.sections.len(), 4, "kinds: {section_kinds:?}");
        assert!(section_kinds.contains(&34235), "a kind we don't write is still content");
        assert!(section_kinds.contains(&KIND_PUBLICATION_SECTION));
        assert!(section_kinds.contains(&30023));
        assert!(section_kinds.contains(&30818));
        // The 30040 a-tag is a nested index, not a leaf.
        assert_eq!(publication.nested.len(), 1);
        assert_eq!(publication.nested[0].addr.kind, KIND_PUBLICATION_INDEX);
        // A plain note (kind 1) is neither — dropped.
        assert!(!section_kinds.contains(&1));
    }

    // --- load_publication_tree (recursive depth-N loader) ---

    /// Test signing key (shared with the engine's signed-publication tests).
    const TEST_SECRET: &str =
        "e698fdd6e2e780b7d9800266bfc02d56630835856a0146969cc984bb21b068c6";

    /// Derive the x-only pubkey hex for [`TEST_SECRET`].
    fn test_pubkey() -> String {
        use secp256k1::{PublicKey, Secp256k1, SecretKey};
        let secp = Secp256k1::new();
        let sk = SecretKey::from_slice(&hex::decode(TEST_SECRET).unwrap()).unwrap();
        let pk = PublicKey::from_secret_key(&secp, &sk);
        hex::encode(&pk.serialize()[1..33])
    }

    /// Build a fixture event with a correct NIP-01 id and a real Schnorr
    /// signature, so nostrdb accepts it on ingest.
    fn fixture_event(pubkey: &str, kind: u64, tags: Value, content: &str) -> Value {
        let created_at = 1_700_000_000u64;
        let id_array = serde_json::json!([0, pubkey, created_at, kind, tags, content]);
        let id = calculate_event_id(&id_array);
        let sig = crate::identity::sign_event_hash(&id, TEST_SECRET).expect("sign fixture");
        serde_json::json!({
            "id": id,
            "pubkey": pubkey,
            "created_at": created_at,
            "kind": kind,
            "tags": tags,
            "content": content,
            "sig": sig,
        })
    }

    fn fixture_index(pubkey: &str, d_tag: &str, title: &str, children: &[&NAddr]) -> Value {
        let mut tags = vec![
            serde_json::json!(["d", d_tag]),
            serde_json::json!(["title", title]),
        ];
        for c in children {
            tags.push(serde_json::json!(["a", c.to_a_tag()]));
        }
        fixture_event(pubkey, KIND_PUBLICATION_INDEX, Value::Array(tags), "")
    }

    fn fixture_section(pubkey: &str, d_tag: &str, title: &str, content: &str) -> Value {
        fixture_section_tagged(pubkey, d_tag, title, content, &[])
    }

    /// `fixture_section` plus extra `[name, value]` tags (e.g. an `m` mimetype).
    fn fixture_section_tagged(
        pubkey: &str,
        d_tag: &str,
        title: &str,
        content: &str,
        extra: &[(&str, &str)],
    ) -> Value {
        let mut tags = vec![
            serde_json::json!(["d", d_tag]),
            serde_json::json!(["title", title]),
        ];
        for (n, v) in extra {
            tags.push(serde_json::json!([n, v]));
        }
        fixture_event(pubkey, KIND_PUBLICATION_SECTION, Value::Array(tags), content)
    }

    /// `fixture_index` plus extra `[name, value]` tags.
    fn fixture_index_tagged(
        pubkey: &str,
        d_tag: &str,
        title: &str,
        children: &[&NAddr],
        extra: &[(&str, &str)],
    ) -> Value {
        // Tags must be in place BEFORE `fixture_event` computes the id/sig —
        // mutating afterwards yields an event nostrdb rejects on ingest.
        let mut tags = vec![
            serde_json::json!(["d", d_tag]),
            serde_json::json!(["title", title]),
        ];
        for c in children {
            tags.push(serde_json::json!(["a", c.to_a_tag()]));
        }
        for (n, v) in extra {
            tags.push(serde_json::json!([n, v]));
        }
        fixture_event(pubkey, KIND_PUBLICATION_INDEX, Value::Array(tags), "")
    }

    /// Spin up an in-memory engine, ingest the events, and poll until every
    /// ingested addressable event is locally queryable (nostrdb processes
    /// ingests asynchronously). The returned `TempDir` must be kept alive for
    /// as long as the engine.
    async fn engine_with_events(events: &[Value]) -> (Engine, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::with_config(dir.path(), &[], 1000).unwrap();
        for ev in events {
            engine
                .ingest_event(&serde_json::to_string(ev).unwrap())
                .expect("ingest");
        }

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let mut all_visible = true;
            for ev in events {
                let kind = ev["kind"].as_u64().unwrap();
                let pubkey = ev["pubkey"].as_str().unwrap();
                let d_tag = ev["tags"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find_map(|t| {
                        let t = t.as_array()?;
                        (t.first()?.as_str()? == "d").then(|| t.get(1)?.as_str())?
                    })
                    .expect("event has a d tag");
                let found = engine
                    .get_addressable(kind, pubkey, d_tag, FetchPolicy::LocalOnly)
                    .await
                    .unwrap()
                    .is_some();
                if !found {
                    all_visible = false;
                    break;
                }
            }
            if all_visible {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "ingested events did not become queryable within timeout"
            );
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        (engine, dir)
    }

    #[tokio::test]
    async fn test_load_publication_tree_depth() {
        let pk_owned = test_pubkey();
        let pk = pk_owned.as_str();
        let root_sec = NAddr::new(KIND_PUBLICATION_SECTION, pk, "root-sec");
        let nested_sec = NAddr::new(KIND_PUBLICATION_SECTION, pk, "nested-sec");
        let nested_idx = NAddr::new(KIND_PUBLICATION_INDEX, pk, "nested-idx");
        let root_idx = NAddr::new(KIND_PUBLICATION_INDEX, pk, "root-idx");

        let (engine, _dir) = engine_with_events(&[
            fixture_section(pk, "root-sec", "Root Section", "root body"),
            fixture_section(pk, "nested-sec", "Nested Section", "nested body"),
            fixture_index(pk, "nested-idx", "Nested", &[&nested_sec]),
            fixture_index(pk, "root-idx", "Root", &[&root_sec, &nested_idx]),
        ])
        .await;
        let pe = PublicationEngine::new(&engine);

        // depth 1: root sections + one level of nested indexes resolved.
        let tree = pe
            .load_publication_tree(&root_idx, 1, FetchPolicy::LocalOnly)
            .await
            .expect("load depth 1");
        assert!(tree.is_root);
        assert_eq!(tree.sections.len(), 1);
        assert!(tree.sections[0].event.is_loaded());
        assert_eq!(tree.nested.len(), 1);
        assert!(
            tree.nested[0].index.is_loaded(),
            "nested index resolved at depth 1"
        );
        assert!(!tree.nested[0].is_root);
        assert_eq!(tree.nested[0].sections.len(), 1);
        assert!(tree.nested[0].sections[0].event.is_loaded());

        // depth 0: the nested index stays a Pending stub.
        let tree0 = pe
            .load_publication_tree(&root_idx, 0, FetchPolicy::LocalOnly)
            .await
            .expect("load depth 0");
        assert!(tree0.sections[0].event.is_loaded());
        assert_eq!(tree0.nested.len(), 1);
        assert!(
            !tree0.nested[0].index.is_loaded(),
            "nested index NOT resolved at depth 0"
        );
        assert!(tree0.nested[0].sections.is_empty());
    }

    #[tokio::test]
    async fn test_load_publication_tree_cycle_safe() {
        let pk_owned = test_pubkey();
        let pk = pk_owned.as_str();
        let a = NAddr::new(KIND_PUBLICATION_INDEX, pk, "cyc-a");
        let b = NAddr::new(KIND_PUBLICATION_INDEX, pk, "cyc-b");

        // A references B; B references A back — a cycle.
        let (engine, _dir) = engine_with_events(&[
            fixture_index(pk, "cyc-a", "A", &[&b]),
            fixture_index(pk, "cyc-b", "B", &[&a]),
        ])
        .await;
        let pe = PublicationEngine::new(&engine);

        // A deliberately large depth must still terminate.
        let tree = pe
            .load_publication_tree(&a, 100, FetchPolicy::LocalOnly)
            .await
            .expect("cyclic load terminates");

        assert_eq!(tree.addr, a);
        assert_eq!(tree.nested.len(), 1);
        let b_node = &tree.nested[0];
        assert_eq!(b_node.addr, b);
        assert!(b_node.index.is_loaded(), "B resolved under A");

        // B references A, but A is an ancestor — cycle guard leaves it Pending.
        assert_eq!(b_node.nested.len(), 1);
        assert_eq!(b_node.nested[0].addr, a);
        assert!(
            !b_node.nested[0].index.is_loaded(),
            "ancestor A not re-recursed (cycle guard)"
        );
    }

    // --- resolve_refs (nostrdown {{ }} resolution) ---

    #[tokio::test]
    async fn test_resolve_refs() {
        let pk_owned = test_pubkey();
        let pk = pk_owned.as_str();
        // Real section d-tags are opaque nanoids — `{{ref:chapter-three}}` must
        // resolve via the title-slug, not the d-tag. Use a non-slug d-tag here
        // to prove that path (the section is titled "Chapter Three").
        let intro = NAddr::new(KIND_PUBLICATION_SECTION, pk, "intro");
        let ch3 = NAddr::new(KIND_PUBLICATION_SECTION, pk, "sec-7h2x9");
        let root_idx = NAddr::new(KIND_PUBLICATION_INDEX, pk, "root-idx");
        let wiki = fixture_event(
            pk,
            30818,
            serde_json::json!([["d", "fable"], ["title", "Fable"]]),
            "A fable is a short story.",
        );

        let (engine, _dir) = engine_with_events(&[
            fixture_section(pk, "intro", "Introduction", "the intro body"),
            fixture_section(pk, "sec-7h2x9", "Chapter Three", "ch3 body"),
            fixture_index(pk, "root-idx", "Root", &[&intro, &ch3]),
            wiki,
        ])
        .await;
        let pe = PublicationEngine::new(&engine);

        let content = "See {{ref:chapter-three|Ch. 3}} and {{wiki:fable}}; \
                       embed {{embed:intro}}; missing {{ref:nope}}.";
        let refs = pe
            .resolve_refs(
                content,
                Some(&root_idx.to_a_tag()),
                Some(pk),
                &[],
                FetchPolicy::LocalOnly,
            )
            .await;
        assert_eq!(refs.len(), 4, "one resolved ref per token, in source order");

        // ref: resolves to the sibling by TITLE-slug (d-tag is a nanoid), keeps
        // the explicit display label.
        let r0 = &refs[0];
        assert_eq!(r0.kind, crate::nostrdown::RefKind::Ref);
        assert!(r0.found, "ref resolved via title-slug despite nanoid d-tag");
        assert_eq!(r0.label, "Ch. 3");
        assert!(r0.naddr.as_deref().unwrap().starts_with("naddr1"));
        assert_eq!(
            r0.coord.as_deref(),
            Some(format!("{KIND_PUBLICATION_SECTION}:{pk}:sec-7h2x9").as_str())
        );
        assert_eq!(r0.event_kind, Some(KIND_PUBLICATION_SECTION));

        // wiki: resolves to the 30818 article; its title lifts into the label.
        let r1 = &refs[1];
        assert_eq!(r1.kind, crate::nostrdown::RefKind::Wiki);
        assert!(r1.found);
        assert_eq!(r1.label, "Fable");
        assert_eq!(r1.event_kind, Some(30818));
        // Preview metadata populated from the resolved event.
        assert_eq!(r1.title.as_deref(), Some("Fable"));
        assert_eq!(r1.author_pubkey.as_deref(), Some(pk));

        // embed: pulls the sibling section's content for transclusion.
        let r2 = &refs[2];
        assert_eq!(r2.kind, crate::nostrdown::RefKind::Embed);
        assert!(r2.found);
        assert_eq!(r2.content.as_deref(), Some("the intro body"));
        assert_eq!(r2.label, "Introduction");

        // unresolved ref: still returned so the renderer can show its label.
        let r3 = &refs[3];
        assert!(!r3.found);
        assert_eq!(r3.label, "nope");
        assert!(r3.naddr.is_none());
    }

    /// A draft (no events in nostrdb, no publication coordinate) still resolves
    /// `{{ref:slug}}` against the inline sibling list the composer's draft-reader
    /// passes — the title-slug match, sourced from the request. This is the path
    /// the draft preview uses before anything is signed/published.
    #[tokio::test]
    async fn test_resolve_refs_draft_siblings() {
        // Empty db — nothing is published; resolution must come from the inline
        // siblings alone.
        let (engine, _dir) = engine_with_events(&[]).await;
        let pe = PublicationEngine::new(&engine);

        let siblings = vec![
            DraftSibling {
                title: Some("The Ascent".to_string()),
                d_tag: "sec-abc123".to_string(),
            },
            DraftSibling {
                title: Some("The Return".to_string()),
                d_tag: "sec-def456".to_string(),
            },
        ];

        let content = "Everything in {{ref:The Ascent}} turns; see {{ref:nope}}.";
        let refs = pe
            .resolve_refs(content, None, None, &siblings, FetchPolicy::LocalOnly)
            .await;
        assert_eq!(refs.len(), 2);

        // ref: resolves against the draft sibling by title-slug; the title lifts
        // into the label so the preview card isn't blank. No naddr — the section
        // isn't published yet — but a synthetic coord for in-draft navigation.
        let r0 = &refs[0];
        assert!(r0.found, "ref resolved against the inline draft sibling");
        assert_eq!(r0.label, "The Ascent");
        assert_eq!(r0.title.as_deref(), Some("The Ascent"));
        assert_eq!(r0.event_kind, Some(KIND_PUBLICATION_SECTION));
        assert_eq!(
            r0.coord.as_deref(),
            Some(format!("{KIND_PUBLICATION_SECTION}::sec-abc123").as_str())
        );

        // A ref naming no draft sibling stays unresolved.
        assert!(!refs[1].found);
    }

    /// A `[[wikilink]]` whose topic names a sibling section of the containing
    /// publication is an internal link: it resolves to that section (by
    /// title-slug — the d-tag is a nanoid) and beats a global wiki article
    /// carrying the same d-tag.
    #[tokio::test]
    async fn test_resolve_refs_wiki_prefers_publication_sibling() {
        let pk_owned = test_pubkey();
        let pk = pk_owned.as_str();
        let ch3 = NAddr::new(KIND_PUBLICATION_SECTION, pk, "sec-7h2x9");
        let root_idx = NAddr::new(KIND_PUBLICATION_INDEX, pk, "root-idx");
        // A global 30818 sharing the section's title-slug — the sibling wins.
        let decoy = fixture_event(
            pk,
            30818,
            serde_json::json!([["d", "chapter-three"], ["title", "Chapter Three (global)"]]),
            "global article body",
        );
        let (engine, _dir) = engine_with_events(&[
            fixture_section(pk, "sec-7h2x9", "Chapter Three", "ch3 body"),
            fixture_index(pk, "root-idx", "Root", &[&ch3]),
            decoy,
        ])
        .await;
        let pe = PublicationEngine::new(&engine);

        let refs = pe
            .resolve_refs(
                "See [[Chapter Three]].",
                Some(&root_idx.to_a_tag()),
                Some(pk),
                &[],
                FetchPolicy::LocalOnly,
            )
            .await;
        assert_eq!(refs.len(), 1);
        let r0 = &refs[0];
        assert_eq!(r0.kind, crate::nostrdown::RefKind::Wiki);
        assert!(r0.found, "wikilink resolved document-locally");
        assert_eq!(
            r0.coord.as_deref(),
            Some(format!("{KIND_PUBLICATION_SECTION}:{pk}:sec-7h2x9").as_str()),
            "the sibling section wins over the same-slug global wiki article"
        );
        assert_eq!(r0.label, "Chapter Three");
    }

    /// In the composer, a `[[wikilink]]` naming another section of the unsigned
    /// draft resolves against the inline sibling list — including a punctuated
    /// title, whose NIP-54 slug (`aesops-fables`) differs from its minted d-tag
    /// form (`aesop-s-fables`).
    #[tokio::test]
    async fn test_resolve_refs_wiki_draft_siblings() {
        let (engine, _dir) = engine_with_events(&[]).await;
        let pe = PublicationEngine::new(&engine);

        let siblings = vec![DraftSibling {
            title: Some("Aesop's Fables".to_string()),
            d_tag: "sec-abc123".to_string(),
        }];
        let refs = pe
            .resolve_refs(
                "As told in [[Aesop's Fables]]; but [[Unwritten]].",
                None,
                None,
                &siblings,
                FetchPolicy::LocalOnly,
            )
            .await;
        assert_eq!(refs.len(), 2);

        let r0 = &refs[0];
        assert_eq!(r0.kind, crate::nostrdown::RefKind::Wiki);
        assert!(r0.found, "wikilink resolved against the draft's own section");
        assert_eq!(r0.title.as_deref(), Some("Aesop's Fables"));
        assert_eq!(
            r0.coord.as_deref(),
            Some(format!("{KIND_PUBLICATION_SECTION}::sec-abc123").as_str())
        );

        // A topic naming nothing local stays unresolved (→ the UI's search
        // fallback).
        assert!(!refs[1].found);
    }

    /// Entity targets: a `{{ref:naddr…}}` (or coordinate ref) resolves ONLY
    /// when it addresses a sibling of the containing publication — a ref never
    /// leaves the document. An entity `[[nevent…]]` wikilink is a general
    /// pointer and resolves to the event itself; a coordinate `{{embed:…}}`
    /// transcludes like its naddr form.
    #[tokio::test]
    async fn test_resolve_refs_entity_targets() {
        let pk_owned = test_pubkey();
        let pk = pk_owned.as_str();
        let ch3 = NAddr::new(KIND_PUBLICATION_SECTION, pk, "sec-7h2x9");
        let root_idx = NAddr::new(KIND_PUBLICATION_INDEX, pk, "root-idx");
        let section = fixture_section(pk, "sec-7h2x9", "Chapter Three", "ch3 body");
        let event_id = section.get("id").unwrap().as_str().unwrap().to_string();
        let (engine, _dir) =
            engine_with_events(&[section, fixture_index(pk, "root-idx", "Root", &[&ch3])]).await;
        let pe = PublicationEngine::new(&engine);

        let naddr = crate::nip19::encode_naddr(30041, pk, "sec-7h2x9", &[]).unwrap();
        let nevent = crate::nip19::encode_nevent(&event_id, &[], Some(pk), Some(30041)).unwrap();
        let content = format!(
            "See {{{{ref:{naddr}}}}} and [[nostr:{nevent}][the event]]; \
             also {{{{embed:30041:{pk}:sec-7h2x9}}}}."
        );
        let refs = pe
            .resolve_refs(
                &content,
                Some(&root_idx.to_a_tag()),
                None,
                &[],
                FetchPolicy::LocalOnly,
            )
            .await;
        assert_eq!(refs.len(), 3);

        let r0 = &refs[0];
        assert_eq!(r0.kind, crate::nostrdown::RefKind::Ref);
        assert!(r0.found, "entity ref addressing a sibling resolves");
        assert_eq!(
            r0.coord.as_deref(),
            Some(format!("30041:{pk}:sec-7h2x9").as_str())
        );
        assert_eq!(r0.label, "Chapter Three", "title lifts into the label");
        assert!(r0.content.is_none(), "a ref links; it doesn't transclude");

        let r1 = &refs[1];
        assert_eq!(r1.kind, crate::nostrdown::RefKind::Wiki);
        assert!(r1.found, "entity wikilink resolved to the local event");
        assert_eq!(r1.event_id.as_deref(), Some(event_id.as_str()));
        assert_eq!(r1.label, "the event", "explicit display wins");
        assert!(r1.coord.is_none(), "nevent targets have no coordinate");

        // The coordinate embed rode the entity pipeline: verbatim match,
        // content transcluded — not slug-mangled.
        let r2 = &refs[2];
        assert_eq!(r2.kind, crate::nostrdown::RefKind::Embed);
        assert!(r2.found, "coordinate embed resolved");
        assert_eq!(r2.content.as_deref(), Some("ch3 body"));
        assert_eq!(
            r2.coord.as_deref(),
            Some(format!("30041:{pk}:sec-7h2x9").as_str())
        );
    }

    /// The target form sets a ref's scope (decided 2026-09-15): a slug is a
    /// handle inside the document, an entity is a pointer that may leave it.
    /// An entity ref that addresses no sibling resolves as a direct event link
    /// (sibling-first, else entity) — local → filled, not local → `pending`,
    /// nevent → `event_id`. A slug ref still never leaves the document.
    #[tokio::test]
    async fn test_resolve_refs_entity_ref_scope_by_target() {
        let pk_owned = test_pubkey();
        let pk = pk_owned.as_str();
        // The referenced event exists locally — but there is no containing
        // publication, so it is nobody's sibling.
        let section = fixture_section(pk, "sec-7h2x9", "Chapter Three", "ch3 body");
        let event_id = section.get("id").unwrap().as_str().unwrap().to_string();
        let (engine, _dir) = engine_with_events(&[section]).await;
        let pe = PublicationEngine::new(&engine);

        let naddr = crate::nip19::encode_naddr(30041, pk, "sec-7h2x9", &[]).unwrap();
        let foreign = crate::nip19::encode_naddr(30818, pk, "nowhere", &[]).unwrap();
        let nevent = crate::nip19::encode_nevent(&event_id, &[], Some(pk), Some(30041)).unwrap();
        let content = format!(
            "{{{{ref:{naddr}}}}} {{{{ref:{foreign}|elsewhere}}}} {{{{ref:{nevent}}}}} {{{{ref:chapter-three}}}}"
        );
        let refs = pe
            .resolve_refs(&content, None, None, &[], FetchPolicy::LocalOnly)
            .await;
        assert_eq!(refs.len(), 4);

        let r0 = &refs[0];
        assert!(r0.found, "an entity ref outside any publication resolves as a link");
        assert!(!r0.pending);
        assert_eq!(
            r0.coord.as_deref(),
            Some(format!("30041:{pk}:sec-7h2x9").as_str())
        );
        assert_eq!(r0.label, "Chapter Three", "title lifts into the label");
        assert!(r0.content.is_none(), "a ref links; it doesn't transclude");

        let r1 = &refs[1];
        assert!(r1.found, "a valid address is found even when not local");
        assert!(r1.pending, "…but pending until fetched");
        assert_eq!(r1.label, "elsewhere", "explicit display wins");

        let r2 = &refs[2];
        assert!(r2.found, "an nevent ref resolves as a direct event link");
        assert_eq!(r2.event_id.as_deref(), Some(event_id.as_str()));
        assert!(r2.coord.is_none());

        let r3 = &refs[3];
        assert!(!r3.found, "a slug ref is a document handle: no sibling, no match");
        assert!(!r3.pending);
    }

    /// Global wiki fallback semantics: 30818 matches by `d` (the topic IS the
    /// article name); 30040/30041 match by their `T` title-slug tag (their `d`
    /// tags are opaque nanoids, deliberately not topic handles).
    #[tokio::test]
    async fn test_resolve_refs_wiki_30818_only() {
        let pk_owned = test_pubkey();
        let pk = pk_owned.as_str();
        // Global wikilinks resolve to 30818 by `d` ONLY (decided 2026-08-12):
        // a 30041 with a matching `T` title-slug — the former fallback — must
        // no longer be a global link target.
        let section = fixture_event(
            pk,
            30041,
            serde_json::json!([
                ["d", "sec-9x1k2"],
                ["title", "Knowledge Problem"],
                ["T", "knowledge-problem"]
            ]),
            "section body",
        );
        // Nor a 30041 whose *d* happens to match the topic.
        let decoy = fixture_event(
            pk,
            30041,
            serde_json::json!([["d", "knowledge-problem"], ["title", "Decoy"]]),
            "decoy body",
        );
        // The real wiki article — this is what resolves.
        let wiki = fixture_event(
            pk,
            30818,
            serde_json::json!([["d", "knowledge-problem"], ["title", "Knowledge Problem"]]),
            "wiki body",
        );
        let (engine, _dir) = engine_with_events(&[section, decoy, wiki]).await;
        let pe = PublicationEngine::new(&engine);

        let refs = pe
            .resolve_refs(
                "See [[knowledge problem]].",
                None,
                None,
                &[],
                FetchPolicy::LocalOnly,
            )
            .await;
        assert_eq!(refs.len(), 1);
        let r0 = &refs[0];
        assert!(r0.found, "wiki resolved to the 30818 by d-tag");
        assert_eq!(
            r0.coord.as_deref(),
            Some(format!("30818:{pk}:knowledge-problem").as_str())
        );

        // Without the 30818, the same link stays unresolved — sections are
        // ref:/sibling territory, not global wikilink targets.
        let (engine2, _dir2) = engine_with_events(&[
            fixture_event(
                pk,
                30041,
                serde_json::json!([
                    ["d", "sec-9x1k2"],
                    ["title", "Knowledge Problem"],
                    ["T", "knowledge-problem"]
                ]),
                "section body",
            ),
        ])
        .await;
        let pe2 = PublicationEngine::new(&engine2);
        let refs2 = pe2
            .resolve_refs(
                "See [[knowledge problem]].",
                None,
                None,
                &[],
                FetchPolicy::LocalOnly,
            )
            .await;
        assert_eq!(refs2.len(), 1);
        assert!(
            !refs2[0].found,
            "a 30041 T-slug match no longer resolves a global wikilink"
        );
    }

    /// An entity `{{embed:naddr…}}` whose event isn't local resolves as a valid
    /// *address* (`found`) but `pending` — the card then offers a relay fetch.
    /// Resolve itself never touches the network (LocalOnly), so a missing embed
    /// can't stall a page render.
    #[tokio::test]
    async fn test_resolve_refs_entity_pending() {
        let pk_owned = test_pubkey();
        let pk = pk_owned.as_str();
        let (engine, _dir) = engine_with_events(&[]).await; // empty db
        let pe = PublicationEngine::new(&engine);

        let naddr =
            crate::nip19::encode_naddr(KIND_PUBLICATION_SECTION as u32, pk, "ghost-section", &[])
                .expect("encode naddr");
        let content = format!("see {{{{embed:{naddr}}}}}");
        let refs = pe
            .resolve_refs(&content, None, None, &[], FetchPolicy::LocalOnly)
            .await;
        assert_eq!(refs.len(), 1);
        let r = &refs[0];
        assert!(r.found, "the naddr is a valid address");
        assert!(r.pending, "event not local → pending a fetch");
        assert!(r.content.is_none(), "nothing transcluded yet");
        assert_eq!(r.event_kind, Some(KIND_PUBLICATION_SECTION));
        assert_eq!(
            r.coord.as_deref(),
            Some(format!("{KIND_PUBLICATION_SECTION}:{pk}:ghost-section").as_str())
        );
    }

    // --- stream_publication_tree (streaming loader) ---

    /// Drain a streaming load into a vec of events (test helper).
    async fn stream_to_vec(
        engine: &Engine,
        addr: &NAddr,
        max_depth: usize,
    ) -> (usize, Vec<PubLoadEvent>) {
        let pe = PublicationEngine::new(engine);
        let (tx, mut rx) = tokio::sync::mpsc::channel::<PubLoadEvent>(256);
        let loader = pe.stream_publication_tree(addr, max_depth, FetchPolicy::LocalOnly, tx);
        let drain = async {
            let mut events = Vec::new();
            while let Some(ev) = rx.recv().await {
                events.push(ev);
            }
            events
        };
        tokio::join!(loader, drain)
    }

    #[tokio::test]
    async fn stream_places_listed_events_and_videos_in_tag_order() {
        let pk = &test_pubkey();
        let clip = fixture_event(pk, 34235, serde_json::json!([["d", "clip"], ["title", "Clip"], ["imeta", "url https://a/v.mp4", "m video/mp4"]]), "About it");
        let poll = fixture_event(pk, 1068, serde_json::json!([["d", "poll"], ["option", "0", "Yes"]]), "Is it?");
        let poll_id = poll["id"].as_str().unwrap().to_string();
        let gone = "ab".repeat(32);
        let root = fixture_event(pk, KIND_PUBLICATION_INDEX, serde_json::json!([
            ["d", "course"], ["title", "Course"],
            ["e", poll_id, "", pk], ["a", format!("34235:{pk}:clip")], ["e", gone]
        ]), "");
        let (engine, _dir) = engine_with_events(&[clip, poll, root]).await;
        let addr = NAddr::new(KIND_PUBLICATION_INDEX, pk, "course");
        let (total, events) = stream_to_vec(&engine, &addr, 1).await;
        assert_eq!(total, 4, "index + three children, each answered once");
        let PubLoadEvent::Index { children, .. } = &events[0] else { panic!("index first") };
        assert_eq!(children.iter().map(|c| c.addr.d_tag.as_str()).collect::<Vec<_>>(), vec![poll_id.as_str(), "clip", gone.as_str()]);
        let cards: Vec<(u64, Option<String>)> = events.iter().filter_map(|e| match e {
            PubLoadEvent::Leaf { card: Some(c), content, .. } => { assert!(content.is_none()); Some((c.kind, c.text.clone())) }
            _ => None,
        }).collect();
        assert_eq!(cards, vec![(34235, Some("About it".into())), (1068, Some("Is it?".into()))]);
        assert_eq!(events.iter().filter(|e| matches!(e, PubLoadEvent::Error { .. })).count(), 1);
    }

    #[tokio::test]
    async fn test_stream_tree_emits_per_node() {
        let pk_owned = test_pubkey();
        let pk = pk_owned.as_str();
        let root_sec = NAddr::new(KIND_PUBLICATION_SECTION, pk, "root-sec");
        let nested_sec = NAddr::new(KIND_PUBLICATION_SECTION, pk, "nested-sec");
        let nested_idx = NAddr::new(KIND_PUBLICATION_INDEX, pk, "nested-idx");
        let root_idx = NAddr::new(KIND_PUBLICATION_INDEX, pk, "root-idx");

        let (engine, _dir) = engine_with_events(&[
            fixture_section(pk, "root-sec", "Root Section", "root body"),
            fixture_section(pk, "nested-sec", "Nested Section", "nested body"),
            fixture_index(pk, "nested-idx", "Nested", &[&nested_sec]),
            fixture_index(pk, "root-idx", "Root", &[&root_sec, &nested_idx]),
        ])
        .await;

        let (total, events) = stream_to_vec(&engine, &root_idx, 1).await;

        let indexes = events
            .iter()
            .filter(|e| matches!(e, PubLoadEvent::Index { .. }))
            .count();
        let leaves = events
            .iter()
            .filter(|e| matches!(e, PubLoadEvent::Leaf { .. }))
            .count();
        let errors = events
            .iter()
            .filter(|e| matches!(e, PubLoadEvent::Error { .. }))
            .count();
        assert_eq!(indexes, 2, "one Index per 30040");
        assert_eq!(leaves, 2, "one Leaf per resolved section");
        assert_eq!(errors, 0);

        // Exactly one Done, last, carrying the authoritative in-horizon total.
        match events.last() {
            Some(PubLoadEvent::Done { total: t }) => {
                assert_eq!(*t, total);
                assert_eq!(*t, 4, "2 indexes + 2 leaves");
            }
            other => panic!("expected Done last, got {other:?}"),
        }

        // The root index is emitted first, before any nested events.
        match events.first() {
            Some(PubLoadEvent::Index { is_root, .. }) => assert!(*is_root),
            other => panic!("expected root Index first, got {other:?}"),
        }
    }

    /// Format precedence on the stream: a leaf's own `m` wins; an untagged
    /// leaf inherits from the nearest enclosing 30040 that declares a `text/*`
    /// `m`; an index stamped `application/json` (NKBIP-06) declares nothing
    /// and passes the outer inheritance through; no tags anywhere = none.
    #[test]
    fn format_fields_precedence_is_own_kind_inherited() {
        let inh = FormatInherit {
            mimetype: "text/markdown".into(),
            from: NAddr::new(KIND_PUBLICATION_INDEX, &test_pubkey(), "idx"),
        };
        // Own tag beats everything.
        assert_eq!(
            format_fields(Some("text/org"), Some("text/asciidoc"), Some(&inh)),
            (
                Some("text/org".into()),
                Some("text/org".into()),
                FORMAT_SOURCE_OWN,
                None
            )
        );
        // A kind's spec-defined format beats an ancestor's declaration.
        assert_eq!(
            format_fields(None, Some("text/asciidoc"), Some(&inh)),
            (None, Some("text/asciidoc".into()), FORMAT_SOURCE_KIND, None)
        );
        assert_eq!(
            format_fields(None, None, Some(&inh)),
            (
                None,
                Some("text/markdown".into()),
                FORMAT_SOURCE_INHERITED,
                Some(inh.from.clone())
            )
        );
        assert_eq!(
            format_fields(None, None, None),
            (None, None, FORMAT_SOURCE_NONE, None)
        );
    }

    #[tokio::test]
    async fn test_stream_tree_effective_format() {
        let pk_owned = test_pubkey();
        let pk = pk_owned.as_str();
        let own = NAddr::new(KIND_PUBLICATION_SECTION, pk, "own");
        let inherits = NAddr::new(KIND_PUBLICATION_SECTION, pk, "inherits");
        let deep = NAddr::new(KIND_PUBLICATION_SECTION, pk, "deep");
        let bare = NAddr::new(KIND_PUBLICATION_SECTION, pk, "bare");
        let json_idx = NAddr::new(KIND_PUBLICATION_INDEX, pk, "json-idx");
        let md_idx = NAddr::new(KIND_PUBLICATION_INDEX, pk, "md-idx");
        let bare_idx = NAddr::new(KIND_PUBLICATION_INDEX, pk, "bare-idx");
        let root_idx = NAddr::new(KIND_PUBLICATION_INDEX, pk, "root-idx");

        let (engine, _dir) = engine_with_events(&[
            // Legacy `format` tag on the leaf itself → own.
            fixture_section_tagged(pk, "own", "Own", "* org", &[("format", "org")]),
            fixture_section(pk, "inherits", "Inherits", "md"),
            fixture_section(pk, "deep", "Deep", "md too"),
            fixture_section(pk, "bare", "Bare", "nothing"),
            // An NKBIP-06-style index: `application/json` is not a content format.
            fixture_index_tagged(pk, "json-idx", "Json", &[&deep], &[("m", "application/json")]),
            fixture_index_tagged(
                pk,
                "md-idx",
                "Md",
                &[&own, &inherits, &json_idx],
                &[("m", "text/markdown")],
            ),
            fixture_index(pk, "bare-idx", "Bare", &[&bare]),
            fixture_index(pk, "root-idx", "Root", &[&md_idx, &bare_idx]),
        ])
        .await;

        let (_total, events) = stream_to_vec(&engine, &root_idx, 3).await;
        let leaf = |d: &str| {
            events
                .iter()
                .find_map(|e| match e {
                    PubLoadEvent::Leaf {
                        addr,
                        format,
                        effective_format,
                        format_source,
                        format_from,
                        ..
                    } if addr.d_tag == d => Some((
                        format.clone(),
                        effective_format.clone(),
                        *format_source,
                        format_from.clone(),
                    )),
                    _ => None,
                })
                .unwrap_or_else(|| panic!("no leaf {d}"))
        };
        assert_eq!(
            leaf("own"),
            (Some("text/org".into()), Some("text/org".into()), "own", None)
        );
        assert_eq!(
            leaf("inherits"),
            (None, Some("text/markdown".into()), "inherited", Some(md_idx.clone()))
        );
        // Through the application/json index: still the markdown ancestor.
        assert_eq!(
            leaf("deep"),
            (None, Some("text/markdown".into()), "inherited", Some(md_idx.clone()))
        );
        assert_eq!(leaf("bare"), (None, None, "none", None));

        // The markdown index reports its own declaration; the json one inherits.
        let idx = |d: &str| {
            events
                .iter()
                .find_map(|e| match e {
                    PubLoadEvent::Index {
                        addr,
                        format,
                        effective_format,
                        format_source,
                        ..
                    } if addr.d_tag == d => {
                        Some((format.clone(), effective_format.clone(), *format_source))
                    }
                    _ => None,
                })
                .unwrap_or_else(|| panic!("no index {d}"))
        };
        assert_eq!(
            idx("md-idx"),
            (Some("text/markdown".into()), Some("text/markdown".into()), "own")
        );
        assert_eq!(idx("json-idx"), (None, Some("text/markdown".into()), "inherited"));
        assert_eq!(idx("root-idx"), (None, None, "none"));
    }

    #[tokio::test]
    async fn test_stream_tree_in_horizon_flag() {
        let pk_owned = test_pubkey();
        let pk = pk_owned.as_str();
        let nested_idx = NAddr::new(KIND_PUBLICATION_INDEX, pk, "nested-idx");
        let root_idx = NAddr::new(KIND_PUBLICATION_INDEX, pk, "root-idx");

        let (engine, _dir) = engine_with_events(&[
            fixture_index(pk, "nested-idx", "Nested", &[]),
            fixture_index(pk, "root-idx", "Root", &[&nested_idx]),
        ])
        .await;

        // depth 0: the nested index is beyond the horizon.
        let (_total, events) = stream_to_vec(&engine, &root_idx, 0).await;

        let children = events
            .iter()
            .find_map(|e| match e {
                PubLoadEvent::Index {
                    is_root: true,
                    children,
                    ..
                } => Some(children),
                _ => None,
            })
            .expect("root Index present");
        assert_eq!(children.len(), 1);
        assert!(children[0].is_index);
        assert!(
            !children[0].in_horizon,
            "nested index beyond depth 0 is a frontier stub"
        );
        // No Index event was streamed for the beyond-horizon nested index.
        let nested_indexes = events
            .iter()
            .filter(|e| matches!(e, PubLoadEvent::Index { is_root: false, .. }))
            .count();
        assert_eq!(nested_indexes, 0);
    }

    #[tokio::test]
    async fn test_stream_tree_zettel_leaf() {
        let pk_owned = test_pubkey();
        let pk = pk_owned.as_str();
        let longform = NAddr::new(30023, pk, "lf");
        let root_idx = NAddr::new(KIND_PUBLICATION_INDEX, pk, "z-idx");

        let longform_event = fixture_event(
            pk,
            30023,
            serde_json::json!([["d", "lf"], ["title", "Longform"]]),
            "longform body",
        );
        let (engine, _dir) = engine_with_events(&[
            longform_event,
            fixture_index(pk, "z-idx", "Zettel Index", &[&longform]),
        ])
        .await;

        let (_total, events) = stream_to_vec(&engine, &root_idx, 0).await;

        let (addr, content) = events
            .iter()
            .find_map(|e| match e {
                PubLoadEvent::Leaf { addr, content, .. } => Some((addr, content)),
                _ => None,
            })
            .expect("a 30023 leaf was streamed");
        assert_eq!(addr.kind, 30023);
        assert_eq!(content.as_deref(), Some("longform body"));
    }

    #[tokio::test]
    async fn test_stream_tree_cancellation() {
        let pk_owned = test_pubkey();
        let pk = pk_owned.as_str();
        let sec = NAddr::new(KIND_PUBLICATION_SECTION, pk, "sec");
        let root_idx = NAddr::new(KIND_PUBLICATION_INDEX, pk, "root-idx");

        let (engine, _dir) = engine_with_events(&[
            fixture_section(pk, "sec", "Section", "body"),
            fixture_index(pk, "root-idx", "Root", &[&sec]),
        ])
        .await;
        let pe = PublicationEngine::new(&engine);

        // Receiver dropped before the loader starts — every send fails, so the
        // recursion unwinds at once. This test completing proves termination.
        let (tx, rx) = tokio::sync::mpsc::channel::<PubLoadEvent>(256);
        drop(rx);
        let total = pe
            .stream_publication_tree(&root_idx, 5, FetchPolicy::LocalOnly, tx)
            .await;
        assert!(total <= 2, "aborted load emits almost nothing, got {total}");
    }

    // === Republish diff (pure section matching) ===

    fn flat<'a>(title: &'a str, d_tag: &'a str, content: &'a str) -> FlatSection<'a> {
        FlatSection {
            title,
            d_tag,
            content,
        }
    }

    fn sec(title: &str, content: &str) -> RepublishSectionInput {
        RepublishSectionInput {
            title: title.to_string(),
            content: content.to_string(),
        }
    }

    #[test]
    fn republish_diff_matches_added_removed_by_slug() {
        let addr = NAddr::new(KIND_PUBLICATION_INDEX, &test_pubkey(), "my-pub");
        let existing = vec![
            flat("Introduction", "d-intro", "old intro body"),
            flat("Method", "d-method", "method body"),
            flat("Conclusion", "d-concl", "concl body"),
        ];
        // New set: Introduction (changed), Method (unchanged), Results (new).
        // Conclusion is dropped → removed.
        let incoming = vec![
            sec("Introduction", "NEW intro body"),
            sec("Method", "method body"),
            sec("Results", "fresh results"),
        ];

        let diff = compute_republish_diff(
            addr.clone(),
            "My Pub".to_string(),
            &existing,
            &incoming,
        );

        assert_eq!(diff.existing_addr, addr);
        assert_eq!(diff.pub_d_tag, "my-pub");

        // Two matched (Introduction, Method), one added (Results).
        assert_eq!(diff.matched.len(), 2);
        let intro = diff.matched.iter().find(|m| m.t == "introduction").unwrap();
        assert_eq!(intro.d_tag.as_deref(), Some("d-intro"));
        assert_eq!(intro.content_changed, Some(true));
        let method = diff.matched.iter().find(|m| m.t == "method").unwrap();
        assert_eq!(method.content_changed, Some(false));

        assert_eq!(diff.added.len(), 1);
        assert_eq!(diff.added[0].t, "results");
        assert_eq!(diff.added[0].d_tag, None);

        // Conclusion removed.
        assert_eq!(diff.removed.len(), 1);
        assert_eq!(diff.removed[0].t, "conclusion");
        assert_eq!(diff.removed[0].d_tag.as_deref(), Some("d-concl"));

        // sectionDTagByT carries the matched reuse map only.
        assert_eq!(diff.section_d_tag_by_t.len(), 2);
        assert_eq!(
            diff.section_d_tag_by_t.get("introduction").map(String::as_str),
            Some("d-intro")
        );
    }

    #[test]
    fn republish_diff_content_trim_insensitive() {
        // Whitespace-only differences are not a content change (matches the TS
        // twin's `.trim()` comparison).
        let addr = NAddr::new(KIND_PUBLICATION_INDEX, &test_pubkey(), "p");
        let existing = vec![flat("Intro", "d1", "  body \n")];
        let incoming = vec![sec("Intro", "body")];
        let diff = compute_republish_diff(addr, "P".into(), &existing, &incoming);
        assert_eq!(diff.matched[0].content_changed, Some(false));
    }

    #[test]
    fn republish_diff_all_added_when_no_overlap() {
        let addr = NAddr::new(KIND_PUBLICATION_INDEX, &test_pubkey(), "p");
        let existing = vec![flat("Old One", "d1", "x")];
        let incoming = vec![sec("Brand New", "y")];
        let diff = compute_republish_diff(addr, "P".into(), &existing, &incoming);
        assert_eq!(diff.matched.len(), 0);
        assert_eq!(diff.added.len(), 1);
        assert_eq!(diff.removed.len(), 1);
        assert!(diff.section_d_tag_by_t.is_empty());
    }

    fn blank_resolved() -> crate::nostrdown::ResolvedRef {
        crate::nostrdown::ResolvedRef { kind: crate::nostrdown::RefKind::Ref, start: 0, end: 0, target: String::new(), label: String::new(), found: false, pending: false, naddr: None, coord: None, event_id: None, event_kind: None, content: None, title: None, summary: None, image: None, author: None, author_pubkey: None, created_at: None }
    }

    #[test]
    fn a_definition_ref_resolves_with_its_first_sentence_as_summary() {
        let ev = serde_json::json!({
            "kind": 30041, "pubkey": "f".repeat(64), "created_at": 1, "content": "Two theories are incommensurable when the terms of one cannot be translated into the other. Background: Kuhn and Feyerabend, 1962.",
            "tags": [["d", "b9w1qe"], ["title", "Incommensurability"], ["t", "definition"]]
        });
        let mut r = blank_resolved();
        apply_event(&mut r, &ev, false, false);
        assert_eq!(r.title.as_deref(), Some("Incommensurability"));
        assert_eq!(r.summary.as_deref(), Some("Two theories are incommensurable when the terms of one cannot be translated into the other."));
        // a plain section keeps the old behaviour: no summary without a tag
        let plain = serde_json::json!({ "kind": 30041, "content": "Body. More.", "tags": [["d", "x"], ["title", "Plain"]] });
        let mut r2 = blank_resolved();
        apply_event(&mut r2, &plain, false, false);
        assert!(r2.summary.is_none());
        assert_eq!(first_sentence("  one two!  three"), Some("one two!".into()));
        assert_eq!(first_sentence("\n\n"), None);
    }
}
