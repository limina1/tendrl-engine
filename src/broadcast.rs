//! Broadcast — re-send already-signed events to relays: one event, or
//! everything connected to it.
//!
//! Broadcasting never signs anything. It takes events already in the local
//! store and sends them, as they are, to relays the user picks. The event
//! menu's Broadcast, the reader's tools sheet and the feed's "broadcast"
//! pill all open the same picker over [`collect`]'s connected set: for a
//! publication the tree (index, nested indexes, sections), for any event
//! itself — and what hangs off either (highlights, comments, annotations,
//! narrations, merge requests, deletions, replies to any of those).
//!
//! It is also local mode's way out (`NetworkMode::Local` signs and stores
//! but never sends): the pick is the approval, so the broadcast runs in any
//! network mode, under a [`crate::relay::RelayPermit`] for exactly the
//! chosen relays.
//!
//! Pure: [`role_of`], [`label_of`], [`deleted_targets`], [`relay_list`],
//! [`for_relay`]. IO: [`collect`] (local store only — never a relay) and
//! the two handlers.

use crate::attached::{children_of, coord_of, dedup_newest};
use crate::engine::{Engine, FetchPolicy};
use crate::error::{EngineError, Result};
use crate::publication::{KIND_PUBLICATION_INDEX, KIND_PUBLICATION_SECTION};
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};

/// Hard ceiling on the connected set — a runaway thread can't stall the
/// modal; the plan says when it was hit.
pub const MAX_EVENTS: usize = 5000;
/// Tree depth walked from the root (nested indexes).
const MAX_DEPTH: usize = 8;
/// Hops out from the tree: 1 = things on the tree, 2 = things on those
/// (an annotation on a highlight, a reply to a comment).
const ATTACH_HOPS: usize = 2;

/// One event the modal lists.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct BroadcastRow {
    pub id: String,
    pub kind: u64,
    pub kind_name: Option<String>,
    pub pubkey: String,
    /// Best kind-0 name held locally.
    pub author: Option<String>,
    pub created_at: u64,
    /// index · section · article · wiki · note · highlight · comment ·
    /// annotation · narration · merge request · deletion · reaction ·
    /// bookshelf · reference.
    pub role: String,
    /// Title or a one-line preview.
    pub label: String,
    pub coord: Option<String>,
    /// Relays nostrdb says it was seen on / sent to (normalized). Empty =
    /// local only.
    pub relays: Vec<String>,
    /// A kind-5 by the same author targets it. Listed, not preselected.
    pub deleted: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct RelayChoice {
    pub url: String,
    /// In the user's publish (write) set — preselected.
    pub publish: bool,
    /// In the broadcast (aggregator) set.
    pub broadcast: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct BroadcastPlan {
    pub root: String,
    pub title: Option<String>,
    pub rows: Vec<BroadcastRow>,
    pub relays: Vec<RelayChoice>,
    /// The engine is in local mode (the modal says so).
    pub local_mode: bool,
    /// The set hit [`MAX_EVENTS`].
    pub truncated: bool,
}

// ---------------------------------------------------------------------------
// Pure
// ---------------------------------------------------------------------------

fn kind_of(ev: &Value) -> u64 {
    ev.get("kind").and_then(Value::as_u64).unwrap_or(0)
}
fn str_of<'a>(ev: &'a Value, k: &str) -> &'a str {
    ev.get(k).and_then(Value::as_str).unwrap_or("")
}
fn tags<'a>(ev: &'a Value, name: &'a str) -> impl Iterator<Item = &'a str> + 'a {
    ev.get("tags")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_array)
        .filter(move |t| t.first().and_then(Value::as_str) == Some(name))
        .filter_map(|t| t.get(1).and_then(Value::as_str))
}
fn first(ev: &Value, name: &str) -> Option<String> {
    tags(ev, name).next().map(str::to_string)
}

/// What the event is to the document.
pub fn role_of(ev: &Value, tree: &HashSet<String>, highlight_ids: &HashSet<String>) -> String {
    let kind = kind_of(ev);
    let in_tree = coord_of(ev).map(|c| tree.contains(&c)).unwrap_or(false);
    match kind {
        KIND_PUBLICATION_INDEX if in_tree => "index",
        KIND_PUBLICATION_SECTION if in_tree => "section",
        KIND_PUBLICATION_SECTION
            if tags(ev, "e")
                .chain(tags(ev, "E"))
                .any(|t| highlight_ids.contains(t)) =>
        {
            "annotation"
        }
        9802 => "highlight",
        1111 => "comment",
        1 => "note",
        30023 => "article",
        30817 | 30818 => "wiki",
        5 => "deletion",
        7 => "reaction",
        818 => "merge request",
        32176 => "narration",
        30045 => "bookshelf",
        _ => "reference",
    }
    .to_string()
}

