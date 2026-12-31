//! What a publication actually contains, found by walking it — not by
//! asking for the kinds we expect.
//!
//! A 30040 lists its content with `a` tags (any replaceable / addressable
//! kind: sections, articles, wiki pages, videos, apps, …) and may place
//! regular events in the reading order with `e` tags (a kind-21 video, a
//! picture, a poll). `child_refs` reads both in tag order; `ContentsEngine::
//! walk` follows nested indexes; `bucket` counts what was found per kind;
//! `EventCard` is what a reader needs to show an event that is not prose.
//!
//! Pure except for `ContentsEngine`, which only reads the local store.

use crate::engine::{Engine, FetchPolicy};
use crate::publication::{is_leaf_kind, NAddr, KIND_PUBLICATION_INDEX};
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};

/// Levels a walk follows below the root, and the most nodes it returns.
pub const WALK_DEPTH: usize = 8;
pub const WALK_MAX_NODES: usize = 5000;

/// One thing an index lists.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ChildRef {
    /// `a` tag: a nested index or an addressable leaf.
    Addr(NAddr),
    /// `e` tag: a regular event, by id. `pubkey` is the tag's author hint
    /// (empty when it gives none).
    Event { id: String, pubkey: String },
}

fn is_hex64(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn tags(event: &Value) -> impl Iterator<Item = Vec<&str>> {
    event.get("tags").and_then(Value::as_array).into_iter().flatten().filter_map(|t| {
        Some(t.as_array()?.iter().map(|v| v.as_str().unwrap_or("")).collect::<Vec<_>>())
    })
}

fn first<'a>(event: &'a Value, name: &str) -> Option<&'a str> {
    tags(event).find(|t| t.first() == Some(&name) && t.get(1).is_some_and(|v| !v.is_empty())).map(|t| t[1])
}

fn str_of<'a>(event: &'a Value, key: &str) -> &'a str {
    event.get(key).and_then(Value::as_str).unwrap_or("")
}

fn kind_of(event: &Value) -> u64 {
    event.get("kind").and_then(Value::as_u64).unwrap_or(0)
}

/// Everything an index lists, in tag order, each once. Skipped: fork markers
/// (lineage, not content), any other *marked* `e` tag (`reply`, `source`, …),
/// and an `e` that only pins the version of an `a` child.
pub fn child_refs(index: &Value) -> Vec<ChildRef> {
    let pinned: HashSet<&str> = tags(index)
        .filter(|t| t.first() == Some(&"a"))
        .filter_map(|t| t.get(3).copied())
        .filter(|v| is_hex64(v))
        .collect();
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for t in tags(index) {
        let mark = t.get(3).copied().unwrap_or("");
        let child = match (t.first().copied(), t.get(1).copied()) {
            (Some("a"), Some(v)) if mark != "fork" => match NAddr::from_a_tag(v) {
                Some(a) if a.kind == KIND_PUBLICATION_INDEX || is_leaf_kind(a.kind) => ChildRef::Addr(a),
                _ => continue,
            },
            (Some("e"), Some(id)) if is_hex64(id) && (mark.is_empty() || is_hex64(mark)) => {
                if pinned.contains(id) {
                    continue;
                }
                ChildRef::Event { id: id.to_ascii_lowercase(), pubkey: mark.to_string() }
            }
            _ => continue,
        };
        if seen.insert(child.clone()) {
            out.push(child);
        }
    }
    out
}

/// The slot address an `e` child travels under in the publication stream:
/// kind 0 with the event id as `d`. Kind 0 is never an index child itself,
/// so it cannot collide with a real coordinate. The leaf's `event_id` and
/// `card.kind` carry the truth.
pub fn slot_addr(id: &str, pubkey: &str) -> NAddr {
    NAddr::new(0, pubkey, id)
}

/// NIP-01 filters for a set of regular events.
pub fn id_filters(ids: &[String]) -> Vec<Value> {
    ids.chunks(50).map(|c| json!({"ids": c, "limit": c.len()})).collect()
}

/// A node the walk reached. `event` is `None` when it is not local.
#[derive(Debug, Clone)]
pub struct Node {
    pub child: ChildRef,
    pub event: Option<Value>,
}