/// Title, else the first line of the content, trimmed to ~90 chars.
pub fn label_of(ev: &Value) -> String {
    let raw = first(ev, "title")
        .filter(|t| !t.trim().is_empty())
        .unwrap_or_else(|| {
            str_of(ev, "content")
                .lines()
                .map(str::trim)
                .find(|l| !l.is_empty())
                .unwrap_or("")
                .to_string()
        });
    let mut out: String = raw.chars().take(90).collect();
    if raw.chars().count() > 90 {
        out.push('…');
    }
    out
}

/// Ids and coordinates a kind-5 retracts, counted only when the deletion
/// and its target share an author (NIP-09). Returns `(ids, coords)` keyed
/// by author: `"pubkey|id"` / `"pubkey|coord"`.
pub fn deleted_targets(events: &[Value]) -> HashSet<String> {
    let mut out = HashSet::new();
    for ev in events.iter().filter(|e| kind_of(e) == 5) {
        let pk = str_of(ev, "pubkey");
        for t in tags(ev, "e").chain(tags(ev, "a")) {
            out.insert(format!("{pk}|{t}"));
        }
    }
    out
}

/// Targets per kind-5. A whole knowledge base is hundreds of events; one
/// deletion per chunk keeps each under relay size caps (~100 × e + a tags
/// ≈ 20 KB) without asking the signer for hundreds of signatures.
/// Tags per deletion request when a relay reports no limit (NIP-11
/// `limitation.max_event_tags`).
pub const DEFAULT_DELETE_TAGS: usize = 100;

/// Rough bytes one deletion tag costs on the wire (an `a` coordinate with
/// a long `d` included) — turns a reported `max_message_length` into tags.
const BYTES_PER_TAG: usize = 160;

/// The tag ceiling for one deletion request sent to all `relays`: each
/// relay's NIP-11 `max_event_tags` (or `DEFAULT_DELETE_TAGS` when it
/// reports none), narrowed by its `max_message_length`; the lowest wins.
/// `limits`: per relay, its `limitation` object (`{}` when its NIP-11
/// has none), or `None` when its NIP-11 could not be read.
pub fn deletion_tag_limit(limits: &[(String, Option<Value>)]) -> (usize, String) {
    let mut best: Option<(usize, String)> = None;
    let mut unreported: Vec<&str> = Vec::new();
    let mut unreadable: Vec<&str> = Vec::new();
    for (url, lim) in limits {
        let get = |k: &str| {
            lim.as_ref()
                .and_then(|l| l.get(k))
                .and_then(Value::as_u64)
                .map(|n| n as usize)
        };
        let short = url.trim_start_matches("wss://").trim_start_matches("ws://");
        let (mut n, mut why) = match get("max_event_tags") {
            Some(t) => (t, format!("{short} reports max {t} tags")),
            None => {
                if lim.is_some() {
                    unreported.push(short);
                } else {
                    unreadable.push(short);
                }
                (DEFAULT_DELETE_TAGS, String::new())
            }
        };
        if let Some(bytes) = get("max_message_length") {
            let by_size = bytes.saturating_sub(512) / BYTES_PER_TAG;
            if by_size < n {
                n = by_size;
                why = format!("{short} reports max {bytes}-byte messages");
            }
        }
        if !why.is_empty() && best.as_ref().map_or(true, |(b, _)| n < *b) {
            best = Some((n, why));
        }
    }
    let default_note = || {
        let mut why = Vec::new();
        if !unreported.is_empty() {
            why.push(format!(
                "{} report{} no tag limit",
                unreported.join(", "),
                if unreported.len() == 1 { "s" } else { "" }
            ));
        }
        if !unreadable.is_empty() {
            why.push(format!("no NIP-11 from {}", unreadable.join(", ")));
        }
        format!("default {DEFAULT_DELETE_TAGS} — {}", why.join("; "))
    };
    let all_reported = unreported.is_empty() && unreadable.is_empty();
    let (n, note) = match best {
        Some((n, why)) if all_reported || n <= DEFAULT_DELETE_TAGS => (n, why),
        _ => (DEFAULT_DELETE_TAGS, default_note()),
    };
    // Room for the `k` tag and one target's `e` + `a`.
    (n.max(3), note)
}

/// NIP-09 deletion requests for `targets` (all the signer's own): grouped
/// by kind so each carries an exact `k`, batched so no request carries
/// more than `max_tags` tags (`deletion_tag_limit`). Each target gets an
/// `e` tag; an addressable one also its `a` coordinate, so relays drop
/// every version up to the deletion's `created_at`.
pub fn deletion_templates(
    targets: &[Value],
    reason: &str,
    created_at: i64,
    max_tags: usize,
) -> Vec<crate::signing::EventTemplate> {
    let mut by_kind: Vec<(u64, Vec<&Value>)> = Vec::new();
    for ev in targets {
        let k = kind_of(ev);
        match by_kind.iter_mut().find(|(kk, _)| *kk == k) {
            Some((_, v)) => v.push(ev),
            None => by_kind.push((k, vec![ev])),
        }
    }
    let mut out = Vec::new();
    for (kind, evs) in by_kind {
        let per_target = if (30000..40000).contains(&kind) { 2 } else { 1 };
        let chunk_size = (max_tags.saturating_sub(1) / per_target).max(1);
        for chunk in evs.chunks(chunk_size) {
            let mut tags: Vec<Vec<String>> = Vec::new();
            for ev in chunk {
                tags.push(vec!["e".into(), str_of(ev, "id").to_string()]);
                if (30000..40000).contains(&kind) {
                    if let Some(c) = coord_of(ev) {
                        tags.push(vec!["a".into(), c]);
                    }
                }
            }
            tags.push(vec!["k".into(), kind.to_string()]);
            out.push(crate::signing::EventTemplate {
                kind: 5,
                created_at,
                tags,
                content: reason.to_string(),
                pubkey: None,
            });
        }
    }
    out
}

fn is_deleted(ev: &Value, deleted: &HashSet<String>) -> bool {
    let pk = str_of(ev, "pubkey");
    deleted.contains(&format!("{pk}|{}", str_of(ev, "id")))
        || coord_of(ev)
            .map(|c| deleted.contains(&format!("{pk}|{c}")))
            .unwrap_or(false)
}

/// Provenance as stored: the `relays` field, normalized, `local` dropped.
fn provenance(ev: &Value) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for r in ev
        .get("relays")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
    {
        let n = crate::relay_url::normalize_relay_url(r);
        if !n.is_empty() && n != "local" && !out.contains(&n) {
            out.push(n);
        }
    }
    out
}

/// Destination choices: publish set (preselected) then broadcast set.
pub fn relay_list(publish: &[String], broadcast: &[String]) -> Vec<RelayChoice> {
    let mut out: Vec<RelayChoice> = Vec::new();
    for (url, is_pub) in publish
        .iter()
        .map(|u| (u, true))
        .chain(broadcast.iter().map(|u| (u, false)))
    {
        let n = crate::relay_url::normalize_relay_url(url);
        if n.is_empty() {
            continue;
        }
        match out.iter_mut().find(|c| c.url == n) {
            Some(c) => {
                c.publish |= is_pub;
                c.broadcast |= !is_pub;
            }
            None => out.push(RelayChoice {
                url: n,
                publish: is_pub,
                broadcast: !is_pub,
            }),
        }
    }
    out
}

/// The event as a relay should receive it: the NIP-01 fields only (local
/// reads carry a `relays` provenance field the wire format doesn't have).
pub fn for_relay(ev: &Value) -> Value {
    let mut out = serde_json::Map::new();
    for k in [
        "id",
        "pubkey",
        "created_at",
        "kind",
        "tags",
        "content",
        "sig",
    ] {
        if let Some(v) = ev.get(k) {
            out.insert(k.to_string(), v.clone());
        }
    }
    Value::Object(out)
}

/// Order for the modal: the root first, the tree in TOC order, then
/// attachments oldest first (a thread reads top-down).
fn sort_rows(rows: &mut [BroadcastRow], root_id: &str, toc: &[String]) {
    let pos = |r: &BroadcastRow| {
        if r.id == root_id {
            return 0;
        }
        r.coord
            .as_ref()
            .and_then(|c| toc.iter().position(|t| t == c))
            .map(|p| p + 1)
            .unwrap_or(usize::MAX)
    };
    rows.sort_by(|a, b| pos(a).cmp(&pos(b)).then(a.created_at.cmp(&b.created_at)));
}

// ---------------------------------------------------------------------------
// IO — local store only
// ---------------------------------------------------------------------------

async fn local(engine: &Engine, filters: Vec<Value>) -> Result<Vec<Value>> {
    if filters.is_empty() {
        return Ok(Vec::new());
    }
    Ok(engine
        .get_events(filters, FetchPolicy::LocalOnly, None)
        .await?
        .events)
}

async fn newest_at(engine: &Engine, coord: &str) -> Result<Option<Value>> {
    let Some(a) = crate::publication::NAddr::from_a_tag(coord) else {
        return Ok(None);
    };
    let evs = local(
        engine,
        vec![json!({"kinds": [a.kind], "authors": [a.pubkey], "#d": [a.d_tag], "limit": 5})],
    )
    .await?;
    Ok(evs
        .into_iter()
        .max_by_key(|e| e.get("created_at").and_then(Value::as_u64).unwrap_or(0)))
}

/// What to broadcast around: the newest version at a coordinate, or one
/// exact event.
#[derive(Debug, Clone)]
pub enum Root {
    Coord(String),
    Id(String),
}