/// The tree's nodes of one kind, in reading order of first appearance.
#[derive(Debug, Clone, Serialize)]
pub struct KindBucket {
    /// `None`: listed by event id and not local, so its kind is unknown.
    pub kind: Option<u64>,
    pub name: Option<String>,
    /// How many the publication lists.
    pub total: usize,
    /// How many of those are not in the local store.
    pub missing: usize,
    pub events: Vec<Value>,
}

/// Count `nodes` per kind.
pub fn bucket(nodes: Vec<Node>) -> Vec<KindBucket> {
    let mut out: Vec<KindBucket> = Vec::new();
    for n in nodes {
        let kind = match (&n.event, &n.child) {
            (Some(ev), _) => Some(kind_of(ev)),
            (None, ChildRef::Addr(a)) => Some(a.kind),
            (None, ChildRef::Event { .. }) => None,
        };
        let i = out.iter().position(|b| b.kind == kind).unwrap_or_else(|| {
            out.push(KindBucket { kind, name: kind.and_then(kind_name), total: 0, missing: 0, events: Vec::new() });
            out.len() - 1
        });
        out[i].total += 1;
        match n.event {
            Some(ev) => out[i].events.push(ev),
            None => out[i].missing += 1,
        }
    }
    out
}

fn kind_name(kind: u64) -> Option<String> {
    u32::try_from(kind).ok().and_then(crate::stats::kind_label).map(str::to_string)
}

/// A media file an event carries (NIP-92 `imeta`, else plain `url` tags).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Media {
    /// `video` | `audio` | `image`
    pub role: &'static str,
    /// The primary address first, then its fallbacks.
    pub urls: Vec<String>,
    pub mime: Option<String>,
    pub poster: Option<String>,
    pub alt: Option<String>,
    pub dim: Option<String>,
    pub duration: Option<f64>,
}

/// A NIP-71 `text-track`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TextTrack {
    pub url: String,
    pub kind: String,
    pub lang: Option<String>,
}

/// What a reader shows for an event that is not prose.
#[derive(Debug, Clone, Serialize)]
pub struct EventCard {
    pub kind: u64,
    pub kind_name: Option<String>,
    /// The event's own words: its description, a poll's question. Clipped.
    pub text: Option<String>,
    pub media: Vec<Media>,
    pub tracks: Vec<TextTrack>,
    /// A poll's options (NIP-88).
    pub options: Vec<String>,
}

fn is_web(u: &str) -> bool {
    let l = u.to_ascii_lowercase();
    l.starts_with("https://") || l.starts_with("http://")
}

/// What a file is: by its mimetype, else by what its event's kind is about.
fn media_role(kind: u64, mime: Option<&str>) -> Option<&'static str> {
    let m = mime.unwrap_or("").to_ascii_lowercase();
    if m.starts_with("video/") || m == "application/x-mpegurl" || m == "application/vnd.apple.mpegurl" {
        return Some("video");
    }
    if m.starts_with("audio/") {
        return Some("audio");
    }
    if m.starts_with("image/") {
        return Some("image");
    }
    match kind {
        _ if !m.is_empty() => None,
        21 | 22 | 34235 | 34236 => Some("video"),
        20 => Some("image"),
        _ => None,
    }
}

/// The media an event declares.
pub fn media_of(event: &Value) -> Vec<Media> {
    let kind = kind_of(event);
    let mut out = Vec::new();
    for t in tags(event).filter(|t| t.first() == Some(&"imeta")) {
        let mut m = Media { role: "", urls: vec![], mime: None, poster: None, alt: None, dim: None, duration: None };
        let mut fallbacks = Vec::new();
        for (k, v) in t[1..].iter().filter_map(|p| p.split_once(' ')) {
            let v = v.trim();
            match k {
                "url" if is_web(v) => m.urls.push(v.into()),
                "fallback" if is_web(v) => fallbacks.push(v.to_string()),
                "m" => m.mime = Some(v.into()),
                "image" | "thumb" if m.poster.is_none() && is_web(v) => m.poster = Some(v.into()),
                "alt" => m.alt = Some(v.into()),
                "dim" => m.dim = Some(v.into()),
                "duration" => m.duration = v.parse().ok(),
                _ => {}
            }
        }
        m.urls.extend(fallbacks);
        let Some(role) = media_role(kind, m.mime.as_deref()) else { continue };
        if m.urls.is_empty() {
            continue;
        }
        m.role = role;
        out.push(m);
    }
    // Older video / file events carry the address in plain tags.
    if out.is_empty() {
        if let (Some(url), Some(role)) = (first(event, "url").filter(|u| is_web(u)), media_role(kind, first(event, "m"))) {
            out.push(Media {
                role,
                urls: vec![url.into()],
                mime: first(event, "m").map(Into::into),
                poster: first(event, "image").or_else(|| first(event, "thumb")).filter(|u| is_web(u)).map(Into::into),
                alt: None,
                dim: first(event, "dim").map(Into::into),
                duration: None,
            });
        }
    }
    let duration = first(event, "duration").and_then(|d| d.parse().ok());
    let alt = first(event, "alt");
    for m in &mut out {
        m.duration = m.duration.or(duration);
        m.alt = m.alt.take().or_else(|| alt.map(Into::into));
    }
    out
}

pub fn card_of(event: &Value) -> EventCard {
    const CLIP: usize = 1200;
    let kind = kind_of(event);
    let media = media_of(event);
    // The content is the description on media kinds, notes and polls. On a
    // kind we don't know it may be data (JSON, a page's HTML), so only its
    // own summary / alt tags speak for it.
    let prose = !media.is_empty() || matches!(kind, 1 | 11 | 20 | 21 | 22 | 1068 | 1111 | 9802 | 34235 | 34236);
    let text = Some(str_of(event, "content").trim())
        .filter(|c| prose && !c.is_empty())
        .or_else(|| ["summary", "description", "alt"].iter().find_map(|n| first(event, n)))
        .map(|s| {
            if s.chars().count() > CLIP {
                s.chars().take(CLIP).chain(['…']).collect()
            } else {
                s.to_string()
            }
        });
    EventCard {
        kind,
        kind_name: kind_name(kind),
        text,
        media,
        tracks: tags(event)
            .filter(|t| t.first() == Some(&"text-track") && t.get(1).is_some_and(|u| is_web(u)))
            .map(|t| TextTrack {
                url: t[1].into(),
                kind: t.get(2).filter(|k| !k.is_empty()).copied().unwrap_or("captions").into(),
                lang: t.get(3).filter(|l| !l.is_empty()).map(|l| l.to_string()),
            })
            .collect(),
        options: if kind == 1068 {
            tags(event).filter(|t| t.first() == Some(&"option")).filter_map(|t| t.get(2).map(|s| s.to_string())).collect()
        } else {
            Vec::new()
        },
    }
}

pub struct ContentsEngine<'a> {
    engine: &'a Engine,
}

impl<'a> ContentsEngine<'a> {
    pub fn new(engine: &'a Engine) -> Self {
        Self { engine }
    }

    async fn local(&self, filters: Vec<Value>) -> Vec<Value> {
        if filters.is_empty() {
            return Vec::new();
        }
        self.engine.get_events(filters, FetchPolicy::LocalOnly, None).await.map(|r| r.events).unwrap_or_default()
    }

    /// Regular events by id, for those that are local.
    pub async fn by_ids(&self, ids: &[String]) -> HashMap<String, Value> {
        self.local(id_filters(ids)).await.into_iter().map(|e| (str_of(&e, "id").to_string(), e)).collect()
    }

    /// Wait until just-fetched events can be read back. nostrdb stores on its
    /// own threads, so a walk right after a fetch can miss what the fetch
    /// brought and take the tree for complete. Gives up once nothing new has
    /// landed for a while: the store refuses some events.
    pub async fn settle(&self, mut ids: Vec<String>) {
        const STEP: std::time::Duration = std::time::Duration::from_millis(10);
        const QUIET: std::time::Duration = std::time::Duration::from_millis(500);
        let mut progress = std::time::Instant::now();
        while !ids.is_empty() {
            let stored = self.by_ids(&ids).await;
            if !stored.is_empty() {
                ids.retain(|id| !stored.contains_key(id));
                progress = std::time::Instant::now();
            } else if progress.elapsed() >= QUIET {
                break;
            }
            if !ids.is_empty() {
                tokio::time::sleep(STEP).await;
            }
        }
    }