/// Everything local connected to `root`.
pub async fn collect(engine: &Engine, root: Root) -> Result<BroadcastPlan> {
    let root_ev = match &root {
        Root::Coord(c) => newest_at(engine, c).await?,
        Root::Id(id) => engine.get_by_id(id, FetchPolicy::LocalOnly).await?,
    }
    .ok_or_else(|| EngineError::NotFound("that event is not in the local store".into()))?;
    let root_id = str_of(&root_ev, "id").to_string();
    let root_label = coord_of(&root_ev).unwrap_or_else(|| root_id.clone());
    let title =
        first(&root_ev, "title").or_else(|| Some(label_of(&root_ev)).filter(|l| !l.is_empty()));

    // 1. The tree, breadth-first, in TOC order (a lone event is a tree of one).
    let mut toc: Vec<String> = coord_of(&root_ev).into_iter().collect();
    let mut tree: HashSet<String> = toc.iter().cloned().collect();
    let mut tree_events: Vec<Value> = vec![root_ev];
    let mut queue: VecDeque<(Value, usize)> = VecDeque::from([(tree_events[0].clone(), 0)]);
    while let Some((node, depth)) = queue.pop_front() {
        if kind_of(&node) != KIND_PUBLICATION_INDEX || depth >= MAX_DEPTH {
            continue;
        }
        for child in children_of(&node) {
            if !tree.insert(child.clone()) || tree.len() > MAX_EVENTS {
                continue;
            }
            toc.push(child.clone());
            if let Some(ev) = newest_at(engine, &child).await? {
                queue.push_back((ev.clone(), depth + 1));
                tree_events.push(ev);
            }
        }
    }

    // 2. Hops out: anything referencing a tree node (by coordinate or id),
    // then anything referencing those. Foreign indexes that merely list
    // one of our sections are another publication — not ours to back up.
    let mut all: Vec<Value> = tree_events.clone();
    let mut seen: HashSet<String> = all.iter().map(|e| str_of(e, "id").to_string()).collect();
    let mut frontier = tree_events;
    let mut truncated = false;
    for _ in 0..ATTACH_HOPS {
        let coords: Vec<String> = frontier.iter().filter_map(coord_of).collect();
        let ids: Vec<String> = frontier
            .iter()
            .map(|e| str_of(e, "id").to_string())
            .collect();
        let mut filters = Vec::new();
        for chunk in coords.chunks(100) {
            filters.push(json!({"#a": chunk, "limit": MAX_EVENTS}));
            filters.push(json!({"#A": chunk, "limit": MAX_EVENTS}));
        }
        for chunk in ids.chunks(100) {
            filters.push(json!({"#e": chunk, "limit": MAX_EVENTS}));
            filters.push(json!({"#E": chunk, "limit": MAX_EVENTS}));
        }
        let mut next = Vec::new();
        for ev in local(engine, filters).await? {
            let id = str_of(&ev, "id").to_string();
            if id.is_empty() || seen.contains(&id) {
                continue;
            }
            if kind_of(&ev) == KIND_PUBLICATION_INDEX
                && !coord_of(&ev).map(|c| tree.contains(&c)).unwrap_or(false)
            {
                continue;
            }
            if all.len() >= MAX_EVENTS {
                truncated = true;
                break;
            }
            seen.insert(id);
            all.push(ev.clone());
            next.push(ev);
        }
        if next.is_empty() || truncated {
            break;
        }
        frontier = next;
    }

    // 3. Newest version per coordinate, then rows.
    let all = dedup_newest(all);
    let deleted = deleted_targets(&all);
    let highlight_ids: HashSet<String> = all
        .iter()
        .filter(|e| kind_of(e) == 9802)
        .map(|e| str_of(e, "id").to_string())
        .collect();
    let pubkeys: Vec<String> = {
        let mut v: Vec<String> = all
            .iter()
            .map(|e| str_of(e, "pubkey").to_string())
            .collect();
        v.sort();
        v.dedup();
        v
    };
    let keys: Vec<[u8; 32]> = pubkeys
        .iter()
        .filter_map(|p| hex::decode(p).ok()?.try_into().ok())
        .collect();
    let names: HashMap<String, Option<String>> = keys
        .iter()
        .map(hex::encode)
        .zip(crate::stats::display_names(engine.ndb(), &keys))
        .collect();

    let mut rows: Vec<BroadcastRow> = all
        .iter()
        .map(|ev| {
            let kind = kind_of(ev);
            let pk = str_of(ev, "pubkey").to_string();
            BroadcastRow {
                id: str_of(ev, "id").to_string(),
                kind,
                kind_name: u32::try_from(kind)
                    .ok()
                    .and_then(crate::stats::kind_label)
                    .map(str::to_string),
                author: names.get(&pk).cloned().flatten(),
                pubkey: pk,
                created_at: ev.get("created_at").and_then(Value::as_u64).unwrap_or(0),
                role: role_of(ev, &tree, &highlight_ids),
                label: label_of(ev),
                coord: coord_of(ev),
                relays: provenance(ev),
                deleted: is_deleted(ev, &deleted),
            }
        })
        .collect();
    sort_rows(&mut rows, &root_id, &toc);

    Ok(BroadcastPlan {
        root: root_label,
        title,
        rows,
        relays: relay_list(&engine.publish_relays(), &engine.broadcast_relays()),
        local_mode: engine.is_local(),
        truncated,
    })
}

pub mod handlers {
    use super::*;
    use crate::api::ChatAppState;
    use axum::extract::{Query, State};
    use axum::response::Json;
    use serde::Deserialize;

    #[derive(Deserialize)]
    pub struct PlanQuery {
        pub coord: Option<String>,
        pub id: Option<String>,
    }