    /// Everything below `root`, from the local store, in reading order. The
    /// root itself is not a node. A node listed twice counts once.
    pub async fn walk(&self, root: &Value, max_depth: usize) -> Vec<Node> {
        let mut events: HashMap<ChildRef, Value> = HashMap::new();
        let mut seen: HashSet<ChildRef> = HashSet::new();
        if let Some(d) = first(root, "d") {
            seen.insert(ChildRef::Addr(NAddr::new(kind_of(root), str_of(root, "pubkey"), d)));
        }
        // Level by level, so each level is one batch of local reads.
        let mut level = child_refs(root);
        for _ in 0..max_depth {
            level.retain(|c| seen.insert(c.clone()));
            level.truncate(WALK_MAX_NODES.saturating_sub(events.len()));
            if level.is_empty() {
                break;
            }
            let mut addrs = Vec::new();
            let mut ids = Vec::new();
            for c in &level {
                match c {
                    ChildRef::Addr(a) => addrs.push(a.clone()),
                    ChildRef::Event { id, .. } => ids.push(id.clone()),
                }
            }
            let by_id = self.by_ids(&ids).await;
            let mut newest: HashMap<NAddr, Value> = HashMap::new();
            for ev in self.local(crate::publication::addr_filters(&addrs)).await {
                let a = NAddr::new(kind_of(&ev), str_of(&ev, "pubkey"), first(&ev, "d").unwrap_or(""));
                let at = |e: &Value| e.get("created_at").and_then(Value::as_u64).unwrap_or(0);
                if newest.get(&a).is_none_or(|p| at(p) < at(&ev)) {
                    newest.insert(a, ev);
                }
            }
            let mut next = Vec::new();
            for c in level {
                let ev = match &c {
                    ChildRef::Addr(a) => newest.get(a),
                    ChildRef::Event { id, .. } => by_id.get(id),
                };
                let Some(ev) = ev else { continue };
                if matches!(&c, ChildRef::Addr(a) if a.kind == KIND_PUBLICATION_INDEX) {
                    next.extend(child_refs(ev));
                }
                events.insert(c, ev.clone());
            }
            level = next;
        }
        // Then depth-first over what was read, for reading order.
        let mut out = Vec::new();
        let mut placed: HashSet<ChildRef> = HashSet::new();
        let mut stack: Vec<ChildRef> = child_refs(root).into_iter().rev().collect();
        while let Some(c) = stack.pop() {
            // `seen` holds the root and everything a level reached.
            if !seen.contains(&c) || !placed.insert(c.clone()) {
                continue;
            }
            if matches!(&c, ChildRef::Addr(a) if Some(a.d_tag.as_str()) == first(root, "d") && a.kind == kind_of(root) && a.pubkey == str_of(root, "pubkey")) {
                continue;
            }
            let event = events.get(&c).cloned();
            if let (Some(ev), ChildRef::Addr(a)) = (&event, &c) {
                if a.kind == KIND_PUBLICATION_INDEX {
                    stack.extend(child_refs(ev).into_iter().rev());
                }
            }
            out.push(Node { child: c, event });
        }
        out
    }
}