    /// `GET /api/v1/broadcast/plan?coord=kind:pubkey:d | id=<hex>` — the
    /// connected set around a document (newest version) or one exact event.
    pub async fn plan(
        State(st): State<ChatAppState>,
        Query(q): Query<PlanQuery>,
    ) -> std::result::Result<Json<BroadcastPlan>, EngineError> {
        let root = match (
            q.coord.as_deref().map(str::trim),
            q.id.as_deref().map(str::trim),
        ) {
            (Some(c), _) if !c.is_empty() => Root::Coord(c.to_string()),
            (_, Some(i)) if i.len() == 64 && i.bytes().all(|b| b.is_ascii_hexdigit()) => {
                Root::Id(i.to_lowercase())
            }
            _ => {
                return Err(EngineError::BadRequest(
                    "coord or a 64-hex id required".into(),
                ))
            }
        };
        Ok(Json(collect(&st.engine, root).await?))
    }

    #[derive(Deserialize)]
    pub struct BroadcastBody {
        pub ids: Vec<String>,
        pub relays: Vec<String>,
        /// Caller-minted operation id (`network::client_operation_id`) —
        /// lets the picker stop its own send via `/network/publish-cancel`.
        #[serde(default)]
        pub client_op: Option<String>,
    }

    /// `POST /api/v1/broadcast/send {ids, relays}` — send the picked
    /// events to the picked relays. Runs in every network mode: the modal
    /// is the approval, and a permit opens the local-mode gate for exactly
    /// these relays while the broadcast runs.
    pub async fn send(
        State(st): State<ChatAppState>,
        Json(body): Json<BroadcastBody>,
    ) -> std::result::Result<Json<Value>, EngineError> {
        let engine = &st.engine;
        let relays: Vec<String> = body
            .relays
            .iter()
            .map(|u| crate::relay_url::normalize_relay_url(u))
            .filter(|u| !u.is_empty())
            .collect();
        if relays.is_empty() {
            return Err(EngineError::BadRequest("pick at least one relay".into()));
        }
        if body.ids.is_empty() {
            return Err(EngineError::BadRequest("pick at least one event".into()));
        }
        let mut events: Vec<Value> = Vec::with_capacity(body.ids.len());
        for id in &body.ids {
            let ev = engine
                .get_by_id(id, FetchPolicy::LocalOnly)
                .await?
                .ok_or_else(|| EngineError::NotFound(format!("no local event with id {id}")))?;
            events.push(for_relay(&ev));
        }
        let event_jsons: Vec<String> = events.iter().map(|e| e.to_string()).collect();
        let ids: Vec<String> = events.iter().map(|e| str_of(e, "id").to_string()).collect();

        let _permit = crate::relay::permit(&relays);
        let manifest = crate::network::PublishManifest::from_events(events.iter());
        let op = engine
            .network()
            .begin_publish_operation_approved(
                format!(
                    "Broadcast — {} event(s) to {} relay(s)",
                    events.len(),
                    relays.len()
                ),
                relays.clone(),
                ids,
                None,
                Some(manifest),
                body.client_op.as_deref(),
            )
            .await
            .map_err(|_| EngineError::BadRequest("broadcast cancelled — nothing sent".into()))?;
        // A bulk confirm may have narrowed the set.
        let relays: Vec<String> = op.relays().to_vec();
        if relays.is_empty() {
            return Err(EngineError::BadRequest(
                "no relay left — nothing sent".into(),
            ));
        }
        for url in &relays {
            op.relay_status(url.clone(), crate::network::RelayStatusValue::Connecting);
        }
        let results = crate::api::publish_and_verify(engine, &op, &relays, &event_jsons).await;
        for r in &results {
            op.relay_status(r.relay_url.clone(), crate::api::publish_result_status(r));
        }
        let accepted = results.iter().filter(|r| r.success).count();
        op.complete(accepted);

        // Provenance per (event, relay); a publication that landed somewhere
        // stops reading as local.
        let by_id: HashMap<&str, &String> = events
            .iter()
            .zip(event_jsons.iter())
            .map(|(e, j)| (str_of(e, "id"), j))
            .collect();
        let mut landed: HashSet<&str> = HashSet::new();
        for r in results.iter().filter(|r| r.success) {
            if let Some(j) = by_id.get(r.event_id.as_str()) {
                let _ = engine.record_event_relay(j, &r.relay_url);
                landed.insert(r.event_id.as_str());
            }
        }
        if let Ok(tracker) = crate::drafts::LocalPublicationTracker::new(engine.data_dir()) {
            for ev in events.iter().filter(|e| landed.contains(str_of(e, "id"))) {
                if let Some(c) = coord_of(ev) {
                    let _ = tracker.mark_published(&c);
                }
            }
        }

        let per_relay: Vec<Value> = relays
            .iter()
            .map(|url| {
                let mine: Vec<_> = results.iter().filter(|r| &r.relay_url == url).collect();
                let ok = mine.iter().filter(|r| r.success).count();
                let first_err = mine
                    .iter()
                    .find(|r| !r.success)
                    .and_then(|r| r.message.clone());
                json!({ "relay": url, "accepted": ok, "rejected": mine.len() - ok, "message": first_err })
            })
            .collect();
        Ok(Json(json!({
            "events": events.len(),
            "landed": landed.len(),
            "relays": per_relay,
        })))
    }
    #[derive(Deserialize)]
    pub struct DeleteBody {
        pub ids: Vec<String>,
        pub relays: Vec<String>,
        #[serde(default)]
        pub reason: Option<String>,
        #[serde(default)]
        pub client_op: Option<String>,
    }