/// Filters that fetch the nodes a walk found missing.
pub fn missing_filters(nodes: &[Node]) -> Vec<Value> {
    let mut addrs = Vec::new();
    let mut ids = Vec::new();
    for n in nodes.iter().filter(|n| n.event.is_none()) {
        match &n.child {
            ChildRef::Addr(a) => addrs.push(a.clone()),
            ChildRef::Event { id, .. } => ids.push(id.clone()),
        }
    }
    let mut out = crate::publication::addr_filters(&addrs);
    out.extend(id_filters(&ids));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(c: char) -> String {
        c.to_string().repeat(64)
    }

    #[test]
    fn children_come_in_tag_order_whatever_their_kind() {
        let pk = id('a');
        let ev = json!({"kind": 30040, "tags": [
            ["d", "step"],
            ["e", id('1'), "wss://r", pk],
            ["a", format!("30023:{pk}:notes"), "wss://r", id('9')],
            ["a", format!("34235:{pk}:clip")],
            ["a", format!("1:{pk}:nope")],
            ["a", format!("30040:{pk}:origin"), "", "fork"],
            ["e", id('2'), "", "fork"],
            ["e", id('3'), "", "source"],
            ["e", id('9')],
            ["e", id('4')],
            ["a", format!("34235:{pk}:clip")]
        ]});
        assert_eq!(child_refs(&ev), vec![
            ChildRef::Event { id: id('1'), pubkey: pk.clone() },
            ChildRef::Addr(NAddr::new(30023, &pk, "notes")),
            ChildRef::Addr(NAddr::new(34235, &pk, "clip")),
            ChildRef::Event { id: id('4'), pubkey: String::new() },
        ]);
    }

    #[test]
    fn video_imeta_reads_as_media() {
        let ev = json!({"kind": 34235, "content": "About.", "tags": [
            ["title", "Clip"], ["duration", "180.5"], ["alt", "a clip"],
            ["imeta", "url https://a/v.mp4", "m video/mp4", "image https://a/p.jpg", "fallback https://b/v.mp4", "fallback javascript:x"],
            ["text-track", "https://a/c.vtt", "captions", "en"]
        ]});
        let c = card_of(&ev);
        assert_eq!(c.text.as_deref(), Some("About."));
        assert_eq!(c.media[0].role, "video");
        assert_eq!(c.media[0].urls, vec!["https://a/v.mp4", "https://b/v.mp4"]);
        assert_eq!(c.media[0].duration, Some(180.5));
        assert_eq!(c.media[0].alt.as_deref(), Some("a clip"));
        assert_eq!(c.tracks[0].lang.as_deref(), Some("en"));
    }

    #[test]
    fn an_unknown_kind_never_shows_its_raw_content() {
        let c = card_of(&json!({"kind": 35130, "content": "<html>", "tags": [["summary", "An app"]]}));
        assert_eq!(c.text.as_deref(), Some("An app"));
        assert!(c.media.is_empty());
    }

    #[test]
    fn buckets_count_what_is_listed_and_what_is_missing() {
        let node = |k: u64, d: &str, local: bool| Node {
            child: ChildRef::Addr(NAddr::new(k, "aa", d)),
            event: local.then(|| json!({"kind": k, "tags": [["d", d]]})),
        };
        let b = bucket(vec![
            node(34235, "v1", true),
            node(30023, "n1", true),
            node(34235, "v2", false),
            Node { child: ChildRef::Event { id: id('1'), pubkey: String::new() }, event: None },
        ]);
        assert_eq!(b.iter().map(|b| (b.kind, b.total, b.missing)).collect::<Vec<_>>(), vec![
            (Some(34235), 2, 1), (Some(30023), 1, 0), (None, 1, 1)
        ]);
    }

    #[tokio::test]
    async fn a_walk_after_settle_sees_what_was_just_ingested() {
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::with_config(dir.path(), &[], 1000).unwrap();
        let contents = ContentsEngine::new(&engine);
        let ev = |d: &str, tags: Vec<Vec<&str>>| -> Value {
            let tags = [vec![vec!["d", d]], tags].concat();
            serde_json::from_str(&crate::engine::build_test_event(30040, "", tags, 1_700_000_000)).unwrap()
        };
        let pk = str_of(&ev("x", vec![]), "pubkey").to_string();
        let at = |n: usize| format!("30040:{pk}:l{n}");
        let root = ev("root", vec![vec!["a", &at(1)]]);
        // One index per round, read straight after its ingest, as backfill does.
        for n in 1..=10usize {
            let e = ev(&format!("l{n}"), vec![vec!["a", &at(n + 1)]]);
            engine.ingest_event(&e.to_string()).unwrap();
            contents.settle(vec![str_of(&e, "id").to_string()]).await;
            let nodes = contents.walk(&root, 20).await;
            assert_eq!(nodes.iter().filter(|x| x.event.is_some()).count(), n);
        }
        // An event the store never takes does not hang the fetch.
        let t = std::time::Instant::now();
        contents.settle(vec![id('f')]).await;
        assert!(t.elapsed() < std::time::Duration::from_secs(2));
    }
}