    /// `POST /api/v1/broadcast/delete {ids, relays, reason?}` — sign NIP-09
    /// deletion requests for the picked events (every one must be the
    /// active signer's own), store them, and send them to the picked
    /// relays. Like `send`, the pick is the approval: runs in every mode.
    pub async fn delete(
        State(st): State<ChatAppState>,
        axum::Extension(signing): axum::Extension<crate::signing::SigningController>,
        Json(body): Json<DeleteBody>,
    ) -> std::result::Result<Json<Value>, EngineError> {
        let engine = &st.engine;
        let relays: Vec<String> = body
            .relays
            .iter()
            .map(|u| crate::relay_url::normalize_relay_url(u))
            .filter(|u| !u.is_empty())
            .collect();
        if relays.is_empty() {
            return Err(EngineError::BadRequest("pick at least one relay".into()));
        }
        if body.ids.is_empty() {
            return Err(EngineError::BadRequest("pick at least one event".into()));
        }
        let me = crate::api::require_active_pubkey(&signing).await?;
        let mut targets: Vec<Value> = Vec::with_capacity(body.ids.len());
        let mut foreign = 0usize;
        for id in &body.ids {
            let ev = engine
                .get_by_id(id, FetchPolicy::LocalOnly)
                .await?
                .ok_or_else(|| EngineError::NotFound(format!("no local event with id {id}")))?;
            if str_of(&ev, "pubkey") != me {
                foreign += 1;
            }
            targets.push(ev);
        }
        if foreign > 0 {
            return Err(EngineError::Auth(format!(
                "{foreign} of the picked events are not yours — only an event's author can request its deletion"
            )));
        }

        // The permit covers the NIP-11 reads below too (local mode).
        let _permit = crate::relay::permit(&relays);
        // Batch to the strictest relay's reported tag limit (NIP-11), 100
        // where a relay reports none. Planned on the picked set before the
        // ask; the ask can only narrow it, which never tightens the limit.
        let mut limits = Vec::with_capacity(relays.len());
        for url in &relays {
            // Loaded without a `limitation` = reports none ({}); unreadable = None.
            let lim = match engine.nip11_cache().get_settled(url).await {
                crate::nip11::Nip11Status::Loaded { doc, .. } => {
                    Some(doc.limitation.unwrap_or_else(|| json!({})))
                }
                _ => None,
            };
            limits.push((url.clone(), lim));
        }
        let (max_tags, limit_note) = deletion_tag_limit(&limits);
        let templates = deletion_templates(
            &targets,
            body.reason.as_deref().unwrap_or(""),
            crate::api::unix_now_i64(),
            max_tags,
        );
        let plan = crate::network::DeletionPlan {
            requests: templates.len(),
            targets: targets.len(),
            max_tags,
            limit_note,
        };

        // Ask (bulk) before anything is signed: the intent lists the
        // targets — what the deletion requests will name.
        let mut manifest = crate::network::PublishManifest::from_events(targets.iter());
        manifest.deletion = Some(plan.clone());
        let target_ids: Vec<String> = targets
            .iter()
            .map(|e| str_of(e, "id").to_string())
            .collect();
        let op = engine
            .network()
            .begin_publish_operation_approved(
                format!(
                    "Delete — {} deletion request(s) for {} event(s) to {} relay(s)",
                    plan.requests,
                    targets.len(),
                    relays.len()
                ),
                relays.clone(),
                target_ids,
                None,
                Some(manifest),
                body.client_op.as_deref(),
            )
            .await
            .map_err(|_| EngineError::BadRequest("deletion cancelled — nothing signed".into()))?;
        let relays: Vec<String> = op.relays().to_vec();
        if relays.is_empty() {
            return Err(EngineError::BadRequest(
                "no relay left — nothing signed".into(),
            ));
        }

        let mut signed: Vec<Value> = Vec::with_capacity(templates.len());
        for mut t in templates {
            if op.is_cancelled() {
                op.fail("stopped before sending — nothing sent");
                return Err(EngineError::BadRequest("stopped — nothing sent".into()));
            }
            t.pubkey = Some(me.clone());
            let ev = match signing.sign(t).await {
                Ok(ev) => ev,
                Err(e) => {
                    let err = crate::api::map_publish_sign_error(e);
                    op.fail(format!("signing failed: {err}"));
                    return Err(err);
                }
            };
            if let Err(e) = engine.ingest_event(&ev.to_string()) {
                op.fail(format!("storing failed: {e}"));
                return Err(e);
            }
            signed.push(ev);
        }
        let event_jsons: Vec<String> = signed.iter().map(|e| e.to_string()).collect();
        for url in &relays {
            op.relay_status(url.clone(), crate::network::RelayStatusValue::Connecting);
        }
        let results = crate::api::publish_and_verify(engine, &op, &relays, &event_jsons).await;
        for r in &results {
            op.relay_status(r.relay_url.clone(), crate::api::publish_result_status(r));
        }
        let accepted = results.iter().filter(|r| r.success).count();
        op.complete(accepted);
        for r in results.iter().filter(|r| r.success) {
            if let Some(j) = event_jsons
                .iter()
                .zip(signed.iter())
                .find(|(_, e)| str_of(e, "id") == r.event_id)
                .map(|(j, _)| j)
            {
                let _ = engine.record_event_relay(j, &r.relay_url);
            }
        }

        let per_relay: Vec<Value> = relays
            .iter()
            .map(|url| {
                let mine: Vec<_> = results.iter().filter(|r| &r.relay_url == url).collect();
                let ok = mine.iter().filter(|r| r.success).count();
                let first_err = mine
                    .iter()
                    .find(|r| !r.success)
                    .and_then(|r| r.message.clone());
                json!({ "relay": url, "accepted": ok, "rejected": mine.len() - ok, "message": first_err })
            })
            .collect();
        Ok(Json(json!({
            "targets": targets.len(),
            "deletions": signed.len(),
            "max_tags": plan.max_tags,
            "limit_note": plan.limit_note,
            "relays": per_relay,
        })))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(id: &str, kind: u64, pk: &str, tags: Vec<Vec<&str>>) -> Value {
        json!({"id": id, "kind": kind, "pubkey": pk, "created_at": 1, "content": "", "tags": tags, "sig": "s"})
    }

    #[test]
    fn roles_follow_the_tree_and_highlights() {
        let tree: HashSet<String> = ["30040:aa:book".into(), "30041:aa:one".into()].into();
        let hl: HashSet<String> = ["h1".into()].into();
        assert_eq!(
            role_of(&ev("1", 30040, "aa", vec![vec!["d", "book"]]), &tree, &hl),
            "index"
        );
        assert_eq!(
            role_of(&ev("2", 30041, "aa", vec![vec!["d", "one"]]), &tree, &hl),
            "section"
        );
        assert_eq!(
            role_of(
                &ev("3", 30041, "bb", vec![vec!["d", "x"], vec!["e", "h1"]]),
                &tree,
                &hl
            ),
            "annotation"
        );
        assert_eq!(
            role_of(&ev("4", 30041, "bb", vec![vec!["d", "y"]]), &tree, &hl),
            "reference"
        );
        assert_eq!(
            role_of(&ev("5", 9802, "bb", vec![]), &tree, &hl),
            "highlight"
        );
    }

    #[test]
    fn deletion_templates_group_by_kind_chunk_and_address() {
        let pk = "aa";
        let mut evs = vec![ev("root", 30040, pk, vec![vec!["d", "root"]])];
        // 30041 is addressable: e + a per target → 49 targets under 100 tags.
        for i in 0..54 {
            let d = format!("s{i}");
            evs.push(ev(&format!("s{i}"), 30041, pk, vec![vec!["d", d.as_str()]]));
        }
        for i in 0..104 {
            evs.push(ev(&format!("h{i}"), 9802, pk, vec![]));
        }
        let ts = deletion_templates(&evs, "gone", 7, DEFAULT_DELETE_TAGS);
        // 30040 ×1, 30041 ×2 (49 + 5), 9802 ×2 (99 + 5)
        assert_eq!(ts.len(), 5);
        assert!(ts
            .iter()
            .all(|t| t.kind == 5 && t.content == "gone" && t.created_at == 7));
        assert!(ts.iter().all(|t| t.tags.len() <= DEFAULT_DELETE_TAGS));
        let k = |t: &crate::signing::EventTemplate| {
            t.tags
                .iter()
                .find(|x| x[0] == "k")
                .map(|x| x[1].clone())
                .unwrap()
        };
        assert_eq!(k(&ts[0]), "30040");
        assert!(ts[0]
            .tags
            .contains(&vec!["a".to_string(), "30040:aa:root".to_string()]));
        assert_eq!(ts[1].tags.iter().filter(|x| x[0] == "e").count(), 49);
        assert_eq!(ts[1].tags.iter().filter(|x| x[0] == "a").count(), 49);
        assert_eq!(ts[2].tags.iter().filter(|x| x[0] == "e").count(), 5);
        assert_eq!(k(&ts[3]), "9802");
        assert_eq!(ts[3].tags.iter().filter(|x| x[0] == "e").count(), 99);
        assert!(!ts[3].tags.iter().any(|x| x[0] == "a"));
        // A larger reported limit packs more per request.
        assert_eq!(deletion_templates(&evs, "", 7, 1000).len(), 3);
    }

    #[test]
    fn deletion_tag_limit_uses_reports_else_100() {
        let none = |u: &str| (u.to_string(), None);
        let lim = |u: &str, v: Value| (u.to_string(), Some(v));
        let (n, note) = deletion_tag_limit(&[none("wss://a")]);
        assert_eq!(n, DEFAULT_DELETE_TAGS);
        assert!(
            note.contains("default 100") && note.contains("no NIP-11 from a"),
            "{note}"
        );
        let (n, note) = deletion_tag_limit(&[lim("wss://a", json!({}))]);
        assert_eq!(n, DEFAULT_DELETE_TAGS);
        assert!(note.contains("a reports no tag limit"), "{note}");
        let (n, note) = deletion_tag_limit(&[lim("wss://a", json!({"max_event_tags": 2000}))]);
        assert_eq!(n, 2000);
        assert!(note.contains("reports max 2000 tags"), "{note}");
        // An unreported relay holds the batch at 100 …
        let (n, _) = deletion_tag_limit(&[
            lim("wss://a", json!({"max_event_tags": 2000})),
            none("wss://b"),
        ]);
        assert_eq!(n, DEFAULT_DELETE_TAGS);
        // … unless a reported one is stricter.
        let (n, note) = deletion_tag_limit(&[
            lim("wss://a", json!({"max_event_tags": 40})),
            none("wss://b"),
        ]);
        assert_eq!(
            (n, note.contains("wss://a") || note.contains("a reports")),
            (40, true)
        );
        // A message-size cap narrows the tag count.
        let (n, note) = deletion_tag_limit(&[lim(
            "wss://a",
            json!({"max_event_tags": 2000, "max_message_length": 16384}),
        )]);
        assert_eq!(n, (16384 - 512) / BYTES_PER_TAG);
        assert!(note.contains("16384-byte"), "{note}");
    }

    #[test]
    fn deletions_count_only_for_the_same_author() {
        let evs = vec![
            ev(
                "d1",
                5,
                "aa",
                vec![vec!["e", "h1"], vec!["a", "30041:aa:one"]],
            ),
            ev("d2", 5, "bb", vec![vec!["e", "h2"]]),
        ];
        let del = deleted_targets(&evs);
        assert!(is_deleted(&ev("h1", 9802, "aa", vec![]), &del));
        assert!(
            !is_deleted(&ev("h2", 9802, "aa", vec![]), &del),
            "bb can't delete aa's"
        );
        assert!(is_deleted(
            &ev("s", 30041, "aa", vec![vec!["d", "one"]]),
            &del
        ));
    }

    #[test]
    fn relay_list_merges_sets_and_preselects_publish() {
        let l = relay_list(
            &["wss://a.example".into(), "wss://b.example/".into()],
            &["wss://b.example".into(), "wss://c.example".into()],
        );
        let urls: Vec<&str> = l.iter().map(|c| c.url.as_str()).collect();
        assert_eq!(urls.len(), 3, "{urls:?}");
        let b = l.iter().find(|c| c.url.contains("b.example")).unwrap();
        assert!(b.publish && b.broadcast);
        let c = l.iter().find(|c| c.url.contains("c.example")).unwrap();
        assert!(!c.publish && c.broadcast);
    }

    #[test]
    fn for_relay_drops_local_fields() {
        let mut e = ev("1", 1, "aa", vec![]);
        e["relays"] = json!(["wss://x"]);
        let out = for_relay(&e);
        assert!(out.get("relays").is_none());
        assert_eq!(out["sig"], "s");
    }

    fn row(id: &str, coord: Option<&str>, at: u64) -> BroadcastRow {
        BroadcastRow {
            id: id.into(),
            kind: 1,
            kind_name: None,
            pubkey: "aa".into(),
            author: None,
            created_at: at,
            role: "note".into(),
            label: String::new(),
            coord: coord.map(str::to_string),
            relays: vec![],
            deleted: false,
        }
    }

    #[test]
    fn the_root_sorts_first_then_the_toc_then_attachments_oldest_first() {
        // A coordinate-less root (a note) still leads; attachments follow by age.
        let mut rows = vec![
            row("c2", None, 30),
            row("s2", Some("30041:aa:two"), 5),
            row("root", None, 50),
            row("c1", None, 10),
            row("s1", Some("30041:aa:one"), 9),
        ];
        let toc = vec!["30041:aa:one".to_string(), "30041:aa:two".to_string()];
        sort_rows(&mut rows, "root", &toc);
        let ids: Vec<&str> = rows.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(ids, ["root", "s1", "s2", "c1", "c2"]);
    }

    #[test]
    fn labels_prefer_title_and_trim() {
        let t = ev("1", 30041, "aa", vec![vec!["title", "Chapter One"]]);
        assert_eq!(label_of(&t), "Chapter One");
        let mut c = ev("2", 1111, "aa", vec![]);
        c["content"] = json!(format!("\n\n{}", "x".repeat(200)));
        let l = label_of(&c);
        assert!(l.ends_with('…') && l.chars().count() == 91);
    }
}
