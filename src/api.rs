//! HTTP API handlers
//!
//! Provides REST endpoints for querying Nostr events.

pub mod merge_requests;
pub mod section_edit;

use crate::engine::{Engine, FetchPolicy, QueryResponse};
use crate::error::EngineError;
use crate::network::{FetchTrigger, NetworkMode};
use axum::{
    extract::{Path, State},
    http::StatusCode,
    response::IntoResponse,
    Extension, Json,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::Arc;
use tracing::{debug, warn};

/// Shared application state
pub type AppState = Arc<Engine>;

/// Per-(relay, event) status for the activity stream. A NIP-42
/// `auth-required` refusal gets its own passive status (the user opts a
/// relay in on the relays screen; nothing prompts here); any other
/// rejection is `Rejected` with the relay's words.
pub(crate) fn publish_result_status(r: &crate::relay::PublishResult) -> crate::network::RelayStatusValue {
    use crate::network::RelayStatusValue;
    if r.success {
        return RelayStatusValue::Accepted;
    }
    let msg = r.message.clone().unwrap_or_default();
    match r.refusal {
        Some(crate::nip42::Refusal::AuthRequired) => RelayStatusValue::AuthRequired { msg },
        _ => RelayStatusValue::Rejected { msg },
    }
}

/// Publish `event_jsons` to `relays` for `op`, expecting rate limits.
///
/// Per relay, concurrently: read back which of the events it already
/// stores (they count as done and are not re-sent — a re-broadcast spends
/// the relay's rate budget only on what's missing), send the rest through
/// the adaptive, windowed sender (`relay::publish_batch_with`), then read
/// those back. What the relay stores settles each result, not what it
/// said. Progress (per event, with the relay's current pace) streams to
/// `op`; a relay the read-back can't reach keeps its publish verdicts.
pub(crate) async fn publish_and_verify(
    engine: &AppState,
    op: &crate::network::PublishOperation,
    relays: &[String],
    event_jsons: &[String],
) -> Vec<crate::relay::PublishResult> {
    use crate::relay::{PublishEvent, PublishResult};

    enum Msg {
        Phase(usize, &'static str),
        Done(usize, bool),
        Pace(usize, std::time::Duration, bool),
    }
    let auth = engine.relay_auth();
    let ids: Vec<String> = event_jsons
        .iter()
        .map(|j| {
            serde_json::from_str::<Value>(j)
                .ok()
                .and_then(|v| v.get("id").and_then(Value::as_str).map(str::to_ascii_lowercase))
                .unwrap_or_default()
        })
        .collect();
    let total = relays.len() * event_jsons.len();
    let host = |r: &str| r.trim_start_matches("wss://").trim_start_matches("ws://").trim_end_matches('/').to_string();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Msg>();

    let tasks: Vec<_> = relays.iter().enumerate().map(|(ri, relay)| {
        let tx = tx.clone();
        let auth = auth.clone();
        let ids = &ids;
        async move {
            let mut results: Vec<PublishResult> = Vec::with_capacity(event_jsons.len());
            let _ = tx.send(Msg::Phase(ri, "checking what it already has"));
            let have: std::collections::HashSet<String> =
                match crate::relay::verify_on_relay(engine.ndb(), relay, ids, &auth).await {
                    Ok(h) => h,
                    Err(e) => {
                        warn!("pre-check of {relay} failed: {e} — sending everything");
                        Default::default()
                    }
                };
            let mut missing_jsons: Vec<String> = Vec::new();
            let mut missing_ids: Vec<String> = Vec::new();
            for (j, id) in event_jsons.iter().zip(ids.iter()) {
                if !id.is_empty() && have.contains(id) {
                    results.push(PublishResult {
                        relay_url: relay.clone(),
                        success: true,
                        message: Some("already on the relay".into()),
                        event_id: id.clone(),
                        refusal: None,
                        authenticated: false,
                        unconfirmed: false,
                    });
                    let _ = tx.send(Msg::Done(ri, true));
                } else {
                    missing_jsons.push(j.clone());
                    missing_ids.push(id.clone());
                }
            }
            if missing_jsons.is_empty() {
                return results;
            }
            let _ = tx.send(Msg::Phase(ri, "sending"));
            let cb = {
                let tx = tx.clone();
                move |e: PublishEvent<'_>| match e {
                    PublishEvent::Result(r) => {
                        let _ = tx.send(Msg::Done(ri, r.success && !r.unconfirmed));
                    }
                    PublishEvent::Pace { gap, rate_limited } => {
                        let _ = tx.send(Msg::Pace(ri, gap, rate_limited));
                    }
                }
            };
            let mut sent = crate::relay::publish_batch_with(relay, &missing_jsons, &auth, &cb).await;
            let _ = tx.send(Msg::Phase(ri, "reading back"));
            match crate::relay::verify_on_relay(engine.ndb(), relay, &missing_ids, &auth).await {
                Ok(found) => {
                    for r in sent.iter_mut() {
                        if found.contains(&r.event_id.to_ascii_lowercase()) {
                            r.success = true;
                            r.unconfirmed = false;
                            r.refusal = None;
                            r.message = Some("verified on the relay".into());
                        } else if r.success {
                            r.success = false;
                            r.message = Some(if r.unconfirmed {
                                "never acknowledged and not on the relay afterwards".into()
                            } else {
                                "accepted, but not on the relay afterwards (read-back)".into()
                            });
                            r.unconfirmed = false;
                        }
                    }
                }
                Err(e) => warn!("read-back from {relay} failed: {e} — keeping the publish verdicts"),
            }
            results.extend(sent);
            results
        }
    }).collect();
    drop(tx);

    // Drive the relays and the progress feed together.
    struct RelayState {
        done: usize,
        ok: usize,
        phase: &'static str,
        gap: Option<std::time::Duration>,
        limited: bool,
    }
    let mut st: Vec<RelayState> = relays
        .iter()
        .map(|_| RelayState { done: 0, ok: 0, phase: "starting", gap: None, limited: false })
        .collect();
    let emit = |st: &Vec<RelayState>, ri: usize| {
        let done: usize = st.iter().map(|s| s.done).sum();
        let ok: usize = st.iter().map(|s| s.ok).sum();
        let s = &st[ri];
        let pace = match s.gap {
            Some(g) if s.limited => format!(" · rate-limited, pacing {}", crate::relay::rate_label(g)),
            Some(g) => format!(" · {}", crate::relay::rate_label(g)),
            None => String::new(),
        };
        let label = if relays.len() == 1 {
            format!("{} · {} · {ok}/{total} confirmed{pace}", host(&relays[ri]), s.phase)
        } else {
            format!("{} relays · {ok}/{total} confirmed · {}: {}{pace}", relays.len(), host(&relays[ri]), s.phase)
        };
        op.progress(label, done, Some(total));
    };
    let all = futures::future::join_all(tasks);
    tokio::pin!(all);
    let per_relay = loop {
        tokio::select! {
            res = &mut all => break res,
            // Stopped by the user: dropping `all` drops every relay's
            // socket work mid-batch. What a relay already took stays there;
            // the rest is reported as not sent.
            _ = op.cancelled() => {
                let done: usize = st.iter().map(|s| s.done).sum();
                let ok: usize = st.iter().map(|s| s.ok).sum();
                op.progress(
                    format!("stopped — {ok}/{total} confirmed before the stop, the rest not sent"),
                    done,
                    Some(total),
                );
                return relays
                    .iter()
                    .flat_map(|relay| {
                        ids.iter().map(move |id| PublishResult {
                            relay_url: relay.clone(),
                            success: false,
                            message: Some("stopped by you".into()),
                            event_id: id.clone(),
                            refusal: None,
                            authenticated: false,
                            unconfirmed: false,
                        })
                    })
                    .collect();
            }
            Some(m) = rx.recv() => {
                let ri = match m {
                    Msg::Phase(ri, p) => { st[ri].phase = p; ri }
                    Msg::Done(ri, ok) => { st[ri].done += 1; if ok { st[ri].ok += 1; } ri }
                    Msg::Pace(ri, g, limited) => { st[ri].gap = Some(g); st[ri].limited = limited; ri }
                };
                emit(&st, ri);
            }
        }
    };
    let results: Vec<PublishResult> = per_relay.into_iter().flatten().collect();
    let confirmed = results.iter().filter(|r| r.success && !r.unconfirmed).count();
    let missing = total - confirmed;
    let mut label = format!("{confirmed}/{total} confirmed on the relays");
    if missing > 0 {
        let first = results.iter().find(|r| !r.success).and_then(|r| r.message.clone()).unwrap_or_default();
        label.push_str(&format!(" · {missing} missing ({first}) — broadcast again to send only those"));
    }
    op.progress(label, total, Some(total));
    results
}

/// Query request body
#[derive(Debug, Deserialize)]
pub struct QueryRequest {
    /// NIP-01 filters
    pub filters: Vec<Value>,
    /// Fetch policy (optional, defaults to local_first)
    #[serde(default)]
    pub policy: Option<String>,
    /// Override relays for this request (optional)
    pub relays: Option<Vec<String>>,
}

/// Health check response
#[derive(Debug, Serialize)]
pub struct HealthResponse {
    pub status: String,
    pub version: String,
    /// Git branch of the checkout the engine process is running from, when
    /// detectable (dev/test runs launched inside the repo). Omitted for
    /// installs that run outside a git checkout.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
}

/// POST /api/v1/query
///
/// Query events with NIP-01 filters
pub async fn query_handler(
    State(engine): State<AppState>,
    Json(req): Json<QueryRequest>,
) -> Result<Json<QueryResponse>, EngineError> {
    let policy = match &req.policy {
        Some(p) => p.parse()?,
        None => FetchPolicy::default(),
    };

    debug!(
        "Query request: {} filters, policy={:?}",
        req.filters.len(),
        policy
    );

    let response = engine
        .get_events(req.filters, policy, req.relays.as_deref())
        .await?;

    Ok(Json(response))
}

/// Optional query for the single-event handler — mirrors
/// `AddressableQuery`: `policy` picks the fetch policy (default
/// local-first), `confirm=true` marks the request user-initiated so it
/// goes through the Confirm-mode intent/approval flow instead of the
/// silent local-only downgrade.
#[derive(Debug, Deserialize, Default)]
pub struct EventQuery {
    pub policy: Option<String>,
    pub confirm: Option<bool>,
    /// Comma-separated relay hints — the relays an `nevent` / `naddr`
    /// names in its own TLVs. They join the proposed set for this fetch.
    pub relays: Option<String>,
}

/// Parse a comma-separated `relays=` hint list into normalized URLs.
fn parse_relay_hints(raw: Option<&str>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for part in raw.unwrap_or_default().split(',') {
        let url = crate::relay_url::normalize_relay_url(part.trim());
        if !url.is_empty() && !out.contains(&url) {
            out.push(url);
        }
    }
    out
}

/// A single-event fetch is a user-initiated operation when
/// `confirm=true` — gate it exactly like `discussions_list_handler`:
/// in Auto mode `begin_fetch_operation` returns at once; in Confirm
/// mode it blocks for the modal; declined → local-only read. Returns
/// the (possibly downgraded) policy, the open operation, and whether
/// consent stands.
async fn begin_single_fetch_gate(
    engine: &AppState,
    confirm: bool,
    policy: FetchPolicy,
    label: String,
    steps: Vec<String>,
    relays: Vec<String>,
) -> (FetchPolicy, Option<crate::network::FetchOperation>, bool) {
    if !confirm {
        return (policy, None, false);
    }
    match engine
        .begin_fetch_operation(
            crate::network::FetchPattern::Event,
            label,
            steps,
            relays,
        )
        .await
    {
        Ok(op) => (policy, Some(op), true),
        Err(_) => (FetchPolicy::LocalOnly, None, false),
    }
}

/// `{ event, format, effective_format, format_source }` — the single-event
/// response shape shared by the id and addressable endpoints. The content
/// format rides along so no frontend re-implements the tag/kind rule: the
/// event's own `m` tag (`own`), else what its kind defines by spec (`kind`:
/// 30023 Markdown, 30818 AsciiDoc), else `none`.
fn single_event_json(e: serde_json::Value) -> serde_json::Value {
    let (effective_format, format_source) = crate::mimetype::declared_or_kind(&e);
    json!({
        "format": crate::mimetype::from_event(&e),
        "effective_format": effective_format,
        "format_source": format_source,
        "event": e,
    })
}

/// GET /api/v1/events/:id
///
/// Get a single event by its ID
pub async fn get_event_handler(
    State(engine): State<AppState>,
    Path(event_id): Path<String>,
    axum::extract::Query(query): axum::extract::Query<EventQuery>,
) -> Result<impl IntoResponse, EngineError> {
    debug!("Get event request: {}", event_id);

    // Validate hex ID format
    if event_id.len() != 64 || hex::decode(&event_id).is_err() {
        return Err(EngineError::InvalidHex(
            "Event ID must be a 64-character hex string".to_string(),
        ));
    }

    let policy = match &query.policy {
        Some(p) => p.parse()?,
        None => FetchPolicy::LocalFirst,
    };
    // Relay hints: a locally stored event that references this id (a
    // comment's root/parent `E`/`e`, a quote's `q`) may name the relay it
    // lives on — often the only place a foreign thread's root can be
    // found. Hints join the proposed set (so the Confirm modal shows
    // them) and, ungated, the fetch set.
    let hints = crate::engine::union_relays(
        parse_relay_hints(query.relays.as_deref()),
        &engine.relay_hints_for_target(&event_id),
    );
    let (policy, op, mode_confirm) = begin_single_fetch_gate(
        &engine,
        query.confirm.unwrap_or(false),
        policy,
        format!("Fetch event {}…", &event_id[..8]),
        vec![format!("Query the relays for event id {event_id}")],
        crate::engine::union_relays(engine.relays_for_kinds(None), &hints),
    )
    .await;
    let chosen: Option<Vec<String>> = match &op {
        Some(o) => Some(o.relays().to_vec()),
        None if !hints.is_empty() => {
            Some(crate::engine::union_relays(engine.relays_for_kinds(None), &hints))
        }
        None => None,
    };

    let event = engine
        .get_by_id_with_options(&event_id, policy, chosen.as_deref(), mode_confirm)
        .await?;
    if let Some(op) = op {
        op.complete(event.is_some() as usize);
    }

    match event {
        Some(e) => Ok((StatusCode::OK, Json(single_event_json(e)))),
        None => Ok((
            StatusCode::NOT_FOUND,
            Json(json!({ "event": null, "message": "Event not found" })),
        )),
    }
}

/// Path parameters for addressable event endpoint
#[derive(Debug, Deserialize)]
pub struct AddressablePath {
    pub kind: u64,
    pub pubkey: String,
    pub d_tag: String,
}

/// Optional query for the addressable handler — lets the web force a
/// `fetch_always` round-trip (per-section "fetch from relays" button in
/// the reader outline) instead of always-local-first.
#[derive(Debug, Deserialize, Default)]
pub struct AddressableQuery {
    pub policy: Option<String>,
    pub confirm: Option<bool>,
    /// Comma-separated relay hints (an `naddr`'s own relay TLVs).
    pub relays: Option<String>,
}

/// GET /api/v1/addressable/:kind/:pubkey/:d_tag
///
/// Get an addressable event by kind, pubkey, and d-tag
pub async fn get_addressable_handler(
    State(engine): State<AppState>,
    Path(params): Path<AddressablePath>,
    axum::extract::Query(query): axum::extract::Query<AddressableQuery>,
) -> Result<impl IntoResponse, EngineError> {
    debug!(
        "Get addressable request: {}:{}:{}",
        params.kind, params.pubkey, params.d_tag
    );

    // Validate hex pubkey format
    if params.pubkey.len() != 64 || hex::decode(&params.pubkey).is_err() {
        return Err(EngineError::InvalidHex(
            "Pubkey must be a 64-character hex string".to_string(),
        ));
    }

    let policy = match &query.policy {
        Some(p) => p.parse()?,
        None => FetchPolicy::LocalFirst,
    };
    // Same relay-hint treatment as the event endpoint, keyed by coordinate
    // (`A`/`a` tags on locally stored comments/highlights/bookshelves).
    let hints = crate::engine::union_relays(
        parse_relay_hints(query.relays.as_deref()),
        &engine.relay_hints_for_target(&format!(
            "{}:{}:{}",
            params.kind, params.pubkey, params.d_tag
        )),
    );
    let (policy, op, mode_confirm) = begin_single_fetch_gate(
        &engine,
        query.confirm.unwrap_or(false),
        policy,
        format!("Fetch kind {} by address", params.kind),
        vec![format!(
            "Query the relays for {}:{}…:{}",
            params.kind,
            &params.pubkey[..8],
            params.d_tag
        )],
        crate::engine::union_relays(engine.relays_for_kinds(Some(&[params.kind])), &hints),
    )
    .await;
    let chosen: Option<Vec<String>> = match &op {
        Some(o) => Some(o.relays().to_vec()),
        None if !hints.is_empty() => Some(crate::engine::union_relays(
            engine.relays_for_kinds(Some(&[params.kind])),
            &hints,
        )),
        None => None,
    };

    let event = engine
        .get_addressable_with_options(
            params.kind,
            &params.pubkey,
            &params.d_tag,
            policy,
            chosen.as_deref(),
            mode_confirm,
        )
        .await?;
    if let Some(op) = op {
        op.complete(event.is_some() as usize);
    }

    match event {
        Some(e) => Ok((StatusCode::OK, Json(single_event_json(e)))),
        None => Ok((
            StatusCode::NOT_FOUND,
            Json(json!({ "event": null, "message": "Addressable event not found" })),
        )),
    }
}

/// GET /health
///
/// Health check endpoint
pub async fn health_handler() -> Json<HealthResponse> {
    Json(HealthResponse {
        status: "ok".to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        branch: git_branch(),
    })
}

/// The git branch of the working directory the engine was launched from,
/// resolved once per process. `None` when git is unavailable, the CWD is not
/// a checkout, or HEAD is detached.
///
/// Debug builds only — this is a *development* affordance (knowing which
/// checkout each engine serves while working across branches/worktrees via
/// `cargo run` / `start.sh`). Release builds compile the lookup out: a
/// shipped binary launched from inside any unrelated git checkout must not
/// report that repo's branch, and release tab titles stay plain "tendrl".
fn git_branch() -> Option<String> {
    if !cfg!(debug_assertions) {
        return None;
    }
    static BRANCH: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    BRANCH
        .get_or_init(|| {
            let out = std::process::Command::new("git")
                .args(["rev-parse", "--abbrev-ref", "HEAD"])
                .output()
                .ok()?;
            if !out.status.success() {
                return None;
            }
            let name = String::from_utf8(out.stdout).ok()?.trim().to_string();
            (!name.is_empty() && name != "HEAD").then_some(name)
        })
        .clone()
}

// ============================================================================
// NIP-19 Decode Endpoint
// ============================================================================

use crate::nip19;
pub mod insertions;
pub mod notifications;
pub mod requests;
pub mod styles;

/// POST /api/v1/decode body.
#[derive(Debug, Deserialize)]
pub struct DecodeRequest {
    /// Bech32 NIP-19 identifier (npub / nprofile / nevent / naddr).
    /// May be prefixed with `nostr:`; the server strips that before decoding.
    pub input: String,
}

/// POST /api/v1/decode
///
/// Decode a NIP-19 bech32 identifier into its structured fields. Returns a
/// `kind`-tagged JSON object — see `nip19::Decoded` for the variants.
pub async fn decode_handler(
    Json(req): Json<DecodeRequest>,
) -> Result<Json<nip19::Decoded>, EngineError> {
    nip19::decode(&req.input)
        .map(Json)
        .map_err(|e| EngineError::InvalidFilter(e.to_string()))
}

/// POST /api/v1/encode body — the inverse of `DecodeRequest`. Tagged by `kind`
/// so the shape mirrors the `Decoded` enum the decode endpoint returns.
#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum EncodeRequest {
    Npub {
        pubkey: String,
    },
    Note {
        event_id: String,
    },
    Nprofile {
        pubkey: String,
        #[serde(default)]
        relays: Vec<String>,
    },
    Nevent {
        event_id: String,
        #[serde(default)]
        relays: Vec<String>,
        #[serde(default)]
        author: Option<String>,
        #[serde(default)]
        kind_int: Option<u32>,
    },
    Naddr {
        kind_int: u32,
        pubkey: String,
        d_tag: String,
        #[serde(default)]
        relays: Vec<String>,
    },
    /// Convenience: encode a raw `kind:pubkey:d_tag` `a`-tag coordinate to `naddr`.
    Atag {
        a_tag: String,
        #[serde(default)]
        relays: Vec<String>,
    },
}

#[derive(Debug, Serialize)]
pub struct EncodeResponse {
    pub encoded: String,
}

/// One section's text + the highlights to place in it. `key` is an opaque
/// caller-chosen identifier (typically the section address) echoed back in the
/// response so a batch can be unpacked.
#[derive(Debug, Deserialize)]
pub struct ResolveHighlightsItem {
    pub key: String,
    pub content: String,
    #[serde(default)]
    pub highlights: Vec<crate::discussions::Highlight>,
}

/// POST /api/v1/highlights/resolve body. Batched so the reader resolves every
/// visible section's highlights in a single round trip.
#[derive(Debug, Deserialize)]
pub struct ResolveHighlightsRequest {
    #[serde(default)]
    pub items: Vec<ResolveHighlightsItem>,
}

#[derive(Debug, Serialize)]
pub struct ResolveHighlightsResponse {
    /// `key` → resolved non-overlapping spans (UTF-16 offsets), one entry per
    /// requested item. The web slices the section text by these and renders
    /// `<mark>`s; focus is applied client-side by comparing span ids.
    pub spans: std::collections::HashMap<String, Vec<crate::discussions::HighlightSpan>>,
}

/// POST /api/v1/highlights/resolve
///
/// Resolve NIP-84 highlight positions within section text — the engine-side
/// replacement for the web's former `computeHighlightSegments`. Pure transform
/// (no engine state); batched over sections. Focus stays a frontend concern.
pub async fn resolve_highlights_handler(
    Json(req): Json<ResolveHighlightsRequest>,
) -> Result<Json<ResolveHighlightsResponse>, EngineError> {
    let spans = req
        .items
        .into_iter()
        .map(|item| {
            let resolved =
                crate::discussions::resolve_highlight_spans(&item.content, &item.highlights);
            (item.key, resolved)
        })
        .collect();
    Ok(Json(ResolveHighlightsResponse { spans }))
}

/// POST /api/v1/encode
///
/// Encode structured fields into a NIP-19 bech32 identifier — the inverse of
/// `/decode`. NIP-19 derivation (encode + decode) lives in Rust so every
/// frontend gets identical, spec-correct output without its own bech32 impl.
pub async fn encode_handler(
    Json(req): Json<EncodeRequest>,
) -> Result<Json<EncodeResponse>, EngineError> {
    let encoded = match req {
        EncodeRequest::Npub { pubkey } => nip19::encode_npub(&pubkey),
        EncodeRequest::Note { event_id } => nip19::encode_note(&event_id),
        EncodeRequest::Nprofile { pubkey, relays } => nip19::encode_nprofile(&pubkey, &relays),
        EncodeRequest::Nevent {
            event_id,
            relays,
            author,
            kind_int,
        } => nip19::encode_nevent(&event_id, &relays, author.as_deref(), kind_int),
        EncodeRequest::Naddr {
            kind_int,
            pubkey,
            d_tag,
            relays,
        } => nip19::encode_naddr(kind_int, &pubkey, &d_tag, &relays),
        EncodeRequest::Atag { a_tag, relays } => nip19::naddr_from_a_tag(&a_tag, &relays),
    }
    .map_err(|e| EngineError::InvalidFilter(e.to_string()))?;
    Ok(Json(EncodeResponse { encoded }))
}

// ============================================================================
// Search API Endpoint
// ============================================================================

use crate::search::{AuthorFilter, ProfileResult, SearchQuery, SearchResponse, TextFilter};

/// Search request body
#[derive(Debug, Deserialize)]
pub struct SearchRequest {
    /// Search query string (e.g. "t:python k:30041 tutorial")
    pub query: String,
    /// Maximum number of results (optional)
    pub limit: Option<usize>,
    /// Fetch policy (optional, defaults to local_first)
    pub policy: Option<String>,
    /// Override relays for this request (optional)
    pub relays: Option<Vec<String>>,
    /// Current user's pubkey hex (required for by:me queries)
    pub my_pubkey: Option<String>,
    /// Set true for explicit user-initiated searches that should reach
    /// the network even when global network mode is offline (the web's
    /// "No events in local DB — search relays?" CTA).
    #[serde(default)]
    pub mode_confirm: bool,
}

/// POST /api/v1/search
///
/// Search for events using the structured search query language
pub async fn search_handler(
    State(engine): State<AppState>,
    Json(mut req): Json<SearchRequest>,
) -> Result<Json<SearchResponse>, EngineError> {
    debug!("Search request: query={:?}", req.query);

    let mut policy = match &req.policy {
        Some(p) => p.parse()?,
        None => FetchPolicy::default(),
    };

    // Parse up front — `relay:`/`limit:` tokens participate in relay
    // selection and the confirm modal below. Compound (`|`) queries carry
    // per-branch tokens; the confirm modal sees the union.
    let is_compound = req.query.contains('|');
    let branches: Vec<SearchQuery> = if is_compound {
        SearchQuery::parse_compound(&req.query)
            .map_err(|e| EngineError::InvalidFilter(e.to_string()))?
            .branches
    } else {
        vec![SearchQuery::parse(&req.query)
            .map_err(|e| EngineError::InvalidFilter(e.to_string()))?]
    };
    let mut token_relays: Vec<String> = Vec::new();
    for branch in &branches {
        for r in &branch.relays {
            if !token_relays.contains(r) {
                token_relays.push(r.clone());
            }
        }
    }

    // An explicit relay search is a user-initiated fetch operation —
    // gate it. In Auto mode this returns at once; in Confirm mode it
    // blocks for the modal. Declined → fall back to a local-only search.
    let mut op: Option<crate::network::FetchOperation> = None;
    let mut override_relays = req.relays.clone();
    if req.mode_confirm {
        // Base list: explicit request relays, else the configured union;
        // `relay:` tokens always join so the modal shows everything the
        // query intends to touch.
        // The composed set is the read relays plus the search relays
        // serving each branch's kinds; an `nevent` / `naddr` / `nprofile`
        // in the query adds the relays it names.
        let mut relays = req.relays.clone().unwrap_or_else(|| {
            if token_relays.is_empty() {
                let mut composed: Vec<String> = Vec::new();
                for branch in &branches {
                    composed = crate::engine::union_relays(
                        composed,
                        &engine.relays_for_kinds(branch.kind_filter.as_deref()),
                    );
                }
                crate::engine::union_relays(
                    composed,
                    &crate::search::entity_relay_hints(&req.query),
                )
            } else {
                Vec::new()
            }
        });
        for r in &token_relays {
            if !relays.contains(r) {
                relays.push(r.clone());
            }
        }

        // Build a structured RequestSummary so the confirm modal
        // renders the DSL sentence + structured filter block instead
        // of a flat opaque "Search relays: <full naddr>" label. The
        // parse may fail (e.g. malformed input) — in that case we
        // fall back to summary: None and the modal renders the legacy
        // flat view. Compound (`|`) queries get parsed below and
        // contribute one filter per branch.
        let summary = build_search_summary(&req.query, &relays, &engine);
        let label = short_search_label(&req.query);

        match engine
            .begin_fetch_operation_with_summary(
                crate::network::FetchPattern::Search,
                label,
                describe_search_steps(&req.query),
                relays,
                summary,
            )
            .await
        {
            Ok(o) => {
                override_relays = Some(o.relays().to_vec());
                op = Some(o);
            }
            Err(_) => {
                req.mode_confirm = false;
                policy = FetchPolicy::LocalOnly;
            }
        }
    }

    // Relays the user brings into a search (typed in the modal, a
    // `relay:` token, an entity's hint) are NOT written to the read set:
    // a modal choice sticks for the session (`network::SessionRelays`),
    // and a durable relay is added in relay management.

    // Once the user has approved a relay set in the confirm modal, that
    // set wins even over per-branch `relay:` tokens (they were already in
    // the modal's list — a trim there is deliberate). Otherwise a branch's
    // own tokens beat the request-level override.
    let approved = op.is_some();

    // Compound query path (contains |)
    if is_compound {
        let mut all_results = Vec::new();
        let mut seen_ids = std::collections::HashSet::new();
        let mut total_local = 0;
        let mut total_relay = 0;
        let mut any_relays_queried = false;
        let mut profile_terms: Vec<String> = Vec::new();

        for mut branch in branches {
            // Token wins; the request-level limit fills absence.
            if branch.limit.is_none() {
                branch.limit = req.limit;
            }
            resolve_author(&mut branch, &req, &engine)?;

            if let Some(term) = query_free_text(&branch) {
                if !profile_terms.contains(&term) {
                    profile_terms.push(term);
                }
            }

            let branch_relays: Option<&[String]> = if !approved && !branch.relays.is_empty() {
                Some(branch.relays.as_slice())
            } else {
                override_relays.as_deref()
            };
            let resp = engine
                .search_with_options(&branch, policy, branch_relays, req.mode_confirm)
                .await?;

            total_local += resp.local_count;
            total_relay += resp.relay_count;
            any_relays_queried |= resp.relays_queried;

            for result in resp.results {
                if seen_ids.insert(result.event_id.clone()) {
                    all_results.push(result);
                }
            }
        }

        let profiles = merge_profile_search(&engine, &profile_terms).await;

        let count = all_results.len();
        let response = SearchResponse {
            results: all_results,
            profiles,
            count,
            local_count: total_local,
            relay_count: total_relay,
            relays_queried: any_relays_queried,
            doc_results: vec![],
            tag_counts: std::collections::HashMap::new(),
        };
        backfill_result_profiles(&engine, &response, req.mode_confirm);
        if let Some(op) = op {
            op.complete(response.count);
        }
        return Ok(Json(response));
    }

    // Single query path
    let mut query = branches
        .into_iter()
        .next()
        .expect("non-compound parse yields one branch");

    // Token wins; the request-level limit fills absence.
    if query.limit.is_none() {
        query.limit = req.limit;
    }

    resolve_author(&mut query, &req, &engine)?;

    let query_relays: Option<&[String]> = if !approved && !query.relays.is_empty() {
        Some(query.relays.as_slice())
    } else {
        override_relays.as_deref()
    };
    let mut response = engine
        .search_with_options(&query, policy, query_relays, req.mode_confirm)
        .await?;

    // Fan out to the people category: any free-text term also scans
    // local profiles, surfaced alongside content in `response.profiles`.
    if let Some(term) = query_free_text(&query) {
        response.profiles = engine.search_profiles(&term).await;
    }

    backfill_result_profiles(&engine, &response, req.mode_confirm);
    if let Some(op) = op {
        op.complete(response.count);
    }
    Ok(Json(response))
}

/// Cache kind-0 profiles for the authors of these search results.
///
/// **Detached.** A profile lookup is a different fetch to different
/// relays than the search that triggered it — the relay that served an
/// event is not necessarily the one carrying its author's kind 0, which
/// is the whole reason the index role exists
/// (`docs/zettel/idea-relay-kind-routing.org`). Awaiting it put a relay
/// round trip, with its 15 s per-relay ceiling, in front of results
/// already sitting in hand. The web hydrates names separately
/// (`prefetchProfiles`, debounced), so the await bought nothing it needed.
///
/// `mode_confirm` is the search request's own flag: a search the user
/// authorized to reach relays despite offline mode carries its profile
/// backfill along on the same okay.
fn backfill_result_profiles(engine: &AppState, response: &SearchResponse, mode_confirm: bool) {
    let pubkeys: Vec<String> = response.results.iter().map(|r| r.author.clone()).collect();
    if pubkeys.is_empty() {
        return;
    }
    let engine = engine.clone();
    tokio::spawn(async move {
        engine.backfill_missing_profiles(pubkeys, mode_confirm).await;
    });
}

/// The free-text component of a query — the keywords or exact phrase
/// profile search matches author names against. `None` for an
/// operator-only or semantic query (semantic fan-out stays
/// content-only — see `docs/search-architecture.org` §20).
fn query_free_text(q: &SearchQuery) -> Option<String> {
    if q.semantic_filter.is_some() {
        return None;
    }
    let term = match &q.text_filter {
        Some(TextFilter::Keywords(words)) => words.join(" "),
        Some(TextFilter::Exact(phrase)) => phrase.clone(),
        None => return None,
    };
    let term = term.trim();
    (!term.is_empty()).then(|| term.to_string())
}

/// Run profile search for each distinct term and merge the hits into one
/// list, de-duplicated by pubkey, sorted by match score. Used by the
/// compound (`|`) query path, where each OR-branch contributes a term.
async fn merge_profile_search(engine: &AppState, terms: &[String]) -> Vec<ProfileResult> {
    let mut merged: Vec<ProfileResult> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    for term in terms {
        for p in engine.search_profiles(term).await {
            if seen.insert(p.pubkey.clone()) {
                merged.push(p);
            }
        }
    }
    merged.sort_by(|a, b| a.score.cmp(&b.score));
    merged
}

/// Resolve by:me / by:assistant in a query to actual pubkey
fn resolve_author(
    query: &mut SearchQuery,
    req: &SearchRequest,
    engine: &AppState,
) -> Result<(), EngineError> {
    match &query.author_filter {
        Some(AuthorFilter::CurrentUser) => {
            // Resolve "me" from the logged-in user session (engine secret or
            // NIP-07 signer), with the request's my_pubkey as a client hint.
            let pk = req.my_pubkey.clone().or_else(|| engine.my_pubkey());
            if let Some(pk) = pk {
                query.author_filter = Some(AuthorFilter::Pubkeys(vec![pk]));
            } else {
                return Err(EngineError::InvalidFilter(
                    "by:me requires a logged-in identity".to_string(),
                ));
            }
        }
        Some(AuthorFilter::AssistantUser) => {
            // Resolve from the live assistant identity session.
            if let Some(pk) = engine.assistant_pubkey() {
                query.author_filter = Some(AuthorFilter::Pubkeys(vec![pk]));
            } else {
                return Err(EngineError::InvalidFilter(
                    "by:assistant requires a logged-in assistant identity".to_string(),
                ));
            }
        }
        Some(AuthorFilter::Name(partial)) => {
            let matches = resolve_pubkeys_by_name(engine.ndb(), partial);
            if matches.is_empty() {
                // No match: short-circuit by inserting an obviously
                // empty pubkey set. We could error instead, but a zero-
                // result query is the more discoverable feedback — the
                // user sees the search ran with no hits and can adjust
                // the partial, rather than getting a 400.
                query.author_filter = Some(AuthorFilter::Pubkeys(vec![]));
            } else {
                query.author_filter = Some(AuthorFilter::Pubkeys(matches));
            }
        }
        _ => {}
    }
    Ok(())
}

/// Resolve `by:name:<partial>` into a concrete pubkey list.
///
/// A thin wrapper over `query::find_profiles_matching` — the same local
/// kind-0 scan that powers profile search — mapped down to pubkeys.
/// Matching the partial therefore also reaches nip05 / lud16 / website,
/// not just name / display_name.
fn resolve_pubkeys_by_name(ndb: &nostrdb::Ndb, partial: &str) -> Vec<String> {
    crate::query::find_profiles_matching(ndb, partial)
        .into_iter()
        .map(|p| p.pubkey)
        .collect()
}

// ============================================================================
// Publication API Endpoints
// ============================================================================

use crate::publication::{NAddr, PublicationEngine, KIND_PUBLICATION_INDEX};

// ----------------------------------------------------------------------------
// Nostrdown reference resolution
// ----------------------------------------------------------------------------

/// One section's content + the context needed to resolve its nostrdown `{{ }}`
/// references. `key` (typically the section address) is echoed back so a batch
/// can be unpacked.
#[derive(Debug, Deserialize)]
pub struct ResolveNostrdownItem {
    pub key: String,
    pub content: String,
    /// The containing publication index coordinate (`"30040:pubkey:dtag"`), for
    /// `ref:`/sibling-`embed:` resolution. Omitted for atomic articles.
    #[serde(default)]
    pub publication: Option<String>,
    /// The coordinate of the event this content belongs to
    /// (`"kind:pubkey:dtag"`). When `publication` is omitted — a section opened
    /// as an isolated document — the resolver derives the containing 30040 by
    /// reverse a-tag lookup (local-only) so sibling refs still resolve.
    #[serde(default)]
    pub coord: Option<String>,
    /// Section author pubkey (hex) — the preferred author for `wiki:` lookups.
    #[serde(default)]
    pub author: Option<String>,
    /// Sibling sections of an unsigned draft (title + synthetic d-tag), for
    /// `{{ref:slug}}` resolution in the composer's draft-reader preview before
    /// anything is published. Empty for published reads (which resolve against
    /// nostrdb via `publication`).
    #[serde(default)]
    pub siblings: Vec<crate::publication::DraftSibling>,
    /// The kind of the event the content belongs to: 1 / 1111 read NIP-27
    /// `nostr:npub…` mentions only, everything else nostrdown + NIP-27.
    /// Absent → the kind of `coord`, else nostrdown + NIP-27.
    #[serde(default)]
    pub kind: Option<u32>,
}

/// POST /api/v1/nostrdown/resolve body. Batched so the reader resolves every
/// visible section's references in one round trip (mirrors highlights/resolve).
#[derive(Debug, Deserialize)]
pub struct ResolveNostrdownRequest {
    #[serde(default)]
    pub items: Vec<ResolveNostrdownItem>,
    /// Fetch policy (optional, defaults to local_first).
    #[serde(default)]
    pub policy: Option<String>,
    /// Marks the request user-initiated ("resolve everything here"): the
    /// relay lookup for unresolved wiki topics goes through the Confirm-mode
    /// intent/approval flow (ONE intent for the whole batch) instead of the
    /// silent local-only downgrade. In Auto mode the gate opens immediately.
    #[serde(default)]
    pub mode_confirm: bool,
}

#[derive(Debug, Serialize)]
pub struct ResolveNostrdownResponse {
    /// `key` → resolved references (UTF-16 spans), one entry per requested item.
    /// The web slices section text by these spans and renders links/embeds.
    pub refs: std::collections::HashMap<String, Vec<crate::nostrdown::ResolvedRef>>,
}

/// POST /api/v1/nostrdown/resolve
///
/// Resolve nostrdown `{{ref|wiki|embed:…}}` references within section text — the
/// engine-side parse + lookup so every frontend renders identical links and
/// transclusions. Batched over visible sections; reads only (no engine
/// mutation). The pure tokenizer lives in [`crate::nostrdown`]; resolution in
/// [`PublicationEngine::resolve_refs`].
pub async fn resolve_nostrdown_handler(
    State(engine): State<AppState>,
    Json(req): Json<ResolveNostrdownRequest>,
) -> Result<Json<ResolveNostrdownResponse>, EngineError> {
    let policy = match &req.policy {
        Some(p) => p.parse()?,
        None => FetchPolicy::LocalFirst,
    };
    // User-initiated "resolve everything": one fetch operation gates the whole
    // batch — in Confirm mode this blocks for a single modal approval; in Auto
    // it opens immediately. Declined → the resolve proceeds local-only.
    let (policy, op, mode_confirm) = begin_single_fetch_gate(
        &engine,
        req.mode_confirm,
        policy,
        "Resolve wiki links…".to_string(),
        vec![
            "Look up unresolved [[wikilink]] / {{wiki:}} topics on the relays".to_string(),
            "Ingest matches; links flip to resolved".to_string(),
        ],
        engine.relays_for_kinds(Some(&[30818])),
    )
    .await;
    let chosen: Option<Vec<String>> = op.as_ref().map(|o| o.relays().to_vec());
    let pub_engine = PublicationEngine::new(&engine);
    // One batched resolve for the whole request: the tree + sibling index
    // load once per distinct publication (not per item), and unresolved wiki
    // topics flush once. Items with no explicit publication derive their
    // containing 30040 inside the batch via one reverse a-tag lookup.
    let items: Vec<crate::publication::ResolveItem> = req
        .items
        .into_iter()
        .map(|item| crate::publication::ResolveItem {
            key: item.key,
            content: item.content,
            publication: item.publication,
            coord: item.coord,
            author: item.author,
            siblings: item.siblings,
            kind: item.kind,
        })
        .collect();
    let refs = pub_engine
        .resolve_refs_batch(items, policy, chosen.as_deref(), mode_confirm)
        .await;
    if let Some(op) = op {
        op.complete(
            refs.values()
                .flatten()
                .filter(|r| r.found && matches!(r.kind, crate::nostrdown::RefKind::Wiki))
                .count(),
        );
    }
    Ok(Json(ResolveNostrdownResponse { refs }))
}

/// POST /api/v1/nostrdown/parse body. Batched (key → content) like resolve, so
/// the reader can locate tokens across visible sections in one round trip; the
/// editor passes a single item.
#[derive(Debug, Deserialize)]
pub struct ParseNostrdownRequest {
    #[serde(default)]
    pub items: std::collections::HashMap<String, String>,
}

#[derive(Debug, Serialize)]
pub struct ParseNostrdownResponse {
    /// `key` → parsed tokens (UTF-16 spans). The editor marks and the reader chips
    /// these before (or instead of) full resolution.
    pub tokens: std::collections::HashMap<String, Vec<crate::nostrdown::ParsedToken>>,
}

/// POST /api/v1/nostrdown/parse
///
/// Locate and classify nostrdown `{{ }}`/`[[ ]]` tokens in text — the pure
/// tokenizer surface, no resolution. This is the single home of the grammar the
/// editor's live decoration and the reader's pre-resolution chips consume, so no
/// frontend re-implements the token regexes. Pure over [`crate::nostrdown::parse_tokens`].
pub async fn parse_nostrdown_handler(
    Json(req): Json<ParseNostrdownRequest>,
) -> Json<ParseNostrdownResponse> {
    let tokens = req
        .items
        .into_iter()
        .map(|(k, content)| (k, crate::nostrdown::parse_tokens(&content)))
        .collect();
    Json(ParseNostrdownResponse { tokens })
}

/// POST /api/v1/nostrdown/normalize body — a batch of strings to NIP-54 slug-
/// normalize. The composer uses it for slug matching (sibling-title filtering,
/// heading scroll, autocomplete) now that the TS normalizer is gone.
#[derive(Debug, Deserialize)]
pub struct NormalizeNostrdownRequest {
    #[serde(default)]
    pub values: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct NormalizeNostrdownResponse {
    /// Normalized slugs, positionally aligned with the request's `values`.
    pub slugs: Vec<String>,
}

/// POST /api/v1/nostrdown/normalize
///
/// NIP-54-normalize a batch of strings (lowercase; spaces/separators → `-`; other
/// punctuation dropped). The single home of slug normalization, matching the
/// tokenizer's own `target` normalization exactly. Pure over [`crate::nostrdown::normalize`].
pub async fn normalize_nostrdown_handler(
    Json(req): Json<NormalizeNostrdownRequest>,
) -> Json<NormalizeNostrdownResponse> {
    let slugs = req
        .values
        .iter()
        .map(|v| crate::nostrdown::normalize(v))
        .collect();
    Json(NormalizeNostrdownResponse { slugs })
}

/// POST /api/v1/nostrdown/fetch-entity body. The card's "fetch from search
/// relays" action for a single `embed` entity (naddr/nevent/note).
#[derive(Debug, Deserialize)]
pub struct FetchNostrdownEntityRequest {
    /// The bech32 entity (`naddr…`/`nevent…`/`note…`), optionally `nostr:`-prefixed.
    pub entity: String,
    /// Whether to pull the event body for transclusion (true for an inline embed).
    #[serde(default = "default_true")]
    pub want_content: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Serialize)]
pub struct FetchNostrdownEntityResponse {
    /// The (re)resolved reference — `pending` cleared and fields filled if the
    /// fetch landed the event; still `pending` if the relays had nothing.
    pub r#ref: crate::nostrdown::ResolvedRef,
}

/// POST /api/v1/nostrdown/fetch-entity
///
/// Force-fetch one nostrdown `embed` entity from the search relays and return
/// its filled [`crate::nostrdown::ResolvedRef`]. Uses `FetchAlways`, so in
/// Confirm mode the engine emits a network intent the UI must approve before the
/// fetch proceeds (the request blocks on that decision). The card swaps the
/// returned ref in to render the now-loaded event.
pub async fn fetch_nostrdown_entity_handler(
    State(engine): State<AppState>,
    Json(req): Json<FetchNostrdownEntityRequest>,
) -> Result<Json<FetchNostrdownEntityResponse>, EngineError> {
    let pub_engine = PublicationEngine::new(&engine);
    let resolved = pub_engine
        .fetch_entity_ref(&req.entity, req.want_content)
        .await;
    Ok(Json(FetchNostrdownEntityResponse { r#ref: resolved }))
}

/// Query parameters for publications list
#[derive(Debug, Deserialize)]
pub struct PublicationsQuery {
    /// Maximum number of publications to return
    #[serde(default = "default_limit")]
    pub limit: usize,
    /// Fetch policy
    pub policy: Option<String>,
    /// Cursor: only return publications created before this timestamp
    pub before: Option<u64>,
    /// Include the broad "general feed" — recent kind-30040 from ALL authors,
    /// not just the scoped by:user(s). Default off (scoped). Logged out the
    /// engine fetches broad regardless (there's no one to scope to).
    #[serde(default)]
    pub general: bool,
    /// Restrict to one relay timeline: only roots whose index event carries
    /// provenance from this relay (URL normalized). The sentinel `local`
    /// selects roots with NO relay provenance (signed here, never accepted
    /// by a relay). With `policy=fetch_always` a relay URL also becomes the
    /// sole fetch target, so a timeline sync pulls from its own relay.
    pub relay: Option<String>,
}

fn default_limit() -> usize {
    20
}

/// GET /api/v1/publications
///
/// List root publications (kind 30040 not referenced by other 30040s)
pub async fn list_publications_handler(
    State(engine): State<AppState>,
    axum::extract::Query(query): axum::extract::Query<PublicationsQuery>,
) -> Result<impl IntoResponse, EngineError> {
    let policy = match &query.policy {
        Some(p) => p.parse()?,
        None => FetchPolicy::default(),
    };

    debug!(
        "List publications request: limit={}, policy={:?}, before={:?}",
        query.limit, policy, query.before
    );

    let pub_engine = PublicationEngine::new(&engine);
    // The feed kind registry + the user's choices (`<data_dir>/feed.json`).
    let prefs = crate::feed_kinds::FeedPrefs::load(engine.data_dir());
    let opts = crate::publication::FeedListOptions {
        kinds: prefs.enabled_kinds(),
        require_profile: prefs.require_profile,
    };
    let listing = pub_engine
        .list_feed(
            policy,
            query.limit,
            query.before,
            query.general,
            query.relay.as_deref(),
            &opts,
        )
        .await?;
    let publications = listing.roots;

    // Pull the kind 0s the feed saw missing — detached, so the response
    // never waits on relays; each author at most once per cooldown. The
    // ingest announcement (kinds [0]) re-reads the feed when they land.
    // A user-approved sync carries its relay okay to the pull (Confirm
    // mode); a local read pulls only in Auto (the backfill's own rule).
    // Authors are marked as asked only when the pull will run: a local read
    // in Confirm mode must not use up the cooldown the approved sync needs.
    let approved = matches!(policy, FetchPolicy::FetchAlways);
    let pulls = !engine.is_local() && (approved || engine.is_auto());
    let due = if pulls {
        crate::feed_kinds::FEED_PROFILE_COOLDOWN.take_due(listing.unprofiled.clone())
    } else {
        Vec::new()
    };
    if !due.is_empty() {
        let eng = engine.clone();
        tokio::spawn(async move {
            for batch in due.chunks(crate::engine::PROFILE_BACKFILL_CAP) {
                eng.backfill_missing_profiles(batch.to_vec(), approved).await;
            }
        });
    }

    // "local" = a signed snapshot the user created that hasn't (successfully)
    // been broadcast to any relay yet. Tracked engine-side; the feed renders a
    // "local" pill off it. Tracker absence (e.g. IO error) just yields false.
    let tracker = local_pub_tracker(&engine).ok();

    // Reverse a-tag lookup: which publications contain each of these. A feed
    // row that is nested under an off-window parent shows up here as a false
    // root, so this is what lets the UI badge it as "part of N". Local-only.
    let coords: Vec<crate::publication::NAddr> =
        publications.iter().map(|p| p.addr.clone()).collect();
    let containing = pub_engine
        .containing_publications(&coords)
        .await
        .unwrap_or_default();

    // Convert to summary format
    let summaries: Vec<Value> = publications
        .iter()
        .map(|p| publication_summary_json(p, tracker.as_ref(), &containing))
        .collect();

    Ok(Json(json!({
        "publications": summaries,
        "count": summaries.len(),
        "kinds": opts.kinds,
        "require_profile": opts.require_profile,
        "unprofiled_authors": listing.unprofiled.len()
    })))
}

/// `GET /api/v1/feed/kinds` — the feed kind registry with the user's
/// choices applied, plus the kind-0 presence option.
pub async fn feed_kinds_get_handler(
    State(engine): State<AppState>,
) -> Result<Json<crate::feed_kinds::FeedKindsView>, EngineError> {
    Ok(Json(crate::feed_kinds::FeedPrefs::load(engine.data_dir()).view()))
}

#[derive(Debug, Deserialize)]
pub struct FeedKindsUpdate {
    /// `{ "30023": false, … }` — kinds to turn on / off.
    #[serde(default)]
    pub kinds: std::collections::BTreeMap<u16, bool>,
    #[serde(default)]
    pub require_profile: Option<bool>,
    /// Check exactly these kinds (every other registry kind unchecked) —
    /// the list's all / none / invert. Applied before `kinds`.
    #[serde(default)]
    pub only: Option<Vec<u16>>,
}

/// `PUT /api/v1/feed/kinds` — update the choices; answers with the view.
pub async fn feed_kinds_put_handler(
    State(engine): State<AppState>,
    Json(update): Json<FeedKindsUpdate>,
) -> Result<Json<crate::feed_kinds::FeedKindsView>, EngineError> {
    let mut prefs = crate::feed_kinds::FeedPrefs::load(engine.data_dir());
    if let Some(only) = &update.only {
        prefs.set_only(only)?;
    }
    for (kind, on) in &update.kinds {
        prefs.set_kind(*kind, *on)?;
    }
    if let Some(r) = update.require_profile {
        prefs.require_profile = r;
    }
    prefs.save(engine.data_dir())?;
    Ok(Json(prefs.view()))
}

/// `GET /api/v1/media/prefs` — the hosts the reader loads images from.
pub async fn media_prefs_get_handler(
    State(engine): State<AppState>,
) -> Result<Json<crate::media_prefs::MediaPrefs>, EngineError> {
    Ok(Json(crate::media_prefs::MediaPrefs::load(engine.data_dir())))
}

#[derive(Debug, Deserialize)]
pub struct MediaPrefsUpdate {
    /// Hosts (or URLs — their host is taken) to trust for images.
    #[serde(default)]
    pub add: Vec<String>,
    #[serde(default)]
    pub remove: Vec<String>,
}

/// `PUT /api/v1/media/prefs` — add / remove image hosts; answers with the list.
pub async fn media_prefs_put_handler(
    State(engine): State<AppState>,
    Json(update): Json<MediaPrefsUpdate>,
) -> Result<Json<crate::media_prefs::MediaPrefs>, EngineError> {
    let mut prefs = crate::media_prefs::MediaPrefs::load(engine.data_dir());
    for h in &update.remove {
        prefs.remove_host(h);
    }
    for h in &update.add {
        prefs.add_host(h)?;
    }
    prefs.save(engine.data_dir())?;
    Ok(Json(prefs))
}

/// The feed-row shape of a publication (`PublicationSummary` on the web):
/// header fields + provenance + the local/contained-in derivations. Shared
/// by the feed listing and the bookshelf so both render the same row.
fn publication_summary_json(
    p: &crate::publication::Publication,
    tracker: Option<&crate::drafts::LocalPublicationTracker>,
    containing: &std::collections::HashMap<String, Vec<crate::publication::NAddr>>,
) -> Value {
    let a_tag = p.addr.to_a_tag();
    let local = tracker.map(|t| t.is_local(&a_tag)).unwrap_or(false);
    let contained_in = containing.get(&a_tag).cloned().unwrap_or_default();
    json!({
        "addr": p.addr,
        "title": p.title,
        "summary": p.summary,
        "image": p.image,
        "author_pubkey": p.author_pubkey,
        "version": p.version,
        "created_at": p.created_at,
        "section_count": p.section_count(),
        "relays": p.relays,
        "signed": p.signed,
        "forked": p.forked,
        "local": local,
        "contained_in": contained_in
    })
}

/// Query for `GET /api/v1/bookshelf`.
#[derive(Debug, Deserialize)]
pub struct BookshelfQuery {
    /// `local_only` (default) / `local_first` / `fetch_always` — the last
    /// two are Confirm-gated and backfill missing indexes.
    pub policy: Option<String>,
    /// Whose bookshelf. Defaults to the signed-in user's.
    pub pubkey: Option<String>,
    /// Which shelf (the 30045 d-tag). Defaults to `my-book-collection`.
    pub shelf: Option<String>,
}

/// GET /api/v1/bookshelf — the user's saved books (kind 30045, d-tag
/// `my-book-collection`, see `bookshelf.rs`).
///
/// Response: `{ pubkey, shelf, shelves: [ShelfSummary], bookshelf:
/// <Bookshelf> | null, books: [row] }`. `shelves` is every 30045 the pubkey
/// publishes (named shelves included), `bookshelf` the one asked for. Each
/// row is a `PublicationSummary` when the store holds the index, else the
/// bare reference with `missing: true` so the UI can offer a fetch. A
/// `null` bookshelf = no event known for that shelf.
pub async fn bookshelf_handler(
    State(engine): State<AppState>,
    axum::extract::Query(query): axum::extract::Query<BookshelfQuery>,
) -> Result<Json<Value>, EngineError> {
    let policy = match &query.policy {
        Some(p) => p.parse()?,
        None => FetchPolicy::default(),
    };
    let pubkey = match query.pubkey.as_deref().map(str::trim).filter(|p| !p.is_empty()) {
        Some(p) => p.to_lowercase(),
        None => engine.my_pubkey().ok_or_else(|| {
            EngineError::NotFound("No identity — sign in to see your bookshelf".into())
        })?,
    };

    let shelf_d = query
        .shelf
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(crate::bookshelf::BOOKSHELF_D_TAG)
        .to_string();
    let loaded = crate::bookshelf::BookshelfEngine::new(&engine)
        .load(&pubkey, &shelf_d, policy)
        .await?;
    let Some(shelf) = loaded.bookshelf else {
        return Ok(Json(json!({
            "pubkey": pubkey,
            "shelf": shelf_d,
            "shelves": loaded.shelves,
            "bookshelf": null,
            "books": []
        })));
    };
    let shelved = loaded.books;

    let tracker = local_pub_tracker(&engine).ok();
    let coords: Vec<crate::publication::NAddr> = shelved
        .iter()
        .filter(|b| b.publication.is_some())
        .map(|b| b.reference.addr.clone())
        .collect();
    let containing = PublicationEngine::new(&engine)
        .containing_publications(&coords)
        .await
        .unwrap_or_default();

    let books = shelved_rows(&shelved, tracker.as_ref(), &containing);

    let local = tracker
        .as_ref()
        .map(|t| t.is_local(&shelf.coordinate()))
        .unwrap_or(false);
    Ok(Json(json!({
        "pubkey": pubkey,
        "shelf": shelf_d,
        "shelves": loaded.shelves,
        "bookshelf": shelf,
        "event": loaded.event,
        "local": local,
        "books": books
    })))
}

/// One feed-shaped row per shelved book (summary when held, else the bare
/// reference with `missing: true`).
fn shelved_rows(
    shelved: &[crate::bookshelf::ShelvedBook],
    tracker: Option<&crate::drafts::LocalPublicationTracker>,
    containing: &std::collections::HashMap<String, Vec<crate::publication::NAddr>>,
) -> Vec<Value> {
    shelved
        .iter()
        .map(|b| match &b.publication {
            Some(p) => {
                let mut row = publication_summary_json(p, tracker, containing);
                row["relay_hint"] = json!(b.reference.relay_hint);
                row["missing"] = json!(false);
                row
            }
            None => json!({
                "addr": b.reference.addr,
                "relay_hint": b.reference.relay_hint,
                "event_hint": b.reference.event_hint,
                "missing": true
            }),
        })
        .collect()
}

/// Query for `GET /api/v1/bookshelf/all`.
#[derive(Debug, Deserialize)]
pub struct BookshelvesQuery {
    /// Whose shelves. Defaults to the signed-in user's.
    pub pubkey: Option<String>,
}

/// GET /api/v1/bookshelf/all — every shelf a pubkey publishes, resolved
/// (the profile's "bookshelves" section). Local only; `local` marks a
/// shelf signed here that no relay has accepted yet.
pub async fn bookshelves_handler(
    State(engine): State<AppState>,
    axum::extract::Query(query): axum::extract::Query<BookshelvesQuery>,
) -> Result<Json<Value>, EngineError> {
    let pubkey = match query.pubkey.as_deref().map(str::trim).filter(|p| !p.is_empty()) {
        Some(p) => p.to_lowercase(),
        None => engine.my_pubkey().ok_or_else(|| {
            EngineError::NotFound("No identity — sign in to see your bookshelves".into())
        })?,
    };
    let resolved = crate::bookshelf::BookshelfEngine::new(&engine)
        .load_all(&pubkey)
        .await?;
    let tracker = local_pub_tracker(&engine).ok();
    let coords: Vec<crate::publication::NAddr> = resolved
        .iter()
        .flat_map(|s| s.books.iter())
        .filter(|b| b.publication.is_some())
        .map(|b| b.reference.addr.clone())
        .collect();
    let containing = PublicationEngine::new(&engine)
        .containing_publications(&coords)
        .await
        .unwrap_or_default();
    let shelves: Vec<Value> = resolved
        .iter()
        .map(|s| {
            let local = tracker
                .as_ref()
                .map(|t| t.is_local(&s.bookshelf.coordinate()))
                .unwrap_or(false);
            json!({
                "bookshelf": s.bookshelf,
                "event": s.event,
                "local": local,
                "books": shelved_rows(&s.books, tracker.as_ref(), &containing)
            })
        })
        .collect();
    Ok(Json(json!({ "pubkey": pubkey, "shelves": shelves })))
}

/// Body for `POST /api/v1/bookshelf/template`.
#[derive(Debug, Deserialize)]
pub struct BookshelfTemplateRequest {
    /// `add` | `remove` | `create`.
    pub action: String,
    /// Which shelf (d-tag). Defaults to `my-book-collection`.
    pub shelf: Option<String>,
    /// Title for `create` (or to retitle on add/remove).
    pub title: Option<String>,
    /// `30040:<pubkey>:<d>` — the book to add/remove.
    pub coordinate: Option<String>,
    /// Relay hint written into the `a` tag on `add`.
    pub relay_hint: Option<String>,
}

/// POST /api/v1/bookshelf/template — derive the next version of MY shelf
/// (read-modify-republish on the addressable event): `add` a book,
/// `remove` one, or `create` an empty named shelf. `add` on an absent
/// shelf creates it implicitly. Returns an unsigned template; the caller
/// signs it (engine key, NIP-07, NIP-55, …) and posts the signed event to
/// `/bookshelf/save`. Mirrors `/spell/book/template`.
pub async fn bookshelf_template_handler(
    State(engine): State<AppState>,
    Json(req): Json<BookshelfTemplateRequest>,
) -> Result<Json<Value>, EngineError> {
    use crate::bookshelf::{BookRef, Bookshelf, BOOKSHELF_D_TAG, KIND_BOOKSHELF, MAX_ITEMS};

    let me = engine.my_pubkey().ok_or_else(|| {
        EngineError::BadRequest("editing a bookshelf requires an active identity".into())
    })?;
    let title = req.title.as_deref().map(str::trim).filter(|t| !t.is_empty());
    // Which shelf: an explicit d-tag, else for `create` the NIP-54 slug of
    // the title (d-tag derivation stays engine-side), else the default.
    let d = match req.shelf.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(d) => d.to_string(),
        None if req.action == "create" => {
            let t = title.ok_or_else(|| {
                EngineError::BadRequest("create needs a shelf name (title) or d-tag".into())
            })?;
            let slug = crate::nostrdown::normalize(t);
            if slug.is_empty() {
                return Err(EngineError::BadRequest(format!(
                    "{t:?} does not slug to a usable d-tag"
                )));
            }
            slug
        }
        None => BOOKSHELF_D_TAG.to_string(),
    };

    // Newest local version of my shelf — own shelves are local-first state.
    let existing = crate::query::query_addressable(engine.ndb(), KIND_BOOKSHELF, &me, &d)?;
    let created = existing.is_none();
    let mut shelf = match &existing {
        Some(ev) => Bookshelf::from_event(ev)?,
        None => Bookshelf::empty(&me, &d),
    };
    if let Some(t) = title {
        shelf.title = Some(t.to_string());
    }

    let coordinate = || -> Result<crate::publication::NAddr, EngineError> {
        let c = req
            .coordinate
            .as_deref()
            .ok_or_else(|| EngineError::BadRequest("this action requires a coordinate".into()))?;
        let addr = crate::publication::NAddr::from_a_tag(c.trim())
            .ok_or_else(|| EngineError::BadRequest(format!("not a coordinate: {c:?}")))?;
        if addr.kind != crate::publication::KIND_PUBLICATION_INDEX {
            return Err(EngineError::BadRequest(
                "a bookshelf holds publication indexes (kind 30040) only".into(),
            ));
        }
        Ok(crate::publication::NAddr::new(addr.kind, &addr.pubkey.to_lowercase(), &addr.d_tag))
    };

    match req.action.as_str() {
        "create" => {
            if !created {
                return Err(EngineError::BadRequest(format!(
                    "shelf {d:?} already exists — add to it instead"
                )));
            }
        }
        "add" => {
            let addr = coordinate()?;
            if shelf.books.iter().any(|b| b.addr == addr) {
                return Err(EngineError::BadRequest("that book is already on this shelf".into()));
            }
            if shelf.books.len() + shelf.events.len() >= MAX_ITEMS {
                return Err(EngineError::BadRequest(format!(
                    "a shelf holds at most {MAX_ITEMS} items"
                )));
            }
            // Event-id hint from the locally held index, when we have it;
            // relay hint from the request, else the index's first
            // provenance relay.
            let held = engine
                .get_addressable(addr.kind, &addr.pubkey, &addr.d_tag, FetchPolicy::LocalOnly)
                .await
                .ok()
                .flatten();
            let event_hint = held
                .as_ref()
                .and_then(|e| e.get("id").and_then(Value::as_str))
                .map(str::to_string);
            let relay_hint = req
                .relay_hint
                .as_deref()
                .map(str::trim)
                .filter(|r| !r.is_empty())
                .map(crate::relay_url::normalize_relay_url)
                .or_else(|| {
                    held.as_ref()
                        .and_then(|e| e.get("relays").and_then(Value::as_array))
                        .and_then(|r| r.first())
                        .and_then(Value::as_str)
                        .map(str::to_string)
                });
            shelf.books.push(BookRef {
                addr,
                relay_hint,
                event_hint,
            });
        }
        "remove" => {
            let addr = coordinate()?;
            let before = shelf.books.len();
            shelf.books.retain(|b| b.addr != addr);
            if shelf.books.len() == before {
                return Err(EngineError::BadRequest("that book is not on this shelf".into()));
            }
        }
        other => {
            return Err(EngineError::BadRequest(format!(
                "unknown action {other:?} (expected add, remove, or create)"
            )));
        }
    }

    // Replaceable same-second race guard: strictly newer than the version
    // we derived from.
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let created_at = std::cmp::max(now, shelf.created_at + 1);
    let template = crate::signing::EventTemplate {
        kind: KIND_BOOKSHELF as u32,
        created_at: created_at as i64,
        tags: shelf.to_tags(),
        content: String::new(),
        pubkey: Some(me),
    };
    shelf.created_at = created_at;
    Ok(Json(json!({
        "template": template,
        "bookshelf": shelf,
        "created": created
    })))
}

/// Body for `POST /api/v1/bookshelf/save`.
#[derive(Debug, Deserialize)]
pub struct BookshelfSaveRequest {
    /// The signed kind-30045 event.
    pub event: Value,
    #[serde(default)]
    pub broadcast: bool,
    pub relays: Option<Vec<String>>,
}

/// POST /api/v1/bookshelf/save — ingest a signed shelf locally, optionally
/// broadcast it, and track local-until-broadcast on its coordinate.
/// Signing is the snapshot; broadcast is the separate step.
pub async fn bookshelf_save_handler(
    State(engine): State<AppState>,
    Json(req): Json<BookshelfSaveRequest>,
) -> Result<Json<Value>, EngineError> {
    for field in ["id", "pubkey", "sig", "kind", "created_at", "tags", "content"] {
        if req.event.get(field).is_none() {
            return Err(EngineError::BadRequest(format!(
                "signed event is missing {field:?}"
            )));
        }
    }
    let shelf = crate::bookshelf::Bookshelf::from_event(&req.event)?;
    let coordinate = shelf.coordinate();
    let event_json = serde_json::to_string(&req.event)?;
    engine.ingest_event(&event_json)?;

    let mut broadcast_results = None;
    let mut accepted = false;
    // Local mode keeps it local: stored, marked local until a backup broadcast.
    if req.broadcast && !engine.is_local() {
        let relays = req.relays.clone().unwrap_or_else(|| engine.publish_relays());
        let results =
            crate::relay::publish_to_relays(&relays, &event_json, &engine.relay_auth()).await;
        accepted = results.iter().any(|r| r.success);
        broadcast_results = Some(results);
    }
    if let Ok(tracker) = local_pub_tracker(&engine) {
        if accepted {
            let _ = tracker.mark_published(&coordinate);
        } else {
            let _ = tracker.mark_local(&coordinate);
        }
    }
    Ok(Json(json!({
        "ingested": true,
        "coordinate": coordinate,
        "bookshelf": shelf,
        "local": !accepted,
        "broadcast_results": broadcast_results
    })))
}

// ─── NIP-34 git: repositories, issues, status ────────────────────────────

#[derive(Debug, Deserialize)]
pub struct GitReposQuery {
    /// Defaults to the engine's own identity.
    pub pubkey: Option<String>,
    pub policy: Option<String>,
}

/// GET /api/v1/git/repos?pubkey=&policy= — every kind-30617 repository a
/// pubkey announces (newest per `d` tag). The profile's "repositories"
/// section. Default policy is local-first; `fetch_always` is Confirm-gated.
pub async fn git_repos_handler(
    State(engine): State<AppState>,
    axum::extract::Query(query): axum::extract::Query<GitReposQuery>,
) -> Result<Json<Value>, EngineError> {
    let policy = match &query.policy {
        Some(p) => p.parse()?,
        None => FetchPolicy::default(),
    };
    let pubkey = match query.pubkey.as_deref().map(str::trim).filter(|p| !p.is_empty()) {
        Some(p) => resolve_pubkey_input(p)?,
        None => engine
            .my_pubkey()
            .ok_or_else(|| EngineError::NotFound("no identity configured".into()))?,
    };
    let repos = crate::git::GitEngine::new(&engine).list(&pubkey, policy).await?;
    Ok(Json(json!({ "pubkey": pubkey, "repositories": repos })))
}

#[derive(Debug, Deserialize)]
pub struct GitRepoQuery {
    pub policy: Option<String>,
}

/// GET /api/v1/git/repo/:pubkey/:d_tag?policy= — one repository with its
/// issues (status folded in, comment counts) and newest state announcement.
/// 404 when the store doesn't hold the announcement and no fetch happened.
pub async fn git_repo_handler(
    State(engine): State<AppState>,
    Path((pubkey, d_tag)): Path<(String, String)>,
    axum::extract::Query(query): axum::extract::Query<GitRepoQuery>,
) -> Result<Json<crate::git::LoadedRepository>, EngineError> {
    let policy = match &query.policy {
        Some(p) => p.parse()?,
        None => FetchPolicy::default(),
    };
    let pubkey = resolve_pubkey_input(&pubkey)?;
    let loaded = crate::git::GitEngine::new(&engine)
        .load(&pubkey, &d_tag, policy)
        .await?;
    Ok(Json(loaded))
}

/// Accept hex or an npub for a path/query pubkey.
fn resolve_pubkey_input(input: &str) -> Result<String, EngineError> {
    let input = input.trim();
    if is_hex64(input) {
        return Ok(input.to_lowercase());
    }
    if input.starts_with("npub1") {
        return crate::identity::decode_npub(input)
            .map_err(|e| EngineError::BadRequest(format!("bad npub: {e}")));
    }
    Err(EngineError::BadRequest(
        "pubkey must be 64-char hex or an npub".into(),
    ))
}

/// The store's newest announcement for a `30617:pubkey:d` coordinate.
async fn git_repo_from_coordinate(
    engine: &AppState,
    coordinate: &str,
) -> Result<crate::git::Repository, EngineError> {
    let addr = NAddr::from_a_tag(coordinate.trim())
        .filter(|a| a.kind == crate::git::KIND_REPOSITORY && is_hex64(&a.pubkey))
        .ok_or_else(|| {
            EngineError::BadRequest(format!(
                "repo must be a 30617:<pubkey>:<d> coordinate, got {coordinate:?}"
            ))
        })?;
    let events = engine
        .get_events(
            vec![crate::git::Repository::filter_one(&addr.pubkey, &addr.d_tag)],
            FetchPolicy::LocalOnly,
            None,
        )
        .await?
        .events;
    crate::git::Repository::newest(&events, &addr.pubkey, &addr.d_tag).ok_or_else(|| {
        EngineError::NotFound(format!(
            "repository {coordinate} is not in the store — open it first"
        ))
    })
}

/// Where a NIP-34 conversation event goes: the caller's override, else the
/// engine's publish set unioned with the repository's own `relays` (the
/// spec says issues and comments SHOULD reach those).
fn git_broadcast_relays(
    engine: &AppState,
    override_relays: Option<Vec<String>>,
    repo_relays: &[String],
) -> Vec<String> {
    if let Some(r) = override_relays {
        return r;
    }
    let mut relays = engine.publish_relays();
    for r in repo_relays {
        if !relays.contains(r) {
            relays.push(r.clone());
        }
    }
    relays
}

#[derive(Debug, Deserialize)]
pub struct GitIssueRequest {
    /// `30617:<pubkey>:<d>` of the repository being filed against.
    pub repo: String,
    pub subject: String,
    pub content: String,
    #[serde(default)]
    pub labels: Vec<String>,
    /// Broadcast override; defaults to publish relays ∪ the repo's relays.
    #[serde(default)]
    pub relays: Option<Vec<String>>,
}

async fn git_issue_template_from_request(
    engine: &AppState,
    req: &GitIssueRequest,
) -> Result<(crate::signing::EventTemplate, crate::git::Repository, Vec<String>), EngineError> {
    if req.content.len() > MAX_DISCUSSION_CONTENT_BYTES {
        return Err(EngineError::BadRequest(format!(
            "issue body exceeds {MAX_DISCUSSION_CONTENT_BYTES} bytes"
        )));
    }
    let repo = git_repo_from_coordinate(engine, &req.repo).await?;
    let hint = repo
        .relays
        .first()
        .cloned()
        .unwrap_or_else(|| discussion_relay_hint(engine));
    let template = crate::git::issue_template(
        &repo,
        &req.subject,
        &req.content,
        &req.labels,
        &hint,
        unix_now_i64(),
    )?;
    let relays = git_broadcast_relays(engine, req.relays.clone(), &repo.relays);
    Ok((template, repo, relays))
}

/// POST /api/v1/git/issue/preview — the unsigned kind-1621 template and
/// the relay set a publish would use. Shares the builder with the publish
/// handler so the preview can't drift from what gets signed.
pub async fn git_issue_preview_handler(
    State(engine): State<AppState>,
    Json(req): Json<GitIssueRequest>,
) -> Result<Json<Value>, EngineError> {
    let (template, repo, relays) = git_issue_template_from_request(&engine, &req).await?;
    Ok(Json(json!({
        "template": template,
        "repository": repo,
        "relays": relays
    })))
}

/// POST /api/v1/git/issue — file an issue: sign (active identity), ingest
/// locally, broadcast (Confirm-gated) to the publish relays plus the
/// repository's own. Replies to the issue go through
/// `/api/v1/discussions/comment` with `root: {event_id, kind: 1621}`.
pub async fn git_issue_handler(
    State(engine): State<AppState>,
    Extension(signing): Extension<crate::signing::SigningController>,
    Json(req): Json<GitIssueRequest>,
) -> Result<Json<Value>, EngineError> {
    let (template, _repo, relays) = git_issue_template_from_request(&engine, &req).await?;
    let resp = sign_ingest_broadcast(&engine, &signing, template, Some(relays)).await?;
    let issue = crate::git::Issue::from_event(&resp.event)?;
    Ok(Json(json!({
        "event": resp.event,
        "broadcast": resp.broadcast,
        "issue": issue
    })))
}

#[derive(Debug, Deserialize)]
pub struct GitStatusRequest {
    pub issue_id: String,
    /// `open` | `resolved` | `closed` | `draft`.
    pub status: String,
    #[serde(default)]
    pub content: String,
    #[serde(default)]
    pub relays: Option<Vec<String>>,
}

/// POST /api/v1/git/status — set an issue's status (kind 1630–1633). Only
/// the issue author or a repository maintainer's status counts per spec,
/// so anyone else is refused up front rather than publishing a no-op.
pub async fn git_status_handler(
    State(engine): State<AppState>,
    Extension(signing): Extension<crate::signing::SigningController>,
    Json(req): Json<GitStatusRequest>,
) -> Result<Json<Value>, EngineError> {
    if !is_hex64(&req.issue_id) {
        return Err(EngineError::BadRequest("issue_id must be 64-char hex".into()));
    }
    let status: crate::git::IssueStatus = req.status.parse()?;
    let me = require_active_pubkey(&signing).await?;
    let git = crate::git::GitEngine::new(&engine);
    let (issue, repo) = git
        .issue(&req.issue_id)
        .await?
        .ok_or_else(|| EngineError::NotFound("issue is not in the store".into()))?;
    let repo = repo.ok_or_else(|| {
        EngineError::NotFound("the issue's repository is not in the store — open it first".into())
    })?;
    if issue.pubkey != me.to_lowercase() && !repo.is_maintainer(&me) {
        return Err(EngineError::Auth(
            "only the issue author or a repository maintainer can change its status".into(),
        ));
    }
    let hint = repo
        .relays
        .first()
        .cloned()
        .unwrap_or_else(|| discussion_relay_hint(&engine));
    let template = crate::git::status_template(
        &repo,
        &issue,
        status,
        &req.content,
        &me,
        &hint,
        unix_now_i64(),
    );
    let relays = git_broadcast_relays(&engine, req.relays, &repo.relays);
    let resp = sign_ingest_broadcast(&engine, &signing, template, Some(relays)).await?;
    Ok(Json(json!({
        "event": resp.event,
        "broadcast": resp.broadcast,
        "status": status
    })))
}

/// GET /api/v1/publications/relays
///
/// Every relay a local publication index (kind 30040) has been seen on,
/// with a distinct-coordinate count per relay plus the number of
/// coordinates with no provenance at all. This is the feed's timeline
/// picker: each row is one relay timeline (`?relay=<url>`), `local` is
/// the unpublished one (`?relay=local`).
pub async fn feed_relays_handler(
    State(engine): State<AppState>,
) -> Result<Json<Value>, EngineError> {
    let prov = engine
        .relay_provenance(crate::publication::KIND_PUBLICATION_INDEX as u32)
        .await?;
    Ok(Json(serde_json::to_value(prov)?))
}

/// Query parameters for policy override (shared by multiple handlers)
#[derive(Debug, Deserialize)]
pub struct PolicyQuery {
    pub policy: Option<String>,
}

/// Path parameters for publication endpoint
#[derive(Debug, Deserialize)]
pub struct PublicationPath {
    pub pubkey: String,
    pub d_tag: String,
}

/// Query parameters for `GET /publications/:pubkey/:d_tag`.
///
/// `depth` controls how many levels of nested 30040 indexes are eagerly
/// resolved. NKBIP-01 publications are hierarchical: an index can reference
/// other indexes. Depth 0 loads only this index and its own sections; depth N
/// recurses N levels of nesting (sections are leaves and never consume a
/// level). Defaults to 2 — enough to render a publication and one level of
/// its sub-publications without a click.
#[derive(Debug, Deserialize)]
pub struct GetPublicationQuery {
    pub policy: Option<String>,
    pub depth: Option<usize>,
}

/// Default eager-expansion depth for `get_publication_handler`.
const DEFAULT_PUBLICATION_DEPTH: usize = 2;
/// Upper bound on `depth` so a crafted request can't trigger an unbounded
/// recursive fetch. The recursive loader is cycle-guarded, but a legitimately
/// deep publication could still fan out a huge number of relay requests.
const MAX_PUBLICATION_DEPTH: usize = 12;

/// GET /api/v1/publications/:pubkey/:d_tag
///
/// Get a publication with its table of contents. The TOC is a recursive tree:
/// each entry carries `depth`, `is_publication` (30040 vs 30041), and — for
/// resolved sections within the depth horizon — `content`. Nested 30040 indexes
/// appear as entries the reader can refocus into.
pub async fn get_publication_handler(
    State(engine): State<AppState>,
    Path(params): Path<PublicationPath>,
    axum::extract::Query(query): axum::extract::Query<GetPublicationQuery>,
) -> Result<impl IntoResponse, EngineError> {
    let policy = match &query.policy {
        Some(p) => p.parse()?,
        None => FetchPolicy::default(),
    };
    let depth = query
        .depth
        .unwrap_or(DEFAULT_PUBLICATION_DEPTH)
        .min(MAX_PUBLICATION_DEPTH);

    debug!(
        "Get publication request: {}:{} policy={:?} depth={}",
        params.pubkey, params.d_tag, policy, depth
    );

    // Validate hex pubkey format
    if params.pubkey.len() != 64 || hex::decode(&params.pubkey).is_err() {
        return Err(EngineError::InvalidHex(
            "Pubkey must be a 64-character hex string".to_string(),
        ));
    }

    let addr = NAddr::new(KIND_PUBLICATION_INDEX, &params.pubkey, &params.d_tag);
    let pub_engine = PublicationEngine::new(&engine);

    // Recursive depth-N load: resolves nested 30040 indexes and fully loads
    // every section within `depth`. `build_toc` then recurses over the filled
    // `nested` tree, so the TOC is the indented N-level view.
    let publication = pub_engine
        .load_publication_tree(&addr, depth, policy)
        .await?;
    let toc = pub_engine.build_toc(&publication, 0);

    Ok((
        StatusCode::OK,
        Json(json!({
            "publication": {
                "addr": publication.addr,
                "title": publication.title,
                "summary": publication.summary,
                "image": publication.image,
                "author_pubkey": publication.author_pubkey,
                "version": publication.version,
                "created_at": publication.created_at,
                "index": publication.index
            },
            "toc": toc,
            "depth": depth,
            "section_count": publication.sections.len()
        })),
    ))
}

/// POST /api/v1/publish/republish-diff body. One section is `{title, content}`
/// — the same minimal shape the publish path consumes.
#[derive(Debug, Deserialize)]
pub struct RepublishDiffRequest {
    pub title: String,
    #[serde(default)]
    pub sections: Vec<RepublishDiffSectionInput>,
}

#[derive(Debug, Deserialize)]
pub struct RepublishDiffSectionInput {
    pub title: String,
    #[serde(default)]
    pub content: String,
}

/// POST /api/v1/publish/republish-diff
///
/// Detect that a same-title publication of the user's already exists and return
/// a section-level diff (matched / added / removed by title slug) so the UI can
/// offer "replace" — reusing the existing 30040/30041 identifiers — instead of
/// forking with fresh d-tags. Returns `null` when there's no match or no
/// signed-in identity (the normal first-publish case). Fail-open: a lookup
/// error resolves to `null`, never an error status, so it can't block a publish.
pub async fn republish_diff_handler(
    State(engine): State<AppState>,
    Extension(signing): Extension<crate::signing::SigningController>,
    Json(req): Json<RepublishDiffRequest>,
) -> Result<Json<Option<crate::publication::RepublishDiff>>, EngineError> {
    let Some(my_pubkey) = active_or_config_pubkey(&engine, &signing).await else {
        return Ok(Json(None));
    };
    let sections: Vec<crate::publication::RepublishSectionInput> = req
        .sections
        .into_iter()
        .map(|s| crate::publication::RepublishSectionInput {
            title: s.title,
            content: s.content,
        })
        .collect();
    let pub_engine = PublicationEngine::new(&engine);
    let diff = pub_engine
        .detect_republish_diff(&my_pubkey, &req.title, &sections)
        .await
        .unwrap_or(None); // fail-open — never block a publish on a lookup error
    Ok(Json(diff))
}

/// POST /api/v1/relays/publish-diff body. Public kinds (10002 / 30002)
/// send `proposed_tags`; the Amethyst private-list kinds send the
/// pre-encryption `proposed_urls` (their published tags are empty).
/// `current_urls` is the client-decrypted membership of the currently
/// published event, for kinds whose list lives in NIP-44 `content` —
/// that plaintext only exists next to the NIP-07 signer.
#[derive(Debug, Deserialize)]
pub struct RelayListDiffRequest {
    pub kind: u64,
    /// Addressable id for kind 30002.
    pub d_tag: Option<String>,
    #[serde(default)]
    pub proposed_tags: Vec<Vec<String>>,
    pub proposed_urls: Option<Vec<String>>,
    pub current_urls: Option<Vec<String>>,
}

/// POST /api/v1/relays/publish-diff
///
/// Compare a proposed relay-list event against the newest one of the
/// user's in the local store and report what publishing would overwrite
/// (replaceable events replace wholesale — see `relay_diff`). Returns
/// `null` when there's no current event or no signed-in identity — a
/// first publish overwrites nothing. Fail-open like the republish diff:
/// a lookup error resolves to `null`, never blocks the publish. The
/// caller is expected to refresh the local copy first (the pull
/// endpoint) so the diff is against the latest published state.
pub async fn relay_list_diff_handler(
    State(engine): State<AppState>,
    Extension(signing): Extension<crate::signing::SigningController>,
    Json(req): Json<RelayListDiffRequest>,
) -> Result<Json<Option<crate::relay_diff::RelayListDiff>>, EngineError> {
    let Some(my_pubkey) = active_or_config_pubkey(&engine, &signing).await else {
        return Ok(Json(None));
    };

    let current_value: Option<serde_json::Value> = if req.kind == 30002 {
        match &req.d_tag {
            Some(d_tag) => {
                crate::query::query_addressable(engine.ndb(), 30002, &my_pubkey, d_tag)
                    .unwrap_or(None)
            }
            None => None,
        }
    } else {
        let filter = serde_json::json!({
            "kinds": [req.kind],
            "authors": [my_pubkey],
            "limit": 5,
        });
        crate::query::query_local(engine.ndb(), &[filter])
            .unwrap_or_default()
            .into_iter()
            .max_by_key(|ev| ev.get("created_at").and_then(|v| v.as_u64()).unwrap_or(0))
    };

    let current = current_value.map(|ev| crate::relay_diff::CurrentEvent {
        id: ev
            .get("id")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string()),
        created_at: ev.get("created_at").and_then(|v| v.as_u64()),
        tags: ev
            .get("tags")
            .cloned()
            .and_then(|t| serde_json::from_value(t).ok())
            .unwrap_or_default(),
        content: ev
            .get("content")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string(),
    });

    let diff = crate::relay_diff::compute_relay_list_diff(
        req.kind,
        current.as_ref(),
        req.current_urls.as_deref(),
        &req.proposed_tags,
        req.proposed_urls.as_deref(),
    );
    Ok(Json(diff))
}

/// GET /api/v1/publications/:pubkey/:d_tag/stream
///
/// POST /api/v1/publications/:pubkey/:d_tag/backfill?depth=N
///
/// Batch-fetch the publication's missing 30041 sections + nested
/// 30040 indexes from relays. In confirm mode pops ONE modal listing
/// the addresses about to be requested (rather than one modal per
/// section). Auto mode fires silently and the activity toast tracks
/// per-relay progress.
#[derive(Debug, Deserialize)]
pub struct BackfillQuery {
    /// How many tree levels to walk when collecting missing children.
    /// Defaults to the same DEFAULT_PUBLICATION_DEPTH used by
    /// get_publication_handler so the backfill horizon matches what
    /// the reader displays.
    pub depth: Option<usize>,
}

pub async fn backfill_publication_handler(
    State(engine): State<AppState>,
    Path(params): Path<PublicationPath>,
    axum::extract::Query(query): axum::extract::Query<BackfillQuery>,
) -> Result<Json<Value>, EngineError> {
    if params.pubkey.len() != 64 || hex::decode(&params.pubkey).is_err() {
        return Err(EngineError::InvalidHex(
            "Pubkey must be a 64-character hex string".to_string(),
        ));
    }

    let depth = query
        .depth
        .unwrap_or(DEFAULT_PUBLICATION_DEPTH)
        .min(MAX_PUBLICATION_DEPTH);
    let addr = NAddr::new(KIND_PUBLICATION_INDEX, &params.pubkey, &params.d_tag);
    let pub_engine = PublicationEngine::new(&engine);

    let (requested, fetched) = pub_engine
        .backfill_publication_sections(&addr, depth)
        .await?;

    Ok(Json(json!({
        "requested": requested,
        "fetched": fetched,
        "depth": depth,
    })))
}

/// SSE variant of `get_publication_handler`: instead of returning the whole
/// TOC in one response, it streams one `PubLoadEvent` per node as the
/// recursive loader resolves it, ending with a `done` event. The client builds
/// the tree incrementally and shows a true per-event load counter. Closing the
/// connection drops the channel receiver, which aborts the engine-side loader.
pub async fn stream_publication_handler(
    State(engine): State<AppState>,
    Path(params): Path<PublicationPath>,
    axum::extract::Query(query): axum::extract::Query<GetPublicationQuery>,
) -> Result<axum::response::Response, EngineError> {
    use axum::response::sse::{Event as SseHttpEvent, KeepAlive, Sse};
    use axum::response::IntoResponse;
    use futures::stream::StreamExt;

    let policy = match &query.policy {
        Some(p) => p.parse()?,
        None => FetchPolicy::default(),
    };
    let depth = query
        .depth
        .unwrap_or(DEFAULT_PUBLICATION_DEPTH)
        .min(MAX_PUBLICATION_DEPTH);

    if params.pubkey.len() != 64 || hex::decode(&params.pubkey).is_err() {
        return Err(EngineError::InvalidHex(
            "Pubkey must be a 64-character hex string".to_string(),
        ));
    }
    let addr = NAddr::new(KIND_PUBLICATION_INDEX, &params.pubkey, &params.d_tag);
    debug!(
        "Stream publication: {}:{} policy={:?} depth={}",
        params.pubkey, params.d_tag, policy, depth
    );

    // The loader runs in a spawned task and sends events into this channel.
    // When the SSE response is dropped (client disconnects) the unfold below
    // drops `rx`; the loader's `send`s then fail and the recursion unwinds.
    let (tx, rx) = tokio::sync::mpsc::channel::<crate::publication::PubLoadEvent>(64);
    let engine_for_task = engine.clone();
    tokio::spawn(async move {
        let pub_engine = PublicationEngine::new(&engine_for_task);
        pub_engine
            .stream_publication_tree(&addr, depth, policy, tx)
            .await;
    });

    let stream = futures::stream::unfold(rx, |mut rx| async move {
        match rx.recv().await {
            Some(ev) => {
                let payload = serde_json::to_string(&ev).unwrap_or_default();
                let sse_event = SseHttpEvent::default().data(payload);
                Some((Ok::<SseHttpEvent, std::convert::Infallible>(sse_event), rx))
            }
            None => None,
        }
    });

    let mut resp = Sse::new(stream.boxed())
        .keep_alive(KeepAlive::default())
        .into_response();
    // See `fetch_events_handler` — `no-transform` stops intermediaries from
    // buffering the event stream.
    resp.headers_mut().insert(
        axum::http::header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-cache, no-transform"),
    );
    Ok(resp)
}

/// POST /api/v1/publications/:pubkey/:d_tag/sections
///
/// Load all sections for a publication
pub async fn load_sections_handler(
    State(engine): State<AppState>,
    Path(params): Path<PublicationPath>,
) -> Result<impl IntoResponse, EngineError> {
    debug!("Load sections request: {}:{}", params.pubkey, params.d_tag);

    if params.pubkey.len() != 64 || hex::decode(&params.pubkey).is_err() {
        return Err(EngineError::InvalidHex(
            "Pubkey must be a 64-character hex string".to_string(),
        ));
    }

    let addr = NAddr::new(KIND_PUBLICATION_INDEX, &params.pubkey, &params.d_tag);
    let pub_engine = PublicationEngine::new(&engine);

    let mut publication = pub_engine
        .load_publication(&addr, FetchPolicy::LocalFirst)
        .await?;
    let loaded_count = pub_engine
        .load_sections(&mut publication, FetchPolicy::LocalFirst)
        .await?;

    // Build response with section content
    let sections: Vec<Value> = publication
        .sections
        .iter()
        .map(|s| {
            json!({
                "addr": s.addr,
                "title": s.title,
                "content": s.content,
                "position": s.position,
                "loaded": s.event.is_loaded(),
                "format": s.event.data().and_then(crate::mimetype::from_event),
            })
        })
        .collect();

    Ok(Json(json!({
        "sections": sections,
        "loaded_count": loaded_count,
        "total_count": publication.sections.len()
    })))
}

/// Path parameters for section endpoint
#[derive(Debug, Deserialize)]
pub struct SectionPath {
    pub pubkey: String,
    pub d_tag: String,
    pub index: usize,
}

/// GET /api/v1/publications/:pubkey/:d_tag/sections/:index
///
/// Load a single section by index
pub async fn get_section_handler(
    State(engine): State<AppState>,
    Path(params): Path<SectionPath>,
    axum::extract::Query(query): axum::extract::Query<PolicyQuery>,
) -> Result<impl IntoResponse, EngineError> {
    let policy = match &query.policy {
        Some(p) => p.parse()?,
        None => FetchPolicy::default(),
    };

    debug!(
        "Get section request: {}:{} index={} policy={:?}",
        params.pubkey, params.d_tag, params.index, policy
    );

    if params.pubkey.len() != 64 || hex::decode(&params.pubkey).is_err() {
        return Err(EngineError::InvalidHex(
            "Pubkey must be a 64-character hex string".to_string(),
        ));
    }

    let addr = NAddr::new(KIND_PUBLICATION_INDEX, &params.pubkey, &params.d_tag);
    let pub_engine = PublicationEngine::new(&engine);

    let mut publication = pub_engine.load_publication(&addr, policy).await?;
    pub_engine
        .load_section(&mut publication, params.index, policy)
        .await?;

    let section = publication
        .sections
        .get(params.index)
        .ok_or_else(|| EngineError::InvalidFilter("Section index out of bounds".into()))?;

    Ok(Json(json!({
        "section": {
            "addr": section.addr,
            "title": section.title,
            "content": section.content,
            "position": section.position,
            "loaded": section.event.is_loaded(),
            "format": section.event.data().and_then(crate::mimetype::from_event),
            "event": section.event.data()
        }
    })))
}

/// Path parameters for section versions endpoint
#[derive(Debug, Deserialize)]
pub struct SectionVersionsPath {
    pub pubkey: String,
    pub d_tag: String,
}

/// GET /api/v1/sections/:pubkey/:d_tag/versions
///
/// Find alternate versions of a section (for forking UI)
pub async fn get_section_versions_handler(
    State(engine): State<AppState>,
    Path(params): Path<SectionVersionsPath>,
) -> Result<impl IntoResponse, EngineError> {
    debug!(
        "Get section versions request: {}:{}",
        params.pubkey, params.d_tag
    );

    if params.pubkey.len() != 64 || hex::decode(&params.pubkey).is_err() {
        return Err(EngineError::InvalidHex(
            "Pubkey must be a 64-character hex string".to_string(),
        ));
    }

    let addr = NAddr::new(
        crate::publication::KIND_PUBLICATION_SECTION,
        &params.pubkey,
        &params.d_tag,
    );
    let pub_engine = PublicationEngine::new(&engine);

    let versions = pub_engine
        .find_section_versions(&addr, FetchPolicy::FetchAlways)
        .await?;

    let version_summaries: Vec<Value> = versions
        .iter()
        .map(|v| {
            json!({
                "author": v.author,
                "created_at": v.created_at,
                "version": v.version,
                "content_preview": v.event.get("content")
                    .and_then(|c| c.as_str())
                    .map(|s| s.chars().take(200).collect::<String>())
            })
        })
        .collect();

    Ok(Json(json!({
        "versions": version_summaries,
        "count": versions.len()
    })))
}

/// POST /api/v1/publications/:pubkey/:d_tag/sections/metadata
///
/// Lightweight metadata-only view of sections (no content).
/// Defaults to LocalOnly for instant response; accepts ?policy= override.
pub async fn load_sections_metadata_handler(
    State(engine): State<AppState>,
    Path(params): Path<PublicationPath>,
    axum::extract::Query(query): axum::extract::Query<PolicyQuery>,
) -> Result<impl IntoResponse, EngineError> {
    let policy = match &query.policy {
        Some(p) => p.parse()?,
        None => FetchPolicy::LocalOnly,
    };

    debug!(
        "Load sections metadata request: {}:{} policy={:?}",
        params.pubkey, params.d_tag, policy
    );

    if params.pubkey.len() != 64 || hex::decode(&params.pubkey).is_err() {
        return Err(EngineError::InvalidHex(
            "Pubkey must be a 64-character hex string".to_string(),
        ));
    }

    let addr = NAddr::new(KIND_PUBLICATION_INDEX, &params.pubkey, &params.d_tag);
    let pub_engine = PublicationEngine::new(&engine);

    let mut publication = pub_engine
        .load_publication(&addr, FetchPolicy::LocalOnly)
        .await?;
    pub_engine.load_sections(&mut publication, policy).await?;

    let sections_meta: Vec<Value> = publication
        .sections
        .iter()
        .map(|s| {
            json!({
                "addr": s.addr,
                "title": s.title,
                "position": s.position,
                "loaded": s.event.is_loaded()
            })
        })
        .collect();

    let total_count = sections_meta.len();

    Ok(Json(json!({
        "sections_meta": sections_meta,
        "total_count": total_count
    })))
}

// ============================================================================
// Document Import API Endpoints
// ============================================================================

/// GET /api/v1/documents — list files in the documents folder
pub async fn list_documents_handler(
    State(engine): State<AppState>,
) -> Result<Json<Value>, EngineError> {
    let docs_dir = engine.documents_path();

    let mut files = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&docs_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("")
                .to_string();
            let ext = path
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("")
                .to_lowercase();
            let supported = [
                "pdf", "docx", "epub", "html", "htm", "txt", "md", "org", "adoc", "asciidoc", "rst",
            ];
            if !supported.contains(&ext.as_str()) {
                continue;
            }
            let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
            let modified = entry
                .metadata()
                .ok()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
                .unwrap_or(0u64);
            files.push(json!({
                "name": name,
                "format": ext,
                "size": size,
                "modified": modified,
            }));
        }
    }

    files.sort_by(|a, b| {
        b.get("modified")
            .and_then(|v| v.as_u64())
            .cmp(&a.get("modified").and_then(|v| v.as_u64()))
    });

    Ok(Json(json!({
        "path": docs_dir.to_string_lossy(),
        "files": files,
        "count": files.len(),
    })))
}

/// POST /api/v1/documents/parse — parse a file from the documents folder
#[derive(Debug, Deserialize)]
pub struct ParseDocRequest {
    pub filename: String,
}

pub async fn parse_document_handler(
    State(engine): State<AppState>,
    Json(req): Json<ParseDocRequest>,
) -> Result<Json<Value>, EngineError> {
    let file_path = engine.documents_path().join(&req.filename);
    if !file_path.exists() {
        return Err(EngineError::InvalidFilter(format!(
            "File not found: {}",
            req.filename
        )));
    }

    let file_bytes = std::fs::read(&file_path)
        .map_err(|e| EngineError::Database(format!("Failed to read file: {e}")))?;

    // Parse in-process (no sidecar)
    let parsed = crate::document::parse_document(&req.filename, &file_bytes)?;
    Ok(Json(serde_json::to_value(parsed)?))
}

/// POST /api/v1/import — upload file, save to docs folder, parse
pub async fn import_document_handler(
    State(engine): State<AppState>,
    mut multipart: axum::extract::Multipart,
) -> Result<Json<Value>, EngineError> {
    let docs_dir = engine.documents_path();
    std::fs::create_dir_all(&docs_dir)
        .map_err(|e| EngineError::Database(format!("Failed to create docs dir: {e}")))?;

    // Read the uploaded file
    let mut filename = String::new();
    let mut file_bytes = Vec::new();

    while let Some(field) = multipart
        .next_field()
        .await
        .map_err(|e| EngineError::Database(format!("Multipart error: {e}")))?
    {
        if field.name() == Some("file") {
            filename = field.file_name().unwrap_or("upload").to_string();
            file_bytes = field
                .bytes()
                .await
                .map_err(|e| EngineError::Database(format!("Read error: {e}")))?
                .to_vec();
        }
    }

    if file_bytes.is_empty() {
        return Err(EngineError::InvalidFilter("No file uploaded".into()));
    }

    // Save to docs folder
    let dest = docs_dir.join(&filename);
    std::fs::write(&dest, &file_bytes)
        .map_err(|e| EngineError::Database(format!("Failed to save file: {e}")))?;

    // Parse in-process (no sidecar)
    let parsed = crate::document::parse_document(&filename, &file_bytes)?;
    let resp = serde_json::to_value(parsed)?;

    // Trigger background doc embedding sync
    if engine.embedding_index().is_some() {
        let eng = engine.clone();
        tokio::spawn(async move {
            if let Err(e) = eng.sync_doc_embeddings().await {
                debug!("Background doc embedding sync after import: {}", e);
            }
        });
    }

    Ok(Json(resp))
}

/// The basename of an uploaded / named document (no directory parts — the
/// upload is saved under it, and a stored file is read from it), refused
/// when empty or a dot entry.
fn document_basename(filename: &str) -> Result<String, EngineError> {
    let base = filename
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("")
        .trim()
        .to_string();
    if base.is_empty() || base == "." || base == ".." {
        return Err(EngineError::InvalidFilter("No file name given".into()));
    }
    Ok(base)
}

fn document_ext(name: &str) -> String {
    std::path::Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
}

/// Validate an `/import/publication` file: its basename and the split depth
/// (EPUB only). Any extension `document::SUPPORTED_EXTENSIONS` lists is
/// accepted (case-insensitive); anything else is a 400.
fn validate_publication_upload(
    filename: &str,
    split: Option<&str>,
) -> Result<(String, crate::epub_import::SplitDepth), EngineError> {
    let base = document_basename(filename)?;
    if !crate::document::SUPPORTED_EXTENSIONS.contains(&document_ext(&base).as_str()) {
        return Err(EngineError::InvalidFilter(format!(
            "Can't open {base} as a publication (supported: {})",
            crate::document::SUPPORTED_EXTENSIONS.join(", ")
        )));
    }
    let split = split
        .map(crate::epub_import::SplitDepth::parse)
        .unwrap_or_default();
    Ok((base, split))
}

/// POST /api/v1/import/publication — a document converted into a 30040/30041
/// publication for the composer. Multipart: `file` (an upload, saved to the
/// documents folder) or `filename` (one already in the folder), plus `split`
/// = `auto` | `parts` | `chapters` for an EPUB. An EPUB becomes AsciiDoc split
/// at its table of contents; every other format keeps its text, one section
/// per extracted page / heading (`document::to_publication`). No event is
/// stored, nothing is signed.
pub async fn import_publication_handler(
    State(engine): State<AppState>,
    mut multipart: axum::extract::Multipart,
) -> Result<Json<crate::epub_import::ImportedPublication>, EngineError> {
    let mut filename = String::new();
    let mut file_bytes = Vec::new();
    let mut stored: Option<String> = None;
    let mut split: Option<String> = None;

    while let Some(field) = multipart
        .next_field()
        .await
        .map_err(|e| EngineError::Database(format!("Multipart error: {e}")))?
    {
        let read_text = |r: std::result::Result<String, axum::extract::multipart::MultipartError>| {
            r.map_err(|e| EngineError::Database(format!("Read error: {e}")))
        };
        match field.name() {
            Some("file") => {
                filename = field.file_name().unwrap_or("upload").to_string();
                file_bytes = field
                    .bytes()
                    .await
                    .map_err(|e| EngineError::Database(format!("Read error: {e}")))?
                    .to_vec();
            }
            Some("filename") => stored = Some(read_text(field.text().await)?),
            Some("split") => split = Some(read_text(field.text().await)?),
            _ => {}
        }
    }

    let docs_dir = engine.documents_path().to_path_buf();
    let uploaded = !file_bytes.is_empty();
    let (filename, split) = if uploaded {
        let (name, split) = validate_publication_upload(&filename, split.as_deref())?;
        std::fs::create_dir_all(&docs_dir)
            .map_err(|e| EngineError::Database(format!("Failed to create docs dir: {e}")))?;
        std::fs::write(docs_dir.join(&name), &file_bytes)
            .map_err(|e| EngineError::Database(format!("Failed to save file: {e}")))?;
        (name, split)
    } else if let Some(stored) = stored {
        let (name, split) = validate_publication_upload(&stored, split.as_deref())?;
        file_bytes = std::fs::read(docs_dir.join(&name))
            .map_err(|_| EngineError::NotFound(format!("No document named {name}")))?;
        (name, split)
    } else {
        return Err(EngineError::InvalidFilter("No file uploaded".into()));
    };

    let is_epub = document_ext(&filename) == "epub";
    let opts = crate::epub_import::ImportOptions { split };
    let name = filename.clone();
    let result = tokio::task::spawn_blocking(move || {
        if is_epub {
            crate::epub_import::import_epub(&file_bytes, &opts)
        } else {
            crate::document::parse_document(&name, &file_bytes)
                .map(|doc| crate::document::to_publication(&doc))
        }
    })
    .await
    .map_err(|e| {
        if e.is_panic() {
            EngineError::Other(format!("Import failed (converter panicked): {filename}"))
        } else {
            EngineError::Other(format!("Import was cancelled: {e}"))
        }
    })??;

    // A new file joins the semantic index of documents.
    if uploaded && engine.embedding_index().is_some() {
        let eng = engine.clone();
        tokio::spawn(async move {
            if let Err(e) = eng.sync_doc_embeddings().await {
                debug!("Background doc embedding sync after import: {}", e);
            }
        });
    }

    Ok(Json(result))
}

/// DELETE /api/v1/documents/:name — remove a file from the documents folder
/// and drop its pages from the semantic index. Anything already opened in the
/// composer (or signed from it) is untouched.
pub async fn delete_document_handler(
    State(engine): State<AppState>,
    Path(name): Path<String>,
) -> Result<Json<Value>, EngineError> {
    let name = document_basename(&name)?;
    let removed_vectors = engine.delete_document(&name).await?;
    Ok(Json(json!({ "deleted": name, "removed_vectors": removed_vectors })))
}

#[cfg(test)]
mod import_publication_tests {
    use super::validate_publication_upload;
    use crate::epub_import::SplitDepth;

    #[test]
    fn accepts_epub_any_case_and_parses_split() {
        let (name, split) = validate_publication_upload("Book.EPUB", Some("chapters")).unwrap();
        assert_eq!(name, "Book.EPUB");
        assert_eq!(split, SplitDepth::Chapters);
        let (_, split) = validate_publication_upload("b.epub", Some("parts")).unwrap();
        assert_eq!(split, SplitDepth::Parts);
        let (_, split) = validate_publication_upload("b.epub", None).unwrap();
        assert_eq!(split, SplitDepth::Auto);
        let (_, split) = validate_publication_upload("b.epub", Some("bogus")).unwrap();
        assert_eq!(split, SplitDepth::Auto);
    }

    #[test]
    fn accepts_every_parseable_format() {
        for name in ["paper.PDF", "notes.md", "a.docx", "b.org", "c.adoc", "d.txt"] {
            assert!(validate_publication_upload(name, None).is_ok(), "{name}");
        }
    }

    #[test]
    fn refuses_other_extensions() {
        for name in ["book", "book.epub.zip", "epub", "", "x.exe"] {
            assert!(
                validate_publication_upload(name, None).is_err(),
                "{name} should be refused"
            );
        }
    }

    #[test]
    fn strips_directory_parts() {
        let (name, _) = validate_publication_upload("../../etc/x.epub", None).unwrap();
        assert_eq!(name, "x.epub");
        let (name, _) = validate_publication_upload("C:\\books\\y.epub", None).unwrap();
        assert_eq!(name, "y.epub");
        assert!(validate_publication_upload("dir/..", None).is_err());
    }
}

// ============================================================================
// Profile API Endpoint
// ============================================================================

fn profile_from_event(pubkey: &str, event: &Value) -> Value {
    let content = event
        .get("content")
        .and_then(|v| v.as_str())
        .unwrap_or("{}");
    // Single source of truth for kind-0 parsing (the inline twin was deleted).
    // A non-JSON content yields all-None — same as the former `unwrap_or({})`.
    let meta = crate::user_data::Metadata::from_event_content(content, 0).unwrap_or_default();
    json!({
        "pubkey": pubkey,
        "name": meta.name,
        "display_name": meta.display_name,
        "picture": meta.picture,
        "about": meta.about,
        "nip05": meta.nip05,
        "found": true
    })
}

/// Query kind 0 profile by pubkey (no d-tag — kind 0 is regular replaceable, not parameterized)
fn query_profile(ndb: &nostrdb::Ndb, pubkey: &str) -> Option<Value> {
    let pubkey_bytes = crate::query::parse_hex_pubkey(pubkey).ok()?;
    let _guard = crate::query::ndb_query_lock();
    let txn = nostrdb::Transaction::new(ndb).ok()?;
    let filter = nostrdb::FilterBuilder::new()
        .kinds([0])
        .authors([pubkey_bytes].iter())
        .limit(1)
        .build();
    let results = ndb.query(&txn, &[filter], 1).ok()?;
    let qr = results.first()?;
    let note = ndb.get_note_by_key(&txn, qr.note_key).ok()?;
    crate::query::note_to_json_pub(&note, &txn).ok()
}

/// GET /api/v1/profile/:pubkey — get kind 0 profile (local only, instant)
pub async fn profile_handler(
    State(engine): State<AppState>,
    Path(pubkey): Path<String>,
) -> Result<impl IntoResponse, EngineError> {
    if pubkey.len() != 64 || hex::decode(&pubkey).is_err() {
        return Err(EngineError::InvalidHex(
            "Pubkey must be a 64-character hex string".to_string(),
        ));
    }

    if let Some(event) = query_profile(engine.ndb(), &pubkey) {
        return Ok(Json(profile_from_event(&pubkey, &event)));
    }

    // Local-only for individual lookups (fast, non-blocking).
    // Use POST /api/v1/profiles/fetch for relay fetching.
    Ok(Json(json!({ "pubkey": pubkey, "found": false })))
}

/// POST /api/v1/profiles/fetch — batch-fetch profiles from relays.
///
/// By default only pubkeys not already in nostrdb are queried. Set
/// `force` to refetch every listed pubkey unconditionally — used by the
/// reader's "Refresh discussions" button and the inline profile-refresh
/// control to pick up renamed / newly-seen authors. A `force` fetch is
/// an explicit user action, so it also bypasses offline mode: the user
/// pressing refresh is the okay to reach relays.
#[derive(Debug, Deserialize)]
pub struct FetchProfilesRequest {
    pub pubkeys: Vec<String>,
    #[serde(default)]
    pub force: bool,
}

pub async fn fetch_profiles_handler(
    State(engine): State<AppState>,
    Json(req): Json<FetchProfilesRequest>,
) -> Result<Json<Value>, EngineError> {
    // When force is set, query every listed pubkey unconditionally so a
    // newer kind 0 supersedes the cached one. Otherwise only pubkeys
    // missing from nostrdb are queried — the default avoids hammering
    // relays on every reader-buffer open.
    let targets: Vec<&str> = req
        .pubkeys
        .iter()
        .filter(|pk| pk.len() == 64 && (req.force || query_profile(engine.ndb(), pk).is_none()))
        .map(|pk| pk.as_str())
        .collect();

    if targets.is_empty() {
        return Ok(Json(json!({ "fetched": 0, "total": req.pubkeys.len() })));
    }

    // Profile lookups go to the read relays plus the search relays
    // serving kind 0 (the former indexers). fetch_with_composition
    // opens the SSE op (carrying the RequestSummary so the toast
    // renders the structured query), streams per-relay RelayStatus
    // events, and emits Completed at the end.
    let filter = json!({"kinds": [0], "authors": targets, "limit": targets.len()});
    let composition = engine.compose_for_filters(std::slice::from_ref(&filter));
    let label = format!(
        "Fetch {} profile{}",
        targets.len(),
        if targets.len() == 1 { "" } else { "s" }
    );

    // The background prefetch (every feed / reader load fires one) must
    // not hold its HTTP request open while relays answer: a browser has
    // only a handful of connections per origin, and a few slow relays
    // would queue every *local* read behind them. So it detaches — the
    // response returns at once and the profiles reach the UI through
    // the `ingested` event on the fetch-events stream. Only an explicit
    // refresh (`force`) waits, because its caller shows the result.
    if !req.force {
        let started = targets.len();
        let engine = Arc::clone(&engine);
        tokio::spawn(async move {
            engine
                .fetch_with_composition(
                    &composition,
                    &[filter],
                    label,
                    crate::network::FetchPattern::Profile,
                    false,
                )
                .await;
        });
        return Ok(Json(json!({
            "fetched": 0,
            "started": started,
            "detached": true,
            "total": req.pubkeys.len()
        })));
    }

    let events = engine
        .fetch_with_composition(
            &composition,
            &[filter],
            label,
            crate::network::FetchPattern::Profile,
            req.force,
        )
        .await;

    let fetched = events.len();

    // Brief wait for nostrdb to process ingested events
    if fetched > 0 {
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }

    Ok(Json(json!({
        "fetched": fetched,
        "total": req.pubkeys.len()
    })))
}

/// POST /api/v1/pull-user-data — fetch the user's relay-list events
/// (kind 10002 NIP-65, 10007 search, 10086 indexer, 10088 broadcast,
/// 30002 NIP-51 named sets) through the indexer composition.
///
/// Phase 4.1 wiring: instead of the previous "hit `initial_relays`
/// directly" path, this routes through `engine.fetch_with_composition`
/// so the read → indexer.default → indexer.fallback chain handles the
/// "kind 10002 isn't cached locally but lives on purplepag.es" case
/// automatically. Emits an SSE op with the structured RequestSummary
/// so the activity toast shows the formal-language query and
/// per-relay status; per-phase fallback shows up as ordered toasts.
#[derive(Debug, Deserialize)]
pub struct PullUserDataRequest {
    /// Hex pubkey of the user whose relay-list events to fetch.
    /// (Typically the logged-in identity, but any author is allowed —
    /// "pull alice's named sets" is a planned secondary use case.)
    pub pubkey: String,
    /// Whether this is user-initiated (default true). Confirm-mode
    /// gates the operation behind the modal when true.
    #[serde(default = "default_pull_confirm")]
    pub mode_confirm: bool,
}

fn default_pull_confirm() -> bool {
    true
}

pub async fn pull_user_data_handler(
    State(engine): State<AppState>,
    Json(req): Json<PullUserDataRequest>,
) -> Result<Json<Value>, EngineError> {
    if req.pubkey.len() != 64 || hex::decode(&req.pubkey).is_err() {
        return Err(EngineError::InvalidHex(
            "Pubkey must be a 64-character hex string".to_string(),
        ));
    }

    // Kinds we pull as relay-list payloads. The 100xx are Amethyst-
    // defined PrivateTagArrayEvents; 30002 is NIP-51 named sets. The
    // web parses each kind appropriately after the fetch lands in
    // local nostrdb.
    let kinds = [10002u64, 10007, 10086, 10088, 30002];

    // One filter for the 100xx replaceable kinds (1 event per
    // {author, kind}) and one for kind 30002 addressable (many per
    // author). We send them as a single REQ subscription with two
    // filters so relays can stream both in one round trip.
    let filter_replaceable = json!({
        "kinds": [10002, 10007, 10086, 10088],
        "authors": [&req.pubkey],
        "limit": 4,
    });
    let filter_addressable = json!({
        "kinds": [30002],
        "authors": [&req.pubkey],
        "limit": 64,
    });

    let filters = [filter_replaceable, filter_addressable];
    let composition = engine.compose_for_filters(&filters);
    let events = engine
        .fetch_with_composition(
            &composition,
            &filters,
            format!("Pull relay lists for @{}", short_id(&req.pubkey)),
            crate::network::FetchPattern::Profile,
            req.mode_confirm,
        )
        .await;

    let fetched = events.len();

    // Brief wait for nostrdb to ingest before the web reads back.
    if fetched > 0 {
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }

    Ok(Json(json!({
        "fetched": fetched,
        "kinds": kinds,
        "author": req.pubkey,
    })))
}

// ============================================================================
// Relay Config API Endpoints
// ============================================================================

/// Request to fetch from one or more relays in a single operation.
#[derive(Debug, Deserialize)]
pub struct FetchRelayRequest {
    /// Single relay (legacy single-target form). Prefer `relays`.
    #[serde(default)]
    pub relay: String,
    /// Relay set — fetched together under one confirm operation.
    #[serde(default)]
    pub relays: Vec<String>,
    #[serde(default)]
    pub kinds: Vec<u64>,
    /// Pubkeys to fetch from (hex). Empty = no author filter.
    #[serde(default)]
    pub authors: Vec<String>,
    #[serde(default = "default_fetch_limit")]
    pub limit: usize,
    /// Set true for explicit user-initiated fetches. In Confirm mode the
    /// engine gates the operation behind the confirm modal; background
    /// pollers must NOT set this.
    #[serde(default)]
    pub mode_confirm: bool,
    /// NIP-50 search string. When present, the REQ filter sent to the
    /// relay includes `"search": "<value>"` so NIP-50-supporting relays
    /// do free-text matching (typically against `content` for kind 1,
    /// and against profile name/display_name/nip05 for kind 0). Relays
    /// that don't support NIP-50 ignore the field per the spec.
    pub search: Option<String>,
    /// NIP-01 `until` bound — backfill cursor. Callers paging older
    /// events pass the oldest timestamp they already hold (exclusive:
    /// send `oldest - 1`).
    pub until: Option<u64>,
}

fn default_fetch_limit() -> usize {
    200
}

/// POST /api/v1/fetch — fetch events from one or more relays
pub async fn fetch_relay_handler(
    State(engine): State<AppState>,
    Json(req): Json<FetchRelayRequest>,
) -> Result<Json<Value>, EngineError> {
    // Relay set: `relays` wins; fall back to the legacy single `relay`.
    let mut targets: Vec<String> = if !req.relays.is_empty() {
        req.relays.clone()
    } else if !req.relay.is_empty() {
        vec![req.relay.clone()]
    } else {
        Vec::new()
    };

    // A search-typed fetch (NIP-50 `search` filter) also goes to the
    // search relays serving its kinds. Non-search fetches are untouched:
    // the caller named its relays.
    if req.search.as_deref().is_some_and(|s| !s.is_empty()) {
        let kinds = (!req.kinds.is_empty()).then_some(req.kinds.as_slice());
        targets = crate::engine::union_relays(targets, &engine.search_relays_for_kinds(kinds));
    }
    if targets.is_empty() {
        return Err(EngineError::InvalidFilter("no relay specified".into()));
    }

    debug!(
        "Fetch from {} relay(s) kinds={:?} authors={} limit={} mode_confirm={}",
        targets.len(),
        req.kinds,
        req.authors.len(),
        req.limit,
        req.mode_confirm
    );

    let mut filter = json!({"limit": req.limit});
    if !req.kinds.is_empty() {
        filter["kinds"] = json!(req.kinds);
    }
    if !req.authors.is_empty() {
        filter["authors"] = json!(req.authors);
    }
    if let Some(s) = req.search.as_deref() {
        if !s.is_empty() {
            filter["search"] = json!(s);
        }
    }
    if let Some(until) = req.until {
        filter["until"] = json!(until);
    }

    // One confirm operation covers the whole relay set — gate once.
    let op = if req.mode_confirm {
        let mut steps = Vec::new();
        if !req.kinds.is_empty() {
            steps.push(format!("kinds {:?}", req.kinds));
        }
        if !req.authors.is_empty() {
            steps.push(format!("{} author(s)", req.authors.len()));
        }
        if let Some(s) = req.search.as_deref().filter(|s| !s.is_empty()) {
            steps.push(format!("NIP-50 search: {s}"));
        }
        if let Some(until) = req.until {
            steps.push(format!("older than {until}"));
        }
        steps.push(format!("limit {}", req.limit));
        match engine
            .begin_fetch_operation(
                crate::network::FetchPattern::Custom,
                format!("Fetch from {} relay(s)", targets.len()),
                steps,
                targets.clone(),
            )
            .await
        {
            Ok(o) => Some(o),
            Err(_) => {
                return Ok(Json(json!({
                    "fetched": 0,
                    "relays": targets,
                    "kinds": req.kinds
                })));
            }
        }
    } else {
        None
    };

    let fetch_relays: Vec<String> = match &op {
        Some(o) => o.relays().to_vec(),
        None => targets,
    };

    let mut count = 0usize;
    for relay_url in &fetch_relays {
        match engine
            .tracked_fetch_with_options(
                relay_url,
                std::slice::from_ref(&filter),
                FetchTrigger::UserAction,
                req.mode_confirm,
            )
            .await
        {
            Ok(events) => count += events.len(),
            Err(e) => debug!("Fetch from {} failed: {}", relay_url, e),
        }
    }
    debug!(
        "Fetched {} events from {} relay(s)",
        count,
        fetch_relays.len()
    );
    if let Some(op) = op {
        op.complete(count);
    }

    // Trigger background embedding sync for newly fetched events
    if count > 0 && engine.auto_embed() && engine.embedding_index().is_some() {
        let eng = engine.clone();
        tokio::spawn(async move {
            if let Err(e) = eng.sync_embeddings().await {
                debug!("Background embedding sync after fetch: {}", e);
            }
        });
    }

    Ok(Json(json!({
        "fetched": count,
        "relays": fetch_relays,
        "kinds": req.kinds
    })))
}

/// POST /api/v1/fetch/authors — fetch from all fetch relays for configured authors
pub async fn fetch_authors_handler(
    State(engine): State<AppState>,
) -> Result<Json<Value>, EngineError> {
    let rc = engine.relay_config();
    let authors = rc.authors_hex();

    if authors.is_empty() {
        return Ok(Json(json!({
            "message": "No authors configured in [relay] authors list",
            "fetched": 0
        })));
    }

    let kinds = &rc.fetch.kinds;

    let mut filter = json!({ "limit": 200, "authors": authors });
    if !kinds.is_empty() {
        filter["kinds"] = json!(kinds);
    }

    // Route through fetch_with_composition — one op fanned out across
    // all fetch relays — so Confirm mode emits a single approvable
    // intent instead of silently returning `fetched: 0` (the dead-button
    // bug: plain tracked_fetch short-circuits to Ok(vec![]) with no
    // intent when not in Auto mode). This endpoint is only hit by an
    // explicit user action, so mode_confirm = true.
    let composition = crate::network::CompositionShape {
        phases: vec![crate::network::PhaseStage {
            label: "primary".into(),
            members: vec![(crate::network::Phase::Read, rc.fetch.urls.clone())],
            start_delay_ms: 0,
        }],
    };
    let events = engine
        .fetch_with_composition(
            &composition,
            &[filter],
            format!("Fetch {} configured author(s)", authors.len()),
            crate::network::FetchPattern::Custom,
            true,
        )
        .await;
    let total_fetched = events.len();

    // Trigger background embedding sync for newly fetched events
    if total_fetched > 0 && engine.auto_embed() && engine.embedding_index().is_some() {
        let eng = engine.clone();
        tokio::spawn(async move {
            if let Err(e) = eng.sync_embeddings().await {
                debug!("Background embedding sync after author fetch: {}", e);
            }
        });
    }

    Ok(Json(json!({
        "fetched": total_fetched,
        "authors": authors.len(),
        "relays": rc.fetch.urls.len()
    })))
}

/// POST /api/v1/fetch/sections — bulk-fetch missing 30041 sections for all known 30040 indexes
pub async fn fetch_sections_handler(
    State(engine): State<AppState>,
) -> Result<Json<Value>, EngineError> {
    let (total_referenced, missing, fetched) = engine.fetch_missing_sections().await?;

    // Trigger background embedding sync for newly fetched sections
    if fetched > 0 && engine.auto_embed() && engine.embedding_index().is_some() {
        let eng = engine.clone();
        tokio::spawn(async move {
            if let Err(e) = eng.sync_embeddings().await {
                debug!("Background embedding sync after section fetch: {}", e);
            }
        });
    }

    Ok(Json(json!({
        "total_referenced": total_referenced,
        "missing": missing,
        "fetched": fetched
    })))
}

// ============================================================================
// Network Mode & Activity API
// ============================================================================

/// GET /api/v1/network/status — current mode, active fetches, recent activity
pub async fn network_status_handler(State(engine): State<AppState>) -> Json<Value> {
    let status = engine.network().status();
    Json(serde_json::to_value(status).unwrap_or_default())
}

/// POST /api/v1/network/fetch-kill body — kill one in-flight fetch by id, or
/// every in-flight fetch when `id` is omitted.
#[derive(Debug, Default, Deserialize)]
pub struct FetchKillRequest {
    #[serde(default)]
    pub id: Option<u64>,
}

#[derive(Debug, Deserialize)]
pub struct PublishCancelRequest {
    pub operation_id: String,
}

/// POST /api/v1/network/publish-cancel {operation_id} — stop an in-flight
/// publish / broadcast. Sends still queued are dropped; events a relay
/// already accepted stay on it.
pub async fn network_publish_cancel_handler(
    State(engine): State<AppState>,
    Json(req): Json<PublishCancelRequest>,
) -> Json<Value> {
    Json(json!({ "cancelled": engine.network().cancel_publish(&req.operation_id) }))
}

/// POST /api/v1/network/fetch-kill
///
/// Cancel in-flight relay fetches. The cancellation token is selected against
/// the relay work inside `tracked_fetch_with_options`, so a killed fetch drops
/// its socket work immediately and logs a `killed` FetchRecord; the owning
/// request continues with whatever it already has (local results).
pub async fn network_fetch_kill_handler(
    State(engine): State<AppState>,
    Json(req): Json<FetchKillRequest>,
) -> Json<Value> {
    let killed = match req.id {
        Some(id) => engine.network().kill_fetch(id) as usize,
        None => engine.network().kill_all_fetches(),
    };
    Json(json!({ "killed": killed }))
}

/// POST /api/v1/network/mode — toggle online/offline
#[derive(Debug, Deserialize)]
pub struct SetNetworkModeRequest {
    pub mode: String,
}

pub async fn set_network_mode_handler(
    State(engine): State<AppState>,
    Json(req): Json<SetNetworkModeRequest>,
) -> Result<Json<Value>, EngineError> {
    let mode: NetworkMode = req
        .mode
        .parse()
        .map_err(|e: String| EngineError::InvalidFilter(e))?;

    engine.set_network_mode(mode);

    // Persist to config.toml in a blocking task to avoid stalling the runtime
    if let Some(config_path) = engine.config_path() {
        let config_path = config_path.to_path_buf();
        let mode_str = mode.to_string();
        tokio::task::spawn_blocking(move || {
            if let Ok(content) = std::fs::read_to_string(&config_path) {
                if let Ok(mut doc) = content.parse::<toml::Table>() {
                    let network = doc
                        .entry("network")
                        .or_insert_with(|| toml::Value::Table(toml::Table::new()));
                    if let toml::Value::Table(table) = network {
                        table.insert("mode".into(), toml::Value::String(mode_str));
                        // Record that the user has explicitly chosen a mode so
                        // the first-run modal never re-appears on this machine.
                        table.insert("mode_chosen".into(), toml::Value::Boolean(true));
                    }
                    if let Ok(serialized) = toml::to_string_pretty(&doc) {
                        let _ = std::fs::write(&config_path, serialized);
                    }
                }
            }
        });
    }

    // Return immediately with current mode — don't wait for status lock
    Ok(Json(json!({ "mode": mode })))
}

/// POST /api/v1/network/reset-mode-choice — re-arm the first-run modal
///
/// Clears the `mode_chosen` flag (engine state + config.toml) so the one-time
/// network-mode choice modal shows again on the next load. The mode value
/// itself is left untouched. Backs the Settings "reset first-run setup" button.
pub async fn reset_mode_choice_handler(
    State(engine): State<AppState>,
) -> Result<Json<Value>, EngineError> {
    engine.reset_mode_choice();

    // Persist the cleared flag in a blocking task to avoid stalling the runtime.
    if let Some(config_path) = engine.config_path() {
        let config_path = config_path.to_path_buf();
        tokio::task::spawn_blocking(move || {
            if let Ok(content) = std::fs::read_to_string(&config_path) {
                if let Ok(mut doc) = content.parse::<toml::Table>() {
                    let network = doc
                        .entry("network")
                        .or_insert_with(|| toml::Value::Table(toml::Table::new()));
                    if let toml::Value::Table(table) = network {
                        table.insert("mode_chosen".into(), toml::Value::Boolean(false));
                    }
                    if let Ok(serialized) = toml::to_string_pretty(&doc) {
                        let _ = std::fs::write(&config_path, serialized);
                    }
                }
            }
        });
    }

    Ok(Json(json!({ "mode_chosen": false })))
}

/// GET /api/v1/store/events — the local store's change stream (SSE): an
/// `ingested` handle per event that lands in nostrdb, a `request` handle per
/// annotation-request change. The reader re-reads a root when a handle
/// names it. Nothing here reaches a relay.
pub async fn store_events_handler(State(engine): State<AppState>) -> axum::response::Response {
    use axum::response::sse::{Event as SseHttpEvent, KeepAlive, Sse};
    use axum::response::IntoResponse;
    use futures::stream::StreamExt;
    use tokio::sync::broadcast::error::RecvError;

    let rx = engine.subscribe_store_events();
    let stream = futures::stream::unfold(rx, |mut rx| async move {
        loop {
            match rx.recv().await {
                Ok(ev) => {
                    let payload = serde_json::to_string(&ev).unwrap_or_default();
                    return Some((Ok::<SseHttpEvent, std::convert::Infallible>(SseHttpEvent::default().data(payload)), rx));
                }
                Err(RecvError::Lagged(_)) => continue,
                Err(RecvError::Closed) => return None,
            }
        }
    });
    let mut resp = Sse::new(stream.boxed())
        .keep_alive(KeepAlive::default())
        .into_response();
    resp.headers_mut().insert(
        axum::http::header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-cache, no-transform"),
    );
    resp
}

/// GET /api/v1/network/fetch-events
///
/// Long-lived SSE stream of fetch-operation events (`intent`,
/// `progress`, `completed`, `failed`). In Confirm mode an `intent`
/// with `needs_confirmation` must be answered via `/network/fetch-confirm`.
pub async fn fetch_events_handler(State(engine): State<AppState>) -> axum::response::Response {
    use axum::response::sse::{Event as SseHttpEvent, KeepAlive, Sse};
    use axum::response::IntoResponse;
    use futures::stream::StreamExt;
    use tokio::sync::broadcast::error::RecvError;

    let rx = engine.subscribe_fetch_events();
    let stream = futures::stream::unfold(rx, |mut rx| async move {
        loop {
            match rx.recv().await {
                Ok(ev) => {
                    let payload = serde_json::to_string(&ev).unwrap_or_default();
                    let sse_event = SseHttpEvent::default().data(payload);
                    return Some((Ok::<SseHttpEvent, std::convert::Infallible>(sse_event), rx));
                }
                // Subscriber fell behind — skip dropped events and keep going.
                Err(RecvError::Lagged(_)) => continue,
                // No more senders — end the stream.
                Err(RecvError::Closed) => return None,
            }
        }
    });

    let mut resp = Sse::new(stream.boxed())
        .keep_alive(KeepAlive::default())
        .into_response();
    // `no-transform` tells intermediaries (vite preview's compression
    // middleware, nginx, …) not to buffer/compress the stream — without
    // it the event-stream is held until the connection closes and the
    // browser's EventSource never sees an event.
    resp.headers_mut().insert(
        axum::http::header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-cache, no-transform"),
    );
    resp
}

#[derive(Debug, Serialize)]
pub struct FetchConfirmResponse {
    pub resolved: bool,
}

/// POST /api/v1/network/session/reset — forget this session's relay
/// overrides (the confirm-modal choices that stick until restart).
pub async fn reset_session_relays_handler(State(engine): State<AppState>) -> Json<Value> {
    let had = engine.network().reset_session_relays();
    Json(json!({ "reset": had, "session": engine.network().session_relays() }))
}

/// POST /api/v1/network/fetch-confirm
///
/// The UI's reply to a confirm intent — body is a `ConfirmDecision`
/// (`operation_id`, `approved`, optional `relays` override).
pub async fn fetch_confirm_handler(
    State(engine): State<AppState>,
    Json(decision): Json<crate::network::ConfirmDecision>,
) -> Json<FetchConfirmResponse> {
    let resolved = engine.resolve_fetch_confirm(decision).await;
    Json(FetchConfirmResponse { resolved })
}

// ============================================================================
// Relay Config API Endpoints
// ============================================================================

/// Request to add relay/author to config
#[derive(Debug, Deserialize)]
pub struct ConfigUpdateRequest {
    /// Add a relay URL to a set ("general", "publish", "fetch")
    pub add_relay: Option<AddRelay>,
    /// Remove a relay URL from a set ("general", "publish", "fetch")
    pub remove_relay: Option<AddRelay>,
    /// Add an author (npub or hex)
    pub add_author: Option<String>,
    /// Remove an author
    pub remove_author: Option<String>,
    /// Create an empty named set (NIP-51 kind 30002 candidate).
    pub create_named_set: Option<CreateNamedSet>,
    /// Delete a named set by d_tag.
    pub delete_named_set: Option<String>,
    /// Rename a named set's title.
    pub rename_named_set: Option<RenameNamedSet>,
    /// Add a relay URL to a named set.
    pub add_to_named_set: Option<NamedSetMember>,
    /// Remove a relay URL from a named set.
    pub remove_from_named_set: Option<NamedSetMember>,
    /// Replace a relay's search kinds (empty list clears them).
    /// See `docs/zettel/idea-relay-kind-routing.org`.
    pub set_relay_kinds: Option<SetRelayKinds>,
    /// Park (`active: false`) or unpark (`active: true`) a relay across
    /// all working sets, keeping its URL/roles/claims on file. The
    /// persistent counterpart of unchecking a relay in a confirm modal.
    pub set_relay_active: Option<SetRelayActive>,
    /// `true` → reset ALL relay working sets to the first-boot default
    /// configuration (re-seed from `initial_relays`, broadcast cleared,
    /// search relays + search kinds back to built-ins). Named sets are preserved.
    /// Local-only — never touches published relay-list events.
    pub reset_relays: Option<bool>,
}

/// Replace one relay's search kinds wholesale — the UI edits a
/// list, so a full replacement avoids add/remove round trips and makes
/// "clear all claims" expressible as an empty list.
#[derive(Debug, Deserialize)]
pub struct SetRelayKinds {
    pub url: String,
    pub kinds: Vec<u64>,
}

#[derive(Debug, Deserialize)]
pub struct SetRelayActive {
    pub url: String,
    pub active: bool,
}

#[derive(Debug, Deserialize)]
pub struct CreateNamedSet {
    pub d_tag: String,
    pub title: String,
}

#[derive(Debug, Deserialize)]
pub struct RenameNamedSet {
    pub d_tag: String,
    pub title: String,
}

#[derive(Debug, Deserialize)]
pub struct NamedSetMember {
    pub d_tag: String,
    pub url: String,
}

#[derive(Debug, Deserialize)]
pub struct AddRelay {
    pub set: String,
    pub url: String,
}

/// POST /api/v1/config/update — apply UI-driven config edits.
///
/// Relay add/remove writes through to `<data_dir>/relays.json` (the
/// live working sets — never to `config.toml`, which carries only the
/// bootstrap `initial_relays` seed). Author add/remove still mutates
/// `config.toml` because the author list hasn't been migrated to a
/// state file yet.
///
/// Relay changes still require a restart to take effect for the running
/// engine instance — the in-memory copy is loaded once at startup.
pub async fn config_update_handler(
    State(engine): State<AppState>,
    Json(req): Json<ConfigUpdateRequest>,
) -> Result<Json<Value>, EngineError> {
    let mut changed = false;

    // Relay edits route through Engine::add_relay / remove_relay, which
    // mutate the live in-memory RelayConfig AND write through to
    // <data_dir>/relays.json — so edits take effect immediately for the
    // running engine instance, no restart needed.
    if let Some(add) = &req.add_relay {
        if engine.add_relay(&add.set, &add.url) {
            changed = true;
        }
    }
    if let Some(rm) = &req.remove_relay {
        if engine.remove_relay(&rm.set, &rm.url) {
            changed = true;
        }
    }
    if let Some(create) = &req.create_named_set {
        if engine.create_named_set(&create.d_tag, &create.title) {
            changed = true;
        }
    }
    if let Some(d_tag) = &req.delete_named_set {
        if engine.delete_named_set(d_tag) {
            changed = true;
        }
    }
    if let Some(rename) = &req.rename_named_set {
        if engine.rename_named_set(&rename.d_tag, &rename.title) {
            changed = true;
        }
    }
    if let Some(m) = &req.add_to_named_set {
        if engine.add_to_named_set(&m.d_tag, &m.url) {
            changed = true;
        }
    }
    if let Some(m) = &req.remove_from_named_set {
        if engine.remove_from_named_set(&m.d_tag, &m.url) {
            changed = true;
        }
    }
    if let Some(sk) = &req.set_relay_kinds {
        if engine.set_relay_search_kinds(&sk.url, &sk.kinds) {
            changed = true;
        }
    }
    if let Some(sa) = &req.set_relay_active {
        if engine.set_relay_active(&sa.url, sa.active) {
            changed = true;
        }
    }
    if req.reset_relays.unwrap_or(false) {
        engine.reset_relays_to_defaults();
        changed = true;
    }

    // Author edits still flow to config.toml — they're a separate concern
    // and not part of this migration.
    if req.add_author.is_some() || req.remove_author.is_some() {
        let config_path = engine.config_path().ok_or_else(|| {
            EngineError::Config("No config file path set (use -c config.toml)".into())
        })?;

        let content = match std::fs::read_to_string(config_path) {
            Ok(c) => c,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(EngineError::Config(format!("Failed to read config: {e}"))),
        };
        let mut doc: toml::Table = toml::from_str(&content)
            .map_err(|e| EngineError::Config(format!("Failed to parse config: {e}")))?;

        if let Some(author) = &req.add_author {
            let relay = doc
                .entry("relay")
                .or_insert_with(|| toml::Value::Table(toml::Table::new()));
            if let toml::Value::Table(relay_table) = relay {
                let authors = relay_table
                    .entry("authors")
                    .or_insert_with(|| toml::Value::Array(Vec::new()));
                if let toml::Value::Array(arr) = authors {
                    let val = toml::Value::String(author.clone());
                    if !arr.contains(&val) {
                        arr.push(val);
                        changed = true;
                    }
                }
            }
        }

        if let Some(author) = &req.remove_author {
            if let Some(toml::Value::Table(relay_table)) = doc.get_mut("relay") {
                if let Some(toml::Value::Array(arr)) = relay_table.get_mut("authors") {
                    let before = arr.len();
                    arr.retain(|v| v.as_str() != Some(author));
                    if arr.len() != before {
                        changed = true;
                    }
                }
            }
        }

        if changed {
            let output = toml::to_string_pretty(&doc)
                .map_err(|e| EngineError::Config(format!("Failed to serialize config: {e}")))?;
            std::fs::write(config_path, &output)
                .map_err(|e| EngineError::Config(format!("Failed to write config: {e}")))?;
        }
    }

    Ok(Json(json!({
        "updated": changed,
        "message": if changed { "Relay config updated." } else { "No changes needed." }
    })))
}

/// POST /api/v1/config/snapshot — write the live engine relay sets into
/// config.toml's `[relay] initial_relays` as a portable bootstrap seed.
///
/// Snapshotting is **only** for portability (moving config between
/// machines, sharing a starter config, restoring after a wipe). At
/// runtime, `<data_dir>/relays.json` is the source of truth for the
/// engine's working sets; this just freezes a copy into TOML so a
/// fresh boot with no relays.json file can seed from it.
///
/// The captured value is the **union** of general / fetch / publish
/// URLs — `initial_relays` seeds all three sets identically on first
/// boot, so the read/write distinction lives in relays.json, not here.
#[derive(Debug, Deserialize, Default)]
pub struct ConfigSnapshotRequest {
    /// Include the live relay set as `[relay] initial_relays` (default true).
    #[serde(default = "default_include_relays")]
    pub include_relays: bool,
    /// Optional editor settings — when present, written to `[editor]`.
    #[serde(default)]
    pub editor: Option<crate::config::EditorConfig>,
    /// Optional compose settings — when present, written to `[compose]`.
    #[serde(default)]
    pub compose: Option<crate::config::ComposeConfig>,
    /// Optional network default — when present, written to `[network] mode`.
    #[serde(default)]
    pub network_mode: Option<String>,
    /// Optional identity source — when present, written to
    /// `[identity] source`. Values: `"engine"` / `"nip07"` / `"nip55"`.
    #[serde(default)]
    pub identity_source: Option<String>,
    /// Optional engine auto-lock timeout in minutes — when present,
    /// written to `[identity] lock_timeout_minutes`. `0` = never.
    #[serde(default)]
    pub identity_lock_timeout_minutes: Option<u64>,
}

fn default_include_relays() -> bool {
    true
}

pub async fn config_snapshot_handler(
    State(engine): State<AppState>,
    body: Option<Json<ConfigSnapshotRequest>>,
) -> Result<Json<Value>, EngineError> {
    let req = body.map(|Json(r)| r).unwrap_or_default();

    let config_path = engine
        .config_path()
        .ok_or_else(|| EngineError::Config("No config file path set (use -c config.toml)".into()))?
        .to_path_buf();

    // Tolerate a not-yet-created config (zero-config run): start from an empty
    // table and let the write below create the file.
    let content = match std::fs::read_to_string(&config_path) {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(EngineError::Config(format!("Failed to read config: {e}"))),
    };
    let mut doc: toml::Table = toml::from_str(&content)
        .map_err(|e| EngineError::Config(format!("Failed to parse config: {e}")))?;

    let mut wrote: Vec<&'static str> = Vec::new();
    let mut relay_count = 0usize;

    if req.include_relays {
        let rc = engine.relay_config();
        let mut seen = std::collections::HashSet::new();
        let mut urls: Vec<String> = Vec::new();
        for u in rc
            .fetch
            .urls
            .iter()
            .chain(&rc.publish.urls)
            .chain(&rc.general.urls)
        {
            if seen.insert(u.clone()) {
                urls.push(u.clone());
            }
        }
        relay_count = urls.len();
        let relay = doc
            .entry("relay")
            .or_insert_with(|| toml::Value::Table(toml::Table::new()));
        let toml::Value::Table(relay_table) = relay else {
            return Err(EngineError::Config(
                "[relay] in config.toml is not a table".into(),
            ));
        };
        let arr: Vec<toml::Value> = urls
            .iter()
            .map(|u| toml::Value::String(u.clone()))
            .collect();
        relay_table.insert("initial_relays".to_string(), toml::Value::Array(arr));
        wrote.push("initial_relays");
    }

    if let Some(editor) = &req.editor {
        let mut t = toml::Table::new();
        t.insert(
            "line_numbers".into(),
            toml::Value::Boolean(editor.line_numbers),
        );
        t.insert("vim_mode".into(), toml::Value::Boolean(editor.vim_mode));
        t.insert(
            "insert_mode".into(),
            toml::Value::String(editor.insert_mode.clone()),
        );
        doc.insert("editor".into(), toml::Value::Table(t));
        wrote.push("editor");
    }

    if let Some(compose) = &req.compose {
        let mut t = toml::Table::new();
        t.insert(
            "default_mode".into(),
            toml::Value::String(compose.default_mode.clone()),
        );
        t.insert(
            "sync_mode".into(),
            toml::Value::String(compose.sync_mode.clone()),
        );
        t.insert(
            "button_labels".into(),
            toml::Value::String(compose.button_labels.clone()),
        );
        doc.insert("compose".into(), toml::Value::Table(t));
        wrote.push("compose");
    }

    if let Some(mode) = &req.network_mode {
        let network = doc
            .entry("network")
            .or_insert_with(|| toml::Value::Table(toml::Table::new()));
        if let toml::Value::Table(t) = network {
            t.insert("mode".into(), toml::Value::String(mode.clone()));
            // Saving settings is an explicit choice — never re-prompt.
            t.insert("mode_chosen".into(), toml::Value::Boolean(true));
            wrote.push("network");
        }
    }

    if let Some(source) = &req.identity_source {
        let identity = doc
            .entry("identity")
            .or_insert_with(|| toml::Value::Table(toml::Table::new()));
        if let toml::Value::Table(t) = identity {
            t.insert("source".into(), toml::Value::String(source.clone()));
            wrote.push("identity.source");
        }
    }

    if let Some(minutes) = req.identity_lock_timeout_minutes {
        let identity = doc
            .entry("identity")
            .or_insert_with(|| toml::Value::Table(toml::Table::new()));
        if let toml::Value::Table(t) = identity {
            t.insert(
                "lock_timeout_minutes".into(),
                toml::Value::Integer(minutes as i64),
            );
            wrote.push("identity.lock_timeout_minutes");
        }
    }

    if wrote.is_empty() {
        return Ok(Json(json!({
            "updated": false,
            "message": "Nothing to snapshot — pass at least one of include_relays/editor/compose/network_mode."
        })));
    }

    let output = toml::to_string_pretty(&doc)
        .map_err(|e| EngineError::Config(format!("Failed to serialize config: {e}")))?;
    std::fs::write(&config_path, &output)
        .map_err(|e| EngineError::Config(format!("Failed to write config: {e}")))?;

    Ok(Json(json!({
        "updated": true,
        "wrote": wrote,
        "relay_count": relay_count,
        "path": config_path.display().to_string(),
        "message": format!("Saved settings ({}) to {}", wrote.join(", "), config_path.display()),
    })))
}

/// GET /api/v1/config/export — download the active config.toml as a portable
/// file. The encrypted engine key (`[identity] ncryptsec`) is **stripped**: the
/// user authenticates via a pasted ncryptsec or NIP-07, so the stored key is
/// not part of a portable/backup copy and must never leave the machine in one.
///
/// Source is the on-disk config the engine reads/writes; if nothing has been
/// saved yet, the serialized defaults are exported so the download is never
/// blank. (Live relay-set edits live in relays.json — snapshot first if you
/// want them folded into the exported `[relay] initial_relays` seed.)
pub async fn config_export_handler(
    State(engine): State<AppState>,
) -> Result<impl IntoResponse, EngineError> {
    let content = match engine.config_path() {
        Some(p) => match std::fs::read_to_string(p) {
            Ok(c) => c,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(EngineError::Config(format!("Failed to read config: {e}"))),
        },
        None => String::new(),
    };

    // Empty (nothing saved yet) → export defaults so the file is meaningful.
    let mut doc: toml::Table = if content.trim().is_empty() {
        let defaults = toml::to_string_pretty(&crate::config::Config::default())
            .map_err(|e| EngineError::Config(format!("Failed to serialize defaults: {e}")))?;
        toml::from_str(&defaults)
            .map_err(|e| EngineError::Config(format!("Failed to parse defaults: {e}")))?
    } else {
        toml::from_str(&content)
            .map_err(|e| EngineError::Config(format!("Failed to parse config: {e}")))?
    };

    // Redact the secret.
    if let Some(toml::Value::Table(identity)) = doc.get_mut("identity") {
        identity.remove("ncryptsec");
    }

    let output = toml::to_string_pretty(&doc)
        .map_err(|e| EngineError::Config(format!("Failed to serialize config: {e}")))?;

    let mut headers = axum::http::HeaderMap::new();
    headers.insert("content-type", "application/toml".parse().unwrap());
    headers.insert(
        "content-disposition",
        "attachment; filename=\"config.toml\"".parse().unwrap(),
    );
    Ok((headers, output))
}

/// Query string for `GET /api/v1/stats/inventory`.
#[derive(Debug, Deserialize)]
pub struct InventoryQuery {
    /// Force a rescan instead of serving the cached snapshot.
    #[serde(default)]
    pub refresh: bool,
    /// Tally which relays each note arrived from. On by default; pass
    /// `relays=false` to skip the per-note cursor on a large database.
    pub relays: Option<bool>,
    /// How many author rows to return (the tail is one-event pubkeys).
    pub top_authors: Option<usize>,
    pub top_relays: Option<usize>,
}

/// GET /api/v1/stats/inventory — aggregate picture of the local database.
///
/// Totals, the kind histogram (labelled), the top authors (kind-0
/// resolved), archive span, disk cost, and embedding coverage. Every
/// tally is derived engine-side; the web renders rows.
pub async fn inventory_handler(
    State(engine): State<AppState>,
    axum::extract::Query(query): axum::extract::Query<InventoryQuery>,
) -> Result<Json<Value>, EngineError> {
    let defaults = crate::stats::InventoryOptions::default();
    let opts = crate::stats::InventoryOptions {
        include_relays: query.relays.unwrap_or(defaults.include_relays),
        // Clamp: an unbounded `top_authors` would serialize every distinct
        // pubkey in the DB into one response.
        top_authors: query.top_authors.unwrap_or(defaults.top_authors).min(500),
        top_relays: query.top_relays.unwrap_or(defaults.top_relays).min(500),
    };

    let inventory = engine.inventory(opts, query.refresh).await?;
    debug!(
        "Inventory: {} events, {} kinds, {} authors ({}ms)",
        inventory.total_events,
        inventory.distinct_kinds,
        inventory.distinct_authors,
        inventory.scan_ms
    );
    Ok(Json(serde_json::to_value(inventory)?))
}

/// GET /api/v1/settings — return editor/compose/network defaults from the
/// current config.toml so the web can hydrate state at boot instead of
/// starting on hard-coded defaults that diverge from the user's last save.
pub async fn settings_handler(State(engine): State<AppState>) -> Result<Json<Value>, EngineError> {
    let config_path = engine.config_path();
    let cfg = match config_path {
        Some(p) => crate::config::Config::from_file(p).unwrap_or_default(),
        None => crate::config::Config::default(),
    };
    Ok(Json(json!({
        "editor": {
            "line_numbers": cfg.editor.line_numbers,
            "vim_mode": cfg.editor.vim_mode,
            "insert_mode": cfg.editor.insert_mode,
        },
        "compose": {
            "default_mode": cfg.compose.default_mode,
            "sync_mode": cfg.compose.sync_mode,
            "button_labels": cfg.compose.button_labels,
        },
        "network": {
            "mode": cfg.network.mode,
        },
        "identity": {
            "source": cfg.identity.source,
            "lock_timeout_minutes": cfg.identity.lock_timeout_minutes,
        },
    })))
}

/// GET /api/v1/relays — get relay configuration
pub async fn relay_config_handler(State(engine): State<AppState>) -> Json<Value> {
    let rc = engine.relay_config();
    Json(json!({
        "general": { "urls": rc.general.urls, "kinds": rc.general.kinds },
        "publish": { "urls": rc.publish.urls, "kinds": rc.publish.kinds },
        "fetch": { "urls": rc.fetch.urls, "kinds": rc.fetch.kinds },
        "broadcast": { "urls": rc.broadcast.urls, "kinds": rc.broadcast.kinds },
        "auth": { "urls": rc.auth.urls, "kinds": rc.auth.kinds },
        // Bulk-trusted relays: a >50-event send to only these skips the
        // "are you sure" (set name `bulk` in /config/update).
        "bulk": { "urls": rc.bulk },
        // Search relays — a per-relay flag like the sets above (set
        // name `search` in /config/update add_relay / remove_relay).
        "search": { "urls": rc.search },
        "named_sets": rc.named_sets,
        // Per-relay search kinds, keyed by normalized URL: the kinds a
        // search relay is asked for (absent = any kind). Edit through
        // /config/update with `set_relay_kinds`.
        "search_kinds": rc.search_kinds,
        // Parked relays: URL → the set memberships held when the relay
        // was deactivated. Presence = inactive. Toggle through
        // /config/update with `set_relay_active`.
        "inactive": rc.inactive,
        "authors": rc.authors_hex(),
        "initial_relays": rc.initial_relays,
    }))
}

#[derive(Debug, Deserialize)]
pub struct RelayInfoQuery {
    pub url: String,
    /// `?refresh=true` bypasses the cache and forces a fresh fetch —
    /// the UI's retry button after a transient failure.
    #[serde(default)]
    pub refresh: bool,
}

/// GET /api/v1/relay/info?url=wss://… — return cached NIP-11 doc
/// for the relay (or kick off a fetch if missing/stale and return
/// `Loading`). See `docs/relay-classes-and-info-port.md` §4 for the
/// caching contract.
///
/// Confirm mode: a plain `get` must not produce outbound HTTP — screen
/// renders prime NIP-11 for every visible relay, which would silently
/// ping each relay host. So without `refresh` we only `peek` the cache.
/// `?refresh=true` is an explicit per-relay user click, which carries
/// its own consent (same convention as `force` on profile fetches).
pub async fn relay_nip11_handler(
    State(engine): State<AppState>,
    axum::extract::Query(q): axum::extract::Query<RelayInfoQuery>,
) -> Json<Value> {
    let status = if q.refresh {
        engine.nip11_cache().refresh(&q.url).await
    } else if engine.is_auto() {
        engine.nip11_cache().get(&q.url).await
    } else {
        engine.nip11_cache().peek(&q.url).await
    };
    Json(json!({
        "url": q.url,
        "status": status,
    }))
}

// ============================================================================
// Ignore List API Endpoints
// ============================================================================

/// Response for ignore list operations
#[derive(Debug, Serialize)]
pub struct IgnoreListResponse {
    pub ignored_event_count: usize,
    pub ignored_pubkey_count: usize,
    pub ignored_coordinate_count: usize,
    pub event_ids: Vec<String>,
    pub pubkeys: Vec<String>,
    pub coordinates: Vec<String>,
}

impl IgnoreListResponse {
    fn from_list(list: &crate::engine::IgnoreList) -> Self {
        Self {
            ignored_event_count: list.event_ids.len(),
            ignored_pubkey_count: list.pubkeys.len(),
            ignored_coordinate_count: list.coordinates.len(),
            event_ids: list.event_ids.iter().cloned().collect(),
            pubkeys: list.pubkeys.iter().cloned().collect(),
            coordinates: list.coordinates.iter().cloned().collect(),
        }
    }
}

/// GET /api/v1/ignore — get current ignore list
pub async fn ignore_list_handler(
    State(engine): State<AppState>,
) -> Result<Json<IgnoreListResponse>, EngineError> {
    let list = engine.ignore_list().read().await;
    Ok(Json(IgnoreListResponse::from_list(&list)))
}

/// Request to ignore/unignore
#[derive(Debug, Deserialize)]
pub struct IgnoreRequest {
    /// Event IDs to add to ignore list
    #[serde(default)]
    pub event_ids: Vec<String>,
    /// Pubkeys to add to ignore list
    #[serde(default)]
    pub pubkeys: Vec<String>,
    /// Addressable coordinates (`kind:pubkey:d_tag`) to add to ignore list —
    /// hides a replaceable publication across all versions.
    #[serde(default)]
    pub coordinates: Vec<String>,
}

/// POST /api/v1/ignore — add events/pubkeys/coordinates to ignore list
pub async fn ignore_add_handler(
    State(engine): State<AppState>,
    Json(req): Json<IgnoreRequest>,
) -> Result<Json<IgnoreListResponse>, EngineError> {
    for id in &req.event_ids {
        engine.ignore_event(id).await?;
    }
    for pk in &req.pubkeys {
        engine.ignore_pubkey(pk).await?;
    }
    for coord in &req.coordinates {
        engine.ignore_coordinate(coord).await?;
    }
    let list = engine.ignore_list().read().await;
    Ok(Json(IgnoreListResponse::from_list(&list)))
}

/// DELETE /api/v1/ignore — remove events/pubkeys/coordinates from ignore list
pub async fn ignore_remove_handler(
    State(engine): State<AppState>,
    Json(req): Json<IgnoreRequest>,
) -> Result<Json<IgnoreListResponse>, EngineError> {
    for id in &req.event_ids {
        engine.unignore_event(id).await?;
    }
    for pk in &req.pubkeys {
        engine.unignore_pubkey(pk).await?;
    }
    for coord in &req.coordinates {
        engine.unignore_coordinate(coord).await?;
    }
    let list = engine.ignore_list().read().await;
    Ok(Json(IgnoreListResponse::from_list(&list)))
}

// ============================================================================
// Purge API Endpoint
// ============================================================================

/// POST /api/v1/purge — delete nostrdb and re-exec the engine process.
///
/// Schedules a background task that deletes `data.mdb` + `lock.mdb`
/// from the data directory, then re-execs the current binary with
/// the same argv via `CommandExt::exec` (Unix). The HTTP response
/// returns immediately so the web can show a "purging…" toast and
/// reconnect to the fresh engine in ~1 second.
///
/// What's preserved: `relays.json` (relay state file, lives in the
/// same data_dir but isn't touched), `config.toml`, the embedding
/// index files. What's purged: the LMDB database holding events,
/// profiles, blocks, ingest queue.
pub async fn purge_handler(
    State(engine): State<AppState>,
) -> Result<Json<serde_json::Value>, EngineError> {
    let data_dir = engine.data_dir().to_path_buf();

    // Schedule the destructive work AFTER this response gets sent.
    // The browser sees a clean 200 with the message, then the engine
    // tears down and re-execs — the SSE channels and any in-flight
    // requests die cleanly with connection-closed rather than a
    // mid-response crash.
    tokio::spawn(async move {
        // Give the HTTP layer a beat to flush this response.
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;

        // Delete the LMDB files. On Linux, unlink succeeds even while
        // the running engine still has the files mapped — the inode
        // stays alive until the engine exits, but the directory entry
        // is removed so the fresh post-exec engine sees an empty dir.
        for name in ["data.mdb", "lock.mdb"] {
            let p = data_dir.join(name);
            if let Err(e) = std::fs::remove_file(&p) {
                tracing::warn!("purge: failed to remove {}: {}", p.display(), e);
            }
        }

        // Re-exec the current binary with the original argv. On Unix
        // this replaces the process image: same PID, same parent,
        // fresh memory + fresh file handles. `exec()` only returns on
        // failure.
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            let exe = match std::env::current_exe() {
                Ok(p) => p,
                Err(e) => {
                    tracing::error!("purge: can't resolve current exe: {}", e);
                    std::process::exit(1);
                }
            };
            let args: Vec<_> = std::env::args().skip(1).collect();
            let err = std::process::Command::new(exe).args(&args).exec();
            tracing::error!(
                "purge: exec failed: {} — aborting so a process supervisor can restart",
                err
            );
            std::process::exit(1);
        }
        #[cfg(not(unix))]
        {
            tracing::error!("purge: in-process re-exec only supported on Unix");
            std::process::exit(1);
        }
    });

    let data_dir_display = engine
        .data_dir()
        .to_path_buf()
        .to_string_lossy()
        .to_string();
    Ok(Json(json!({
        "message": "Purging the local cache and re-execing the engine. Reconnect in ~1 second.",
        "data_dir": data_dir_display,
    })))
}

// ============================================================================
// Discussion counts (NIP-22 comments + NIP-84 highlights)
// ============================================================================

/// Request body for `POST /api/v1/discussions/counts`.
///
/// `addresses` are NIP-01 `a` tag values in `kind:pubkey:d-tag` form.
/// The handler returns, per address, how many kind-1111 comments and
/// kind-9802 highlights reference it.
#[derive(Debug, Deserialize)]
pub struct DiscussionCountsRequest {
    pub addresses: Vec<String>,
    #[serde(default)]
    pub policy: Option<String>,
    pub relays: Option<Vec<String>>,
    /// Bypass the offline-mode policy downgrade. Set true for explicit,
    /// user-initiated refreshes ("Refresh discussions") so the user can
    /// pull comments and highlights into the local DB without having to
    /// flip the global network mode online first.
    #[serde(default)]
    pub mode_confirm: bool,
}

#[derive(Debug, Serialize, Default, Clone)]
pub struct DiscussionCount {
    pub comments: usize,
    pub highlights: usize,
}

/// Tally NIP-22 comments (kind 1111) and NIP-84 highlights (kind 9802) per
/// referenced address. An event is counted once per address it tags via `a`
/// or `A` — a comment carrying both the parent `a` and root `A` for the same
/// coordinate counts once. Every requested address appears in the result, at
/// zero if nothing references it.
///
/// Callers must pass events already deduplicated by id (the `#a`/`#A` filters
/// overlap), otherwise an event matched by both filters is tallied twice. This
/// is the single source of truth for both `discussions/counts` and the
/// `counts` ride-along on `discussions/list`.
/// Drop duplicate events by id, keeping first occurrence. The `#a`/`#A`
/// discussion filters overlap (a top-level comment carries both tags for the
/// same coordinate), so the same event comes back once per matching filter;
/// both discussion handlers dedup through here before tallying/threading.
fn dedup_events_by_id(events: Vec<Value>) -> Vec<Value> {
    let mut seen = std::collections::HashSet::new();
    events
        .into_iter()
        .filter(|e| {
            e.get("id")
                .and_then(|v| v.as_str())
                .map(|id| seen.insert(id.to_string()))
                .unwrap_or(true)
        })
        .collect()
}

fn tally_discussion_counts(
    events: &[Value],
    addresses: &[String],
) -> std::collections::HashMap<String, DiscussionCount> {
    let address_set: std::collections::HashSet<&str> =
        addresses.iter().map(String::as_str).collect();
    let mut counts: std::collections::HashMap<String, DiscussionCount> = addresses
        .iter()
        .map(|a| (a.clone(), DiscussionCount::default()))
        .collect();

    for event in events {
        let kind = event.get("kind").and_then(|v| v.as_u64()).unwrap_or(0);
        let Some(tags) = event.get("tags").and_then(|v| v.as_array()) else {
            continue;
        };
        let mut matched: std::collections::HashSet<&str> = std::collections::HashSet::new();
        for tag in tags {
            let arr = match tag.as_array() {
                Some(a) if a.len() >= 2 => a,
                _ => continue,
            };
            let key = arr[0].as_str().unwrap_or("");
            if !matches!(key, "a" | "A") {
                continue;
            }
            if let Some(val) = arr[1].as_str() {
                if let Some(&hit) = address_set.get(val) {
                    matched.insert(hit);
                }
            }
        }
        for addr in matched {
            let entry = counts.entry(addr.to_string()).or_default();
            match kind {
                1111 => entry.comments += 1,
                9802 => entry.highlights += 1,
                _ => {}
            }
        }
    }
    counts
}

#[derive(Debug, Serialize)]
pub struct DiscussionCountsResponse {
    pub counts: std::collections::HashMap<String, DiscussionCount>,
    pub source: crate::engine::QuerySource,
}

/// POST /api/v1/discussions/counts
///
/// Aggregate NIP-22 (kind 1111) comment counts and NIP-84 (kind 9802)
/// highlight counts for a batch of addressable events. Used by the
/// reader to show "this section has discussions" indicators without
/// fetching the events themselves.
pub async fn discussion_counts_handler(
    State(engine): State<AppState>,
    Json(mut req): Json<DiscussionCountsRequest>,
) -> Result<Json<DiscussionCountsResponse>, EngineError> {
    let mut policy = match &req.policy {
        Some(p) => p.parse()?,
        None => FetchPolicy::default(),
    };

    // De-duplicate and validate addresses up front so we never ask a
    // relay for the same `a` tag twice.
    let mut seen = std::collections::HashSet::new();
    let addresses: Vec<String> = req
        .addresses
        .into_iter()
        .filter(|a| !a.is_empty() && seen.insert(a.clone()))
        .collect();

    if addresses.is_empty() {
        return Ok(Json(DiscussionCountsResponse {
            counts: std::collections::HashMap::new(),
            source: crate::engine::QuerySource {
                local_count: 0,
                relay_count: 0,
            },
        }));
    }

    debug!(
        "Discussion counts: {} addresses, policy={:?}",
        addresses.len(),
        policy
    );

    // A discussion-counts refresh is a user-initiated fetch operation —
    // gate it. Declined → fall back to a local-only count.
    let mut op: Option<crate::network::FetchOperation> = None;
    if req.mode_confirm {
        let proposed = req
            .relays
            .clone()
            .unwrap_or_else(|| engine.relays_for_kinds(Some(&[1111, 9802])));
        match engine
            .begin_fetch_operation(
                crate::network::FetchPattern::Thread,
                format!("Refresh discussion counts ({} target(s))", addresses.len()),
                describe_discussion_steps(&[1111, 9802], &addresses, &[]),
                proposed,
            )
            .await
        {
            Ok(o) => {
                req.relays = Some(o.relays().to_vec());
                op = Some(o);
            }
            Err(_) => {
                req.mode_confirm = false;
                policy = FetchPolicy::LocalOnly;
            }
        }
    }

    // Both tag cases, mirroring `discussions_list_handler`: `#a` catches
    // top-level comments (which carry the address as parent), `#A` catches
    // nested replies — those carry the root address ONLY in uppercase, so an
    // `#a`-only query undercounts by the entire reply set.
    let filters = vec![
        json!({
            "kinds": [1111, 9802],
            "#a": addresses,
        }),
        json!({
            "kinds": [1111, 9802],
            "#A": addresses,
        }),
    ];

    let response = engine
        .get_events_with_options(filters, policy, req.relays.as_deref(), req.mode_confirm)
        .await?;
    let fetched = response.events.len();

    let mut events = dedup_events_by_id(response.events);
    crate::discussions::drop_superseded(&mut events);
    let counts = tally_discussion_counts(&events, &addresses);

    if let Some(op) = op {
        op.complete(fetched);
    }
    Ok(Json(DiscussionCountsResponse {
        counts,
        source: response.source,
    }))
}

/// Request body for `POST /api/v1/discussions/list`.
///
/// The address / event-id sets travel in a JSON body, not the URL: a
/// deep publication tree can reference hundreds of section coordinates,
/// which overflows the request-line/header limit of a GET (HTTP 431).
/// `kinds` empty/missing is treated as `[1111, 9802]`.
#[derive(Debug, Deserialize, Default)]
#[serde(default)]
pub struct DiscussionsListRequest {
    pub addresses: Vec<String>,
    pub event_ids: Vec<String>,
    pub kinds: Vec<u64>,
    pub policy: Option<String>,
    pub relays: Vec<String>,
    pub limit: Option<usize>,
    pub since: Option<i64>,
    pub mode_confirm: bool,
    /// When true, the response also carries the NIP-22 thread forest built
    /// engine-side (`threads_by_address` for address queries, the flat
    /// `threads` for event-id queries). The web consumes that instead of
    /// threading the flat `events` itself.
    pub threaded: bool,
}

#[derive(Debug, Serialize)]
pub struct DiscussionsListResponse {
    pub events: Vec<Value>,
    /// NIP-22 comment / NIP-84 highlight tallies per requested address,
    /// computed engine-side over the same (deduped) event set. Rides along so
    /// the reader can drive its discussion badges without re-deriving counts
    /// from the events client-side, and without a second `discussions/counts`
    /// round trip. Empty when the caller queried by event id only.
    pub counts: std::collections::HashMap<String, DiscussionCount>,
    pub source: crate::engine::QuerySource,
    /// Server's view of when the result was computed (unix seconds).
    /// The web uses this as a `since` cursor for incremental refreshes.
    pub refreshed_at: i64,
    /// NIP-22 thread forest grouped by requested address (kind-1111 comments
    /// only), present when `threaded` was set on an address query. Each address
    /// maps to its root threads; the reader renders these directly. Omitted
    /// (not just empty) when not requested or when the query was event-id-only.
    #[serde(skip_serializing_if = "std::collections::HashMap::is_empty")]
    pub threads_by_address: std::collections::HashMap<String, Vec<crate::discussions::ThreadNode>>,
    /// Flat NIP-22 thread forest over all kind-1111 comments, present when
    /// `threaded` was set on an *event-id* query (no address to group by).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub threads: Vec<crate::discussions::ThreadNode>,
    /// Per kind-9802 id: the section it renders in and whether it was made on
    /// an old version (`discussions::place_highlights`). Address queries only.
    #[serde(skip_serializing_if = "std::collections::HashMap::is_empty")]
    pub highlight_placement:
        std::collections::HashMap<String, crate::discussions::HighlightPlacement>,
}

/// A bare 32-byte event id: exactly 64 hex chars.
fn is_hex64(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// An addressable coordinate: `kind:pubkey:d_tag` (d_tag may be empty).
fn is_addr_coord(s: &str) -> bool {
    let mut p = s.splitn(3, ':');
    matches!(
        (p.next(), p.next(), p.next()),
        (Some(kind), Some(pk), Some(_))
            if !kind.is_empty() && kind.bytes().all(|b| b.is_ascii_digit()) && is_hex64(pk)
    )
}

/// `e0557f939c5e…` — a hex id truncated for display.
fn short_id(s: &str) -> String {
    if s.len() > 12 {
        format!("{}…", &s[..12])
    } else {
        s.to_string()
    }
}

/// `30023:52b4a076…:ab008d4c` — an addressable coord with a short pubkey.
fn short_addr(s: &str) -> String {
    let p: Vec<&str> = s.splitn(3, ':').collect();
    if p.len() == 3 {
        let pk = if p[1].len() > 8 {
            format!("{}…", &p[1][..8])
        } else {
            p[1].to_string()
        };
        format!("{}:{}:{}", p[0], pk, p[2])
    } else {
        s.to_string()
    }
}

/// Confirm-modal step descriptions for a discussions fetch, derived from
/// the actual request — which kinds, against which targets — rather than
/// a canned template. The modal shows the user exactly what this call
/// will ask the relays for.
fn describe_discussion_steps(
    kinds: &[u64],
    addresses: &[String],
    event_ids: &[String],
) -> Vec<String> {
    // Name the kinds being requested, deduped, in request order.
    let mut what: Vec<&str> = Vec::new();
    for k in kinds {
        let name = match k {
            1111 => "comments",
            1621 => "issues",
            9802 => "highlights",
            _ => "events",
        };
        if !what.contains(&name) {
            what.push(name);
        }
    }
    let what = what.join(" & ");
    let kinds_str = kinds
        .iter()
        .map(|k| k.to_string())
        .collect::<Vec<_>>()
        .join(", ");
    let kind_word = if kinds.len() > 1 { "kinds" } else { "kind" };

    let mut steps = Vec::new();
    if !event_ids.is_empty() {
        let targets: Vec<String> = event_ids.iter().map(|s| short_id(s)).collect();
        steps.push(format!(
            "Fetch {what} ({kind_word} {kinds_str}) replying to {}",
            targets.join(", ")
        ));
    }
    if !addresses.is_empty() {
        let targets: Vec<String> = addresses.iter().map(|s| short_addr(s)).collect();
        steps.push(format!(
            "Fetch {what} ({kind_word} {kinds_str}) referencing {}",
            targets.join(", ")
        ));
    }
    steps
}

/// Short, screen-friendly label for the confirm modal's title. The
/// previous form used the full query string, which produced a 500+ char
/// header when the query was a NIP-19 entity (naddr/nevent/etc).
/// Truncate to a head/tail snippet so the header stays one line.
fn short_search_label(query: &str) -> String {
    let q = query.trim();
    if q.len() <= 48 {
        return format!("Search · {q}");
    }
    let head: String = q.chars().take(14).collect();
    let tail: String = q
        .chars()
        .rev()
        .take(8)
        .collect::<String>()
        .chars()
        .rev()
        .collect();
    format!("Search · {head}…{tail}")
}

/// Build a structured RequestSummary for a search query. Returns
/// None when the query fails to parse — caller falls back to the
/// legacy flat-relay modal view. Composition is a single primary
/// "read" stage since search.rs's existing per-class routing isn't
/// wired through this handler yet (planned follow-up).
fn build_search_summary(
    query: &str,
    relays: &[String],
    _engine: &Engine,
) -> Option<crate::network::RequestSummary> {
    use crate::network::{
        nip_filter_from_json, CompositionShape, Phase, PhaseStage, RequestSummary,
    };

    // Try compound parse first — a `|` query splits into multiple
    // branches that each contribute a NIP-01 filter (or several).
    let filter_jsons: Vec<serde_json::Value> = if query.contains('|') {
        SearchQuery::parse_compound(query)
            .ok()?
            .branches
            .into_iter()
            .flat_map(|b| b.to_nip01_filters())
            .collect()
    } else {
        SearchQuery::parse(query).ok()?.to_nip01_filters()
    };
    if filter_jsons.is_empty() {
        return None;
    }

    let composition = CompositionShape {
        phases: vec![PhaseStage {
            label: "primary".into(),
            members: vec![(Phase::Read, relays.to_vec())],
            start_delay_ms: 0,
        }],
    };
    let nip_filters: Vec<_> = filter_jsons.iter().map(nip_filter_from_json).collect();
    let mut summary = RequestSummary {
        filters: nip_filters,
        composition,
        dsl: String::new(),
    };
    summary.dsl = summary.to_dsl();
    Some(summary)
}

/// Confirm-modal steps for a relay search, derived from the parsed
/// query — which kinds, author scope, and tag filters it carries —
/// rather than a fixed template.
fn describe_search_steps(query: &str) -> Vec<String> {
    let mut steps = Vec::new();
    if let Ok(q) = SearchQuery::parse(query) {
        if let Some(kinds) = q.kind_filter.as_ref().filter(|k| !k.is_empty()) {
            let ks = kinds
                .iter()
                .map(|k| k.to_string())
                .collect::<Vec<_>>()
                .join(", ");
            let word = if kinds.len() > 1 { "kinds" } else { "kind" };
            steps.push(format!("Match {word} {ks}"));
        }
        if q.author_filter.is_some() {
            steps.push("Scoped to a specific author".to_string());
        }
        if !q.tag_filters.is_empty() {
            steps.push(format!("Filter by {} tag(s)", q.tag_filters.len()));
        }
    }
    steps.push("Query the relays (NIP-01 / NIP-50) and ingest matches".to_string());
    steps.push("Backfill author profiles (kind 0)".to_string());
    steps
}

/// POST /api/v1/discussions/list
///
/// Returns the full set of NIP-22 (kind 1111) comments and NIP-84 (kind
/// 9802) highlights referencing the requested addresses or event ids.
/// Unlike `discussions/counts`, this endpoint returns whole events so
/// the web can thread them, render comment bodies, and overlay
/// highlights. The same call also warms nostrdb when `policy` admits
/// relay fetches, so subsequent `discussions/counts` queries hit local.
pub async fn discussions_list_handler(
    State(engine): State<AppState>,
    Json(mut req): Json<DiscussionsListRequest>,
) -> Result<Json<DiscussionsListResponse>, EngineError> {
    // Drop malformed refs. A relay URL or other junk in `#e`/`#a` is
    // dropped during nostr-filter parsing, degenerating the query into an
    // unconstrained `kinds:[1111]` dump of every comment on the network.
    // Validate here so a bad ref yields an empty result, not 500 events.
    let mut addresses = std::mem::take(&mut req.addresses);
    let mut event_ids = std::mem::take(&mut req.event_ids);
    let raw_addr = addresses.len();
    let raw_eids = event_ids.len();
    addresses.retain(|s| is_addr_coord(s));
    event_ids.retain(|s| is_hex64(s));
    if addresses.len() != raw_addr || event_ids.len() != raw_eids {
        warn!(
            "Discussions list: dropped {} malformed address(es) and {} malformed event id(s)",
            raw_addr - addresses.len(),
            raw_eids - event_ids.len()
        );
    }

    let kinds: Vec<u64> = if req.kinds.is_empty() {
        vec![1111, 9802]
    } else {
        std::mem::take(&mut req.kinds)
    };

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);

    if (addresses.is_empty() && event_ids.is_empty()) || kinds.is_empty() {
        return Ok(Json(DiscussionsListResponse {
            events: vec![],
            counts: std::collections::HashMap::new(),
            source: crate::engine::QuerySource {
                local_count: 0,
                relay_count: 0,
            },
            refreshed_at: now,
            threads_by_address: std::collections::HashMap::new(),
            threads: vec![],
            highlight_placement: std::collections::HashMap::new(),
        }));
    }

    let mut policy = match &req.policy {
        Some(p) => p.parse()?,
        None => FetchPolicy::default(),
    };
    let limit = req.limit.unwrap_or(500);

    // A discussions pull is a user-initiated fetch operation — gate it.
    // In Auto mode this returns at once; in Confirm mode it blocks for
    // the modal. Declined → fall back to a local-only read.
    let relays_vec = std::mem::take(&mut req.relays);
    // Relay hints for the thread roots (see get_event_handler): a foreign
    // note's comments live where the note lives, and the comment that led
    // here names that relay in its `E`/`A` tag.
    let mut hints: Vec<String> = Vec::new();
    for target in event_ids.iter().chain(addresses.iter()) {
        hints = crate::engine::union_relays(hints, &engine.relay_hints_for_target(target));
    }
    let mut op: Option<crate::network::FetchOperation> = None;
    if req.mode_confirm {
        let label = if event_ids.is_empty() {
            format!("Fetch discussions for {} target(s)", addresses.len())
        } else {
            "Pull comment thread".to_string()
        };
        let proposed = crate::engine::union_relays(
            if relays_vec.is_empty() {
                engine.relays_for_kinds(Some(&kinds))
            } else {
                relays_vec.clone()
            },
            &hints,
        );
        match engine
            .begin_fetch_operation(
                crate::network::FetchPattern::Thread,
                label,
                describe_discussion_steps(&kinds, &addresses, &event_ids),
                proposed,
            )
            .await
        {
            Ok(o) => op = Some(o),
            Err(_) => {
                req.mode_confirm = false;
                policy = FetchPolicy::LocalOnly;
            }
        }
    }

    // Build the filter set. NIP-01 ANDs inside a filter and ORs across
    // filters, so to catch every referencing form we emit:
    //   - `#a` for top-level + addressable-parent refs
    //   - `#A` for nested replies (root scope only carries uppercase A)
    //   - `#e` when the caller passed event ids directly
    let mut filters: Vec<Value> = Vec::new();

    let make_base = || {
        let mut f = serde_json::Map::new();
        f.insert("kinds".to_string(), json!(kinds));
        f.insert("limit".to_string(), json!(limit));
        if let Some(since) = req.since {
            f.insert("since".to_string(), json!(since));
        }
        f
    };

    if !addresses.is_empty() {
        let mut lower = make_base();
        lower.insert("#a".to_string(), json!(addresses));
        filters.push(Value::Object(lower));

        let mut upper = make_base();
        upper.insert("#A".to_string(), json!(addresses));
        filters.push(Value::Object(upper));
    }
    if !event_ids.is_empty() {
        let mut by_e = make_base();
        by_e.insert("#e".to_string(), json!(event_ids));
        filters.push(Value::Object(by_e));

        // NIP-22 nested replies carry only the thread root in uppercase
        // `E`; their lowercase `e` is the parent comment. Without this a
        // reply-to-a-reply never reaches the thread.
        let mut by_upper = make_base();
        by_upper.insert("#E".to_string(), json!(event_ids));
        filters.push(Value::Object(by_upper));
    }

    // The confirm modal can override the relay set; otherwise use the
    // request's relays (or the engine default, resolved inside the engine).
    let chosen_relays: Vec<String> = match &op {
        Some(o) => o.relays().to_vec(),
        None if relays_vec.is_empty() && !hints.is_empty() => {
            crate::engine::union_relays(engine.relays_for_kinds(Some(&kinds)), &hints)
        }
        None => relays_vec.clone(),
    };
    let relays_opt: Option<&[String]> = if chosen_relays.is_empty() {
        None
    } else {
        Some(chosen_relays.as_slice())
    };

    debug!(
        "Discussions list: {} addresses, {} event_ids, kinds={:?}, policy={:?}",
        addresses.len(),
        event_ids.len(),
        kinds,
        policy
    );

    let response = engine
        .get_events_with_options(filters, policy, relays_opt, req.mode_confirm)
        .await?;

    let mut events = dedup_events_by_id(response.events);

    // Second hop (worksheet A7): a comment on a highlight roots at the 9802
    // itself and carries no section address at all, so the address filters
    // above can never return it. Walk the thread with `#e`: a top-level
    // highlight comment e-tags the 9802, its replies e-tag the comment above
    // them, so an iterative frontier covers the whole subtree. (`#e` rather
    // than `#E` deliberately: nostrdb stores 64-hex tag values in its id
    // index, which the string-tag query behind `#E` can't reach — and `#e`
    // is also the filter every relay indexes.)
    if kinds.contains(&1111) {
        let mut known: std::collections::HashSet<String> = events
            .iter()
            .filter_map(|e| e.get("id").and_then(|v| v.as_str()).map(str::to_string))
            .collect();
        let mut frontier: Vec<String> = events
            .iter()
            .filter(|e| e.get("kind").and_then(|v| v.as_u64()) == Some(9802))
            .filter_map(|e| e.get("id").and_then(|v| v.as_str()).map(str::to_string))
            .collect();
        for _ in 0..4 {
            if frontier.is_empty() {
                break;
            }
            let hop = engine
                .get_events_with_options(
                    vec![json!({"kinds": [1111], "#e": frontier, "limit": limit})],
                    policy,
                    relays_opt,
                    req.mode_confirm,
                )
                .await?;
            let mut next = Vec::new();
            for ev in hop.events {
                let Some(id) = ev.get("id").and_then(|v| v.as_str()).map(str::to_string) else {
                    continue;
                };
                if known.insert(id.clone()) {
                    next.push(id);
                    events.push(ev);
                }
            }
            frontier = next;
        }
    }

    // Ignore list: a muted pubkey's comments/highlights neither render nor
    // count. Single chokepoint for both this handler's events and the tallies
    // derived from them below.
    {
        let ignored = engine.ignore_list().read().await;
        if !ignored.pubkeys.is_empty() || !ignored.event_ids.is_empty() {
            events.retain(|e| {
                let pk = e.get("pubkey").and_then(|v| v.as_str()).unwrap_or("");
                let id = e.get("id").and_then(|v| v.as_str()).unwrap_or("");
                !ignored.pubkeys.contains(pk) && !ignored.event_ids.contains(id)
            });
        }
    }

    // NIP-09 tombstones: nostrdb never physically deletes, so hide any event
    // whose author has a local kind-5 naming it. Local-only lookup — deletion
    // requests the engine authored or has already ingested.
    {
        let ids: Vec<String> = events
            .iter()
            .filter_map(|e| e.get("id").and_then(|v| v.as_str()).map(str::to_string))
            .collect();
        if !ids.is_empty() {
            let dels = engine
                .get_events_with_options(
                    vec![json!({"kinds": [5], "#e": ids})],
                    FetchPolicy::LocalOnly,
                    None,
                    false,
                )
                .await?;
            let author_of: std::collections::HashMap<&str, &str> = events
                .iter()
                .filter_map(|e| {
                    Some((
                        e.get("id")?.as_str()?,
                        e.get("pubkey").and_then(|v| v.as_str()).unwrap_or(""),
                    ))
                })
                .collect();
            let mut tombstoned: std::collections::HashSet<String> =
                std::collections::HashSet::new();
            for del in &dels.events {
                let del_pk = del.get("pubkey").and_then(|v| v.as_str()).unwrap_or("");
                let Some(tags) = del.get("tags").and_then(|v| v.as_array()) else {
                    continue;
                };
                for tag in tags {
                    let Some(arr) = tag.as_array() else { continue };
                    if arr.len() >= 2 && arr[0].as_str() == Some("e") {
                        if let Some(eid) = arr[1].as_str() {
                            // Only the author's own deletion request counts.
                            if author_of.get(eid) == Some(&del_pk) {
                                tombstoned.insert(eid.to_string());
                            }
                        }
                    }
                }
            }
            if !tombstoned.is_empty() {
                events.retain(|e| {
                    e.get("id")
                        .and_then(|v| v.as_str())
                        .map(|id| !tombstoned.contains(id))
                        .unwrap_or(true)
                });
            }
        }
    }

    // Recoloured highlights: a 9802 superseded by its author's newer one
    // (`["supersedes", id]`) neither renders nor counts.
    crate::discussions::drop_superseded(&mut events);

    // Tally over the deduped, filtered event set (the `#a`/`#A` filters
    // overlap, so an event matched by both must count once). Addresses-only;
    // an event-id-only query carries no address coordinates, so counts stays
    // empty there.
    let mut counts = tally_discussion_counts(&events, &addresses);

    // Attribute highlight-rooted comments to the section(s) their root
    // highlight references — they carry no address tags of their own (their
    // root scope is the 9802), so the tally above can't see them, but a
    // reader looking at the section should still count that conversation.
    if !addresses.is_empty() {
        let address_set: std::collections::HashSet<&str> =
            addresses.iter().map(String::as_str).collect();
        let tag_values = |e: &Value, names: &[&str]| -> Vec<String> {
            e.get("tags")
                .and_then(|v| v.as_array())
                .map(|tags| {
                    tags.iter()
                        .filter_map(|t| {
                            let arr = t.as_array()?;
                            let name = arr.first()?.as_str()?;
                            if names.contains(&name) {
                                arr.get(1)?.as_str().map(str::to_string)
                            } else {
                                None
                            }
                        })
                        .collect()
                })
                .unwrap_or_default()
        };
        // Which requested address(es) each returned highlight belongs to.
        let mut hl_addrs: std::collections::HashMap<String, Vec<String>> =
            std::collections::HashMap::new();
        for e in &events {
            if e.get("kind").and_then(|v| v.as_u64()) != Some(9802) {
                continue;
            }
            let Some(id) = e.get("id").and_then(|v| v.as_str()) else {
                continue;
            };
            let addrs: Vec<String> = tag_values(e, &["a", "A"])
                .into_iter()
                .filter(|a| address_set.contains(a.as_str()))
                .collect();
            if !addrs.is_empty() {
                hl_addrs.insert(id.to_string(), addrs);
            }
        }
        if !hl_addrs.is_empty() {
            for e in &events {
                if e.get("kind").and_then(|v| v.as_u64()) != Some(1111) {
                    continue;
                }
                // Already counted via its own address tags? Skip.
                if tag_values(e, &["a", "A"])
                    .iter()
                    .any(|a| address_set.contains(a.as_str()))
                {
                    continue;
                }
                for root_id in tag_values(e, &["E"]) {
                    if let Some(addrs) = hl_addrs.get(&root_id) {
                        for addr in addrs {
                            if let Some(entry) = counts.get_mut(addr) {
                                entry.comments += 1;
                            }
                        }
                    }
                }
            }
        }
    }

    // Thread engine-side when asked. Address queries group by section
    // (`threads_by_address`); an event-id-only query has no address to group
    // by, so it gets the flat `threads` forest. The web consumes these instead
    // of threading the flat `events` itself.
    let (threads_by_address, threads) = if req.threaded {
        if !addresses.is_empty() {
            (
                crate::discussions::group_threads_by_address(&events, &addresses),
                Vec::new(),
            )
        } else {
            let comments: Vec<Value> = events
                .iter()
                .filter(|e| e.get("kind").and_then(|v| v.as_u64()) == Some(1111))
                .cloned()
                .collect();
            (
                std::collections::HashMap::new(),
                crate::discussions::build_thread(&comments),
            )
        }
    } else {
        (std::collections::HashMap::new(), Vec::new())
    };

    let highlight_placement = if addresses.is_empty() {
        std::collections::HashMap::new()
    } else {
        let ndb = engine.ndb();
        crate::discussions::place_highlights(&events, &addresses, |coord| {
            let mut it = coord.splitn(3, ':');
            let kind = it.next()?.parse::<u64>().ok()?;
            let (pk, d) = (it.next()?, it.next()?);
            let ev = crate::query::query_addressable(ndb, kind, pk, d).ok()??;
            Some((
                ev.get("id")?.as_str()?.to_string(),
                ev.get("content")?.as_str().unwrap_or("").to_string(),
            ))
        })
    };

    if let Some(op) = op {
        op.complete(events.len());
    }
    Ok(Json(DiscussionsListResponse {
        events,
        counts,
        source: response.source,
        refreshed_at: now,
        threads_by_address,
        threads,
        highlight_placement,
    }))
}

// ============================================================================
// Discussion authoring — comment / highlight / delete
// ============================================================================
//
// The write half of the discussions API (spec:
// docs/discussions-authoring-spec.md §3.3). Tag construction is
// `crate::discussions` (pure, tested); these handlers compose the existing
// pieces: build → sign (SigningController) → ingest into nostrdb FIRST
// (local-first: the event must be queryable even if every relay rejects it)
// → broadcast to the publish relay set → respond with the signed event plus
// per-relay results.

/// Relays commonly cap whole events around 64–512 KB; a comment near that is
/// pathological, so reject early with a clear error.
const MAX_DISCUSSION_CONTENT_BYTES: usize = 64 * 1024;

/// The root a comment scopes to. Exactly one of the three forms:
/// - `address` — an addressable/replaceable coordinate `kind:pubkey:d`;
/// - `event_id` (+ `kind`/`pubkey` when the event isn't cached locally) — a
///   regular event;
/// - `external` + `id_kind` (+ optional `hint` URL) — a NIP-73 external id.
#[derive(Debug, Deserialize, Default)]
#[serde(default)]
pub struct CommentRootRef {
    pub address: Option<String>,
    pub event_id: Option<String>,
    pub kind: Option<u32>,
    pub pubkey: Option<String>,
    pub external: Option<String>,
    pub id_kind: Option<String>,
    pub hint: Option<String>,
}

/// The comment being replied to. Hybrid resolution (worksheet B1): the engine
/// prefers its own nostrdb copy of `event_id` and falls back to the supplied
/// `event` JSON — the client is literally rendering the parent, so a reply
/// must never fail on "event not found".
#[derive(Debug, Deserialize)]
pub struct CommentParentRef {
    pub event_id: String,
    #[serde(default)]
    pub event: Option<Value>,
}

#[derive(Debug, Deserialize)]
pub struct DiscussionCommentRequest {
    #[serde(default)]
    pub root: Option<CommentRootRef>,
    /// Present = reply; the root scope is chased from the parent's own tags
    /// and `root` is ignored.
    #[serde(default)]
    pub parent: Option<CommentParentRef>,
    pub content: String,
    /// Broadcast override; defaults to the engine's publish set.
    #[serde(default)]
    pub relays: Option<Vec<String>>,
}

#[derive(Debug, Deserialize)]
pub struct HighlightTargetRef {
    #[serde(default)]
    pub address: Option<String>,
    /// The exact event version the selection was made against — the offset
    /// reference frame.
    #[serde(default)]
    pub event_id: Option<String>,
    /// Non-nostr web source → NIP-84 `r` tag (normalized/tracker-cleaned
    /// engine-side). Ignored when a nostr target is present.
    #[serde(default)]
    pub url: Option<String>,
    /// Non-nostr, non-web source → NIP-73 `i` tag ("isbn", "doi", …).
    #[serde(default)]
    pub external: Option<ExternalSourceRef>,
}

#[derive(Debug, Deserialize)]
pub struct ExternalSourceRef {
    pub id: String,
    pub id_kind: String,
}

#[derive(Debug, Deserialize)]
pub struct DiscussionHighlightRequest {
    pub target: HighlightTargetRef,
    /// The selected text, verbatim (the web slices it from the source
    /// content, so `offset` and `content` agree by construction).
    pub content: String,
    /// UTF-16 code units into the pinned version's content.
    #[serde(default)]
    pub offset: Option<(u64, u64)>,
    #[serde(default)]
    pub context: Option<String>,
    /// Optional annotation → quote highlight (NIP-84 `comment` tag).
    #[serde(default)]
    pub comment: Option<String>,
    /// The highlight's style → `["highlighter", label, #rrggbb]`.
    #[serde(default)]
    pub highlighter: Option<HighlighterInput>,
    #[serde(default)]
    pub relays: Option<Vec<String>>,
}

/// A highlighter as the web sends it; validated by `Highlighter::new`.
#[derive(Debug, Deserialize)]
pub struct HighlighterInput {
    pub label: String,
    pub color: String,
    /// `fill` / `color` / `underline` / `bold` / `italic`, combinable; none = fill.
    #[serde(default)]
    pub marks: Vec<String>,
}

impl HighlighterInput {
    fn validate(&self) -> Result<crate::discussions::Highlighter, EngineError> {
        crate::discussions::Highlighter::with_marks(&self.label, &self.color, &self.marks)
            .map_err(EngineError::BadRequest)
    }
}

#[derive(Debug, Deserialize)]
pub struct DiscussionDeleteRequest {
    pub event_id: String,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub relays: Option<Vec<String>>,
}

#[derive(Debug, Serialize)]
pub struct DiscussionPublishResponse {
    /// The signed event — already ingested locally, so a follow-up
    /// `discussions/list {policy: local_only}` includes it immediately.
    pub event: Value,
    pub broadcast: BroadcastResponse,
}

/// When the event at `kind:pubkey:d` was first published, from every
/// version in the local store (nostrdb keeps them all). `None` for kinds
/// that carry no `published_at` and for an event never seen.
pub(crate) fn first_published(
    engine: &Engine,
    kind: u32,
    pubkey: &str,
    d: &str,
) -> Result<Option<i64>, EngineError> {
    if !crate::publication::article::carries_published_at(kind) || pubkey.len() != 64 {
        return Ok(None);
    }
    let versions = crate::query::query_local(
        engine.ndb(),
        &[json!({ "kinds": [kind], "authors": [pubkey], "#d": [d], "limit": 500 })],
    )?;
    Ok(crate::publication::article::first_published(&versions))
}

/// Generate an atomic event's `published_at` (`PUBLISHED_AT_KINDS`): the
/// author's own, else the original's when `d` replaces an event already
/// published, else now.
pub(crate) fn stamp_article_published_at(
    engine: &Engine,
    kind: u32,
    pubkey: &str,
    title: &str,
    d_tag: Option<&str>,
    tags: &mut Vec<crate::publication::compose::TagEntry>,
) -> Result<(), EngineError> {
    if !crate::publication::article::carries_published_at(kind) {
        return Ok(());
    }
    let d = crate::publication::article::atomic_identifier(kind, title, d_tag, tags);
    let first = first_published(engine, kind, pubkey, &d)?.unwrap_or_else(unix_now_i64);
    let own: Vec<Vec<String>> = tags
        .iter()
        .filter(|t| t.name == "published_at")
        .map(|t| vec![t.name.clone(), t.value.clone()])
        .collect();
    let at = crate::publication::article::own_published_at(&own)
        .map_err(EngineError::BadRequest)?
        .unwrap_or(first);
    tags.retain(|t| t.name != "published_at");
    tags.push(crate::publication::compose::TagEntry::verbatim(
        "published_at",
        vec![at.to_string()],
    ));
    Ok(())
}

#[derive(Debug, Deserialize)]
pub struct ComposeDefaultsRequest {
    pub kind: u32,
    #[serde(default)]
    pub title: String,
    /// The author's own `d`, when they set one.
    #[serde(default)]
    pub d: Option<String>,
    /// The identifier the draft already has (a resumed publication).
    #[serde(default)]
    pub d_tag: Option<String>,
    /// Editing: the id of the version being edited.
    #[serde(default)]
    pub base: Option<String>,
}

/// A generated tag as the composer shows it, locked until the author
/// changes it.
#[derive(Debug, Serialize)]
pub struct GeneratedTag {
    pub name: &'static str,
    /// What signing will write; `None` = minted when signed.
    pub value: Option<String>,
    /// `title` | `event` | `draft` | `minted` | `declared` |
    /// `first_version` | `now`
    pub source: &'static str,
    /// What an unlocked, still empty field starts from.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub suggestion: Option<String>,
    pub editable: bool,
}

/// POST /api/v1/compose/defaults — the tags the engine generates for this
/// kind and title (`d`, `published_at`), and the event of mine that signing
/// under that address would replace. Reads only the local store.
pub async fn compose_defaults_handler(
    State(engine): State<AppState>,
    Extension(signing): Extension<crate::signing::SigningController>,
    Json(req): Json<ComposeDefaultsRequest>,
) -> Result<Json<Value>, EngineError> {
    use crate::publication::article;
    let me = signing
        .active_pubkey()
        .await
        .or_else(|| engine.my_pubkey())
        .unwrap_or_default();
    let base = match req.base.as_deref() {
        Some(id) => crate::query::query_by_id(engine.ndb(), id)?,
        None => None,
    };
    let text = |ev: &Value, name: &str| {
        crate::publication::event_util::event_tags(ev)
            .into_iter()
            .find(|t| t.first().map(String::as_str) == Some(name))
            .and_then(|t| t.get(1).cloned())
    };
    let owner = base
        .as_ref()
        .and_then(|b| b.get("pubkey").and_then(Value::as_str))
        .unwrap_or(&me)
        .to_string();
    // Someone else's event forks: the copy keeps their tags.
    let editable = owner == me || base.is_none();
    let base_d = base.as_ref().and_then(|b| text(b, "d"));
    let is_index = req.kind == KIND_PUBLICATION_INDEX as u32;
    let slug = article::default_identifier(req.kind, &req.title);
    let slug = (!slug.is_empty()).then_some(slug);
    let draft_d = req.d_tag.clone().filter(|d| !d.is_empty());
    let (value, source, suggestion) = match (&base_d, is_index, draft_d) {
        (Some(d), _, _) => (Some(d.clone()), "event", None),
        (None, true, Some(d)) => (Some(d), "draft", None),
        (None, true, None) => (None, "minted", slug),
        (None, false, _) => (slug, "title", None),
    };
    let own_d = req
        .d
        .as_deref()
        .map(|d| article::clean_identifier(req.kind, d))
        .filter(|d| !d.is_empty());
    let d = own_d.or_else(|| value.clone());
    let mut tags = vec![GeneratedTag { name: "d", value, source, suggestion, editable }];

    if article::carries_published_at(req.kind) {
        // An edited event keeps its own history, whatever `d` it moves to.
        let of = base_d.as_ref().or(d.as_ref());
        let declared = base
            .as_ref()
            .and_then(|b| article::published_at_of(&crate::publication::event_util::event_tags(b)));
        let first = match of {
            Some(d) => first_published(&engine, req.kind, &owner, d)?,
            None => None,
        };
        let (at, source) = match (declared, first) {
            (Some(at), _) => (Some(at), "declared"),
            (None, Some(at)) => (Some(at), "first_version"),
            (None, None) => (None, "now"),
        };
        tags.push(GeneratedTag {
            name: "published_at",
            value: at.map(|t| t.to_string()),
            source,
            suggestion: at.is_none().then(|| unix_now_i64().to_string()),
            editable,
        });
    }

    // Signing under an address of mine that is already taken replaces it.
    let taken = match &d {
        Some(d) if me.len() == 64 && editable && base_d.as_ref() != Some(d) => engine
            .get_addressable(req.kind as u64, &me, d, FetchPolicy::LocalOnly)
            .await?,
        _ => None,
    };
    let replaces = taken.map(|ev| {
        json!({
            "id": ev.get("id"),
            "title": text(&ev, "title"),
            "created_at": ev.get("created_at"),
        })
    });
    Ok(Json(json!({ "d": d, "tags": tags, "replaces": replaces })))
}

pub(crate) fn unix_now_i64() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// First configured general relay — the NIP-22 tag hint should name a relay
/// where the *target* is readable (the fetch side), not our publish set
/// (worksheet B2). Empty string when none; the tag builders then omit the
/// hint slot where the format allows.
fn discussion_relay_hint(engine: &AppState) -> String {
    engine.general_relays().first().cloned().unwrap_or_default()
}

/// Shared tail of the three discussion authoring handlers.
async fn sign_ingest_broadcast(
    engine: &AppState,
    signing: &crate::signing::SigningController,
    mut template: crate::signing::EventTemplate,
    relays_override: Option<Vec<String>>,
) -> Result<DiscussionPublishResponse, EngineError> {
    let active_pubkey = require_active_pubkey(signing).await?;
    template.pubkey = Some(active_pubkey);
    let kind = template.kind;

    let signed = signing
        .sign(template)
        .await
        .map_err(map_publish_sign_error)?;
    let event_json = serde_json::to_string(&signed)
        .map_err(|e| EngineError::Other(format!("event serialize: {e}")))?;
    let event_id = signed
        .get("id")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    // Local-first ingest, verified. nostrdb processes asynchronously (the
    // publish path sleeps a blind 300ms before its check); poll with a short
    // backoff so the common case returns in one tick.
    engine.ingest_event(&event_json)?;
    let mut persisted = false;
    for _ in 0..20 {
        if crate::query::query_by_id(engine.ndb(), &event_id)?.is_some() {
            persisted = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    if !persisted {
        return Err(EngineError::Database(
            "signed event did not persist to nostrdb".into(),
        ));
    }

    // Broadcast. Unlike /broadcast, an empty relay set is NOT an error and a
    // declined confirm doesn't fail the request — the event is already local;
    // the response's 0/N results tell the client it hasn't propagated.
    let relays = relays_override.unwrap_or_else(|| engine.publish_relays().to_vec());
    let results: Vec<crate::relay::PublishResult> = if relays.is_empty() {
        Vec::new()
    } else {
        let summary = crate::network::RequestSummary {
            filters: vec![],
            composition: crate::network::CompositionShape {
                phases: vec![crate::network::PhaseStage {
                    label: "primary".into(),
                    members: vec![(crate::network::Phase::Broadcast, relays.clone())],
                    start_delay_ms: 0,
                }],
            },
            dsl: format!("pub k:{kind} via:discussions"),
        };
        let manifest = crate::network::PublishManifest::from_events(std::iter::once(&signed));
        match engine
            .begin_publish_operation(
                format!("Publishing kind {kind} to {} relay(s)", relays.len()),
                relays.clone(),
                vec![event_id.clone()],
                Some(summary),
                Some(manifest),
            )
            .await
        {
            Ok(op) => {
                let chosen = op.relays().to_vec();
                for url in &chosen {
                    op.relay_status(url.clone(), crate::network::RelayStatusValue::Connecting);
                }
                let results =
                    crate::relay::publish_to_relays(&chosen, &event_json, &engine.relay_auth())
                        .await;
                for r in &results {
                    let status = publish_result_status(r);
                    op.relay_status(r.relay_url.clone(), status);
                    if r.success {
                        if let Err(e) = engine.record_event_relay(&event_json, &r.relay_url) {
                            debug!("record relay metadata: {e}");
                        }
                    }
                }
                op.complete(results.iter().filter(|r| r.success).count());
                results
            }
            // User declined the broadcast in Confirm mode — local-only post.
            Err(_) => Vec::new(),
        }
    };

    let successful = results.iter().filter(|r| r.success).count();
    let total = results.len();
    Ok(DiscussionPublishResponse {
        event: signed,
        broadcast: BroadcastResponse {
            successful,
            total,
            results,
        },
    })
}

/// Resolve a `CommentRootRef` to a typed scope, filling what nostrdb knows
/// locally (never a network fetch inside a publish handler).
async fn resolve_comment_root(
    engine: &AppState,
    r: &CommentRootRef,
) -> Result<crate::discussions::CommentScope, EngineError> {
    use crate::discussions::{normalize_external_id, CommentScope, DiscussionTarget};

    if let Some(external) = &r.external {
        let id_kind = r
            .id_kind
            .clone()
            .ok_or_else(|| EngineError::BadRequest("external root requires `id_kind`".into()))?;
        return Ok(CommentScope::External {
            id: normalize_external_id(external, &id_kind),
            id_kind,
            hint: r.hint.clone(),
        });
    }

    if let Some(addr) = &r.address {
        if !is_addr_coord(addr) {
            return Err(EngineError::BadRequest(format!(
                "malformed address coordinate `{addr}`"
            )));
        }
        let mut parts = addr.splitn(3, ':');
        let kind: u32 = parts
            .next()
            .and_then(|k| k.parse().ok())
            .ok_or_else(|| EngineError::BadRequest("address kind must be numeric".into()))?;
        let pubkey = parts.next().unwrap_or("").to_string();
        let d_tag = parts.next().unwrap_or("");
        // Version pin from the local cache only.
        let event_id = engine
            .get_addressable(kind as u64, &pubkey, d_tag, FetchPolicy::LocalOnly)
            .await
            .ok()
            .flatten()
            .and_then(|ev| ev.get("id").and_then(|v| v.as_str()).map(str::to_string));
        return Ok(CommentScope::Event(DiscussionTarget {
            address: Some(addr.clone()),
            event_id,
            kind,
            pubkey,
        }));
    }

    if let Some(id) = &r.event_id {
        if !is_hex64(id) {
            return Err(EngineError::BadRequest(
                "event_id must be 64-char hex".into(),
            ));
        }
        // `root_scope_from_parent` on a non-1111 event builds the scope from
        // the event itself (coordinate for addressable kinds, E for regular)
        // — exactly what "this event is the root" means.
        if let Some(ev) = crate::query::query_by_id(engine.ndb(), id)? {
            return crate::discussions::root_scope_from_parent(&ev)
                .map_err(EngineError::BadRequest);
        }
        let kind = r.kind.ok_or_else(|| {
            EngineError::BadRequest(
                "event root not cached locally — supply `kind` and `pubkey`".into(),
            )
        })?;
        let pubkey = r.pubkey.clone().ok_or_else(|| {
            EngineError::BadRequest(
                "event root not cached locally — supply `kind` and `pubkey`".into(),
            )
        })?;
        return Ok(CommentScope::Event(DiscussionTarget {
            address: None,
            event_id: Some(id.clone()),
            kind,
            pubkey,
        }));
    }

    Err(EngineError::BadRequest(
        "root requires `address`, `event_id`, or `external`".into(),
    ))
}

/// POST /api/v1/discussions/comment — publish a NIP-22 comment (kind 1111)
/// against any root: publication/section/article coordinates, regular events
/// of any kind (kind-1 notes included — worksheet A5), or NIP-73 external
/// ids. With `parent`, publishes a threaded reply whose root scope is chased
/// from the parent's own tags.
///
/// Convenience routing: a `root.event_id` that resolves to a local kind-1111
/// event is treated as a reply to that comment — the universal "(c) comment"
/// action can pass whatever event it's looking at and get correct threading.
pub async fn discussion_comment_handler(
    State(engine): State<AppState>,
    Extension(signing): Extension<crate::signing::SigningController>,
    Json(req): Json<DiscussionCommentRequest>,
) -> Result<Json<DiscussionPublishResponse>, EngineError> {
    use crate::discussions::{build_comment_template, root_scope_from_parent, ParentComment};

    let content = req.content.trim().to_string();
    if content.is_empty() {
        return Err(EngineError::BadRequest("comment content is empty".into()));
    }
    if content.len() > MAX_DISCUSSION_CONTENT_BYTES {
        return Err(EngineError::BadRequest(format!(
            "comment content exceeds {MAX_DISCUSSION_CONTENT_BYTES} bytes"
        )));
    }

    // Normalize the "commenting on a comment" case into a reply.
    let mut parent_ref = req.parent;
    if parent_ref.is_none() {
        if let Some(id) = req.root.as_ref().and_then(|r| r.event_id.as_deref()) {
            if let Ok(Some(ev)) = crate::query::query_by_id(engine.ndb(), id) {
                if ev.get("kind").and_then(|v| v.as_u64()) == Some(1111) {
                    parent_ref = Some(CommentParentRef {
                        event_id: id.to_string(),
                        event: Some(ev),
                    });
                }
            }
        }
    }

    let relay_hint = discussion_relay_hint(&engine);

    let (root, parent) = match &parent_ref {
        Some(p) => {
            if !is_hex64(&p.event_id) {
                return Err(EngineError::BadRequest(
                    "parent event_id must be 64-char hex".into(),
                ));
            }
            let parent_event = crate::query::query_by_id(engine.ndb(), &p.event_id)?
                .or_else(|| p.event.clone())
                .ok_or_else(|| {
                    EngineError::NotFound(
                        "parent event not cached locally — include `parent.event`".into(),
                    )
                })?;
            let root = root_scope_from_parent(&parent_event).map_err(EngineError::BadRequest)?;
            let kind = parent_event
                .get("kind")
                .and_then(|v| v.as_u64())
                .unwrap_or(1111) as u32;
            let pubkey = parent_event
                .get("pubkey")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            (
                root,
                Some(ParentComment {
                    event_id: p.event_id.clone(),
                    kind,
                    pubkey,
                }),
            )
        }
        None => {
            let r = req.root.as_ref().ok_or_else(|| {
                EngineError::BadRequest("either `root` or `parent` is required".into())
            })?;
            (resolve_comment_root(&engine, r).await?, None)
        }
    };

    let template = build_comment_template(
        &root,
        parent.as_ref(),
        &content,
        &relay_hint,
        unix_now_i64(),
    )
    .map_err(EngineError::BadRequest)?;

    // NIP-34: a comment under an issue / patch / PR SHOULD also reach the
    // repository's own relays. Resolved engine-side from the root's `a`
    // tag (or, for a reply, the parent's `E` chain) — the client only
    // knows the event id.
    let relays = match req.relays {
        Some(r) => Some(r),
        None => {
            let root_event = match &parent_ref {
                Some(p) => crate::query::query_by_id(engine.ndb(), &p.event_id)?
                    .or_else(|| p.event.clone()),
                None => match req.root.as_ref().and_then(|r| r.event_id.as_deref()) {
                    Some(id) => crate::query::query_by_id(engine.ndb(), id)?,
                    None => None,
                },
            };
            match root_event {
                Some(ev) => {
                    let repo_relays = crate::git::GitEngine::new(&engine)
                        .conversation_relays(&ev)
                        .await;
                    (!repo_relays.is_empty())
                        .then(|| git_broadcast_relays(&engine, None, &repo_relays))
                }
                None => None,
            }
        }
    };

    let resp = sign_ingest_broadcast(&engine, &signing, template, relays).await?;
    Ok(Json(resp))
}

/// Resolve a highlight request into the unsigned kind-9802 template —
/// the shared front half of publish and preview, so the preview can never
/// drift from what actually gets signed. When `offset` is supplied and the
/// pinned version is cached, the content must equal the slice — corrupt
/// offsets are rejected at write time instead of entering the permanent
/// record (worksheet B6).
async fn highlight_template_from_request(
    engine: &AppState,
    req: &DiscussionHighlightRequest,
) -> Result<crate::signing::EventTemplate, EngineError> {
    use crate::discussions::{
        build_highlight_template, normalize_external_id, DiscussionTarget, HighlightSource,
    };

    if req.content.trim().is_empty() {
        return Err(EngineError::BadRequest("highlight content is empty".into()));
    }
    if req.content.len() > MAX_DISCUSSION_CONTENT_BYTES {
        return Err(EngineError::BadRequest(format!(
            "highlight content exceeds {MAX_DISCUSSION_CONTENT_BYTES} bytes"
        )));
    }

    let source = match (&req.target.address, &req.target.event_id) {
        (Some(addr), pin) => {
            if !is_addr_coord(addr) {
                return Err(EngineError::BadRequest(format!(
                    "malformed address coordinate `{addr}`"
                )));
            }
            let mut parts = addr.splitn(3, ':');
            let kind: u32 = parts
                .next()
                .and_then(|k| k.parse().ok())
                .ok_or_else(|| EngineError::BadRequest("address kind must be numeric".into()))?;
            let pubkey = parts.next().unwrap_or("").to_string();
            let d_tag = parts.next().unwrap_or("");
            // Pin the exact version: caller's pin wins; else the local copy.
            let event_id = match pin {
                Some(id) => Some(id.clone()),
                None => engine
                    .get_addressable(kind as u64, &pubkey, d_tag, FetchPolicy::LocalOnly)
                    .await
                    .ok()
                    .flatten()
                    .and_then(|ev| ev.get("id").and_then(|v| v.as_str()).map(str::to_string)),
            };
            HighlightSource::Event(DiscussionTarget {
                address: Some(addr.clone()),
                event_id,
                kind,
                pubkey,
            })
        }
        (None, Some(id)) => {
            let ev = crate::query::query_by_id(engine.ndb(), id)?.ok_or_else(|| {
                EngineError::NotFound(
                    "highlight target not cached locally — pass `target.address`".into(),
                )
            })?;
            HighlightSource::Event(DiscussionTarget {
                address: None,
                event_id: Some(id.clone()),
                kind: ev.get("kind").and_then(|v| v.as_u64()).unwrap_or(0) as u32,
                pubkey: ev
                    .get("pubkey")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
            })
        }
        // Non-nostr sources: a web URL (NIP-84 `r` tag) or a NIP-73 external
        // id (`i` tag) — the generalized-highlighter path.
        (None, None) => {
            let url_arg = req.target.url.as_deref().map(str::trim).filter(|u| !u.is_empty());
            if let Some(url) = url_arg {
                let normalized = normalize_external_id(url, "web");
                if !normalized.starts_with("https://") && !normalized.starts_with("http://") {
                    return Err(EngineError::BadRequest(format!(
                        "source URL must be a full http(s) URL: `{url}`"
                    )));
                }
                HighlightSource::Url(normalized)
            } else if let Some(ext) = &req.target.external {
                if ext.id.trim().is_empty() || ext.id_kind.trim().is_empty() {
                    return Err(EngineError::BadRequest(
                        "external source requires `id` and `id_kind`".into(),
                    ));
                }
                HighlightSource::External {
                    id: normalize_external_id(&ext.id, &ext.id_kind),
                    id_kind: ext.id_kind.trim().to_string(),
                }
            } else {
                return Err(EngineError::BadRequest(
                    "highlight target requires `address`, `event_id`, `url`, or `external`".into(),
                ));
            }
        }
    };

    // Write-time offset verification against the pinned version.
    if let HighlightSource::Event(target) = &source {
        if let (Some((start, end)), Some(pin)) = (req.offset, &target.event_id) {
            if start >= end {
                return Err(EngineError::BadRequest("offset start must be < end".into()));
            }
            if let Some(ev) = crate::query::query_by_id(engine.ndb(), pin)? {
                let pinned_content = ev.get("content").and_then(|v| v.as_str()).unwrap_or("");
                let units: Vec<u16> = pinned_content.encode_utf16().collect();
                let (s, e) = (start as usize, end as usize);
                let slice_ok =
                    e <= units.len() && String::from_utf16_lossy(&units[s..e]) == req.content;
                if !slice_ok {
                    return Err(EngineError::BadRequest(
                        "offset does not slice the pinned content to the highlighted text".into(),
                    ));
                }
            }
        }
    }

    let highlighter = req.highlighter.as_ref().map(HighlighterInput::validate).transpose()?;
    let relay_hint = discussion_relay_hint(engine);
    let mut template = build_highlight_template(
        &source,
        &req.content,
        req.offset,
        req.context.as_deref(),
        req.comment.as_deref(),
        &relay_hint,
        unix_now_i64(),
    )
    .map_err(EngineError::BadRequest)?;
    if let Some(h) = highlighter {
        template.tags.push(h.to_tag());
    }
    Ok(template)
}

/// POST /api/v1/discussions/highlight — publish a NIP-84 highlight
/// (kind 9802).
pub async fn discussion_highlight_handler(
    State(engine): State<AppState>,
    Extension(signing): Extension<crate::signing::SigningController>,
    Json(req): Json<DiscussionHighlightRequest>,
) -> Result<Json<DiscussionPublishResponse>, EngineError> {
    let template = highlight_template_from_request(&engine, &req).await?;
    let resp = sign_ingest_broadcast(&engine, &signing, template, req.relays.clone()).await?;
    Ok(Json(resp))
}

/// Body of `POST /api/v1/discussions/highlight/restyle` (+ `/preview`).
#[derive(Debug, Deserialize)]
pub struct HighlightRestyleRequest {
    /// The 9802 to recolour — must be the active signer's own.
    pub event_id: String,
    /// The new style; `None` makes it a plain highlight.
    #[serde(default)]
    pub highlighter: Option<HighlighterInput>,
    #[serde(default)]
    pub relays: Option<Vec<String>>,
}

async fn restyle_template_from_request(
    signing: &crate::signing::SigningController,
    engine: &AppState,
    req: &HighlightRestyleRequest,
) -> Result<crate::signing::EventTemplate, EngineError> {
    let highlighter = req.highlighter.as_ref().map(HighlighterInput::validate).transpose()?;
    let old = crate::query::query_by_id(engine.ndb(), &req.event_id)?
        .ok_or_else(|| EngineError::NotFound(format!("highlight {} is not in the store", req.event_id)))?;
    let me = require_active_pubkey(signing).await?;
    if old.get("pubkey").and_then(Value::as_str) != Some(me.as_str()) {
        return Err(EngineError::BadRequest(
            "only your own highlights can be recoloured — highlight the passage with this style instead".into(),
        ));
    }
    crate::discussions::build_restyle_template(&old, highlighter.as_ref(), unix_now_i64())
        .map_err(EngineError::BadRequest)
}

/// POST /api/v1/discussions/highlight/restyle — recolour one of your
/// highlights: a new 9802 with the old one's content + tags, the new
/// `highlighter`, and `["supersedes", <old-id>]`; the old one drops out of
/// every list (`discussions::drop_superseded`).
pub async fn discussion_highlight_restyle_handler(
    State(engine): State<AppState>,
    Extension(signing): Extension<crate::signing::SigningController>,
    Json(req): Json<HighlightRestyleRequest>,
) -> Result<Json<DiscussionPublishResponse>, EngineError> {
    let template = restyle_template_from_request(&signing, &engine, &req).await?;
    let resp = sign_ingest_broadcast(&engine, &signing, template, req.relays.clone()).await?;
    Ok(Json(resp))
}

/// POST /api/v1/discussions/highlight/restyle/preview — the template the
/// restyle would sign.
pub async fn discussion_highlight_restyle_preview_handler(
    State(engine): State<AppState>,
    Extension(signing): Extension<crate::signing::SigningController>,
    Json(req): Json<HighlightRestyleRequest>,
) -> Result<Json<serde_json::Value>, EngineError> {
    let mut template = restyle_template_from_request(&signing, &engine, &req).await?;
    crate::signing::ensure_client_tag(&mut template.tags);
    template.pubkey = signing.active_pubkey().await;
    Ok(Json(json!({ "event": template })))
}

#[derive(Debug, Deserialize)]
pub struct HighlightsAttachedRequest {
    /// kind-9802 ids.
    pub ids: Vec<String>,
    /// `local_only` (default) / `local_first` / `fetch_always`.
    #[serde(default)]
    pub policy: Option<String>,
}

/// POST /api/v1/highlights/attached — what hangs off each highlight: its
/// author's annotation (`annotation`; every annotation by anyone in
/// `annotations`, the author's first) (a kind-30041 anchored to it, the "why", for
/// knowledge-base clients) and the kind-1111 comments on it (social,
/// threaded engine-side). Keyed by highlight id.
pub async fn highlights_attached_handler(
    State(engine): State<AppState>,
    Json(req): Json<HighlightsAttachedRequest>,
) -> Result<Json<Value>, EngineError> {
    let ids: Vec<String> = req
        .ids
        .iter()
        .map(|i| i.to_ascii_lowercase())
        .filter(|i| is_hex64(i))
        .collect();
    if ids.is_empty() {
        return Ok(Json(json!({ "items": {} })));
    }
    let policy: FetchPolicy = match req.policy.as_deref() {
        Some(p) => p.parse()?,
        None => FetchPolicy::LocalOnly,
    };
    let highlights = engine
        .get_events_with_options(vec![json!({ "ids": ids })], FetchPolicy::LocalOnly, None, false)
        .await?
        .events;
    // Comments root at the 9802 (`E`); annotations parent on it (`e`).
    let attached = engine
        .get_events_with_options(
            vec![
                json!({ "kinds": [1111], "#E": ids, "limit": 2000 }),
                json!({ "kinds": [crate::discussions::ANNOTATION_KIND], "#e": ids, "limit": 2000 }),
            ],
            policy,
            None,
            false,
        )
        .await?;
    let events = dedup_events_by_id(attached.events);
    let mut items = serde_json::Map::new();
    for id in &ids {
        let author = highlights
            .iter()
            .find(|h| h.get("id").and_then(Value::as_str) == Some(id.as_str()))
            .and_then(|h| h.get("pubkey").and_then(Value::as_str))
            .unwrap_or("");
        let annotation = crate::discussions::annotation_for(id, author, &events).cloned();
        let annotations: Vec<Value> = crate::discussions::annotations_for(id, author, &events)
            .into_iter()
            .cloned()
            .collect();
        let comments: Vec<Value> = events
            .iter()
            .filter(|e| e.get("kind").and_then(Value::as_u64) == Some(1111))
            .filter(|e| crate::discussions::root_event_id(e).as_deref() == Some(id.as_str()))
            .cloned()
            .collect();
        let count = comments.len();
        items.insert(
            id.clone(),
            json!({
                "annotation": annotation,
                "annotations": annotations,
                "comments": crate::discussions::build_thread(&comments),
                "comment_count": count,
            }),
        );
    }
    Ok(Json(json!({ "items": items })))
}

#[derive(Debug, Deserialize)]
pub struct HighlightAnnotateRequest {
    pub highlight_id: String,
    pub content: String,
    /// Root scope — the publication coordinate the reader is in; omitted →
    /// the highlight's own `a` source.
    #[serde(default)]
    pub root: Option<String>,
    #[serde(default)]
    pub relays: Option<Vec<String>>,
}

async fn annotate_template_from_request(
    signing: &crate::signing::SigningController,
    engine: &AppState,
    req: &HighlightAnnotateRequest,
) -> Result<crate::signing::EventTemplate, EngineError> {
    let hl = crate::query::query_by_id(engine.ndb(), &req.highlight_id)?
        .ok_or_else(|| EngineError::NotFound(format!("highlight {} is not in the store", req.highlight_id)))?;
    let me = require_active_pubkey(signing).await?;
    if hl.get("pubkey").and_then(Value::as_str) != Some(me.as_str()) {
        return Err(EngineError::BadRequest(
            "an annotation is the highlighter's own note — comment on someone else's highlight instead".into(),
        ));
    }
    // A new version of my existing annotation keeps its `d`.
    let mine = engine
        .get_events_with_options(
            vec![json!({ "kinds": [crate::discussions::ANNOTATION_KIND], "authors": [me], "#e": [req.highlight_id.to_ascii_lowercase()] })],
            FetchPolicy::LocalOnly,
            None,
            false,
        )
        .await?
        .events;
    let d = crate::discussions::annotation_for(&req.highlight_id, &me, &mine).and_then(|e| {
        e.get("tags")?.as_array()?.iter().find_map(|t| {
            let arr = t.as_array()?;
            (arr.first()?.as_str()? == "d").then(|| arr.get(1)?.as_str().map(str::to_string))?
        })
    });
    crate::discussions::build_highlight_annotation_template(
        &hl,
        req.root.as_deref(),
        &req.content,
        d.as_deref(),
        &discussion_relay_hint(engine),
        unix_now_i64(),
    )
    .map_err(EngineError::BadRequest)
}

/// POST /api/v1/highlights/annotate — publish (or revise) your annotation
/// on one of your highlights.
pub async fn highlight_annotate_handler(
    State(engine): State<AppState>,
    Extension(signing): Extension<crate::signing::SigningController>,
    Json(req): Json<HighlightAnnotateRequest>,
) -> Result<Json<DiscussionPublishResponse>, EngineError> {
    let template = annotate_template_from_request(&signing, &engine, &req).await?;
    let resp = sign_ingest_broadcast(&engine, &signing, template, req.relays.clone()).await?;
    Ok(Json(resp))
}

#[derive(Debug, Deserialize)]
pub struct HighlightersQuery {
    /// Hex or npub. Omitted → the active signer.
    #[serde(default)]
    pub pubkey: Option<String>,
    /// `local_only` (default) or `fetch_always` (Confirm-gated relay round).
    #[serde(default)]
    pub policy: Option<String>,
}

/// GET /api/v1/highlighters?pubkey=&policy= — the label → colour pairs found
/// on an author's highlights (`discussions::highlighter_pairs`): the capture
/// picker's "Your highlights" / "Use another's" chips.
pub async fn highlighters_handler(
    State(engine): State<AppState>,
    Extension(signing): Extension<crate::signing::SigningController>,
    axum::extract::Query(q): axum::extract::Query<HighlightersQuery>,
) -> Result<Json<Value>, EngineError> {
    let pubkey = match q.pubkey.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(p) if p.starts_with("npub1") => crate::identity::decode_npub(p)
            .map_err(|e| EngineError::BadRequest(format!("bad npub: {e}")))?,
        Some(p) if is_hex64(p) => p.to_ascii_lowercase(),
        Some(p) => return Err(EngineError::BadRequest(format!("{p:?} is not an npub or hex pubkey"))),
        None => require_active_pubkey(&signing).await?,
    };
    let policy: FetchPolicy = match q.policy.as_deref() {
        Some(p) => p.parse()?,
        None => FetchPolicy::LocalOnly,
    };
    let filter = json!({ "kinds": [9802], "authors": [pubkey], "limit": 2000 });
    let mut events = engine
        .get_events_with_options(vec![filter.clone()], FetchPolicy::LocalOnly, None, false)
        .await?
        .events;
    let mut fetched = false;
    if matches!(policy, FetchPolicy::FetchAlways) {
        let relays = engine.relays_for_kinds(Some(&[9802]));
        if let Ok(op) = engine
            .begin_fetch_operation(
                crate::network::FetchPattern::Custom,
                "Fetch highlights for their highlighters".to_string(),
                vec![format!("Kind 9802 by {}", &pubkey[..12])],
                relays,
            )
            .await
        {
            let chosen = op.relays().to_vec();
            let res = engine
                .get_events_with_options(vec![filter], FetchPolicy::FetchAlways, Some(&chosen), true)
                .await;
            op.complete(res.as_ref().map(|r| r.events.len()).unwrap_or(0));
            events.extend(res?.events);
            fetched = true;
        }
    }
    let mut events = dedup_events_by_id(events);
    // The author's own NIP-09 deletions hide those highlights here too.
    let ids: Vec<String> = events
        .iter()
        .filter_map(|e| e.get("id").and_then(Value::as_str).map(str::to_string))
        .collect();
    if !ids.is_empty() {
        let dels = engine
            .get_events_with_options(
                vec![json!({"kinds": [5], "authors": [pubkey], "#e": ids})],
                FetchPolicy::LocalOnly,
                None,
                false,
            )
            .await?;
        let gone: std::collections::HashSet<String> = dels
            .events
            .iter()
            .flat_map(|d| {
                d.get("tags")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(|t| {
                        let arr = t.as_array()?;
                        (arr.first()?.as_str()? == "e").then(|| arr.get(1)?.as_str().map(str::to_string))?
                    })
            })
            .collect();
        events.retain(|e| !e.get("id").and_then(Value::as_str).is_some_and(|id| gone.contains(id)));
    }
    let highlights = events.len() - crate::discussions::superseded_ids(&events).len();
    let pairs = crate::discussions::highlighter_pairs(&events);
    Ok(Json(json!({
        "pubkey": pubkey,
        "highlights": highlights,
        "highlighters": pairs,
        "fetched": fetched,
    })))
}

/// POST /api/v1/discussions/highlight/preview — the exact unsigned template
/// the publish path would sign: same builder, same validation, client tag
/// stamped like the signing chokepoint does, pubkey filled when a signer is
/// active. `id`/`sig` (and the final `created_at`) only exist at signing.
pub async fn discussion_highlight_preview_handler(
    State(engine): State<AppState>,
    Extension(signing): Extension<crate::signing::SigningController>,
    Json(req): Json<DiscussionHighlightRequest>,
) -> Result<Json<serde_json::Value>, EngineError> {
    let mut template = highlight_template_from_request(&engine, &req).await?;
    crate::signing::ensure_client_tag(&mut template.tags);
    if let Ok(pk) = require_active_pubkey(&signing).await {
        template.pubkey = Some(pk);
    }
    Ok(Json(json!({ "event": template })))
}

// ---------------------------------------------------------------------------
// Generic event composition from kind templates (`event_template.rs`)
// ---------------------------------------------------------------------------

/// A filled kind-template form plus the broadcast override — the generic
/// twin of `DiscussionHighlightRequest`.
#[derive(Debug, Deserialize)]
pub struct EventComposeRequest {
    #[serde(flatten)]
    pub form: crate::event_template::EventRequest,
    #[serde(default)]
    pub relays: Option<Vec<String>>,
}

/// GET /api/v1/event/templates — the kind templates the composer can
/// offer: builtins plus `<data_dir>/event-templates/*.json`.
pub async fn event_templates_handler(
    State(engine): State<AppState>,
) -> Result<Json<serde_json::Value>, EngineError> {
    let reg = crate::event_template::Registry::load(engine.data_dir());
    Ok(Json(json!({ "templates": reg.list() })))
}

/// GET /api/v1/event/mint-d — a fresh opaque identifier for an addressable
/// event, the same nanoid shape compose stamps on publications. The
/// composer's "generate" button; a pasted one replaces an existing event.
pub async fn event_mint_d_handler() -> Json<serde_json::Value> {
    Json(json!({ "d": crate::publication::mint_d_tag() }))
}

/// Shared front half of preview and publish: the unsigned template the
/// form resolves to, plus every validation problem. Same builder on both
/// paths so the preview can never drift from what gets signed.
fn event_from_form(
    engine: &AppState,
    form: &crate::event_template::EventRequest,
) -> Result<crate::event_template::Built, EngineError> {
    if form.content.len() > MAX_DISCUSSION_CONTENT_BYTES {
        return Err(EngineError::BadRequest(format!(
            "content exceeds {MAX_DISCUSSION_CONTENT_BYTES} bytes"
        )));
    }
    let reg = crate::event_template::Registry::load(engine.data_dir());
    crate::event_template::build(&reg, form, unix_now_i64()).map_err(EngineError::BadRequest)
}

/// Generate a form event's `published_at` when its kind carries one and
/// the form left it blank. A written value is the form's to validate.
fn stamp_form_published_at(
    engine: &AppState,
    built: &mut crate::event_template::Built,
    me: Option<&str>,
) -> Result<(), EngineError> {
    use crate::publication::article;
    let ev = &mut built.event;
    if !article::carries_published_at(ev.kind) || ev.tags.iter().any(|t| t[0] == "published_at") {
        return Ok(());
    }
    let d = ev.tags.iter().find(|t| t[0] == "d").and_then(|t| t.get(1)).cloned();
    let first = match (me, d) {
        (Some(pk), Some(d)) => first_published(engine, ev.kind, pk, &d)?,
        _ => None,
    };
    article::stamp_published_at(ev.kind, &mut ev.tags, first.unwrap_or(ev.created_at));
    Ok(())
}

/// POST /api/v1/event/preview — `{event, problems}`: the exact unsigned
/// template `publish` would sign (client tag stamped, pubkey filled when
/// a signer is active) and the validation findings, so the form can show
/// both live. Never 4xx for a half-filled form — only for a malformed
/// request (unknown template, kind mismatch).
pub async fn event_preview_handler(
    State(engine): State<AppState>,
    Extension(signing): Extension<crate::signing::SigningController>,
    Json(req): Json<EventComposeRequest>,
) -> Result<Json<serde_json::Value>, EngineError> {
    let mut built = event_from_form(&engine, &req.form)?;
    let me = require_active_pubkey(&signing).await.ok();
    stamp_form_published_at(&engine, &mut built, me.as_deref())?;
    crate::signing::ensure_client_tag(&mut built.event.tags);
    built.event.pubkey = me;
    Ok(Json(json!({ "event": built.event, "problems": built.problems })))
}

/// POST /api/v1/event/publish — sign, ingest, broadcast a template-built
/// event. Refuses (400) while the form has validation problems.
pub async fn event_publish_handler(
    State(engine): State<AppState>,
    Extension(signing): Extension<crate::signing::SigningController>,
    Json(req): Json<EventComposeRequest>,
) -> Result<Json<DiscussionPublishResponse>, EngineError> {
    let mut built = event_from_form(&engine, &req.form)?;
    let me = require_active_pubkey(&signing).await?;
    stamp_form_published_at(&engine, &mut built, Some(&me))?;
    if !built.is_ok() {
        let msg = built
            .problems
            .iter()
            .map(|p| format!("{}: {}", p.field, p.message))
            .collect::<Vec<_>>()
            .join("; ");
        return Err(EngineError::BadRequest(msg));
    }
    let resp = sign_ingest_broadcast(&engine, &signing, built.event, req.relays.clone()).await?;
    Ok(Json(resp))
}

/// POST /api/v1/discussions/delete — publish a NIP-09 deletion request for
/// one of the caller's own events. The list handler's tombstone filter hides
/// the target locally regardless of relay acceptance.
pub async fn discussion_delete_handler(
    State(engine): State<AppState>,
    Extension(signing): Extension<crate::signing::SigningController>,
    Json(req): Json<DiscussionDeleteRequest>,
) -> Result<Json<DiscussionPublishResponse>, EngineError> {
    if !is_hex64(&req.event_id) {
        return Err(EngineError::BadRequest(
            "event_id must be 64-char hex".into(),
        ));
    }
    let target = crate::query::query_by_id(engine.ndb(), &req.event_id)?
        .ok_or_else(|| EngineError::NotFound("event not found locally".into()))?;

    let active = require_active_pubkey(&signing).await?;
    let target_pubkey = target.get("pubkey").and_then(|v| v.as_str()).unwrap_or("");
    if target_pubkey != active {
        return Err(EngineError::Auth(
            "only the author can request deletion of an event".into(),
        ));
    }

    let kind = target.get("kind").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    // Addressable targets also carry their coordinate so relays can drop
    // every version (NIP-09).
    let address = if (30000..40000).contains(&kind) {
        let d = target
            .get("tags")
            .and_then(|v| v.as_array())
            .and_then(|tags| {
                tags.iter().find_map(|t| {
                    let arr = t.as_array()?;
                    if arr.first()?.as_str()? == "d" {
                        arr.get(1)?.as_str().map(str::to_string)
                    } else {
                        None
                    }
                })
            })
            .unwrap_or_default();
        Some(format!("{kind}:{target_pubkey}:{d}"))
    } else {
        None
    };

    // A recoloured highlight: delete the versions it superseded too.
    let mut ids = vec![req.event_id.clone()];
    if kind == 9802 {
        let ndb = engine.ndb();
        ids.extend(crate::discussions::supersedes_chain(&target, |id| {
            crate::query::query_by_id(ndb, id).ok().flatten()
        }));
    }
    let template = crate::discussions::build_deletion_template_many(
        &ids,
        kind,
        address.as_deref(),
        req.reason.as_deref().unwrap_or(""),
        unix_now_i64(),
    );

    let resp = sign_ingest_broadcast(&engine, &signing, template, req.relays).await?;
    Ok(Json(resp))
}

// ============================================================================
// Drafts API — local unsigned-publication storage (DraftStore)
// ============================================================================
//
// Drafts persist the full compose state (title, tags, sections + their content,
// levels, and stable d-tags) to `<data_dir>/drafts/` so an in-progress
// publication survives a browser refresh / engine restart, can be listed and
// resumed, and is reachable from any frontend — unlike the in-memory compose
// buffer or an unsigned event dumped into the feed. Storage + (de)serialization
// live in `src/drafts.rs`; these handlers are the thin HTTP surface.

use crate::drafts::{DraftError, DraftStore};

fn draft_store(engine: &Engine) -> std::result::Result<DraftStore, EngineError> {
    DraftStore::new(engine.data_dir()).map_err(draft_err)
}

fn draft_err(e: DraftError) -> EngineError {
    match e {
        DraftError::NotFound(id) => EngineError::NotFound(format!("draft: {id}")),
        DraftError::Io(e) => EngineError::Io(e),
        DraftError::Json(e) => EngineError::Serialization(e),
    }
}

/// Resolve "my" pubkey for owner-scoped lookups (republish detection, diff vs
/// published). Prefers the active identity — engine session OR external NIP-07/
/// NIP-46 signer — over the config `[identity] pubkey`, because `my_pubkey()` is
/// only set from config at startup and stays `None` for a session/NIP-07 login.
async fn active_or_config_pubkey(
    engine: &Engine,
    signing: &crate::signing::SigningController,
) -> Option<String> {
    if let Some(pk) = signing.active_pubkey().await {
        return Some(pk);
    }
    engine.my_pubkey().map(|s| s.to_string())
}

/// Tracker of locally-created publications not yet pushed to a relay — drives
/// the feed's "local / not broadcast" pill. Marked local when a signed snapshot
/// is ingested without (successful) broadcast, marked published once it lands.
fn local_pub_tracker(
    engine: &Engine,
) -> std::result::Result<crate::drafts::LocalPublicationTracker, EngineError> {
    crate::drafts::LocalPublicationTracker::new(engine.data_dir()).map_err(draft_err)
}

/// The `kind:pubkey:d_tag` coordinate of a (replaceable) event, matching
/// `NAddr::to_a_tag`. `None` if the event carries no `d` tag.
fn event_a_tag(event: &Value) -> Option<String> {
    let kind = event.get("kind").and_then(|v| v.as_u64())?;
    let pubkey = event.get("pubkey").and_then(|v| v.as_str())?;
    let d = event
        .get("tags")
        .and_then(|v| v.as_array())?
        .iter()
        .find_map(|t| {
            let arr = t.as_array()?;
            if arr.first()?.as_str()? == "d" {
                arr.get(1)?.as_str()
            } else {
                None
            }
        })?;
    Some(format!("{kind}:{pubkey}:{d}"))
}

#[derive(Debug, Deserialize)]
pub struct DraftSectionRequest {
    pub title: String,
    /// Per-section content-format override; absent = inherit.
    #[serde(default)]
    pub format: Option<String>,
    #[serde(default)]
    pub content: String,
    #[serde(default)]
    pub tags: Vec<crate::publication::compose::WireTag>,
    /// Heading depth (2 = top-level; 3+ nests at publish time). Default 2.
    #[serde(default)]
    pub level: Option<u8>,
    /// Stable section d-tag to preserve on resume / republish (minted if absent).
    #[serde(default)]
    pub d_tag: Option<String>,
    /// Transclude slot target (naddr or coordinate to a 30040/30041) — persisted
    /// so a resumed draft restores the slot rather than an empty section.
    #[serde(default)]
    pub slot: Option<String>,
}

/// POST /api/v1/drafts body. Mirrors the compose payload `PublishRequest`
/// carries, minus signing/broadcast — a draft is never signed.
#[derive(Debug, Deserialize)]
pub struct SaveDraftRequest {
    pub title: String,
    /// Default content format for the sections — see `PublishRequest::format`.
    #[serde(default)]
    pub format: Option<String>,
    #[serde(default)]
    pub tags: Vec<crate::publication::compose::WireTag>,
    #[serde(default)]
    pub sections: Vec<DraftSectionRequest>,
    /// Existing publication d-tag to preserve addressable identity on resume.
    #[serde(default)]
    pub d_tag: Option<String>,
    /// Output kind — `None`/`30040` = publication; any other kind marks an
    /// atomic draft (blog/wiki/custom) so resume reopens in the right mode.
    #[serde(default)]
    pub kind: Option<u32>,
}

fn compose_from_draft_request(req: SaveDraftRequest) -> ComposeState {
    let mut compose = ComposeState::new();
    compose.title = req.title;
    compose.d_tag = req.d_tag;
    compose.kind = req.kind;
    compose.format = req.format;
    compose.tags = req
        .tags
        .into_iter()
        .map(crate::publication::compose::TagEntry::from)
        .collect();
    compose.sections = req
        .sections
        .into_iter()
        .map(|s| SectionCompose {
            title: s.title,
            content: s.content,
            level: s.level.unwrap_or(2),
            d_tag: s.d_tag,
            format: s.format,
            slot_coord: s
                .slot
                .as_deref()
                .and_then(crate::publication::compose::normalize_slot_coord),
            tags: s
                .tags
                .into_iter()
                .map(crate::publication::compose::TagEntry::from)
                .collect(),
            ..Default::default()
        })
        .collect();
    compose
}

/// POST /api/v1/drafts
///
/// Save a draft snapshot from the current compose state. Each save is a new
/// `<d-tag>-<millis>-<seq>` snapshot (versions never overwrite); returns the
/// `draft_id` and the publication `d_tag`. Thread that `d_tag` back onto later
/// saves to keep them versions of the same article — its absence mints a fresh
/// nanoid, i.e. a new article (which may share a title with another).
pub async fn save_draft_handler(
    State(engine): State<AppState>,
    Json(req): Json<SaveDraftRequest>,
) -> Result<Json<Value>, EngineError> {
    let store = draft_store(&engine)?;
    let mut compose = compose_from_draft_request(req);
    // A publication's own `d` is the draft's identity too; an atomic draft
    // keeps it in its tags (its `d_tag` only groups the saved versions).
    if compose.kind.is_none_or(|k| k == KIND_PUBLICATION_INDEX as u32) {
        compose.absorb_identifier();
    }
    // The d-tag (nanoid) is the article's identity; the title is just a label.
    // Versions group by d-tag, NOT title — two articles may share a title
    // (different d-tags) and one article may be renamed (same d-tag, new title).
    // So we never merge by title: a threaded `req.d_tag` versions that article;
    // its absence mints a fresh nanoid (a new article). The web threads the
    // session d-tag across saves and restores it when a draft is resumed.
    let draft_id = store.save_draft(&mut compose).map_err(draft_err)?;
    let d_tag = compose.d_tag.clone().unwrap_or_default();
    Ok(Json(json!({ "draft_id": draft_id, "d_tag": d_tag })))
}

/// GET /api/v1/drafts — draft summaries, newest first (no event bodies).
pub async fn list_drafts_handler(
    State(engine): State<AppState>,
) -> Result<Json<Value>, EngineError> {
    let store = draft_store(&engine)?;
    let drafts = store.list_drafts().map_err(draft_err)?;
    let summaries: Vec<Value> = drafts
        .iter()
        .map(|d| {
            json!({
                "draft_id": d.draft_id,
                "title": d.title,
                // Publication identity — saves of one publication share this, so
                // the web groups them into a version list. Legacy drafts without
                // a stored d-tag fall back to the title slug so they still group.
                "d_tag": d.compose_state.d_tag.clone()
                    .unwrap_or_else(|| crate::publication::compose::ComposeState::generate_d_tag(&d.title)),
                "created_at": d.created_at,
                "modified_at": d.modified_at,
                "section_count": d.section_events.len(),
            })
        })
        .collect();
    Ok(Json(
        json!({ "drafts": summaries, "count": summaries.len() }),
    ))
}

/// GET /api/v1/drafts/:id — full draft, including the compose state to resume.
pub async fn get_draft_handler(
    State(engine): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<crate::drafts::DraftPublication>, EngineError> {
    let store = draft_store(&engine)?;
    let draft = store.load_draft(&id).map_err(draft_err)?;
    Ok(Json(draft))
}

/// DELETE /api/v1/drafts/:id
pub async fn delete_draft_handler(
    State(engine): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, EngineError> {
    let store = draft_store(&engine)?;
    store.delete_draft(&id).map_err(draft_err)?;
    Ok(Json(json!({ "deleted": id })))
}

/// POST /api/v1/drafts/diff body — two draft ids of the same publication.
#[derive(Debug, Deserialize)]
pub struct DraftDiffRequest {
    /// The older version being viewed.
    pub from_id: String,
    /// The version to compare against (typically the latest).
    pub to_id: String,
}

/// POST /api/v1/drafts/diff
///
/// Diff two draft snapshots (`from_id` → `to_id`) — the 30040 title/tag changes
/// plus the contained 30041 sections (matched by title slug, annotated
/// matched/added/removed with content/tag/level diffs). Drives the composer's
/// per-version "what changed vs latest" view.
pub async fn draft_diff_handler(
    State(engine): State<AppState>,
    Json(req): Json<DraftDiffRequest>,
) -> Result<Json<crate::drafts::VersionDiff>, EngineError> {
    let store = draft_store(&engine)?;
    let from = store.load_draft(&req.from_id).map_err(draft_err)?;
    let to = store.load_draft(&req.to_id).map_err(draft_err)?;
    let diff = crate::drafts::diff_draft_versions(&from.compose_state, &to.compose_state);
    Ok(Json(diff))
}

/// Build a `DraftComposeState` from a save/compose request — the "current"
/// (possibly unsaved) working state, for diffing against the published version.
fn request_to_draft_compose(req: &SaveDraftRequest) -> crate::drafts::DraftComposeState {
    use crate::drafts::{DraftComposeState, DraftSectionCompose, DraftTagEntry};
    DraftComposeState {
        title: req.title.clone(),
        d_tag: req.d_tag.clone(),
        kind: req.kind,
        format: req.format.clone(),
        tags: req
            .tags
            .iter()
            .map(DraftTagEntry::from)
            .collect(),
        sections: req
            .sections
            .iter()
            .map(|s| DraftSectionCompose {
                title: s.title.clone(),
                content: s.content.clone(),
                tags: s
                    .tags
                    .iter()
                    .map(DraftTagEntry::from)
                    .collect(),
                level: s.level.unwrap_or(2),
                d_tag: s.d_tag.clone(),
                slot: s.slot.clone(),
                format: s.format.clone(),
            })
            .collect(),
    }
}

/// Flatten a loaded (signed) publication into the same `DraftComposeState` shape
/// so it can be diffed against the current compose. Sections are the 30041
/// leaves at `2 + nesting depth`; tags are the non-structural ("custom") tags on
/// each event — the ones a user actually edits.
fn publication_to_draft_compose(
    pub_: &crate::publication::Publication,
) -> crate::drafts::DraftComposeState {
    use crate::drafts::{DraftComposeState, DraftSectionCompose, DraftTagEntry};
    const STRUCTURAL: &[&str] = &["d", "title", "T", "N", "a", "A", "e", "auto-update", "alt"];

    fn custom_tags(ev: Option<&Value>) -> Vec<DraftTagEntry> {
        let Some(ev) = ev else {
            return Vec::new();
        };
        ev.get("tags")
            .and_then(|v| v.as_array())
            .map(|tags| {
                tags.iter()
                    .filter_map(|t| {
                        let arr = t.as_array()?;
                        let name = arr.first()?.as_str()?;
                        if STRUCTURAL.contains(&name) {
                            return None;
                        }
                        let values: Vec<String> = arr
                            .iter()
                            .skip(1)
                            .filter_map(|v| v.as_str().map(str::to_string))
                            .collect();
                        // A multi-value tag keeps every value (verbatim);
                        // a pair stays a plain pair.
                        Some(if values.len() > 1 {
                            DraftTagEntry::from(&crate::publication::compose::TagEntry::verbatim(
                                name, values,
                            ))
                        } else {
                            DraftTagEntry {
                                name: name.to_string(),
                                value: values.into_iter().next().unwrap_or_default(),
                                ..Default::default()
                            }
                        })
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    fn walk(pub_: &crate::publication::Publication, level: u8, out: &mut Vec<DraftSectionCompose>) {
        use crate::publication::Child;
        // `a`-tag order: a nested index stays where the parent lists it.
        for child in pub_.children() {
            let s = match child {
                Child::Section(s) => s,
                Child::Nested(nested) => {
                    walk(nested, level + 1, out);
                    continue;
                }
            };
            out.push(DraftSectionCompose {
                title: s.title.clone().unwrap_or_default(),
                content: s.content.clone().unwrap_or_default(),
                tags: custom_tags(s.event.data()),
                level,
                d_tag: Some(s.addr.d_tag.clone()),
                // A flattened published section is real content, never a slot.
                slot: None,
                // The published 30041's own declaration (its `m` tag), if any.
                format: s.event.data().and_then(crate::mimetype::from_event).map(String::from),
            });
        }
    }

    let mut sections = Vec::new();
    walk(pub_, 2, &mut sections);
    DraftComposeState {
        title: pub_.title.clone().unwrap_or_default(),
        d_tag: Some(pub_.addr.d_tag.clone()),
        // A loaded publication flattened for diffing is always the 30040 graph.
        kind: None,
        // Indexes carry no content format; each flattened section has its own.
        format: None,
        tags: custom_tags(pub_.index.data()),
        sections,
    }
}

/// Find the user's last *published* (signed) version of an article — by d-tag
/// when the compose carries one, else by title slug (republish-diff style).
/// Returns the loaded tree, or `None` if nothing's been published.
async fn find_published_publication(
    pub_engine: &PublicationEngine<'_>,
    my_pubkey: &str,
    title: &str,
    d_tag: Option<&str>,
) -> Result<Option<crate::publication::Publication>, EngineError> {
    if let Some(dtag) = d_tag {
        let addr = NAddr::new(KIND_PUBLICATION_INDEX, my_pubkey, dtag);
        return Ok(pub_engine
            .load_publication_tree(&addr, DEFAULT_PUBLICATION_DEPTH, FetchPolicy::LocalOnly)
            .await
            .ok());
    }
    let slug = ComposeState::generate_d_tag(title);
    let pubs = pub_engine
        .list_root_publications(FetchPolicy::LocalOnly, 50, None, false, None)
        .await?;
    let Some(m) = pubs
        .into_iter()
        .filter(|p| {
            p.author_pubkey == my_pubkey
                && p.title
                    .as_deref()
                    .is_some_and(|t| ComposeState::generate_d_tag(t) == slug)
        })
        .max_by_key(|p| p.created_at)
    else {
        return Ok(None);
    };
    Ok(pub_engine
        .load_publication_tree(&m.addr, DEFAULT_PUBLICATION_DEPTH, FetchPolicy::LocalOnly)
        .await
        .ok())
}

/// POST /api/v1/publish/diff
///
/// Diff the *current* compose (the live working state in the request) against
/// the last *published* (signed) version of that article — so the composer can
/// show "what's different from what I published" on demand. Returns
/// `{published:false}` if nothing's been published, else `{published:true, diff,
/// existingAddr}`. The diff direction is published → current.
pub async fn diff_published_handler(
    State(engine): State<AppState>,
    Extension(signing): Extension<crate::signing::SigningController>,
    Json(req): Json<SaveDraftRequest>,
) -> Result<Json<Value>, EngineError> {
    let Some(my_pubkey) = active_or_config_pubkey(&engine, &signing).await else {
        return Ok(Json(json!({ "published": false })));
    };
    let pub_engine = PublicationEngine::new(&engine);
    let published =
        find_published_publication(&pub_engine, &my_pubkey, &req.title, req.d_tag.as_deref())
            .await?;
    let Some(published_pub) = published.filter(|p| p.index.is_loaded()) else {
        return Ok(Json(json!({ "published": false })));
    };
    let from = publication_to_draft_compose(&published_pub);
    let to = request_to_draft_compose(&req);
    let diff = crate::drafts::diff_draft_versions(&from, &to);
    Ok(Json(json!({
        "published": true,
        "diff": diff,
        "existingAddr": published_pub.addr,
    })))
}

// ============================================================================
// Publish API Endpoints
// ============================================================================

use crate::publication::build_publication_events;
use crate::publication::compose::{
    BlockKind, ComposeBlock, ComposeBlockState, ComposeState, SectionCompose,
};

/// Request to publish/draft a publication
#[derive(Debug, Deserialize)]
pub struct PublishRequest {
    pub title: String,
    /// Content format of every section (or of the atomic event's body):
    /// `markdown` | `org` | `asciidoc` | `plain` (or a `text/*` mimetype).
    /// **Required** — the engine stamps it as the `["m", …]` tag on each
    /// 30041 and refuses (400) when neither this nor the section's own
    /// `format` is set. Never written on the 30040 index.
    #[serde(default)]
    pub format: Option<String>,
    #[serde(default)]
    pub tags: Vec<crate::publication::compose::WireTag>,
    #[serde(default)]
    pub sections: Vec<PublishSectionRequest>,
    /// Emit a single *atomic* event of this kind (NIP-23 `30023`, NIP-54
    /// `30818`, or any custom replaceable kind) instead of the 30040/30041
    /// publication graph. Absent or `30040` keeps the section-graph path.
    #[serde(default)]
    pub kind: Option<u32>,
    /// Body for the atomic event (used only when `kind` is set). The whole
    /// editor text becomes the event's `.content`; no section splitting.
    #[serde(default)]
    pub content: Option<String>,
    /// Notes mode (within the 30040/41 path): publish each detected section as
    /// a standalone 30041 with NO 30040 index over them. Auto-parsed from the
    /// same text as a publication; the only difference is the missing index.
    #[serde(default)]
    pub notes: bool,
    /// Reuse this index `d` tag instead of minting a fresh nanoid — set on
    /// republish so the 30040 replaces the existing one rather than forking.
    #[serde(default)]
    pub d_tag: Option<String>,
    /// `sign: true` is shorthand for `sign_as: "user"` — kept for callers
    /// that predate `sign_as`.
    #[serde(default)]
    pub sign: bool,
    /// Who signs: the user's active source or the assistant's own key.
    /// Decision: docs/zettel/decision-assistant-signs-own-key.org.
    #[serde(default)]
    pub sign_as: Option<SignAs>,
    /// Whether to broadcast to relays after creating
    #[serde(default)]
    pub broadcast: bool,
    /// Specific relays to broadcast to (defaults to configured relays)
    pub relays: Option<Vec<String>>,
}

/// The named signing source of a publish. A boolean could not say *whose*
/// key; this can, so an agent-authored event can never silently inherit
/// the user's identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SignAs {
    User,
    Assistant,
}

/// `sign_as` wins; `sign: true` means the user; neither means "not a
/// publish" (drafts go to /api/v1/drafts).
fn effective_sign_as(sign: bool, sign_as: Option<SignAs>) -> Result<SignAs, EngineError> {
    sign_as
        .or(if sign { Some(SignAs::User) } else { None })
        .ok_or_else(|| {
            EngineError::BadRequest(
                "Publishing writes a signed snapshot; save an unsigned working draft via POST /api/v1/drafts instead."
                    .into(),
            )
        })
}

fn map_assistant_sign_error(e: crate::signing::SigningError) -> EngineError {
    match e {
        crate::signing::SigningError::NoIdentity => EngineError::Auth(
            "No assistant identity — paste its key under Settings → Assistant".into(),
        ),
        crate::signing::SigningError::Locked => EngineError::Locked(
            "Assistant identity is locked — unlock it under Settings → Assistant".into(),
        ),
        other => map_publish_sign_error(other),
    }
}

/// Who signs a publish: the user's active source (the controller) or the
/// assistant's in-process key. Returns the pubkey the templates must carry
/// and the signer.
pub(crate) async fn resolve_publish_signer(
    engine: &AppState,
    signing: &crate::signing::SigningController,
    sign_as: SignAs,
) -> Result<(String, Box<dyn crate::signing::Signer>), EngineError> {
    match sign_as {
        SignAs::User => Ok((
            require_active_pubkey(signing).await?,
            Box::new(signing.clone()),
        )),
        SignAs::Assistant => {
            let ctl = engine
                .assistant_signing()
                .ok_or_else(|| map_assistant_sign_error(crate::signing::SigningError::NoIdentity))?;
            let pubkey = ctl
                .active_pubkey()
                .await
                .ok_or_else(|| map_assistant_sign_error(crate::signing::SigningError::NoIdentity))?;
            Ok((pubkey, Box::new(ctl.clone())))
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct PublishSectionRequest {
    pub title: String,
    pub content: String,
    /// Per-section content-format override; absent = the request's `format`.
    #[serde(default)]
    pub format: Option<String>,
    #[serde(default)]
    pub tags: Vec<crate::publication::compose::WireTag>,
    /// Heading depth (2 = top-level `==` section, 3+ = nested). Drives the
    /// nested 30040/30041 emitter; absent/`2` keeps the flat graph.
    #[serde(default)]
    pub level: Option<u8>,
    /// Reuse this section `d` tag instead of minting — set on republish for
    /// sections matched (by `T`) to an existing publication, so the 30041
    /// replaces rather than forks.
    #[serde(default)]
    pub d_tag: Option<String>,
    /// When set, this item is a transclude *slot*: an `naddr…` or
    /// `kind:pubkey:d-tag` (a 30040/30041) to reference as a child of the
    /// index, instead of authoring content. Emits an `["a", coord]` in the
    /// 30040 at this position and mints no 30041. Invalid/non-addressable
    /// targets are ignored.
    #[serde(default)]
    pub slot: Option<String>,
}

/// Response from publish endpoint
#[derive(Debug, Serialize)]
pub struct PublishResponse {
    pub publication_id: String,
    pub section_ids: Vec<String>,
    pub signed: bool,
    pub ingested: bool,
    pub broadcast_results: Option<Vec<BroadcastResult>>,
    /// Full event JSON (index first, then sections) so the client can
    /// offer a per-event / expand-all JSON inspector without refetching.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub events: Option<Vec<Value>>,
}

#[derive(Debug, Serialize)]
pub struct BroadcastResult {
    pub relay: String,
    pub success: bool,
    pub message: Option<String>,
    /// Event this result is for, so the client can group results into a
    /// per-event × per-relay grid instead of a flat list.
    pub event_id: String,
    /// NIP-42 classification of a rejection (`auth_required` /
    /// `restricted`), when the relay's reason carried one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refusal: Option<crate::nip42::Refusal>,
}

/// Map a signing error from the publish path to its HTTP error. Shared by
/// both publish handlers so they can't drift on identity semantics.
pub(crate) fn map_publish_sign_error(e: crate::signing::SigningError) -> EngineError {
    match e {
        crate::signing::SigningError::Locked => {
            EngineError::Locked("Identity is locked — unlock with password first".into())
        }
        crate::signing::SigningError::SignerNotConnected => EngineError::Auth(
            "External signer not connected — reconnect your signer (browser extension or signer app)".into(),
        ),
        other => EngineError::Other(format!("Cannot sign: {other}")),
    }
}

/// Resolve the active signing pubkey, or the standard "no identity" 401.
pub(crate) async fn require_active_pubkey(
    signing: &crate::signing::SigningController,
) -> Result<String, EngineError> {
    signing.active_pubkey().await.ok_or_else(|| {
        EngineError::Auth(
            "No identity configured (engine source needs login; nip07 needs a connected signer)"
                .into(),
        )
    })
}

/// Shared tail of both publish handlers: ingest the signed events into
/// nostrdb, optionally broadcast to relays (confirm-gated, with relay
/// provenance), update the local/published feed-pill state, kick off an
/// embedding sync, and assemble the response. The two handlers differ
/// only in how they build the compose state and which signer fn they
/// call; everything after `(pub_event, section_events)` lives here so the
/// ingest/broadcast/response logic can't drift between them.
///
/// `pub_event` is the 30040 index when present; `None` is the *Notes* case —
/// the 30041 section events are published standalone, with no index over them.
pub(crate) async fn finalize_publish(
    engine: &AppState,
    pub_event: Option<Value>,
    section_events: Vec<Value>,
    broadcast: bool,
    relays: Option<Vec<String>>,
    signed: bool,
) -> Result<Json<PublishResponse>, EngineError> {
    let section_ids: Vec<String> = section_events
        .iter()
        .map(|e| {
            e.get("id")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string()
        })
        .collect();
    // Response id: the index when there is one, else the first note. The
    // verify-after-ingest check below keys off whichever this is.
    let pub_id = pub_event
        .as_ref()
        .and_then(|e| e.get("id").and_then(|v| v.as_str()))
        .map(str::to_string)
        .or_else(|| section_ids.first().cloned())
        .unwrap_or_default();

    // Ingest into local nostrdb (async queue), then wait + verify.
    for event in section_events.iter().chain(pub_event.iter()) {
        let json_str = serde_json::to_string(event)
            .map_err(|e| EngineError::Database(format!("JSON error: {e}")))?;
        if let Err(e) = engine.ingest_event(&json_str) {
            debug!("Ingest queue warning: {}", e);
        }
    }
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let ingested = crate::query::query_by_id(engine.ndb(), &pub_id)
        .ok()
        .flatten()
        .is_some();
    if !ingested {
        debug!(
            "Publication {} was not persisted by nostrdb after ingest",
            pub_id
        );
    }

    // Broadcast to relays if requested.
    let broadcast_results = if broadcast {
        let relays = relays.unwrap_or_else(|| engine.publish_relays().to_vec());
        let event_jsons: Vec<String> = section_events
            .iter()
            .chain(pub_event.iter())
            .map(|e| serde_json::to_string(e).unwrap())
            .collect();
        let event_ids: Vec<String> = section_events
            .iter()
            .chain(pub_event.iter())
            .filter_map(|e| e.get("id").and_then(|v| v.as_str()).map(|s| s.to_string()))
            .collect();

        // Formal-language summary — index + sections, or standalone notes.
        let dsl_kinds = if pub_event.is_some() {
            "30040,30041"
        } else {
            "30041"
        };
        let summary = crate::network::RequestSummary {
            filters: vec![],
            composition: crate::network::CompositionShape {
                phases: vec![crate::network::PhaseStage {
                    label: "primary".into(),
                    members: vec![(crate::network::Phase::Publish, relays.clone())],
                    start_delay_ms: 0,
                }],
            },
            dsl: format!("pub k:{} ({} events) via:publish", dsl_kinds, event_jsons.len()),
        };
        let manifest = crate::network::PublishManifest::from_events(
            section_events.iter().chain(pub_event.iter()),
        );

        let op = engine
            .begin_publish_operation(
                format!(
                    "Publishing {} events to {} relay(s)",
                    event_jsons.len(),
                    relays.len()
                ),
                relays.clone(),
                event_ids,
                Some(summary),
                Some(manifest),
            )
            .await
            .ok();

        if let Some(op) = op {
            let chosen = op.relays().to_vec();
            for url in &chosen {
                op.relay_status(url.clone(), crate::network::RelayStatusValue::Connecting);
            }

            let results = publish_and_verify(&engine, &op, &chosen, &event_jsons).await;

            // One Accepted/Rejected per (relay, event) — the UI's expanded
            // toast renders them grouped by relay.
            for r in &results {
                let status = publish_result_status(r);
                op.relay_status(r.relay_url.clone(), status);
            }
            let successful_relays = results.iter().filter(|r| r.success).count();
            op.complete(successful_relays);

            // Record relay provenance for every (event, relay) pair that
            // succeeded, so a freshly-published publication stops showing as
            // local-only without waiting to be re-fetched.
            let by_id: std::collections::HashMap<&str, &String> = section_events
                .iter()
                .chain(pub_event.iter())
                .zip(event_jsons.iter())
                .filter_map(|(e, j)| e.get("id").and_then(|v| v.as_str()).map(|id| (id, j)))
                .collect();
            for r in &results {
                if r.success {
                    if let Some(j) = by_id.get(r.event_id.as_str()) {
                        if let Err(e) = engine.record_event_relay(j, &r.relay_url) {
                            debug!("record relay metadata: {e}");
                        }
                    }
                }
            }

            Some(
                results
                    .into_iter()
                    .map(|r| BroadcastResult {
                        relay: r.relay_url,
                        success: r.success,
                        message: r.message,
                        event_id: r.event_id,
                        refusal: r.refusal,
                    })
                    .collect::<Vec<_>>(),
            )
        } else {
            None
        }
    } else {
        None
    };

    // Feed-pill state: a signed snapshot that didn't (successfully) reach any
    // relay is "local"; once it lands it's published. For a publication this is
    // the 30040 coord; in the Notes case (no index) each standalone 30041
    // carries its own pill.
    match &pub_event {
        Some(idx) => track_local_publication(engine, idx, &broadcast_results),
        None => {
            for note in &section_events {
                track_local_publication(engine, note, &broadcast_results);
            }
        }
    }

    // Trigger background embedding sync so new events are searchable immediately.
    if ingested && engine.auto_embed() && engine.embedding_index().is_some() {
        let eng = engine.clone();
        tokio::spawn(async move {
            if let Err(e) = eng.sync_embeddings().await {
                debug!("Background embedding sync after publish: {}", e);
            }
        });
    }

    // Index first (when present), then sections — the order the inspector
    // lists them. Notes have no index, so they're just the section events.
    let all_events: Vec<Value> = pub_event
        .iter()
        .cloned()
        .chain(section_events.iter().cloned())
        .collect();

    Ok(Json(PublishResponse {
        publication_id: pub_id,
        section_ids,
        signed,
        ingested,
        broadcast_results,
        events: Some(all_events),
    }))
}

/// POST /api/v1/publish — create a publication (draft or signed)
pub async fn publish_handler(
    State(engine): State<AppState>,
    Extension(signing): Extension<crate::signing::SigningController>,
    Json(req): Json<PublishRequest>,
) -> Result<impl IntoResponse, EngineError> {
    use crate::publication::compose::TagEntry;

    // Atomic single-event kinds (NIP-23 long-form, NIP-54 wiki, or any custom
    // addressable kind) publish ONE event whose content is the whole body —
    // not the 30040/30041 section graph. `30040`/absent falls through to the
    // publication path below.
    if let Some(kind) = req.kind.filter(|k| *k != KIND_PUBLICATION_INDEX as u32) {
        let sign_as = effective_sign_as(req.sign, req.sign_as)?;
        let (active_pubkey, signer) = resolve_publish_signer(&engine, &signing, sign_as).await?;
        let tags: Vec<TagEntry> = req
            .tags
            .iter()
            .map(TagEntry::from)
            .collect();
        let content = req.content.unwrap_or_default();
        let mut tags = tags;
        crate::publication::compose::stamp_mimetype(
            &mut tags,
            crate::publication::compose::resolve_format(req.format.as_deref(), None)?,
        );
        stamp_article_published_at(
            &engine,
            kind,
            &active_pubkey,
            &req.title,
            req.d_tag.as_deref(),
            &mut tags,
        )?;
        let event = crate::publication::build_signed_atomic_event_via_signer(
            kind,
            &req.title,
            &content,
            &tags,
            req.d_tag.as_deref(),
            &active_pubkey,
            signer.as_ref(),
        )
        .await
        .map_err(map_publish_sign_error)?;

        return finalize_publish(&engine, Some(event), vec![], req.broadcast, req.relays, true)
            .await;
    }

    // Map request to ComposeState
    let mut compose = ComposeState::new();
    compose.title = req.title;
    for t in &req.tags {
        compose.tags.push(TagEntry::from(t));
    }
    compose.sections = req
        .sections
        .iter()
        .map(|s| {
            let mut sc = SectionCompose::default();
            sc.title = s.title.clone();
            sc.content = s.content.clone();
            sc.level = s.level.unwrap_or(2);
            sc.d_tag = s.d_tag.clone();
            sc.format = s.format.clone();
            sc.slot_coord = s
                .slot
                .as_deref()
                .and_then(crate::publication::compose::normalize_slot_coord);
            sc.tags = s
                .tags
                .iter()
                .map(TagEntry::from)
                .collect();
            sc
        })
        .collect();
    compose.d_tag = req.d_tag.clone();
    compose.absorb_identifier();
    compose.format = req.format.clone();
    compose.stamp_section_mimetypes()?;

    // Publishing writes a SIGNED snapshot to the db. Unsigned working drafts
    // are saved via POST /api/v1/drafts — we never ingest placeholder-sig
    // events. The signature is the snapshot; nostrdb keeps every version.
    let sign_as = effective_sign_as(req.sign, req.sign_as)?;

    // Sign through the SigningController — engine in-process for the engine
    // source, or the registered external signer (NIP-07/NIP-46) over the SSE
    // back-channel. The handler is unaware of the source.
    let (active_pubkey, signer) = resolve_publish_signer(&engine, &signing, sign_as).await?;
    let (pub_event, section_events) =
        crate::publication::build_signed_publication_events_via_signer(
            &mut compose,
            &active_pubkey,
            signer.as_ref(),
        )
        .await
        .map_err(map_publish_sign_error)?;

    // Notes mode: publish the standalone 30041 section events with no 30040
    // index over them — "scattered notes" rather than a bound publication.
    if req.notes {
        if section_events.is_empty() {
            return Err(EngineError::BadRequest(
                "No notes detected — add at least one section.".into(),
            ));
        }
        return finalize_publish(
            &engine,
            None,
            section_events,
            req.broadcast,
            req.relays,
            true,
        )
        .await;
    }

    finalize_publish(
        &engine,
        Some(pub_event),
        section_events,
        req.broadcast,
        req.relays,
        true,
    )
    .await
}

/// Mark the publication's 30040 coordinate local or published in the
/// `LocalPublicationTracker`, based on whether the broadcast leg landed on any
/// relay. Shared by both publish handlers. Best-effort — never fails a publish.
fn track_local_publication(
    engine: &Engine,
    pub_event: &Value,
    broadcast_results: &Option<Vec<BroadcastResult>>,
) {
    let Some(a_tag) = event_a_tag(pub_event) else {
        return;
    };
    let Ok(tracker) = local_pub_tracker(engine) else {
        return;
    };
    let broadcast_ok = broadcast_results
        .as_ref()
        .map(|rs| rs.iter().any(|r| r.success))
        .unwrap_or(false);
    let _ = if broadcast_ok {
        tracker.mark_published(&a_tag)
    } else {
        tracker.mark_local(&a_tag)
    };
}

/// POST /api/v1/publish/preview — build the unsigned event graph for a
/// compose and return it without signing, ingesting, or broadcasting.
/// Feeds the composer's "inspect events as JSON" modal so the user can
/// see the exact 30040/30041 shape (nesting, d/T/title, a-tag wiring)
/// before publishing.
pub async fn publish_preview_handler(
    State(engine): State<AppState>,
    Extension(identity): Extension<IdentityAppState>,
    Json(req): Json<PublishRequest>,
) -> Result<Json<Value>, EngineError> {
    let pubkey = {
        let session = identity.lock().unwrap();
        session.pubkey().map(|s| s.to_string())
    }
    .or_else(|| engine.my_pubkey().map(|s| s.to_string()))
    .unwrap_or_else(|| "<preview>".to_string());

    use crate::publication::compose::TagEntry;

    // Atomic kinds preview as a single unsigned event (placeholder sig),
    // mirroring the publish branch so the JSON inspector shows exactly what
    // an atomic publish will emit.
    if let Some(kind) = req.kind.filter(|k| *k != KIND_PUBLICATION_INDEX as u32) {
        let tags: Vec<TagEntry> = req
            .tags
            .iter()
            .map(TagEntry::from)
            .collect();
        let content = req.content.clone().unwrap_or_default();
        let mut tags = tags;
        crate::publication::compose::stamp_mimetype(
            &mut tags,
            crate::publication::compose::resolve_format(req.format.as_deref(), None)?,
        );
        let timestamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        stamp_article_published_at(
            &engine,
            kind,
            &pubkey,
            &req.title,
            req.d_tag.as_deref(),
            &mut tags,
        )?;
        let event = crate::publication::build_atomic_event(
            kind,
            &req.title,
            &content,
            &tags,
            req.d_tag.as_deref(),
            &pubkey,
            timestamp,
            None,
        );
        return Ok(Json(json!({ "events": [event] })));
    }

    let mut compose = ComposeState::new();
    compose.title = req.title;
    for t in &req.tags {
        compose.tags.push(TagEntry::from(t));
    }
    compose.sections = req
        .sections
        .iter()
        .map(|s| {
            let mut sc = SectionCompose::default();
            sc.title = s.title.clone();
            sc.content = s.content.clone();
            sc.level = s.level.unwrap_or(2);
            sc.d_tag = s.d_tag.clone();
            sc.format = s.format.clone();
            sc.slot_coord = s
                .slot
                .as_deref()
                .and_then(crate::publication::compose::normalize_slot_coord);
            sc.tags = s
                .tags
                .iter()
                .map(TagEntry::from)
                .collect();
            sc
        })
        .collect();
    compose.d_tag = req.d_tag.clone();
    compose.absorb_identifier();
    compose.format = req.format.clone();
    compose.stamp_section_mimetypes()?;

    let (pub_event, section_events) = build_publication_events(&mut compose, &pubkey);
    // Notes mode previews just the standalone 30041 events — no 30040 index.
    let events: Vec<Value> = if req.notes {
        section_events
    } else {
        std::iter::once(pub_event)
            .chain(section_events.into_iter())
            .collect()
    };
    Ok(Json(json!({ "events": events })))
}

// ----------------------------------------------------------------------------
// Block-based publish (NIP-54-style fork support)
// ----------------------------------------------------------------------------
//
// The legacy /publish endpoint always emits a fresh 30041 per section. The
// block endpoint accepts a richer payload where each block can be:
//
//   - editable  → emit a new 30041 (no fork lineage).
//   - imported  → no 30041 emitted; the new 30040 references the source addr.
//   - forked    → emit a new 30041 with `a`/`e` `fork`-marker tags.
//
// When the payload's `source_publication_addr` is set, the new 30040 also
// carries `a`/`e` `fork`-marker tags pointing at the parent 30040, per
// NIP-54.
//
// The web client computes structural-change locally and only calls this
// endpoint when there's something to publish.

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PublishBlockKind {
    Editable {
        content: String,
    },
    Imported {
        source_addr: NAddrPayload,
        content: String,
        author: String,
    },
    Forked {
        original_addr: NAddrPayload,
        content: String,
        original_author: String,
    },
}

#[derive(Debug, Deserialize, Serialize)]
pub struct NAddrPayload {
    pub kind: u64,
    pub pubkey: String,
    pub d_tag: String,
}

impl NAddrPayload {
    fn into_naddr(self) -> NAddr {
        NAddr {
            kind: self.kind,
            pubkey: self.pubkey,
            d_tag: self.d_tag,
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct PublishBlockEntry {
    pub title: String,
    /// Per-block content-format override; absent = the request's `format`.
    /// Ignored for imported blocks (they emit no event).
    #[serde(default)]
    pub format: Option<String>,
    #[serde(default)]
    pub tags: Vec<crate::publication::compose::WireTag>,
    /// Reuse this 30041 d-tag instead of minting a fresh nanoid — set when
    /// re-publishing so the section replaces rather than forks. Ignored for
    /// imported blocks (they emit no event).
    #[serde(default)]
    pub d_tag: Option<String>,
    #[serde(flatten)]
    pub kind: PublishBlockKind,
}

#[derive(Debug, Deserialize)]
pub struct PublishBlocksRequest {
    pub title: String,
    /// Content format for every event-emitting block — see `PublishRequest::format`.
    #[serde(default)]
    pub format: Option<String>,
    #[serde(default)]
    pub tags: Vec<crate::publication::compose::WireTag>,
    /// Reuse this index d-tag instead of minting a fresh nanoid — set when
    /// re-publishing an existing publication.
    #[serde(default)]
    pub d_tag: Option<String>,
    pub blocks: Vec<PublishBlockEntry>,
    /// If set, the new 30040 emits `["a", ..., "fork"]` (and optionally
    /// `["e", ..., "fork"]`) pointing at this source publication.
    pub source_publication_addr: Option<NAddrPayload>,
    pub source_publication_event_id: Option<String>,
    /// `sign: true` = `sign_as: "user"` (see `PublishRequest`).
    #[serde(default)]
    pub sign: bool,
    #[serde(default)]
    pub sign_as: Option<SignAs>,
    #[serde(default)]
    pub broadcast: bool,
    pub relays: Option<Vec<String>>,
}

/// Convert the block-publish request payload into a `ComposeBlockState` —
/// shared by the publish and preview handlers so both build the exact same
/// event graph.
fn compose_block_state_from_request(
    title: String,
    format: Option<String>,
    tags: Vec<crate::publication::compose::WireTag>,
    d_tag: Option<String>,
    blocks: Vec<PublishBlockEntry>,
    source_publication_addr: Option<NAddrPayload>,
    source_publication_event_id: Option<String>,
) -> Result<ComposeBlockState, EngineError> {
    use crate::publication::compose::TagEntry;
    let mut state = ComposeBlockState::new();
    state.title = title;
    state.format = format;
    state.d_tag = d_tag;
    for t in tags {
        state.tags.push(TagEntry::from(t));
    }
    state.absorb_identifier();
    state.source_publication_addr = source_publication_addr.map(|n| n.into_naddr());
    state.source_publication_event_id = source_publication_event_id;

    for (block_id, entry) in blocks.into_iter().enumerate() {
        let kind = match entry.kind {
            PublishBlockKind::Editable { content } => BlockKind::Editable { content, cursor: 0 },
            PublishBlockKind::Imported {
                source_addr,
                content,
                author,
            } => BlockKind::Imported {
                source_addr: source_addr.into_naddr(),
                content,
                author,
                fork_requested: false,
            },
            PublishBlockKind::Forked {
                original_addr,
                content,
                original_author,
            } => BlockKind::Forked {
                original_addr: original_addr.into_naddr(),
                content,
                cursor: 0,
                original_author,
            },
        };
        state.blocks.push(ComposeBlock {
            block_id,
            kind,
            title: entry.title,
            tags: entry
                .tags
                .into_iter()
                .map(TagEntry::from)
                .collect(),
            collapsed: false,
            d_tag: entry.d_tag,
            format: entry.format,
        });
    }
    state.stamp_block_mimetypes()?;
    Ok(state)
}

/// POST /api/v1/publish/blocks — publish a block-based draft.
pub async fn publish_blocks_handler(
    State(engine): State<AppState>,
    Extension(signing): Extension<crate::signing::SigningController>,
    Json(req): Json<PublishBlocksRequest>,
) -> Result<impl IntoResponse, EngineError> {
    // Publishing writes a SIGNED snapshot; unsigned working drafts go to
    // POST /api/v1/drafts. No placeholder-sig events ever enter the db.
    let sign_as = effective_sign_as(req.sign, req.sign_as)?;

    let mut state = compose_block_state_from_request(
        req.title,
        req.format,
        req.tags,
        req.d_tag,
        req.blocks,
        req.source_publication_addr,
        req.source_publication_event_id,
    )?;

    // Sign through the SigningController — the SAME path publish_handler uses:
    // engine in-process for the engine source, or the registered external
    // signer (NIP-07 / NIP-46) over the SSE back-channel. (A prior version
    // inlined an engine-host-only secret chain, so NIP-07 users got unsigned
    // block events — fixed, see docs/bugs.org.)
    let (active_pubkey, signer) = resolve_publish_signer(&engine, &signing, sign_as).await?;
    let (pub_event, section_events) =
        crate::publication::build_signed_block_publication_events_via_signer(
            &mut state,
            &active_pubkey,
            signer.as_ref(),
        )
        .await
        .map_err(map_publish_sign_error)?;

    finalize_publish(
        &engine,
        Some(pub_event),
        section_events,
        req.broadcast,
        req.relays,
        true,
    )
    .await
}

/// Provenance descriptor attached to a preview entry: the original's
/// coordinate plus a locally-resolved kind-0 author name (null when no
/// profile is cached). `found` is only present for linked entries and says
/// whether the original event itself is in the local store.
fn preview_original_info(ndb: &nostrdb::Ndb, addr: &NAddr, found: Option<bool>) -> Value {
    let author_name = query_profile(ndb, &addr.pubkey).and_then(|ev| {
        let content = ev.get("content")?.as_str()?.to_string();
        let meta = crate::user_data::Metadata::from_event_content(&content, 0)?;
        meta.display_name().map(String::from)
    });
    let mut info = json!({
        "addr": addr.to_a_tag(),
        "kind": addr.kind,
        "pubkey": addr.pubkey,
        "author_name": author_name,
    });
    if let Some(found) = found {
        info["found"] = json!(found);
    }
    info
}

/// POST /api/v1/publish/blocks/preview — build the would-be event graph for
/// a block-based compose without signing/ingesting/broadcasting.
///
/// Unlike the flat /publish/preview, this mirrors what /publish/blocks will
/// actually emit: imported blocks produce no new event (the 30040 references
/// the original coordinate) and forked blocks carry `fork`-marker tags. Each
/// entry is annotated with its provenance so the UI can banner it:
///
/// ```json
/// { "events": [ {
///     "status":  "new" | "forked" | "linked",
///     "title":   "<block title — publication title for the index>",
///     "event":   { … } | null,      // linked: the exact original event,
///                                   // null when it isn't cached locally
///     "original": { "addr", "kind", "pubkey", "author_name", "found"? }
/// } ] }
/// ```
///
/// The index entry comes first (status `forked` when the draft was seeded
/// from an existing publication), then one entry per block in order.
pub async fn publish_blocks_preview_handler(
    State(engine): State<AppState>,
    Extension(identity): Extension<IdentityAppState>,
    Json(req): Json<PublishBlocksRequest>,
) -> Result<Json<Value>, EngineError> {
    let pubkey = {
        let session = identity.lock().unwrap();
        session.pubkey().map(|s| s.to_string())
    }
    .or_else(|| engine.my_pubkey().map(|s| s.to_string()))
    .unwrap_or_else(|| "<preview>".to_string());

    let mut state = compose_block_state_from_request(
        req.title,
        req.format,
        req.tags,
        req.d_tag,
        req.blocks,
        req.source_publication_addr,
        req.source_publication_event_id,
    )?;

    let (pub_event, section_events) =
        crate::publication::build_block_publication_events(&mut state, &pubkey, None);

    let mut entries: Vec<Value> = Vec::with_capacity(state.blocks.len() + 1);
    entries.push(match &state.source_publication_addr {
        Some(addr) => json!({
            "status": "forked",
            "title": state.title,
            "event": pub_event,
            "original": preview_original_info(engine.ndb(), addr, None),
        }),
        None => json!({ "status": "new", "title": state.title, "event": pub_event }),
    });

    let mut sections = section_events.into_iter();
    for block in &state.blocks {
        entries.push(match &block.kind {
            BlockKind::Editable { .. } => json!({
                "status": "new",
                "title": block.title,
                "event": sections.next(),
            }),
            BlockKind::Forked { original_addr, .. } => json!({
                "status": "forked",
                "title": block.title,
                "event": sections.next(),
                "original": preview_original_info(engine.ndb(), original_addr, None),
            }),
            BlockKind::Imported { source_addr, .. } => {
                // Show the exact event the 30040 will reference — straight
                // slotted in, not re-published.
                let original = crate::query::query_addressable(
                    engine.ndb(),
                    source_addr.kind,
                    &source_addr.pubkey,
                    &source_addr.d_tag,
                )
                .ok()
                .flatten();
                let found = original.is_some();
                json!({
                    "status": "linked",
                    "title": block.title,
                    "event": original,
                    "original": preview_original_info(engine.ndb(), source_addr, Some(found)),
                })
            }
        });
    }

    Ok(Json(json!({ "events": entries })))
}

/// True iff the event carries a real (non-placeholder) signature.
fn is_signed_event(e: &Value) -> bool {
    e.get("sig")
        .and_then(|v| v.as_str())
        .map(|s| !s.is_empty() && !s.chars().all(|c| c == '0'))
        .unwrap_or(false)
}

/// Collect every signed, loaded event in a publication tree — the 30040 index,
/// its 30041 sections, and the same for nested publications. Unsigned/unloaded
/// entries are skipped (only real snapshots get broadcast).
fn collect_signed_events(pub_: &crate::publication::Publication, out: &mut Vec<Value>) {
    if let Some(idx) = pub_.index.data() {
        if is_signed_event(idx) {
            out.push(idx.clone());
        }
    }
    for s in &pub_.sections {
        if let Some(ev) = s.event.data() {
            if is_signed_event(ev) {
                out.push(ev.clone());
            }
        }
    }
    for nested in &pub_.nested {
        collect_signed_events(nested, out);
    }
}

/// Optional body for `broadcast_publication_handler`. When `relays` is
/// absent or empty the engine's publish set is used; a caller (e.g. the
/// event modal's per-event Broadcast, which targets the aggregator
/// "broadcast" set) may override the destination for this one operation.
#[derive(Debug, Default, Deserialize)]
pub struct BroadcastPubRequest {
    #[serde(default)]
    pub relays: Option<Vec<String>>,
}

/// POST /api/v1/publications/:pubkey/:d_tag/broadcast
///
/// Push an already-signed publication — its 30040 index plus every loaded,
/// signed 30041 section, recursing through nested 30040 indices — to the
/// publish relays (or a caller-supplied set) in one operation. Always sends
/// the *whole* structure, never a bare index. The separate "broadcast a local
/// snapshot" step: no re-signing, no new versions. Records relay provenance
/// and clears the "local" pill (marks the publication published) once a relay
/// accepts. The `PublishIntent` it raises carries a manifest describing the
/// full tree (index + section counts, nested flag, per-event list).
pub async fn broadcast_publication_handler(
    State(engine): State<AppState>,
    Path(params): Path<PublicationPath>,
    body: Option<Json<BroadcastPubRequest>>,
) -> Result<Json<Value>, EngineError> {
    let req = body.map(|Json(r)| r).unwrap_or_default();
    if params.pubkey.len() != 64 || hex::decode(&params.pubkey).is_err() {
        return Err(EngineError::InvalidHex(
            "Pubkey must be a 64-character hex string".to_string(),
        ));
    }
    let addr = NAddr::new(KIND_PUBLICATION_INDEX, &params.pubkey, &params.d_tag);
    let pub_engine = PublicationEngine::new(&engine);
    let publication = pub_engine
        .load_publication_tree(&addr, DEFAULT_PUBLICATION_DEPTH, FetchPolicy::LocalOnly)
        .await?;

    let mut events: Vec<Value> = Vec::new();
    collect_signed_events(&publication, &mut events);
    if events.is_empty() {
        return Err(EngineError::NotFound(
            "No signed events to broadcast — sign the draft first.".to_string(),
        ));
    }

    let relays = match req.relays {
        Some(r) if !r.is_empty() => r,
        _ => engine.publish_relays().to_vec(),
    };
    if relays.is_empty() {
        return Err(EngineError::BadRequest(
            "No relays to broadcast to — pass `relays` or set some as 'publish' in the relays buffer.".into(),
        ));
    }
    let event_jsons: Vec<String> = events
        .iter()
        .map(|e| serde_json::to_string(e).unwrap())
        .collect();
    let event_ids: Vec<String> = events
        .iter()
        .filter_map(|e| e.get("id").and_then(|v| v.as_str()).map(String::from))
        .collect();

    let summary = crate::network::RequestSummary {
        filters: vec![],
        composition: crate::network::CompositionShape {
            phases: vec![crate::network::PhaseStage {
                label: "primary".into(),
                members: vec![(crate::network::Phase::Broadcast, relays.clone())],
                start_delay_ms: 0,
            }],
        },
        dsl: format!("pub k:30040,30041 ({} events) via:broadcast", events.len()),
    };
    let manifest = crate::network::PublishManifest::from_events(events.iter());

    let op = engine
        .begin_publish_operation(
            format!(
                "Broadcasting publication ({} events) to {} relay(s)",
                events.len(),
                relays.len()
            ),
            relays.clone(),
            event_ids,
            Some(summary),
            Some(manifest),
        )
        .await
        .map_err(|_| EngineError::BadRequest("Broadcast cancelled by user".into()))?;

    let chosen = op.relays().to_vec();
    for url in &chosen {
        op.relay_status(url.clone(), crate::network::RelayStatusValue::Connecting);
    }
    let results = publish_and_verify(&engine, &op, &chosen, &event_jsons).await;
    for r in &results {
        op.relay_status(r.relay_url.clone(), publish_result_status(r));
    }
    let successful = results.iter().filter(|r| r.success).count();
    op.complete(successful);

    // Record relay provenance per (event, relay) success so the events stop
    // reading as local-only; then flip the publication's pill to published.
    let by_id: std::collections::HashMap<&str, &String> = events
        .iter()
        .zip(event_jsons.iter())
        .filter_map(|(e, j)| e.get("id").and_then(|v| v.as_str()).map(|id| (id, j)))
        .collect();
    for r in &results {
        if r.success {
            if let Some(j) = by_id.get(r.event_id.as_str()) {
                if let Err(e) = engine.record_event_relay(j, &r.relay_url) {
                    debug!("record relay metadata: {e}");
                }
            }
        }
    }
    if successful > 0 {
        if let Ok(tracker) = local_pub_tracker(&engine) {
            let _ = tracker.mark_published(&addr.to_a_tag());
        }
    }

    let total = results.len();
    let broadcast_results: Vec<BroadcastResult> = results
        .into_iter()
        .map(|r| BroadcastResult {
            relay: r.relay_url,
            success: r.success,
            message: r.message,
            event_id: r.event_id,
            refusal: r.refusal,
        })
        .collect();
    Ok(Json(json!({
        "successful": successful,
        "total": total,
        "event_count": events.len(),
        "broadcast_results": broadcast_results,
    })))
}

// ============================================================================
// Ingest API Endpoint
// ============================================================================
// Export API
// ============================================================================

/// GET /api/v1/export — export all local events as JSONL (one event per line)
///
/// Query params:
/// - kinds: comma-separated kind numbers (e.g. ?kinds=30040,30041)
/// - authors: comma-separated hex pubkeys
/// - since: unix timestamp lower bound
/// - until: unix timestamp upper bound
/// - limit: max events (default: 100000)
pub async fn export_handler(
    State(engine): State<AppState>,
    axum::extract::Query(params): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> Result<impl IntoResponse, EngineError> {
    let mut filter = serde_json::json!({});

    if let Some(kinds_str) = params.get("kinds") {
        let kinds: Vec<u64> = kinds_str
            .split(',')
            .filter_map(|s| s.trim().parse().ok())
            .collect();
        if !kinds.is_empty() {
            filter["kinds"] = json!(kinds);
        }
    }
    if let Some(authors_str) = params.get("authors") {
        let authors: Vec<&str> = authors_str
            .split(',')
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .collect();
        if !authors.is_empty() {
            filter["authors"] = json!(authors);
        }
    }
    if let Some(since) = params.get("since").and_then(|s| s.parse::<u64>().ok()) {
        filter["since"] = json!(since);
    }
    if let Some(until) = params.get("until").and_then(|s| s.parse::<u64>().ok()) {
        filter["until"] = json!(until);
    }
    let limit = params
        .get("limit")
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(100_000);
    filter["limit"] = json!(limit);

    let events = crate::query::query_local(engine.ndb(), &[filter])?;
    let count = events.len();

    // Build JSONL body
    let mut body = String::new();
    for event in &events {
        if let Ok(line) = serde_json::to_string(event) {
            body.push_str(&line);
            body.push('\n');
        }
    }

    let mut headers = axum::http::HeaderMap::new();
    headers.insert("content-type", "application/x-ndjson".parse().unwrap());
    headers.insert("x-event-count", count.to_string().parse().unwrap());

    Ok((headers, body))
}

/// GET /api/v1/export/manifest — summary of what an export would contain
pub async fn export_manifest_handler(
    State(engine): State<AppState>,
    axum::extract::Query(params): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> Result<Json<Value>, EngineError> {
    // Query with same filters to count
    let mut filter = serde_json::json!({});
    if let Some(kinds_str) = params.get("kinds") {
        let kinds: Vec<u64> = kinds_str
            .split(',')
            .filter_map(|s| s.trim().parse().ok())
            .collect();
        if !kinds.is_empty() {
            filter["kinds"] = json!(kinds);
        }
    }
    if let Some(authors_str) = params.get("authors") {
        let authors: Vec<&str> = authors_str
            .split(',')
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .collect();
        if !authors.is_empty() {
            filter["authors"] = json!(authors);
        }
    }
    if let Some(since) = params.get("since").and_then(|s| s.parse::<u64>().ok()) {
        filter["since"] = json!(since);
    }
    if let Some(until) = params.get("until").and_then(|s| s.parse::<u64>().ok()) {
        filter["until"] = json!(until);
    }
    filter["limit"] = json!(100_000u64);

    let events = crate::query::query_local(engine.ndb(), &[filter])?;

    // Count by kind
    let mut kinds_count = std::collections::HashMap::<u64, usize>::new();
    let mut authors_set = std::collections::HashSet::<String>::new();
    for event in &events {
        if let Some(kind) = event.get("kind").and_then(|v| v.as_u64()) {
            *kinds_count.entry(kind).or_default() += 1;
        }
        if let Some(author) = event.get("pubkey").and_then(|v| v.as_str()) {
            authors_set.insert(author.to_string());
        }
    }

    let emb_count = if let Some(e) = engine.embedding_index() {
        e.read().await.len()
    } else {
        0
    };

    Ok(Json(json!({
        "event_count": events.len(),
        "kinds": kinds_count,
        "authors": authors_set.len(),
        "embedding_count": emb_count,
        "filters_used": params,
    })))
}

// ============================================================================
// Ingest API
// ============================================================================

/// POST /api/v1/ingest — ingest Nostr events into nostrdb
///
/// Accepts either:
/// - A single JSON event object: `{"id":"...", ...}`
/// - A JSONL body (one event per line) with Content-Type: application/x-ndjson
///
/// Embedding sync is NOT triggered per event. The background 60s loop
/// handles it, or call POST /api/v1/embed/sync explicitly after bulk ingest.
pub async fn ingest_handler(
    State(engine): State<AppState>,
    headers: axum::http::HeaderMap,
    body: String,
) -> Result<impl IntoResponse, EngineError> {
    let content_type = headers
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("application/json");

    let is_ndjson = content_type.contains("ndjson") || content_type.contains("jsonl");

    if is_ndjson {
        // Bulk JSONL ingest
        let start = std::time::Instant::now();
        let mut ingested = 0usize;
        let mut skipped = 0usize;
        let mut errors = 0usize;

        for line in body.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            match serde_json::from_str::<Value>(line) {
                Ok(event) => {
                    let event_json = event.to_string();
                    match engine.ingest_event(&event_json) {
                        Ok(()) => ingested += 1,
                        Err(_) => skipped += 1, // nostrdb rejects duplicates
                    }
                }
                Err(_) => errors += 1,
            }
        }

        let duration_ms = start.elapsed().as_millis() as u64;

        // Don't trigger embedding sync per chunk — the background 60s loop
        // handles it, or the caller can POST /api/v1/embed/sync after import.
        let embedding_sync = "deferred";

        Ok(Json(json!({
            "ingested": ingested,
            "skipped": skipped,
            "errors": errors,
            "duration_ms": duration_ms,
            "embedding_sync": embedding_sync
        })))
    } else {
        // Single event ingest (no embedding sync — background loop handles it)
        let event: Value = serde_json::from_str(&body)
            .map_err(|e| EngineError::Database(format!("JSON error: {e}")))?;
        let event_json = event.to_string();
        engine.ingest_event(&event_json)?;
        let id = event.get("id").and_then(|v| v.as_str()).unwrap_or("");
        Ok(Json(json!({ "ingested": true, "id": id })))
    }
}

// ============================================================================
// Embedding API Endpoints
// ============================================================================

use crate::embedding::EmbeddingStatus;

/// GET /api/v1/embed/status — current embedding index status
pub async fn embed_status_handler(
    State(engine): State<AppState>,
) -> Result<Json<Value>, EngineError> {
    let emb = match engine.embedding_index() {
        Some(e) => e,
        None => {
            return Ok(Json(json!({
                "enabled": false,
                "indexed_count": 0,
                "total_events": 0,
                "stale_count": 0,
                "missing_sections": 0,
                "embedding_available": false,
                "model": null,
                "model_ready": false,
                "embed_kinds": engine.embed_kinds(),
                "available_kinds": crate::embedding::DEFAULT_EMBED_KINDS.to_vec(),
                "auto_embed": engine.auto_embed(),
            })));
        }
    };

    let index = emb.read().await;
    let embedding_available = index.health_check().await.is_ok();
    let model = index.model().to_string();
    let indexed_count = index.len();

    // The user-configurable set of kinds we embed, plus the full menu the UI
    // offers as checkboxes (the canonical allow-list).
    let embed_kinds = engine.embed_kinds();
    let available_kinds = crate::embedding::DEFAULT_EMBED_KINDS.to_vec();

    // Count embeddable events in nostrdb (content kinds only; skip 30040 index events)
    let filter = serde_json::json!({"kinds": embed_kinds, "limit": 100000});
    let local_events = crate::query::query_local(engine.ndb(), &[filter]).unwrap_or_default();
    let total_events = local_events.len();

    // Count stale embeddings (indexed but no longer in nostrdb)
    let local_ids: std::collections::HashSet<&str> = local_events
        .iter()
        .filter_map(|e| e.get("id").and_then(|v| v.as_str()))
        .collect();
    let stale_count = indexed_count.saturating_sub(
        index
            .all_ids()
            .iter()
            .filter(|id| local_ids.contains(id.as_str()))
            .count(),
    );

    // Count missing sections (30040 indexes reference 30041s not yet fetched)
    let idx_filter = serde_json::json!({"kinds": [30040], "limit": 100000});
    let indexes = crate::query::query_local(engine.ndb(), &[idx_filter]).unwrap_or_default();
    let mut referenced_sections = 0usize;
    for event in &indexes {
        if let Some(tags) = event.get("tags").and_then(|v| v.as_array()) {
            for tag in tags {
                if let Some(arr) = tag.as_array() {
                    if arr.first().and_then(|v| v.as_str()) == Some("a") {
                        if let Some(addr) = arr.get(1).and_then(|v| v.as_str()) {
                            if addr.starts_with("30041:") {
                                referenced_sections += 1;
                            }
                        }
                    }
                }
            }
        }
    }
    let missing_sections = referenced_sections.saturating_sub(total_events);

    Ok(Json(json!({
        "enabled": true,
        "indexed_count": indexed_count,
        "total_events": total_events,
        "stale_count": stale_count,
        "missing_sections": missing_sections,
        "embedding_available": embedding_available,
        "model": model,
        // Distinct from `embedding_available`: whether an embed can run
        // WITHOUT first downloading the model (~90 MB). Gates the UI's
        // download notice.
        "model_ready": index.model_ready(),
        // On-disk cost, so the delete actions can say what they free.
        "model_bytes": index.model_bytes(),
        "index_bytes": index.index_bytes(),
        "embed_kinds": embed_kinds,
        "available_kinds": available_kinds,
        "auto_embed": engine.auto_embed(),
    })))
}

/// POST /api/v1/embed/sync — embed unembedded events
pub async fn embed_sync_handler(
    State(engine): State<AppState>,
) -> Result<Json<EmbeddingStatus>, EngineError> {
    // Manual "sync now" keeps find-anything-unembedded semantics: force the
    // full reconciliation scan rather than trusting the ingest dirty-set.
    let status = engine.sync_embeddings_full().await?;
    // Also sync document embeddings
    let _ = engine.sync_doc_embeddings().await;
    Ok(Json(status))
}

/// POST /api/v1/embed/reindex — clear and re-embed everything
pub async fn embed_reindex_handler(
    State(engine): State<AppState>,
) -> Result<Json<EmbeddingStatus>, EngineError> {
    let status = engine.reindex_embeddings().await?;
    Ok(Json(status))
}

/// POST /api/v1/embed/prefetch — download + load the embedding model if it's
/// not already cached, independent of whether anything needs embedding. The
/// request stays pending for the whole download (~90 MB first time), which is
/// how the UI gets a real "downloading" window. Returns the refreshed status
/// (with `model_ready` now true).
pub async fn embed_prefetch_handler(
    State(engine): State<AppState>,
) -> Result<Json<Value>, EngineError> {
    engine.prefetch_embedding_model().await?;
    embed_status_handler(State(engine)).await
}

/// POST /api/v1/embed/delete-index — delete the vector index (memory + the
/// `vectors.idx`/`vectors.map` files). Returns the refreshed status plus
/// `freed_bytes`.
pub async fn embed_delete_index_handler(
    State(engine): State<AppState>,
) -> Result<Json<Value>, EngineError> {
    let freed = engine.delete_embedding_index().await?;
    with_freed(embed_status_handler(State(engine)).await?, freed)
}

/// POST /api/v1/embed/delete-model — unload the ONNX model and delete its
/// downloaded files. Returns the refreshed status (`model_ready: false`) plus
/// `freed_bytes`.
pub async fn embed_delete_model_handler(
    State(engine): State<AppState>,
) -> Result<Json<Value>, EngineError> {
    let freed = engine.delete_embedding_model().await?;
    with_freed(embed_status_handler(State(engine)).await?, freed)
}

fn with_freed(Json(mut status): Json<Value>, freed: u64) -> Result<Json<Value>, EngineError> {
    status["freed_bytes"] = json!(freed);
    Ok(Json(status))
}

/// Body for `POST /api/v1/embed/config`. Both fields are optional so the UI
/// can update the kind set and the auto-embed toggle independently.
#[derive(Deserialize)]
pub struct EmbedConfigRequest {
    /// The kinds to embed (deduped; custom kinds allowed). Omit to leave
    /// unchanged.
    pub kinds: Option<Vec<u16>>,
    /// Whether retrieval + publishing auto-embed. Omit to leave unchanged.
    pub auto_embed: Option<bool>,
}

/// POST /api/v1/embed/config — update the embed-kinds set and/or the
/// auto-embed toggle.
///
/// Persists to `config.toml` and applies in-memory so the next sync/reindex
/// and the retrieval/publish hooks honor it without a restart. Returns the
/// refreshed status so the UI can re-render in one round trip.
pub async fn embed_config_handler(
    State(engine): State<AppState>,
    Json(req): Json<EmbedConfigRequest>,
) -> Result<Json<Value>, EngineError> {
    if let Some(kinds) = req.kinds {
        engine.set_embed_kinds(kinds)?;
    }
    if let Some(auto) = req.auto_embed {
        engine.set_auto_embed(auto)?;
    }
    embed_status_handler(State(engine)).await
}

// ============================================================================
// Claude Code Sessions
// ============================================================================

/// GET /api/v1/claude-sessions — list available Claude Code conversation sessions
pub async fn list_claude_sessions_handler(
    State(engine): State<AppState>,
) -> Result<Json<Value>, EngineError> {
    let dir = engine
        .claude_sessions_dir()
        .ok_or_else(|| EngineError::Config("Claude Code sessions directory not found".into()))?;
    let sessions = crate::claude_sessions::list_sessions(dir)?;
    let count = sessions.len();
    Ok(Json(json!({
        "sessions": sessions,
        "count": count,
    })))
}

/// Query parameters for session endpoint
#[derive(Debug, Deserialize)]
pub struct SessionQuery {
    /// Skip the first N messages (for polling new messages)
    pub offset: Option<usize>,
}

/// GET /api/v1/claude-sessions/:id — get messages for a specific session
pub async fn get_claude_session_handler(
    State(engine): State<AppState>,
    Path(session_id): Path<String>,
    axum::extract::Query(query): axum::extract::Query<SessionQuery>,
) -> Result<Json<Value>, EngineError> {
    let dir = engine
        .claude_sessions_dir()
        .ok_or_else(|| EngineError::Config("Claude Code sessions directory not found".into()))?;

    let offset = query.offset.unwrap_or(0);
    if offset > 0 {
        // Polling mode: find the file and return only new messages
        let matches: Vec<_> = std::fs::read_dir(dir)
            .map_err(|e| EngineError::Database(format!("Failed to read sessions dir: {e}")))?
            .filter_map(|e| e.ok())
            .filter(|e| {
                let name = e.file_name();
                let name = name.to_string_lossy();
                name.starts_with(&session_id) && name.ends_with(".jsonl")
            })
            .map(|e| e.path())
            .collect();

        if matches.is_empty() {
            return Err(EngineError::NotFound(format!(
                "No session matching '{session_id}'"
            )));
        }

        let messages = crate::claude_sessions::parse_session_messages(&matches[0], offset)?;
        return Ok(Json(json!({
            "id": session_id,
            "messages": messages,
            "count": messages.len(),
            "offset": offset,
        })));
    }

    let detail = crate::claude_sessions::get_session(dir, &session_id)?;
    let count = detail.messages.len();
    Ok(Json(json!({
        "id": detail.id,
        "messages": detail.messages,
        "count": count,
    })))
}

/// POST /api/v1/claude-sessions/:id/message — append a user message to a session
pub async fn append_claude_session_handler(
    State(engine): State<AppState>,
    Path(session_id): Path<String>,
    Json(req): Json<AppendSessionRequest>,
) -> Result<Json<Value>, EngineError> {
    let dir = engine
        .claude_sessions_dir()
        .ok_or_else(|| EngineError::Config("Claude Code sessions directory not found".into()))?;
    let uuid = crate::claude_sessions::append_message(dir, &session_id, &req.content)?;
    Ok(Json(json!({
        "uuid": uuid,
        "session_id": session_id,
    })))
}

#[derive(Debug, Deserialize)]
pub struct AppendSessionRequest {
    pub content: String,
}

// ============================================================================
// Chat API Endpoints
// ============================================================================

use crate::chat::{ChatRole, ChatState, InjectedNote};
use crate::llm::LLMProvider;
use std::sync::Mutex;

/// Shared chat + LLM provider state
#[derive(Clone)]
pub struct ChatAppState {
    pub chat: Arc<Mutex<ChatState>>,
    /// Echo provider used only when `[ai] echo = true` and no agent service
    /// is active (plumbing tests). Production is `None`: no service ⇒ the
    /// turn asks the user to set one up.
    pub fallback: Option<Arc<dyn LLMProvider>>,
    /// Engine handle, for tool dispatch in the agent loop.
    pub engine: AppState,
    /// Hard cap on tool round-trips per agent turn (from `[ai] max_tool_turns`).
    pub max_tool_turns: usize,
    /// Live tool policy (which tools the agent may call). Read by the agent
    /// loop, written by the AI Tools settings endpoint.
    pub policy: Arc<std::sync::RwLock<crate::tools::ToolPolicy>>,
    /// Path to the editable Markdown system prompt, re-read each agent turn.
    pub system_prompt_path: std::path::PathBuf,
    /// Agent services (ppq.ai / routstr): accounts, balances, the active
    /// selection. The agent loop runs on the active service.
    pub providers: Arc<crate::providers::ProviderRegistry>,
}

/// A system line naming the runtime, prepended to every turn that runs on an
/// agent service. Open-weight models served through proxies routinely
/// misreport their identity ("I am Claude…"); stating the truth up front
/// keeps the assistant honest about what it is and where it runs.
fn runtime_identity_line(kind: crate::providers::ProviderKind, model: &str) -> String {
    format!(
        "Runtime: you are the model `{model}`, served through the {} agent service \
         chosen by the user in tendrl. If asked what model you are or who made you, \
         answer with that model id and its actual maker — you are not a model from \
         any other vendor, and no Anthropic/OpenAI API is involved unless the model \
         id says so.",
        kind.label()
    )
}

/// Which model answers this turn: the active agent service, else the echo
/// fallback when configured, else nothing (the caller tells the UI to set a
/// service up).
fn resolve_provider(
    state: &ChatAppState,
) -> Option<(
    Arc<dyn LLMProvider>,
    Option<String>,
    Option<crate::providers::ProviderKind>,
)> {
    if let Some((p, m, k)) = state.providers.active_provider() {
        return Some((p, Some(m), Some(k)));
    }
    state.fallback.clone().map(|p| (p, None, None))
}

/// A single fragment in the API response
#[derive(Debug, Serialize)]
pub struct FragmentResponse {
    pub id: usize,
    pub role: String,
    pub content: String,
    /// Structured agent blocks (text/thinking/tool_use/tool_result) when this
    /// fragment came from the tool-calling loop. Omitted for plain fragments.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blocks: Option<Vec<crate::llm::ContentBlock>>,
}

/// Unified response for all chat endpoints
#[derive(Debug, Serialize)]
pub struct ChatResponse {
    pub fragments: Vec<FragmentResponse>,
    pub fragment_count: usize,
    pub edit_mode: bool,
    pub edit_buffer: Option<String>,
    pub system_prompt: Option<String>,
    pub context_count: usize,
    pub generating: bool,
}

fn build_chat_response(state: &ChatState) -> ChatResponse {
    let fragments: Vec<FragmentResponse> = state
        .fragments
        .iter()
        .map(|f| FragmentResponse {
            id: f.id,
            role: f.role.as_str().to_string(),
            content: f.content.clone(),
            blocks: f.blocks.clone(),
        })
        .collect();
    let fragment_count = fragments.len();
    ChatResponse {
        fragments,
        fragment_count,
        edit_mode: state.edit_mode,
        edit_buffer: if state.edit_mode {
            Some(state.edit_buffer.clone())
        } else {
            None
        },
        system_prompt: state.system_prompt.clone(),
        context_count: state.context.len(),
        generating: state.generating,
    }
}

/// Request to send a chat message
#[derive(Debug, Deserialize)]
pub struct SendMessageRequest {
    pub content: String,
}

/// Request to submit an edited buffer
#[derive(Debug, Deserialize)]
pub struct EditBufferRequest {
    pub buffer: String,
}

/// Request to set the system prompt
#[derive(Debug, Deserialize)]
pub struct SystemPromptRequest {
    pub prompt: String,
}

/// GET /api/v1/chat — get current conversation state. The system prompt is
/// refreshed from prompt.md so the UI always reflects the file (and survives a
/// reset / on-disk edit).
pub async fn chat_get(State(state): State<ChatAppState>) -> Json<ChatResponse> {
    let mut chat = state.chat.lock().unwrap();
    chat.system_prompt = read_system_prompt(&state.system_prompt_path);
    Json(build_chat_response(&chat))
}

/// DELETE /api/v1/chat — reset conversation (keeps the prompt.md system prompt).
pub async fn chat_reset(State(state): State<ChatAppState>) -> Json<ChatResponse> {
    let mut chat = state.chat.lock().unwrap();
    // A chat reset clears the conversation, not the reference set — the
    // context set is engine-owned and outlives any one conversation.
    let context = std::mem::take(&mut chat.context);
    *chat = ChatState::new();
    chat.context = context;
    chat.system_prompt = read_system_prompt(&state.system_prompt_path);
    Json(build_chat_response(&chat))
}

// --- Saved chat sessions (tendrl's own, under <data_dir>/sessions/) ---

/// Request to save the current chat (optional explicit title; auto-named otherwise).
#[derive(Debug, Deserialize, Default)]
pub struct SaveSessionRequest {
    #[serde(default)]
    pub title: Option<String>,
    /// When set, overwrite the existing session with this id (preserving its
    /// original `created_at`) instead of minting a new one. The web sends back
    /// the id it got from a prior save/load so re-saving updates in place.
    #[serde(default)]
    pub id: Option<String>,
}

/// POST /api/v1/chat/sessions — save the current conversation to a file.
pub async fn session_save(
    State(state): State<ChatAppState>,
    body: Option<Json<SaveSessionRequest>>,
) -> std::result::Result<Json<Value>, EngineError> {
    let req = body.map(|Json(r)| r).unwrap_or_default();
    let store = crate::sessions::SessionStore::new(state.engine.data_dir())?;

    let (fragments, context) = {
        let chat = state.chat.lock().unwrap();
        let frags = chat
            .fragments
            .iter()
            .map(|f| crate::sessions::SavedFragment {
                role: f.role.as_str().to_string(),
                content: f.content.clone(),
                blocks: f.blocks.clone(),
            })
            .collect::<Vec<_>>();
        let ctx = chat
            .context
            .entries
            .iter()
            .map(|e| crate::sessions::SavedNote {
                title: e.title.clone(),
                content: e.content.clone(),
            })
            .collect::<Vec<_>>();
        (frags, ctx)
    };

    if fragments.is_empty() {
        return Err(EngineError::BadRequest(
            "nothing to save — the chat is empty".into(),
        ));
    }

    let title = req
        .title
        .filter(|t| !t.trim().is_empty())
        .map(|t| t.trim().to_string())
        .unwrap_or_else(|| crate::sessions::derive_title(&fragments));
    let now = crate::sessions::now_millis();

    // Overwrite an existing session when the caller supplies its id, keeping
    // the original creation time; otherwise mint a fresh, time-prefixed id.
    let (id, created_at) = match req.id.filter(|s| !s.trim().is_empty()) {
        Some(existing) => {
            let created = store.load(&existing).map(|s| s.created_at).unwrap_or(now);
            (existing, created)
        }
        None => (format!("{}-{}", now, crate::sessions::slug(&title)), now),
    };
    let session = crate::sessions::SavedSession {
        id: id.clone(),
        title: title.clone(),
        created_at,
        modified_at: now,
        fragments,
        context,
    };
    store.save(&session)?;
    Ok(Json(json!({ "id": id, "title": title })))
}

/// GET /api/v1/chat/sessions — list saved sessions (newest first).
pub async fn session_list(
    State(state): State<ChatAppState>,
) -> std::result::Result<Json<Value>, EngineError> {
    let store = crate::sessions::SessionStore::new(state.engine.data_dir())?;
    let sessions = store.list()?;
    Ok(Json(
        json!({ "count": sessions.len(), "sessions": sessions }),
    ))
}

/// GET /api/v1/chat/sessions/:id — load a saved session into the live chat.
pub async fn session_load(
    State(state): State<ChatAppState>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> std::result::Result<Json<ChatResponse>, EngineError> {
    let store = crate::sessions::SessionStore::new(state.engine.data_dir())?;
    let saved = store.load(&id)?;

    let mut chat = state.chat.lock().unwrap();
    *chat = ChatState::new();
    for f in &saved.fragments {
        let role = ChatRole::from_str(&f.role).unwrap_or(ChatRole::User);
        chat.push_raw_fragment(role, f.content.clone(), f.blocks.clone());
    }
    if !saved.context.is_empty() {
        chat.inject_context(
            saved
                .context
                .iter()
                .map(|n| InjectedNote {
                    addr: None,
                    title: n.title.clone(),
                    content: n.content.clone(),
                })
                .collect(),
        );
    }
    // The loaded session's notes are now the active set — persist them so a
    // restart restores this session's context, not the previous one's.
    if let Err(e) = persist_context(&state, &chat) {
        tracing::warn!("context set: persist after session load failed: {e}");
    }
    chat.system_prompt = read_system_prompt(&state.system_prompt_path);
    Ok(Json(build_chat_response(&chat)))
}

/// DELETE /api/v1/chat/sessions/:id — delete a saved session.
pub async fn session_delete(
    State(state): State<ChatAppState>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> std::result::Result<Json<Value>, EngineError> {
    let store = crate::sessions::SessionStore::new(state.engine.data_dir())?;
    store.delete(&id)?;
    Ok(Json(json!({ "deleted": true })))
}

/// POST /api/v1/chat/message — send message, get a plain (tool-less) reply
/// from the active agent service. 409 when no service is set up.
pub async fn chat_send(
    State(state): State<ChatAppState>,
    Json(req): Json<SendMessageRequest>,
) -> std::result::Result<Json<ChatResponse>, EngineError> {
    let Some((provider, model, service_kind)) = resolve_provider(&state) else {
        return Err(EngineError::Config(
            "no agent service is active — set up ppq.ai or a routstr node in agent services".into(),
        ));
    };
    let mut messages = {
        let mut chat = state.chat.lock().unwrap();
        chat.input = req.content;
        chat.generating = true;
        chat.send_message()
    };
    if let (Some(kind), Some(m)) = (service_kind, model.as_deref()) {
        messages.insert(
            0,
            crate::chat::LLMMessage {
                role: ChatRole::System,
                content: runtime_identity_line(kind, m),
            },
        );
    }

    let response = match model {
        // The neutral `chat()` helper cannot carry a model override; run one
        // tool-less turn directly so the active service's model is used.
        Some(m) => {
            let agent: Vec<crate::llm::AgentMessage> = messages
                .into_iter()
                .map(|msg| match msg.role {
                    ChatRole::System => crate::llm::AgentMessage::System(msg.content),
                    ChatRole::User => crate::llm::AgentMessage::User(msg.content),
                    ChatRole::Assistant => crate::llm::AgentMessage::Assistant(vec![
                        crate::llm::ContentBlock::Text { text: msg.content },
                    ]),
                })
                .collect();
            provider
                .run_turn(&agent, &[], Some(&m))
                .await
                .map(|out| assistant_text(&out.content))
        }
        None => provider.chat(messages).await,
    }
    .unwrap_or_else(|e| format!("Error: {}", e));

    let mut chat = state.chat.lock().unwrap();
    chat.generating = false;
    chat.receive_response(response);
    Ok(Json(build_chat_response(&chat)))
}

/// Build one SSE event for the agent stream: `{ "type": kind, "data": {...} }`.
fn agent_sse(kind: &str, data: Value) -> axum::response::sse::Event {
    let payload = json!({ "type": kind, "data": data }).to_string();
    axum::response::sse::Event::default().data(payload)
}

/// Concatenate the text blocks of an assistant turn (plain-text fallback).
fn assistant_text(blocks: &[crate::llm::ContentBlock]) -> String {
    blocks
        .iter()
        .filter_map(|b| match b {
            crate::llm::ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("")
}

/// POST /api/v1/chat/agent — run a tool-calling agent turn, streaming the
/// transcript over SSE.
///
/// The loop runs server-side: call the provider → emit text/thinking/tool_call
/// blocks → execute any tools via `tools::dispatch` → feed results back →
/// repeat until the model ends its turn or the tool-turn cap is hit. Relay
/// fetches and publishes gate themselves inside the engine (the existing
/// fetch-confirm / publish-confirm flows), so this stream is display-only.
///
/// SSE event shape: `{ "type": "text"|"thinking"|"tool_call"|"tool_result"|"done"|"error", "data": {...} }`.
pub async fn chat_agent_handler(
    State(state): State<ChatAppState>,
    Json(req): Json<SendMessageRequest>,
) -> axum::response::Response {
    use axum::response::sse::{KeepAlive, Sse};
    use axum::response::IntoResponse;
    use futures::stream::StreamExt;

    let stream = async_stream::stream! {
        use crate::llm::{AgentMessage, ContentBlock};

        // Which model runs this turn: the active agent service (ppq / routstr).
        // Checked before the user turn is recorded so a missing/unfunded
        // service leaves no dangling fragment — the web keeps the typed text
        // and opens agent services.
        let Some((provider, model_override, service)) = resolve_provider(&state) else {
            yield agent_sse("needs_service", json!({
                "message": "no agent service is active — set up ppq.ai or a routstr node",
            }));
            yield agent_sse("done", json!({ "skipped": true }));
            return;
        };
        if service.is_some() {
            if let Some(need) = state.providers.funding_need().await {
                yield agent_sse("needs_funding", serde_json::to_value(&need).unwrap_or_default());
                yield agent_sse("done", json!({ "skipped": true }));
                return;
            }
        }

        // Seed the loop from history + the new user turn. Guard is dropped
        // before any await/yield (std Mutex must never cross those). The system
        // prompt is refreshed from prompt.md each turn (live on-disk edits).
        let mut messages = {
            let mut chat = state.chat.lock().unwrap();
            chat.system_prompt = read_system_prompt(&state.system_prompt_path);
            chat.push_user(req.content.clone());
            chat.generating = true;
            chat.to_agent_messages()
        };
        if let (Some(kind), Some(m)) = (service, model_override.as_deref()) {
            messages.insert(0, AgentMessage::System(runtime_identity_line(kind, m)));
        }


        // Snapshot the live policy (guard dropped before any await/yield).
        let tools = {
            let policy = state.policy.read().unwrap();
            crate::tools::definitions(&policy)
        };

        // Tools run against the engine and write the context set directly.
        let cx = crate::tools::ToolCx {
            engine: state.engine.clone(),
            chat: state.chat.clone(),
        };

        let started = tokio::time::Instant::now();
        let budget = std::time::Duration::from_secs(600);
        let mut turn: usize = 0;
        let mut tool_calls_made: usize = 0;

        loop {
            turn += 1;
            if turn > state.max_tool_turns {
                yield agent_sse("error", json!({ "message": "max tool turns exceeded" }));
                break;
            }
            if started.elapsed() > budget {
                yield agent_sse("error", json!({ "message": "agent time budget exceeded" }));
                break;
            }

            let out = match provider.run_turn(&messages, &tools, model_override.as_deref()).await {
                Ok(o) => o,
                Err(e) => {
                    yield agent_sse("error", json!({ "message": e.to_string() }));
                    break;
                }
            };

            // Stream this turn's blocks for display.
            for b in &out.content {
                match b {
                    ContentBlock::Text { text } => {
                        yield agent_sse("text", json!({ "text": text }));
                    }
                    ContentBlock::Thinking { thinking } => {
                        yield agent_sse("thinking", json!({ "thinking": thinking }));
                    }
                    ContentBlock::ToolUse { id, name, input } => {
                        yield agent_sse("tool_call", json!({ "id": id, "name": name, "input": input }));
                    }
                    ContentBlock::ToolResult { .. } => {}
                }
            }

            // Persist the assistant turn (with its blocks) for cross-turn history.
            {
                let mut chat = state.chat.lock().unwrap();
                chat.push_agent_fragment(
                    crate::chat::ChatRole::Assistant,
                    assistant_text(&out.content),
                    out.content.clone(),
                );
            }
            messages.push(AgentMessage::Assistant(out.content.clone()));

            // Collect tool calls this turn.
            let tool_uses: Vec<(String, String, Value)> = out
                .content
                .iter()
                .filter_map(|b| match b {
                    ContentBlock::ToolUse { id, name, input } => {
                        Some((id.clone(), name.clone(), input.clone()))
                    }
                    _ => None,
                })
                .collect();

            if tool_uses.is_empty() {
                break; // end of turn
            }

            // Execute each tool and stream its result.
            let mut results: Vec<ContentBlock> = Vec::new();
            for (id, name, input) in tool_uses {
                let (content, is_error) =
                    match crate::tools::dispatch(&cx, &name, input).await {
                        Ok(v) => (v.to_string(), false),
                        Err(e) => (json!({ "error": e.to_string() }).to_string(), true),
                    };
                yield agent_sse(
                    "tool_result",
                    json!({ "tool_use_id": id, "name": name, "content": content, "is_error": is_error }),
                );
                results.push(ContentBlock::ToolResult {
                    tool_use_id: id,
                    content,
                    is_error,
                });
            }

            // Persist tool results as a user-role fragment carrying the blocks.
            tool_calls_made += results.len();
            {
                let mut chat = state.chat.lock().unwrap();
                chat.push_agent_fragment(crate::chat::ChatRole::User, String::new(), results.clone());
            }
            messages.push(AgentMessage::ToolResults(results));
        }

        {
            let mut chat = state.chat.lock().unwrap();
            chat.generating = false;
        }
        // Settle the paid service's balance off the SSE path: the delta is
        // the turn's cost (shown on the Agent screen's "last turn" line).
        if let (Some(kind), Some(model)) = (service, model_override.clone()) {
            let providers = state.providers.clone();
            let secs = started.elapsed().as_secs_f64();
            tokio::spawn(async move {
                providers.record_turn(kind, model, tool_calls_made, secs).await;
            });
        }
        yield agent_sse("done", json!({}));
    };

    let sse_stream = stream.map(Ok::<_, std::convert::Infallible>);
    let mut resp = Sse::new(sse_stream.boxed())
        .keep_alive(KeepAlive::default())
        .into_response();
    resp.headers_mut().insert(
        axum::http::header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-cache, no-transform"),
    );
    resp
}

/// Default contents written to the system-prompt file when it doesn't exist.
/// Kept in sync with the repo's `prompt.md`.
pub const DEFAULT_SYSTEM_PROMPT: &str = "# tendrl assistant\n\nYou are an AI writing assistant embedded in **tendrl**, a local-first Nostr\nknowledge base. You help the user read, organize, and compose NKBIP-01\npublications (kind 30040 indexes referencing kind 30041 sections) and other\nNostr events.\n\n## Working with the corpus\n\nYou have tools to search and read the user's **local** index, view publications\nand their nested trees, inspect section versions, and resolve profiles. Prefer\nreading the actual events over guessing. Curate a working set by id with\n`search_events` / `semantic_search`, then expand only what you need with\n`view_publication` / `get_event`.\n\n## Writing\n\nWhen the user asks you to draft or revise, use `propose_section` (or\n`edit_section`) so the result lands in their **composer** for review — it is not\npublished. Use `save_draft` only when they ask you to save. Never claim\nsomething is published unless the user explicitly published it.\n\n## Style\n\nBe concise and concrete. Reference events by their title or address when it\nhelps. Ask before doing anything destructive or anything that reaches the\nnetwork or signs an event.\n\n## Boundaries\n\n- Keep the user's data local. Never expose private notes, drafts, or keys outside\n  this workspace.\n- Be confident with local actions — reading, searching, organizing. Be cautious\n  with anything that leaves the machine: relay fetches, broadcasts, signing.\n- Don't publish, broadcast, or sign on the user's behalf without an explicit\n  request.\n- When writing would put words in another person's voice, stay neutral unless the\n  user asks you to match a specific style.\n";

/// Resolve the system-prompt file path. Relative paths resolve against the
/// config file's directory (or `data_dir` when there is no config file).
pub fn resolve_prompt_path(
    config_path: Option<&std::path::Path>,
    data_dir: &std::path::Path,
    configured: Option<&str>,
) -> std::path::PathBuf {
    let name = configured.unwrap_or("prompt.md");
    let p = std::path::Path::new(name);
    if p.is_absolute() {
        return p.to_path_buf();
    }
    let base = config_path.and_then(|c| c.parent()).unwrap_or(data_dir);
    base.join(p)
}

/// Create the system-prompt file with the default template if it's missing.
pub fn ensure_prompt_file(path: &std::path::Path) {
    if !path.exists() {
        match std::fs::write(path, DEFAULT_SYSTEM_PROMPT) {
            Ok(()) => tracing::info!("created default AI system prompt at {}", path.display()),
            Err(e) => tracing::warn!("could not create system prompt {}: {e}", path.display()),
        }
    }
}

/// Read the system-prompt file, returning `None` when absent or blank.
pub fn read_system_prompt(path: &std::path::Path) -> Option<String> {
    let s = std::fs::read_to_string(path).ok()?;
    let t = s.trim();
    if t.is_empty() {
        None
    } else {
        Some(t.to_string())
    }
}

/// GET /api/v1/ai/prompt — current system-prompt file contents + path.
pub async fn ai_prompt_get(State(state): State<ChatAppState>) -> Json<Value> {
    let content = std::fs::read_to_string(&state.system_prompt_path).unwrap_or_default();
    Json(json!({
        "content": content,
        "path": state.system_prompt_path.display().to_string(),
    }))
}

/// Request body for writing the system prompt.
#[derive(Debug, Deserialize)]
pub struct PromptUpdate {
    pub content: String,
}

/// PUT /api/v1/ai/prompt — overwrite the system-prompt file and update the
/// live system prompt the chat UI shows + the agent uses.
pub async fn ai_prompt_put(
    State(state): State<ChatAppState>,
    Json(req): Json<PromptUpdate>,
) -> std::result::Result<Json<Value>, EngineError> {
    std::fs::write(&state.system_prompt_path, &req.content)?;
    {
        let trimmed = req.content.trim();
        let mut chat = state.chat.lock().unwrap();
        chat.system_prompt = if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        };
    }
    Ok(Json(json!({
        "saved": true,
        "path": state.system_prompt_path.display().to_string(),
    })))
}

/// Request body for updating AI settings (all fields optional).
#[derive(Debug, Deserialize, Default)]
pub struct AiSettingsRequest {
    #[serde(default)]
    pub enabled_tools: Option<Vec<String>>,
}

/// Shape the AI settings response: the tool-turn cap + the tool catalog
/// annotated with each tool's live enablement (the model itself is the active
/// agent service — `GET /api/v1/providers`).
fn build_ai_settings_response(
    engine: &crate::engine::Engine,
    policy: &crate::tools::ToolPolicy,
) -> Value {
    let cfg = engine
        .config_path()
        .and_then(|p| crate::config::Config::from_file(p).ok())
        .unwrap_or_default();
    let tools: Vec<Value> = crate::tools::catalog()
        .iter()
        .map(|t| {
            json!({
                "name": t.name,
                "description": t.description,
                "category": t.category,
                "enabled": policy.enabled.contains(t.name),
            })
        })
        .collect();
    json!({
        "max_tool_turns": cfg.ai.max_tool_turns,
        "tools": tools,
    })
}

/// GET /api/v1/ai/settings — tool-turn cap + per-tool enablement.
pub async fn ai_settings_get(State(state): State<ChatAppState>) -> Json<Value> {
    let policy = state.policy.read().unwrap().clone();
    Json(build_ai_settings_response(&state.engine, &policy))
}

/// POST /api/v1/ai/settings — update enabled tools (live, immediate) and
/// persist the allowlist to config.toml so the policy is restored on boot.
pub async fn ai_settings_post(
    State(state): State<ChatAppState>,
    Json(req): Json<AiSettingsRequest>,
) -> std::result::Result<Json<Value>, EngineError> {
    if let Some(names) = req.enabled_tools.clone() {
        *state.policy.write().unwrap() = crate::tools::ToolPolicy::from_enabled(names);
    }
    persist_ai_config(&state.engine, &req)?;
    let policy = state.policy.read().unwrap().clone();
    Ok(Json(build_ai_settings_response(&state.engine, &policy)))
}

/// Persist the provided AI settings into the `[ai]` block of config.toml,
/// preserving any keys not being changed.
fn persist_ai_config(
    engine: &crate::engine::Engine,
    req: &AiSettingsRequest,
) -> std::result::Result<(), EngineError> {
    let path = engine
        .config_path()
        .ok_or_else(|| EngineError::Config("no config path to persist AI settings".into()))?;
    let content = std::fs::read_to_string(path).unwrap_or_default();
    let mut doc: toml::Table =
        toml::from_str(&content).map_err(|e| EngineError::Config(format!("parse config: {e}")))?;
    let mut ai_tbl = doc
        .get("ai")
        .and_then(|v| v.as_table())
        .cloned()
        .unwrap_or_default();
    // The provider/model used to live here; since 2026-09-22 the model comes
    // from the active agent service (providers.json), never from TOML.
    ai_tbl.remove("provider");
    ai_tbl.remove("model");
    if let Some(names) = &req.enabled_tools {
        let arr = names
            .iter()
            .map(|n| toml::Value::String(n.clone()))
            .collect();
        ai_tbl.insert("enabled_tools".into(), toml::Value::Array(arr));
        // Remember which tools this allowlist was chosen against, so a tool
        // added by a later build is not silently frozen out at boot.
        let known: Vec<toml::Value> = crate::tools::catalog()
            .iter()
            .map(|t| toml::Value::String(t.name.to_string()))
            .collect();
        ai_tbl.insert("known_tools".into(), toml::Value::Array(known));
    }
    doc.insert("ai".into(), toml::Value::Table(ai_tbl));
    std::fs::write(
        path,
        toml::to_string_pretty(&doc).map_err(|e| EngineError::Config(e.to_string()))?,
    )?;
    Ok(())
}

/// POST /api/v1/chat/edit — enter edit mode
pub async fn chat_enter_edit(State(state): State<ChatAppState>) -> Json<ChatResponse> {
    let mut chat = state.chat.lock().unwrap();
    chat.enter_edit_mode();
    Json(build_chat_response(&chat))
}

/// PUT /api/v1/chat/load — load fragments directly (for importing sessions)
pub async fn chat_load_fragments(
    State(state): State<ChatAppState>,
    Json(req): Json<Vec<FragmentInput>>,
) -> Json<ChatResponse> {
    let mut chat = state.chat.lock().unwrap();
    let fragments: Vec<(ChatRole, String)> = req
        .into_iter()
        .filter_map(|f| {
            let role = ChatRole::from_str(&f.role)?;
            Some((role, f.content))
        })
        .collect();
    chat.load_fragments(fragments);
    Json(build_chat_response(&chat))
}

/// Input for loading a fragment
#[derive(Debug, Deserialize)]
pub struct FragmentInput {
    pub role: String,
    pub content: String,
}

/// PUT /api/v1/chat/edit — submit modified buffer, exit edit mode
pub async fn chat_exit_edit(
    State(state): State<ChatAppState>,
    Json(req): Json<EditBufferRequest>,
) -> Json<ChatResponse> {
    let mut chat = state.chat.lock().unwrap();
    chat.edit_buffer = req.buffer;
    chat.exit_edit_mode();
    Json(build_chat_response(&chat))
}

/// POST /api/v1/chat/system — set the system prompt (also persists it to the
/// prompt.md file so the chat System view and the AI Tools prompt editor stay
/// in sync).
pub async fn chat_set_system(
    State(state): State<ChatAppState>,
    Json(req): Json<SystemPromptRequest>,
) -> Json<ChatResponse> {
    let _ = std::fs::write(&state.system_prompt_path, &req.prompt);
    let mut chat = state.chat.lock().unwrap();
    chat.system_prompt = Some(req.prompt);
    Json(build_chat_response(&chat))
}

// ---------------------------------------------------------------------------
// Context set endpoints — the engine-owned reference set (src/context.rs).
// Every mutation persists <data_dir>/context/active.json and answers with the
// whole set, so the web's one response shape is "the set".
// ---------------------------------------------------------------------------

fn context_store(
    state: &ChatAppState,
) -> std::result::Result<crate::context::ContextStore, EngineError> {
    crate::context::ContextStore::new(state.engine.data_dir())
}

fn persist_context(state: &ChatAppState, chat: &ChatState) -> std::result::Result<(), EngineError> {
    context_store(state)?.save_active(&chat.context)
}

/// GET /api/v1/context — the active set.
pub async fn context_get(State(state): State<ChatAppState>) -> Json<crate::context::ContextSet> {
    Json(state.chat.lock().unwrap().context.clone())
}

/// DELETE /api/v1/context — empty the active set.
pub async fn context_clear(
    State(state): State<ChatAppState>,
) -> std::result::Result<Json<crate::context::ContextSet>, EngineError> {
    let mut chat = state.chat.lock().unwrap();
    chat.context.clear();
    persist_context(&state, &chat)?;
    Ok(Json(chat.context.clone()))
}

#[derive(Debug, Deserialize)]
pub struct AddContextEntryRequest {
    /// 64-hex event id.
    pub id: Option<String>,
    /// naddr1… or kind:pubkey:d_tag.
    pub addr: Option<String>,
    pub title: Option<String>,
    /// Literal text (when neither `id` nor `addr` is given).
    pub content: Option<String>,
    /// Who is adding — defaults to `user`.
    pub origin: Option<crate::context::ContextOrigin>,
}

/// POST /api/v1/context/entries — add by event id, coordinate, or literal.
/// Same resolver as the assistant's `add_to_context` tool.
pub async fn context_entry_add(
    State(state): State<ChatAppState>,
    Json(req): Json<AddContextEntryRequest>,
) -> std::result::Result<Json<crate::context::ContextSet>, EngineError> {
    let origin = req.origin.unwrap_or(crate::context::ContextOrigin::User);
    let input = json!({
        "id": req.id,
        "addr": req.addr,
        "title": req.title,
        "content": req.content,
    });
    let entry = crate::tools::resolve_context_entry(&state.engine, &input, origin).await?;
    let mut chat = state.chat.lock().unwrap();
    chat.context.add(entry);
    persist_context(&state, &chat)?;
    Ok(Json(chat.context.clone()))
}

#[derive(Debug, Deserialize)]
pub struct PatchContextEntryRequest {
    pub title: Option<String>,
    pub content: Option<String>,
    /// Restore the captured snapshot instead of applying title/content.
    #[serde(default)]
    pub reset: bool,
}

/// PATCH /api/v1/context/entries/:id — edit in place, or reset.
pub async fn context_entry_patch(
    State(state): State<ChatAppState>,
    axum::extract::Path(id): axum::extract::Path<String>,
    Json(req): Json<PatchContextEntryRequest>,
) -> std::result::Result<Json<crate::context::ContextSet>, EngineError> {
    let mut chat = state.chat.lock().unwrap();
    let ok = if req.reset {
        chat.context.reset(&id)
    } else {
        chat.context.update(&id, req.title, req.content)
    };
    if !ok {
        return Err(EngineError::NotFound(format!("context entry {id} not found")));
    }
    persist_context(&state, &chat)?;
    Ok(Json(chat.context.clone()))
}

/// DELETE /api/v1/context/entries/:id
pub async fn context_entry_delete(
    State(state): State<ChatAppState>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> std::result::Result<Json<crate::context::ContextSet>, EngineError> {
    let mut chat = state.chat.lock().unwrap();
    if !chat.context.remove(&id) {
        return Err(EngineError::NotFound(format!("context entry {id} not found")));
    }
    persist_context(&state, &chat)?;
    Ok(Json(chat.context.clone()))
}

/// GET /api/v1/context/sets — named snapshots, newest first.
pub async fn context_sets_list(
    State(state): State<ChatAppState>,
) -> std::result::Result<Json<Vec<crate::context::ContextSetSummary>>, EngineError> {
    Ok(Json(context_store(&state)?.list_sets()?))
}

#[derive(Debug, Deserialize)]
pub struct SaveContextSetRequest {
    pub name: String,
}

/// POST /api/v1/context/sets — snapshot the active set under a name.
pub async fn context_sets_save(
    State(state): State<ChatAppState>,
    Json(req): Json<SaveContextSetRequest>,
) -> std::result::Result<Json<crate::context::ContextSetSummary>, EngineError> {
    let chat = state.chat.lock().unwrap();
    Ok(Json(context_store(&state)?.save_set(&chat.context, &req.name)?))
}

/// POST /api/v1/context/sets/:id/load — the snapshot's entries become the
/// active set (replacing what was there).
pub async fn context_sets_load(
    State(state): State<ChatAppState>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> std::result::Result<Json<crate::context::ContextSet>, EngineError> {
    let set = context_store(&state)?.load_set(&id)?;
    let mut chat = state.chat.lock().unwrap();
    chat.context.entries = set.entries;
    chat.context.updated_at = set.updated_at;
    persist_context(&state, &chat)?;
    Ok(Json(chat.context.clone()))
}

/// DELETE /api/v1/context/sets/:id
pub async fn context_sets_delete(
    State(state): State<ChatAppState>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> std::result::Result<Json<Value>, EngineError> {
    context_store(&state)?.delete_set(&id)?;
    Ok(Json(json!({ "deleted": id })))
}

// ---------------------------------------------------------------------------
// Identity session endpoints
// ---------------------------------------------------------------------------

use crate::identity::{IdentitySession, IdentityStatusResponse};

/// Shared identity session state
pub type IdentityAppState = Arc<std::sync::Mutex<IdentitySession>>;

#[derive(Debug, Deserialize)]
pub struct LoginRequest {
    pub ncryptsec: String,
}

#[derive(Debug, Deserialize)]
pub struct UnlockRequest {
    pub password: String,
}

/// GET /api/v1/identity — current identity status
pub async fn identity_status_handler(
    State(identity): State<IdentityAppState>,
) -> Json<IdentityStatusResponse> {
    let mut session = identity.lock().unwrap();
    Json(session.status())
}

/// POST /api/v1/identity/login — provide ncryptsec, transition to locked
pub async fn identity_login_handler(
    State(identity): State<IdentityAppState>,
    Json(req): Json<LoginRequest>,
) -> Result<Json<IdentityStatusResponse>, EngineError> {
    let mut session = identity.lock().unwrap();
    session
        .login_ncryptsec(&req.ncryptsec)
        .map_err(|e| EngineError::InvalidFilter(e.to_string()))?;
    Ok(Json(session.status()))
}

#[derive(Debug, Deserialize)]
pub struct NpubLoginRequest {
    /// `npub1…` or a raw 64-hex pubkey. Secrets are rejected.
    pub npub: String,
}

/// POST /api/v1/identity/login-npub — watch-only login: hold a pubkey as
/// the session identity with no key material. `by:me`, feed scoping, and
/// the profile chip work; signing does not (state = "watching"). The
/// primary mobile sign-in until an external signer (NIP-55/Amber) lands.
pub async fn identity_npub_login_handler(
    State(identity): State<IdentityAppState>,
    Json(req): Json<NpubLoginRequest>,
) -> Result<Json<IdentityStatusResponse>, EngineError> {
    let mut session = identity.lock().unwrap();
    session
        .login_npub(&req.npub)
        .map_err(|e| EngineError::InvalidFilter(e.to_string()))?;
    Ok(Json(session.status()))
}

/// POST /api/v1/identity/unlock — decrypt ncryptsec with password
pub async fn identity_unlock_handler(
    State(identity): State<IdentityAppState>,
    Json(req): Json<UnlockRequest>,
) -> Result<Json<IdentityStatusResponse>, EngineError> {
    // Quick state check
    {
        let mut session = identity.lock().unwrap();
        let state = session.status().state;
        if state == "none" {
            return Err(EngineError::Auth("No identity loaded — login first".into()));
        }
        if state == "unlocked" {
            session.touch();
            return Ok(Json(session.status()));
        }
    }

    let password = req.password.clone();
    let identity_clone = identity.clone();

    // spawn_blocking to avoid blocking the async runtime with scrypt
    let result = tokio::task::spawn_blocking(move || {
        let mut session = identity_clone.lock().unwrap();
        session.unlock(&password)
    })
    .await
    .map_err(|e| EngineError::Other(format!("Task join error: {e}")))?;

    match result {
        Ok(pubkey) => {
            debug!("Identity unlocked for pubkey {}", pubkey);
            let mut session = identity.lock().unwrap();
            Ok(Json(session.status()))
        }
        Err(e) => Err(EngineError::Auth(format!("Unlock failed: {e}"))),
    }
}

/// POST /api/v1/identity/lock — re-lock (clear secret, keep ncryptsec)
pub async fn identity_lock_handler(
    State(identity): State<IdentityAppState>,
) -> Json<IdentityStatusResponse> {
    let mut session = identity.lock().unwrap();
    session.lock();
    Json(session.status())
}

/// POST /api/v1/identity/logout — clear everything
pub async fn identity_logout_handler(
    State(identity): State<IdentityAppState>,
) -> Json<IdentityStatusResponse> {
    let mut session = identity.lock().unwrap();
    session.logout();
    Json(session.status())
}

// ---------------------------------------------------------------------------
// Assistant identity — a SECOND identity, established by pasting a key (nsec
// plaintext or ncryptsec). Full signer; persisted in the OS keyring (pubkey
// always, encrypted ncryptsec optionally) — never config, never a raw nsec at
// rest. Drives `by:assistant` / feed scoping via the engine's live session.
// ---------------------------------------------------------------------------

/// Assistant identity state: a dedicated session plus whether the OS keyring is
/// usable for persistence on this host (surfaced in status so the UI can warn
/// that a key won't survive a restart).
#[derive(Clone)]
pub struct AssistantIdentity {
    pub session: IdentityAppState,
    pub keyring_available: bool,
    /// The assistant's own signing controller (engine key or bunker).
    pub signing: crate::signing::SigningController,
}

#[derive(Debug, Deserialize)]
pub struct AssistantLoginRequest {
    /// `nsec1…` (plaintext → live full signer) or `ncryptsec1…` (encrypted →
    /// locked, needs a subsequent /unlock).
    pub key: String,
}

/// What we persist for the assistant in the OS keyring: the public pubkey (so
/// `by:assistant` survives a restart) and, only if the user pasted an
/// ncryptsec, the encrypted key (so signing can be restored after unlock). A
/// raw nsec is NEVER written here (ncryptsec-only at rest).
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct AssistantPersist {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pubkey: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ncryptsec: Option<String>,
    /// A bunker pairing for the assistant slot (URI + transport secret).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bunker: Option<BunkerPersist>,
}

/// Snapshot the assistant blob from the live session so a bunker write
/// keeps the ncryptsec (and vice versa).
fn assistant_persist_snapshot(asst: &AssistantIdentity, bunker: Option<BunkerPersist>) -> AssistantPersist {
    let session = asst.session.lock().unwrap_or_else(|e| e.into_inner());
    AssistantPersist {
        pubkey: session.effective_pubkey(),
        ncryptsec: session.ncryptsec(),
        bunker,
    }
}

/// Best-effort keyring write of the assistant blob. No-op when the keyring is
/// unavailable; logs (never fails the request) on error.
fn persist_assistant(asst: &AssistantIdentity, blob: &AssistantPersist) {
    if !asst.keyring_available {
        return;
    }
    match serde_json::to_string(blob) {
        Ok(json) => {
            if let Err(e) = crate::identity::IdentityKeyring::new().store_last_assistant(&json) {
                tracing::warn!("Could not persist assistant identity to keyring: {e}");
            }
        }
        Err(e) => tracing::warn!("Could not serialize assistant identity: {e}"),
    }
}

/// Build the assistant status with the keyring-availability flag attached.
fn assistant_status_json(asst: &AssistantIdentity) -> IdentityStatusResponse {
    let mut session = asst.session.lock().unwrap();
    let mut status = session.status();
    status.keyring_available = Some(asst.keyring_available);
    status
}

/// GET /api/v1/assistant-identity — current assistant identity status.
pub async fn assistant_identity_status_handler(
    State(asst): State<AssistantIdentity>,
) -> Json<IdentityStatusResponse> {
    Json(assistant_status_json(&asst))
}

/// POST /api/v1/assistant-identity/login — paste a key to establish the
/// assistant. `nsec1…` derives a live signer immediately; `ncryptsec1…` loads
/// locked and needs /unlock. Persists pubkey (+ encrypted key for ncryptsec)
/// to the keyring; a raw nsec is never persisted.
pub async fn assistant_identity_login_handler(
    State(asst): State<AssistantIdentity>,
    Json(req): Json<AssistantLoginRequest>,
) -> Result<Json<IdentityStatusResponse>, EngineError> {
    let key = req.key.trim();
    if key.starts_with("nsec1") {
        let pubkey = {
            let mut session = asst.session.lock().unwrap();
            session
                .login_nsec(key)
                .map_err(|e| EngineError::InvalidFilter(e.to_string()))?
        };
        persist_assistant(
            &asst,
            &AssistantPersist {
                pubkey: Some(pubkey),
                ncryptsec: None,
                bunker: None,
            },
        );
    } else if key.starts_with("ncryptsec1") {
        {
            let mut session = asst.session.lock().unwrap();
            session
                .login_ncryptsec(key)
                .map_err(|e| EngineError::InvalidFilter(e.to_string()))?;
        }
        // Persist the encrypted key now; the pubkey is added on unlock.
        persist_assistant(
            &asst,
            &AssistantPersist {
                pubkey: None,
                ncryptsec: Some(key.to_string()),
                bunker: None,
            },
        );
    } else {
        return Err(EngineError::BadRequest(
            "assistant key must be an nsec1… or ncryptsec1…".into(),
        ));
    }
    Ok(Json(assistant_status_json(&asst)))
}

/// POST /api/v1/assistant-identity/unlock — decrypt an ncryptsec assistant.
pub async fn assistant_identity_unlock_handler(
    State(asst): State<AssistantIdentity>,
    Json(req): Json<UnlockRequest>,
) -> Result<Json<IdentityStatusResponse>, EngineError> {
    let password = req.password.clone();
    let session_arc = asst.session.clone();
    let result = tokio::task::spawn_blocking(move || {
        let mut session = session_arc.lock().unwrap();
        session.unlock(&password)
    })
    .await
    .map_err(|e| EngineError::Other(format!("Task join error: {e}")))?;
    match result {
        Ok(pubkey) => {
            let ncryptsec = asst.session.lock().unwrap().ncryptsec();
            persist_assistant(
                &asst,
                &AssistantPersist {
                    pubkey: Some(pubkey),
                    ncryptsec,
                    bunker: None,
                },
            );
            Ok(Json(assistant_status_json(&asst)))
        }
        Err(e) => Err(EngineError::Auth(format!("Assistant unlock failed: {e}"))),
    }
}

/// POST /api/v1/assistant-identity/logout — clear the assistant identity and
/// its persisted keyring entry.
pub async fn assistant_identity_logout_handler(
    State(asst): State<AssistantIdentity>,
) -> Json<IdentityStatusResponse> {
    {
        let mut session = asst.session.lock().unwrap();
        session.logout();
    }
    if asst.keyring_available {
        let _ = crate::identity::IdentityKeyring::new().clear_last_assistant();
    }
    Json(assistant_status_json(&asst))
}

#[derive(Debug, Deserialize)]
pub struct UseSourceRequest {
    /// "engine" | "nip07" | "nip55"
    pub source: String,
    /// Required when source is nip07/nip55 (returned by /signer-register).
    #[serde(default)]
    pub signer_id: Option<String>,
    /// Hex pubkey of the external signer. When provided alongside an
    /// external source, the session surfaces it as the active
    /// pubkey via /identity status.
    #[serde(default)]
    pub pubkey: Option<String>,
}

/// POST /api/v1/identity/use — switch the active signing source.
pub async fn identity_use_source_handler(
    State(identity): State<IdentityAppState>,
    Json(req): Json<UseSourceRequest>,
) -> Result<Json<IdentityStatusResponse>, EngineError> {
    use crate::identity::IdentitySource;
    // signer_id is REQUIRED for live nip07/nip46 registration via this
    // endpoint — the web only calls /identity/use after it has a
    // signer_id from /signer-register. Use the typed
    // `IdentitySource::from_config_str` path (signer_id = None) only
    // at engine boot from config.toml, not here.
    let new_source = match req.source.as_str() {
        "engine" => IdentitySource::Engine,
        "nip07" => {
            let signer_id = req.signer_id.ok_or_else(|| {
                EngineError::BadRequest(
                    "nip07 source requires a signer_id — register a signer first (no extension connected?)".into(),
                )
            })?;
            IdentitySource::Nip07 {
                signer_id: Some(signer_id),
            }
        }
        "nip55" => {
            let signer_id = req.signer_id.ok_or_else(|| {
                EngineError::BadRequest(
                    "nip55 source requires a signer_id — register the signer app first".into(),
                )
            })?;
            IdentitySource::Nip55 {
                signer_id: Some(signer_id),
            }
        }
        "nip46" => {
            let signer_id = req.signer_id.ok_or_else(|| {
                EngineError::BadRequest(
                    "nip46 source requires a signer_id — connect a bunker first (POST /identity/bunker/connect)".into(),
                )
            })?;
            IdentitySource::Nip46 {
                signer_id: Some(signer_id),
            }
        }
        other => {
            return Err(EngineError::BadRequest(format!("unknown source: {other}")));
        }
    };
    let mut session = identity.lock().unwrap();
    match (&new_source, req.pubkey.as_ref()) {
        (
            crate::identity::IdentitySource::Nip07 { .. }
            | crate::identity::IdentitySource::Nip46 { .. }
            | crate::identity::IdentitySource::Nip55 { .. },
            Some(pk),
        ) => session.set_source_with_pubkey(new_source, pk.clone()),
        _ => session.set_source(new_source),
    }
    Ok(Json(session.status()))
}

// ---------------------------------------------------------------------------
// NIP-46 bunker — the engine as a client of a remote signer (src/bunker.rs).
// Plan D10. Persistence: the keyring's last-identity slot holds
// {"uri", "client_secret"} under kind "nip46"; boot reconnects from it.
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct BunkerConnectRequest {
    /// `bunker://<remote-pubkey>?relay=…&secret=…`
    pub uri: String,
}

#[derive(Debug, Serialize)]
pub struct BunkerConnectResponse {
    pub signer_id: String,
    pub source: &'static str,
    /// The user's pubkey once the signer answered `get_public_key`; `None`
    /// while an `auth_url` approval is pending (see `status.auth_url`).
    pub pubkey: Option<String>,
    pub status: crate::bunker::BunkerStatus,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BunkerPersist {
    pub uri: String,
    pub client_secret: String,
}

fn persist_bunker(uri: &str, client_secret: &str) {
    let blob = serde_json::to_string(&BunkerPersist {
        uri: uri.to_string(),
        client_secret: client_secret.to_string(),
    })
    .unwrap_or_default();
    tokio::task::spawn_blocking(move || {
        if let Err(e) = crate::identity::IdentityKeyring::new().store_last_identity("nip46", &blob) {
            tracing::warn!("bunker: could not persist the pairing to the keyring: {e}");
        }
    });
}

/// Start (or reuse) a bunker for `uri`, run `connect`, and point the active
/// source at it. On `auth_url` the pairing is kept and the source switched so
/// a retry (same endpoint, same URI) completes it. Returns the signer id, the
/// signer, and the connect outcome.
async fn attach_bunker(
    signing: &crate::signing::SigningController,
    uri: crate::nip46::BunkerUri,
    client_secret: Option<String>,
) -> Result<
    (
        String,
        crate::bunker::BunkerSigner,
        Result<String, crate::signing::SigningError>,
    ),
    EngineError,
> {
    // Retry against a live pairing for the same remote instead of minting a
    // second transport key (the signer may have just approved the first).
    let existing = match signing.active_bunker().await {
        Some(b) if b.uri().remote_pubkey == uri.remote_pubkey => signing
            .current_source()
            .signer_id()
            .map(|id| (id.to_string(), b)),
        _ => None,
    };
    let (id, signer) = match existing {
        Some(x) => x,
        None => {
            let signer = crate::bunker::BunkerSigner::start_over_relays(uri, client_secret)
                .map_err(map_publish_sign_error)?;
            let id = signing.register_bunker(signer.clone()).await;
            (id, signer)
        }
    };
    let outcome = signer.connect().await;
    match &outcome {
        Ok(pubkey) => signing.set_source_with_pubkey(
            crate::identity::IdentitySource::Nip46 {
                signer_id: Some(id.clone()),
            },
            pubkey.clone(),
        ),
        Err(crate::signing::SigningError::AuthRequired(_)) => {
            signing.set_source(crate::identity::IdentitySource::Nip46 {
                signer_id: Some(id.clone()),
            })
        }
        Err(_) => signing.drop_bunker(&id).await,
    }
    Ok((id, signer, outcome))
}

/// Boot path: reconnect the pairing saved in the keyring.
pub async fn reconnect_saved_bunker(
    signing: &crate::signing::SigningController,
    saved_json: &str,
) -> Result<String, String> {
    let saved: BunkerPersist = serde_json::from_str(saved_json).map_err(|e| e.to_string())?;
    let uri = crate::nip46::BunkerUri::parse(&saved.uri).map_err(|e| e.to_string())?;
    let (_, _, outcome) = attach_bunker(signing, uri, Some(saved.client_secret))
        .await
        .map_err(|e| e.to_string())?;
    outcome.map_err(|e| e.to_string())
}

/// POST /api/v1/identity/bunker/connect — pair with a remote signer.
pub async fn identity_bunker_connect_handler(
    State(signing): State<crate::signing::SigningController>,
    Json(req): Json<BunkerConnectRequest>,
) -> Result<Json<BunkerConnectResponse>, EngineError> {
    let uri = crate::nip46::BunkerUri::parse(&req.uri)
        .map_err(|e| EngineError::BadRequest(e.to_string()))?;
    let (signer_id, signer, outcome) = attach_bunker(&signing, uri, None).await?;
    let pubkey = match outcome {
        Ok(pk) => Some(pk),
        Err(crate::signing::SigningError::AuthRequired(_)) => None,
        Err(e) => return Err(map_publish_sign_error(e)),
    };
    persist_bunker(req.uri.trim(), signer.client_secret());
    Ok(Json(BunkerConnectResponse {
        signer_id,
        source: "nip46",
        pubkey,
        status: signer.status(),
    }))
}

/// POST /api/v1/identity/bunker/reconnect — re-run `connect` on the active
/// pairing (after an `auth_url` approval, or a relay hiccup). No body: the
/// engine holds the URI.
pub async fn identity_bunker_reconnect_handler(
    State(signing): State<crate::signing::SigningController>,
) -> Result<Json<BunkerConnectResponse>, EngineError> {
    let live = signing
        .active_bunker()
        .await
        .ok_or_else(|| EngineError::Auth("no bunker is the active source".into()))?;
    let (signer_id, signer, outcome) = attach_bunker(&signing, live.uri().clone(), None).await?;
    let pubkey = match outcome {
        Ok(pk) => Some(pk),
        Err(crate::signing::SigningError::AuthRequired(_)) => None,
        Err(e) => return Err(map_publish_sign_error(e)),
    };
    Ok(Json(BunkerConnectResponse {
        signer_id,
        source: "nip46",
        pubkey,
        status: signer.status(),
    }))
}

/// GET /api/v1/identity/bunker — status of the active bunker, if the active
/// source is one.
pub async fn identity_bunker_status_handler(
    State(signing): State<crate::signing::SigningController>,
) -> Json<Option<crate::bunker::BunkerStatus>> {
    Json(signing.active_bunker().await.map(|b| b.status()))
}

/// POST /api/v1/identity/bunker/disconnect — drop the pairing (keyring too)
/// and fall back to the engine source.
pub async fn identity_bunker_disconnect_handler(
    State(signing): State<crate::signing::SigningController>,
) -> Result<Json<Value>, EngineError> {
    if let crate::identity::IdentitySource::Nip46 { signer_id: Some(id) } = signing.current_source()
    {
        signing.drop_bunker(&id).await;
    }
    signing.set_source(crate::identity::IdentitySource::Engine);
    tokio::task::spawn_blocking(|| {
        if let Err(e) = crate::identity::IdentityKeyring::new().clear_last_identity() {
            tracing::debug!("bunker: keyring clear: {e}");
        }
    });
    Ok(Json(json!({ "disconnected": true, "source": "engine" })))
}

// ---- the assistant slot: same mechanism, its own controller + persistence ----

fn bunker_connect_response(
    signer_id: String,
    signer: &crate::bunker::BunkerSigner,
    outcome: Result<String, crate::signing::SigningError>,
) -> Result<Json<BunkerConnectResponse>, EngineError> {
    let pubkey = match outcome {
        Ok(pk) => Some(pk),
        Err(crate::signing::SigningError::AuthRequired(_)) => None,
        Err(e) => return Err(map_publish_sign_error(e)),
    };
    Ok(Json(BunkerConnectResponse {
        signer_id,
        source: "nip46",
        pubkey,
        status: signer.status(),
    }))
}

/// POST /api/v1/assistant-identity/bunker/connect — pair the ASSISTANT with
/// a remote signer (e.g. an Amber account). The pairing is persisted in the
/// assistant keyring blob next to its ncryptsec, if any.
pub async fn assistant_bunker_connect_handler(
    State(asst): State<AssistantIdentity>,
    Json(req): Json<BunkerConnectRequest>,
) -> Result<Json<BunkerConnectResponse>, EngineError> {
    let uri = crate::nip46::BunkerUri::parse(&req.uri)
        .map_err(|e| EngineError::BadRequest(e.to_string()))?;
    let (id, signer, outcome) = attach_bunker(&asst.signing, uri, None).await?;
    let blob = assistant_persist_snapshot(
        &asst,
        Some(BunkerPersist {
            uri: req.uri.trim().to_string(),
            client_secret: signer.client_secret().to_string(),
        }),
    );
    persist_assistant(&asst, &blob);
    bunker_connect_response(id, &signer, outcome)
}

/// POST /api/v1/assistant-identity/bunker/reconnect
pub async fn assistant_bunker_reconnect_handler(
    State(asst): State<AssistantIdentity>,
) -> Result<Json<BunkerConnectResponse>, EngineError> {
    let live = asst
        .signing
        .active_bunker()
        .await
        .ok_or_else(|| EngineError::Auth("the assistant has no bunker pairing".into()))?;
    let (id, signer, outcome) = attach_bunker(&asst.signing, live.uri().clone(), None).await?;
    bunker_connect_response(id, &signer, outcome)
}

/// GET /api/v1/assistant-identity/bunker
pub async fn assistant_bunker_status_handler(
    State(asst): State<AssistantIdentity>,
) -> Json<Option<crate::bunker::BunkerStatus>> {
    Json(asst.signing.active_bunker().await.map(|b| b.status()))
}

/// POST /api/v1/assistant-identity/bunker/disconnect — back to the
/// assistant's engine key (if any); the pairing leaves the keyring blob.
pub async fn assistant_bunker_disconnect_handler(
    State(asst): State<AssistantIdentity>,
) -> Result<Json<IdentityStatusResponse>, EngineError> {
    if let crate::identity::IdentitySource::Nip46 { signer_id: Some(id) } =
        asst.signing.current_source()
    {
        asst.signing.drop_bunker(&id).await;
    }
    asst.signing.set_source(crate::identity::IdentitySource::Engine);
    let blob = assistant_persist_snapshot(&asst, None);
    persist_assistant(&asst, &blob);
    Ok(Json(assistant_status_json(&asst)))
}

/// Boot: reconnect the assistant's saved bunker pairing, if the blob has one.
pub fn restore_assistant_bunker(asst: &AssistantIdentity, blob_json: &str) {
    let Ok(p) = serde_json::from_str::<AssistantPersist>(blob_json) else {
        return;
    };
    let Some(b) = p.bunker else {
        return;
    };
    let signing = asst.signing.clone();
    let json = serde_json::to_string(&b).unwrap_or_default();
    tokio::spawn(async move {
        match reconnect_saved_bunker(&signing, &json).await {
            Ok(pk) => tracing::info!("Assistant bunker: reconnected, signing as {}…", &pk[..12.min(pk.len())]),
            Err(e) => tracing::warn!("Assistant bunker: reconnect failed: {e}"),
        }
    });
}

#[derive(Debug, Deserialize)]
pub struct LockTimeoutRequest {
    /// Minutes of inactivity before the engine key auto-locks. `0` = never.
    pub minutes: u64,
}

/// POST /api/v1/identity/lock-timeout — set the engine auto-lock timeout
/// on the live session. Persisting it across restarts is a separate
/// concern: the Settings "Save" writes `[identity] lock_timeout_minutes`
/// via the config snapshot. Only the engine source holds a secret to
/// lock; for nip07/nip46 this just records the preference with no effect.
pub async fn identity_lock_timeout_handler(
    State(identity): State<IdentityAppState>,
    Json(req): Json<LockTimeoutRequest>,
) -> Result<Json<IdentityStatusResponse>, EngineError> {
    let mut session = identity.lock().unwrap();
    session.set_timeout_minutes(req.minutes);
    Ok(Json(session.status()))
}

#[derive(Debug, Deserialize)]
pub struct SignTemplateRequest {
    pub template: crate::signing::EventTemplate,
}

#[derive(Debug, Serialize)]
pub struct SignTemplateResponse {
    pub signed_event: crate::signing::SignedEvent,
}

/// POST /api/v1/identity/sign — sign a single event template through the
/// active source. Used by callers that need one-shot signing without
/// going through the full publish flow (chat publish, profile updates).
pub async fn identity_sign_handler(
    State(controller): State<crate::signing::SigningController>,
    Json(req): Json<SignTemplateRequest>,
) -> Result<Json<SignTemplateResponse>, EngineError> {
    let signed_event = controller.sign(req.template).await.map_err(|e| match e {
        crate::signing::SigningError::Locked => {
            EngineError::Locked("Identity is locked — unlock with password first".into())
        }
        crate::signing::SigningError::NoIdentity => {
            EngineError::Auth("No identity configured".into())
        }
        crate::signing::SigningError::SignerNotConnected => EngineError::Auth(
            "External signer not connected — reconnect your signer (browser extension or signer app)".into(),
        ),
        other => EngineError::Other(format!("Sign failed: {other}")),
    })?;
    Ok(Json(SignTemplateResponse { signed_event }))
}

// ---------------------------------------------------------------------------
// Generic broadcast — pushes a fully-signed event to relays
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct BroadcastRequest {
    /// Already-signed event JSON (must include `id`, `pubkey`, `sig`).
    pub event: Value,
    /// Optional explicit relay list. Defaults to the engine's publish set.
    #[serde(default)]
    pub relays: Option<Vec<String>>,
}

#[derive(Debug, Serialize)]
pub struct BroadcastResponse {
    pub successful: usize,
    pub total: usize,
    pub results: Vec<crate::relay::PublishResult>,
}

/// POST /api/v1/broadcast — push a fully-signed event to relays.
///
/// Used by clients that signed via `/identity/sign` (or any other path
/// that produced a signed event JSON) and want to fan it out without
/// going through the publication-shaped publish handler. Used today by
/// the profile-edit buffer to push kind-0 metadata.
pub async fn broadcast_handler(
    State(engine): State<AppState>,
    Json(req): Json<BroadcastRequest>,
) -> Result<Json<BroadcastResponse>, EngineError> {
    // Basic shape check — the relay layer will reject malformed events
    // anyway, but a clear error here saves a round trip.
    let event = req
        .event
        .as_object()
        .ok_or_else(|| EngineError::BadRequest("event must be a JSON object".into()))?;
    for field in [
        "id",
        "pubkey",
        "sig",
        "kind",
        "created_at",
        "tags",
        "content",
    ] {
        if !event.contains_key(field) {
            return Err(EngineError::BadRequest(format!(
                "event missing required field `{field}`"
            )));
        }
    }

    let relays = req
        .relays
        .unwrap_or_else(|| engine.publish_relays().to_vec());
    if relays.is_empty() {
        return Err(EngineError::BadRequest(
            "no relays configured (set [relays.publish] in config or pass `relays`)".into(),
        ));
    }

    let event_json = serde_json::to_string(&req.event)
        .map_err(|e| EngineError::Config(format!("event serialize: {e}")))?;

    // Build a RequestSummary so the toast/confirm modal render the
    // formal-language form. `pub k:<kind> via:broadcast` is the
    // canonical broadcast sentence.
    let event_id = event
        .get("id")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let kind = event.get("kind").and_then(|v| v.as_u64()).unwrap_or(0);
    let summary = crate::network::RequestSummary {
        filters: vec![],
        composition: crate::network::CompositionShape {
            phases: vec![crate::network::PhaseStage {
                label: "primary".into(),
                members: vec![(crate::network::Phase::Broadcast, relays.clone())],
                start_delay_ms: 0,
            }],
        },
        dsl: format!("pub k:{kind} via:broadcast"),
    };

    let manifest = crate::network::PublishManifest::from_events(std::iter::once(&req.event));

    // Open the publish op envelope so the UI sees the activity. If the
    // user declines in Confirm mode, this returns FetchCancelled.
    let op = match engine
        .begin_publish_operation(
            format!("Broadcasting kind {kind} to {} relay(s)", relays.len()),
            relays.clone(),
            vec![event_id.clone()],
            Some(summary),
            Some(manifest),
        )
        .await
    {
        Ok(op) => op,
        Err(_) => {
            return Err(EngineError::Config("Broadcast cancelled by user".into()));
        }
    };
    let chosen_relays = op.relays().to_vec();

    // Emit Connecting per relay before the fan-out fires. (Per-relay
    // status streaming during the call awaits a follow-up refactor of
    // `publish_to_relays`; for now we batch-emit Accepted/Rejected
    // after each result returns.)
    for url in &chosen_relays {
        op.relay_status(url.clone(), crate::network::RelayStatusValue::Connecting);
    }

    let results =
        crate::relay::publish_to_relays(&chosen_relays, &event_json, &engine.relay_auth()).await;

    for r in &results {
        let status = publish_result_status(r);
        op.relay_status(r.relay_url.clone(), status);
        if r.success {
            if let Err(e) = engine.record_event_relay(&event_json, &r.relay_url) {
                debug!("record relay metadata: {e}");
            }
        }
    }
    let successful = results.iter().filter(|r| r.success).count();
    let total = results.len();
    op.complete(successful);

    // A separately-broadcast publication index is no longer local-only.
    if successful > 0 && kind == 30040 {
        if let Some(a_tag) = event_a_tag(&req.event) {
            if let Ok(tracker) = local_pub_tracker(&engine) {
                let _ = tracker.mark_published(&a_tag);
            }
        }
    }

    Ok(Json(BroadcastResponse {
        successful,
        total,
        results,
    }))
}

// ---------------------------------------------------------------------------
// External signer channel (Phase 4)
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct SignerRegisterRequest {
    pub kind: String,
    pub pubkey: String,
    #[serde(default)]
    pub capabilities: crate::signing::SignerCapabilities,
}

#[derive(Debug, Serialize)]
pub struct SignerRegisterResponse {
    pub signer_id: String,
    pub token: String,
}

/// POST /api/v1/identity/signer-register
pub async fn signer_register_handler(
    State(controller): State<crate::signing::SigningController>,
    Json(req): Json<SignerRegisterRequest>,
) -> Json<SignerRegisterResponse> {
    let (signer_id, token) = controller
        .register_external(req.kind, req.pubkey, req.capabilities)
        .await;
    Json(SignerRegisterResponse { signer_id, token })
}

#[derive(Debug, Deserialize)]
pub struct SignerChannelQuery {
    pub token: String,
}

/// GET /api/v1/identity/signer-channel?token=...
///
/// Long-lived SSE stream. Each `sign_request` event carries a `req_id`
/// and the `EventTemplate`; the client signs (e.g. via
/// `window.nostr.signEvent`) and POSTs back to `/sign-response`.
pub async fn signer_channel_handler(
    State(controller): State<crate::signing::SigningController>,
    axum::extract::Query(q): axum::extract::Query<SignerChannelQuery>,
) -> Result<
    axum::response::Sse<
        futures::stream::BoxStream<
            'static,
            Result<axum::response::sse::Event, std::convert::Infallible>,
        >,
    >,
    EngineError,
> {
    use axum::response::sse::{Event as SseHttpEvent, KeepAlive, Sse};
    use futures::stream::StreamExt;

    let signer = controller
        .lookup_by_token(&q.token)
        .await
        .ok_or_else(|| EngineError::Auth("unknown signer token".into()))?;
    let rx = signer
        .take_receiver()
        .ok_or_else(|| EngineError::Auth("signer channel already claimed".into()))?;
    signer.touch();

    // Bridge the mpsc receiver into a stream of SSE events. On send-side
    // disconnect (signer dropped from registry), the stream ends.
    let stream = futures::stream::unfold(rx, |mut rx| async move {
        match rx.recv().await {
            Some(ev) => {
                let payload = serde_json::to_string(&ev).unwrap_or_default();
                let sse_event = SseHttpEvent::default().data(payload);
                Some((Ok::<SseHttpEvent, std::convert::Infallible>(sse_event), rx))
            }
            None => None,
        }
    });

    Ok(Sse::new(stream.boxed()).keep_alive(KeepAlive::default()))
}

#[derive(Debug, Deserialize)]
pub struct SignResponseRequest {
    pub signer_id: String,
    pub req_id: String,
    #[serde(default)]
    pub signed_event: Option<Value>,
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct SignResponseResponse {
    pub resolved: bool,
}

/// POST /api/v1/identity/sign-response
pub async fn sign_response_handler(
    State(controller): State<crate::signing::SigningController>,
    Json(req): Json<SignResponseRequest>,
) -> Json<SignResponseResponse> {
    let reply = match (req.signed_event, req.error) {
        (Some(ev), _) => crate::signing::SignerReply::Ok(ev),
        (None, Some(msg)) => crate::signing::SignerReply::Err(msg),
        (None, None) => crate::signing::SignerReply::Err("empty response".into()),
    };
    let resolved = controller
        .resolve_sign_response(&req.signer_id, &req.req_id, reply)
        .await;
    Json(SignResponseResponse { resolved })
}

#[cfg(test)]
mod discussion_tally_tests {
    use super::*;

    fn ev(kind: u64, tags: Value) -> Value {
        json!({ "kind": kind, "tags": tags })
    }

    const A1: &str = "30041:1111111111111111111111111111111111111111111111111111111111111111:s1";
    const A2: &str = "30041:2222222222222222222222222222222222222222222222222222222222222222:s2";

    #[test]
    fn buckets_by_kind_and_zero_fills() {
        let addrs = vec![A1.to_string(), A2.to_string()];
        let events = vec![
            ev(1111, json!([["a", A1]])),
            ev(1111, json!([["a", A1]])),
            ev(9802, json!([["a", A1]])),
        ];
        let counts = tally_discussion_counts(&events, &addrs);
        assert_eq!(counts[A1].comments, 2);
        assert_eq!(counts[A1].highlights, 1);
        // Unreferenced address is present at zero, not absent.
        assert_eq!(counts[A2].comments, 0);
        assert_eq!(counts[A2].highlights, 0);
    }

    #[test]
    fn a_and_a_uppercase_on_same_event_count_once() {
        let addrs = vec![A1.to_string()];
        // A nested reply tagging the same coord as both parent `a` and root `A`.
        let events = vec![ev(1111, json!([["a", A1], ["A", A1]]))];
        let counts = tally_discussion_counts(&events, &addrs);
        assert_eq!(
            counts[A1].comments, 1,
            "a+A on one event must not double-count"
        );
    }

    #[test]
    fn counts_uppercase_a_root_scope() {
        let addrs = vec![A1.to_string()];
        // Nested reply that only carries the uppercase root-scope `A` tag.
        let events = vec![ev(1111, json!([["A", A1]]))];
        let counts = tally_discussion_counts(&events, &addrs);
        assert_eq!(counts[A1].comments, 1);
    }

    #[test]
    fn one_event_referencing_two_addresses_bumps_both() {
        let addrs = vec![A1.to_string(), A2.to_string()];
        let events = vec![ev(9802, json!([["a", A1], ["a", A2]]))];
        let counts = tally_discussion_counts(&events, &addrs);
        assert_eq!(counts[A1].highlights, 1);
        assert_eq!(counts[A2].highlights, 1);
    }

    #[test]
    fn ignores_unrequested_addresses_and_other_kinds() {
        let addrs = vec![A1.to_string()];
        let events = vec![
            ev(1111, json!([["a", A2]])),         // address not requested
            ev(30023, json!([["a", A1]])),        // not a discussion kind
            ev(1111, json!([["e", "deadbeef"]])), // wrong tag type
        ];
        let counts = tally_discussion_counts(&events, &addrs);
        assert_eq!(counts[A1].comments, 0);
        assert_eq!(counts.len(), 1);
    }

    #[test]
    fn dedup_then_tally_counts_reply_once() {
        let addrs = vec![A1.to_string()];
        // What the overlapping #a/#A filters return for one top-level comment
        // (matched by both filters → two copies) plus one nested reply
        // (uppercase A only → one copy). The counts handler must see 2, not 3.
        let top = json!({ "id": "aa", "kind": 1111, "tags": [["a", A1], ["A", A1]] });
        let reply = json!({ "id": "bb", "kind": 1111, "tags": [["A", A1]] });
        let fetched = vec![top.clone(), reply, top];

        let events = dedup_events_by_id(fetched);
        assert_eq!(events.len(), 2, "duplicate top-level comment dropped");

        let counts = tally_discussion_counts(&events, &addrs);
        assert_eq!(counts[A1].comments, 2, "top-level once + reply once");
    }
}

#[cfg(test)]
mod chat_api_tests {
    use super::*;

    fn make_state() -> ChatAppState {
        use crate::llm::NoopProvider;
        let dir = tempfile::tempdir().unwrap();
        let prompt_path = dir.path().join("prompt.md");
        let engine = Arc::new(crate::engine::Engine::new(dir.path()).unwrap());
        let data_dir = dir.path().to_path_buf();
        std::mem::forget(dir); // keep the temp dir alive for the test process
        ChatAppState {
            chat: Arc::new(Mutex::new(ChatState::new())),
            fallback: Some(Arc::new(NoopProvider::echo())),
            engine,
            max_tool_turns: 25,
            policy: Arc::new(std::sync::RwLock::new(crate::tools::ToolPolicy::default())),
            system_prompt_path: prompt_path,
            providers: Arc::new(crate::providers::ProviderRegistry::new(&data_dir).unwrap()),
        }
    }

    #[tokio::test]
    async fn test_identity_and_publish_tools_on_a_bare_engine() {
        use crate::tools::{dispatch, ToolCx};
        let state = make_state();
        let cx = ToolCx {
            engine: state.engine.clone(),
            chat: state.chat.clone(),
        };
        // No identities configured: the tool still answers, and says so.
        let v = dispatch(&cx, "get_identities", json!({})).await.unwrap();
        assert_eq!(v["assistant"]["can_publish"], false);
        assert_eq!(v["assistant"]["search"], "by:assistant");
        assert_eq!(v["user"]["logged_in"], false);
        assert_eq!(v["user"]["search"], "by:me");
        // publish needs at least one id.
        let err = dispatch(&cx, "publish", json!({})).await.unwrap_err();
        assert!(matches!(err, EngineError::BadRequest(_)), "{err}");
        // publish_publication without an assistant identity is an auth error,
        // never a fall-through to the user's key.
        let err = dispatch(
            &cx,
            "publish_publication",
            json!({ "title": "t", "sections": [{ "content": "hello" }] }),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, EngineError::Auth(_)), "{err}");
        // Every tool is enabled by default, Publish included.
        let policy = crate::tools::ToolPolicy::default();
        assert!(policy.enabled.contains("publish_publication"));
        assert!(policy.enabled.contains("get_identities"));
    }

    /// In Confirm mode an AI relay search (scope: "relays", or from_relays on
    /// a lookup) must raise the SAME fetch intent the user's own searches do,
    /// and a decline must come back as approved:false — never a silent local
    /// downgrade, never an ungated relay hit. Local scope raises nothing.
    #[tokio::test]
    async fn test_ai_relay_search_raises_a_confirm_intent() {
        use crate::network::{ConfirmDecision, FetchEvent};
        use crate::tools::{dispatch, ToolCx};
        let state = make_state();
        assert!(!state.engine.is_auto(), "fresh engine should be in Confirm mode");
        let cx = ToolCx {
            engine: state.engine.clone(),
            chat: state.chat.clone(),
        };

        // Local scope: no intent, no network.
        let mut rx = state.engine.subscribe_fetch_events();
        let v = dispatch(&cx, "search_events", json!({ "query": "k:30040 d:test-slug" }))
            .await
            .unwrap();
        assert_eq!(v["scope"], "local");
        assert!(rx.try_recv().is_err(), "local search must not emit an intent");

        // Relay scope with a tag filter: an Intent appears; declining it
        // returns approved:false with the note the model is told to act on.
        let cx2 = ToolCx {
            engine: state.engine.clone(),
            chat: state.chat.clone(),
        };
        let task = tokio::spawn(async move {
            dispatch(
                &cx2,
                "search_events",
                json!({ "query": "k:30041 T:what's-up", "scope": "relays" }),
            )
            .await
        });
        let intent = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if let Ok(FetchEvent::Intent { operation_id, label, .. }) = rx.recv().await {
                    break (operation_id, label);
                }
            }
        })
        .await
        .expect("an Intent within 5s");
        assert!(intent.1.contains("AI relay search"), "{}", intent.1);
        assert!(
            state
                .engine
                .network()
                .resolve_confirm(ConfirmDecision {
                    operation_id: intent.0,
                    approved: false,
                    relays: None,
                })
                .await
        );
        let v = task.await.unwrap().unwrap();
        assert_eq!(v["scope"], "relays");
        assert_eq!(v["approved"], false);
        assert_eq!(v["count"], 0);

        // from_relays on a lookup goes through the same gate.
        let cx3 = ToolCx {
            engine: state.engine.clone(),
            chat: state.chat.clone(),
        };
        let mut rx2 = state.engine.subscribe_fetch_events();
        let task = tokio::spawn(async move {
            dispatch(
                &cx3,
                "get_event",
                json!({ "id": "f".repeat(64), "from_relays": true }),
            )
            .await
        });
        let op_id = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if let Ok(FetchEvent::Intent { operation_id, .. }) = rx2.recv().await {
                    break operation_id;
                }
            }
        })
        .await
        .expect("an Intent for get_event");
        state
            .engine
            .network()
            .resolve_confirm(ConfirmDecision {
                operation_id: op_id,
                approved: false,
                relays: None,
            })
            .await;
        let v = task.await.unwrap().unwrap();
        assert_eq!(v["approved"], false);
        assert_eq!(v["found"], false);
    }

    /// Broadcasting is gated the same way: `publish` (and the broadcast half
    /// of `publish_publication` / `sign_draft`) opens a publish operation →
    /// PublishIntent → PublishConfirmModal in Confirm mode; a decline comes
    /// back as published:false and nothing reaches a relay.
    #[tokio::test]
    async fn test_ai_broadcast_raises_a_publish_intent() {
        use crate::network::{ConfirmDecision, FetchEvent};
        use crate::tools::{dispatch, ToolCx};
        let state = make_state();
        assert!(!state.engine.is_auto());
        let ev = crate::engine::build_test_event(1, "ai broadcast gate probe", vec![], 1_700_000_002);
        let id = serde_json::from_str::<Value>(&ev).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();
        state.engine.ingest_event(&ev).unwrap();
        for _ in 0..100 {
            if state
                .engine
                .get_by_id(&id, crate::engine::FetchPolicy::LocalOnly)
                .await
                .unwrap()
                .is_some()
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        }
        let mut rx = state.engine.subscribe_fetch_events();
        let cx = ToolCx {
            engine: state.engine.clone(),
            chat: state.chat.clone(),
        };
        let id2 = id.clone();
        let task = tokio::spawn(async move {
            dispatch(&cx, "publish", json!({ "ids": [id2] })).await
        });
        let (op_id, label) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if let Ok(FetchEvent::PublishIntent { operation_id, label, .. }) = rx.recv().await {
                    break (operation_id, label);
                }
            }
        })
        .await
        .expect("a PublishIntent within 5s");
        assert!(label.contains("AI broadcast"), "{label}");
        assert!(
            state
                .engine
                .network()
                .resolve_confirm(ConfirmDecision {
                    operation_id: op_id,
                    approved: false,
                    relays: None,
                })
                .await
        );
        let v = task.await.unwrap().unwrap();
        assert_eq!(v["published"], false);
        assert!(v["note"].as_str().unwrap().contains("declined"));
    }

    #[tokio::test]
    async fn test_chat_api_get_empty() {
        let state = make_state();
        let Json(resp) = chat_get(State(state)).await;
        assert_eq!(resp.fragment_count, 0);
        assert!(!resp.edit_mode);
        assert!(resp.edit_buffer.is_none());
        assert!(resp.system_prompt.is_none());
        assert_eq!(resp.context_count, 0);
        assert!(!resp.generating);
    }

    #[tokio::test]
    async fn test_chat_api_send_message() {
        let state = make_state();
        let req = SendMessageRequest {
            content: "Hello world".into(),
        };
        let Json(resp) = chat_send(State(state), Json(req)).await.unwrap();
        assert_eq!(resp.fragment_count, 2);
        assert_eq!(resp.fragments[0].role, "user");
        assert_eq!(resp.fragments[0].content, "Hello world");
        assert_eq!(resp.fragments[1].role, "assistant");
        assert_eq!(resp.fragments[1].content, "Echo: Hello world");
    }

    #[tokio::test]
    async fn test_chat_api_edit_roundtrip() {
        let state = make_state();

        // Send a message first
        let req = SendMessageRequest {
            content: "Hello".into(),
        };
        let _ = chat_send(State(state.clone()), Json(req)).await;

        // Enter edit mode
        let Json(resp) = chat_enter_edit(State(state.clone())).await;
        assert!(resp.edit_mode);
        assert!(resp.edit_buffer.is_some());
        let buffer = resp.edit_buffer.unwrap();
        assert!(buffer.contains("[user]"));
        assert!(buffer.contains("Hello"));

        // Modify and exit
        let req = EditBufferRequest {
            buffer: "[user]\nHello\n---\n[assistant]\nCustom response\n---\n[user]\nFollow-up"
                .into(),
        };
        let Json(resp) = chat_exit_edit(State(state.clone()), Json(req)).await;
        assert!(!resp.edit_mode);
        assert_eq!(resp.fragment_count, 3);
        assert_eq!(resp.fragments[2].role, "user");
        assert_eq!(resp.fragments[2].content, "Follow-up");
    }

    #[tokio::test]
    async fn test_chat_api_reset() {
        let state = make_state();

        let req = SendMessageRequest {
            content: "Hello".into(),
        };
        let _ = chat_send(State(state.clone()), Json(req)).await;

        let Json(resp) = chat_reset(State(state)).await;
        assert_eq!(resp.fragment_count, 0);
    }

    #[tokio::test]
    async fn test_chat_api_system_prompt() {
        let state = make_state();
        let req = SystemPromptRequest {
            prompt: "You are a helpful assistant.".into(),
        };
        let Json(resp) = chat_set_system(State(state), Json(req)).await;
        assert_eq!(
            resp.system_prompt,
            Some("You are a helpful assistant.".to_string())
        );
    }

    fn literal(title: &str, content: &str) -> AddContextEntryRequest {
        AddContextEntryRequest {
            id: None,
            addr: None,
            title: Some(title.into()),
            content: Some(content.into()),
            origin: None,
        }
    }

    fn patch(title: Option<&str>, content: Option<&str>, reset: bool) -> PatchContextEntryRequest {
        PatchContextEntryRequest {
            title: title.map(str::to_string),
            content: content.map(str::to_string),
            reset,
        }
    }

    #[tokio::test]
    async fn test_context_api_add_patch_delete_clear_persists() {
        use crate::context::ContextOrigin;
        let state = make_state();

        let Json(set) = context_entry_add(State(state.clone()), Json(literal("Idea", "a thought")))
            .await
            .unwrap();
        assert_eq!(set.len(), 1);
        assert_eq!(set.entries[0].origin, ContextOrigin::User);
        let id = set.entries[0].id.clone();

        // The chat response reflects the set.
        let Json(resp) = chat_get(State(state.clone())).await;
        assert_eq!(resp.context_count, 1);

        let Json(set) = context_entry_patch(
            State(state.clone()),
            axum::extract::Path(id.clone()),
            Json(patch(None, Some("edited"), false)),
        )
        .await
        .unwrap();
        assert!(set.entries[0].modified());
        let Json(set) = context_entry_patch(
            State(state.clone()),
            axum::extract::Path(id.clone()),
            Json(patch(None, None, true)),
        )
        .await
        .unwrap();
        assert!(!set.entries[0].modified());
        assert!(context_entry_patch(
            State(state.clone()),
            axum::extract::Path("nope".into()),
            Json(patch(Some("t"), None, false)),
        )
        .await
        .is_err());

        // Persisted: a fresh store on the same data dir sees it.
        let store = crate::context::ContextStore::new(state.engine.data_dir()).unwrap();
        assert_eq!(store.load_active().unwrap().unwrap().len(), 1);

        let Json(set) = context_entry_delete(State(state.clone()), axum::extract::Path(id))
            .await
            .unwrap();
        assert!(set.is_empty());
        let _ = context_entry_add(State(state.clone()), Json(literal("x", "y")))
            .await
            .unwrap();
        let Json(set) = context_clear(State(state.clone())).await.unwrap();
        assert!(set.is_empty());
        assert_eq!(store.load_active().unwrap().unwrap().len(), 0);
    }

    #[tokio::test]
    async fn test_chat_reset_keeps_the_context_set() {
        let state = make_state();
        let _ = context_entry_add(State(state.clone()), Json(literal("keep", "me")))
            .await
            .unwrap();
        state.chat.lock().unwrap().push_user("hello".into());
        let Json(resp) = chat_reset(State(state.clone())).await;
        assert_eq!(resp.fragment_count, 0);
        assert_eq!(resp.context_count, 1, "reset clears the chat, not the set");
    }

    /// The two keys must never cross: an assistant publish carries the
    /// assistant's pubkey, a user publish the user's. Seeds both sessions
    /// with distinct nsecs and drives `sign_draft` and the user resolver.
    #[tokio::test]
    async fn test_sign_as_assistant_and_user_never_cross() {
        use crate::identity::{encode_nsec, IdentitySession};
        const USER_SEC: &str = "0000000000000000000000000000000000000000000000000000000000000003";
        const ASST_SEC: &str = "0000000000000000000000000000000000000000000000000000000000000004";

        let dir = tempfile::tempdir().unwrap();
        let mut engine = crate::engine::Engine::new(dir.path()).unwrap();
        let user = Arc::new(Mutex::new(IdentitySession::new()));
        let user_pk = user
            .lock()
            .unwrap()
            .login_nsec(&encode_nsec(USER_SEC).unwrap())
            .unwrap();
        let asst = Arc::new(Mutex::new(IdentitySession::new()));
        let asst_pk = asst
            .lock()
            .unwrap()
            .login_nsec(&encode_nsec(ASST_SEC).unwrap())
            .unwrap();
        assert_ne!(user_pk, asst_pk);
        engine.set_user_session(user.clone());
        engine.set_assistant_session(asst.clone());
        engine.set_assistant_signing(crate::signing::SigningController::new(asst));
        let engine = Arc::new(engine);
        std::mem::forget(dir);

        // User path resolves the controller's active source.
        let signing = crate::signing::SigningController::new(user);
        let (pk, _) = resolve_publish_signer(&engine, &signing, SignAs::User)
            .await
            .unwrap();
        assert_eq!(pk, user_pk);
        // Assistant path resolves the assistant session — never the user.
        let (pk, _) = resolve_publish_signer(&engine, &signing, SignAs::Assistant)
            .await
            .unwrap();
        assert_eq!(pk, asst_pk);
        assert_eq!(effective_sign_as(true, None).unwrap(), SignAs::User);
        assert_eq!(
            effective_sign_as(false, Some(SignAs::Assistant)).unwrap(),
            SignAs::Assistant
        );
        assert!(effective_sign_as(false, None).is_err());

        // The tool: save a draft, sign it as the assistant, check the events.
        let cx = crate::tools::ToolCx {
            engine: engine.clone(),
            chat: Arc::new(Mutex::new(ChatState::new())),
        };
        let saved = crate::tools::dispatch(
            &cx,
            "save_draft",
            json!({ "title": "Assistant notes", "sections": [{ "title": "One", "content": "written by the assistant" }] }),
        )
        .await
        .unwrap();
        let draft_id = saved["draft_id"].as_str().unwrap().to_string();
        let out = crate::tools::dispatch(&cx, "sign_draft", json!({ "draft_id": draft_id }))
            .await
            .unwrap();
        assert_eq!(out["signed_as"], "assistant");
        assert_eq!(out["pubkey"], asst_pk);
        assert_ne!(out["pubkey"], user_pk);
        let pub_id = out["publication_id"].as_str().unwrap();
        let stored = crate::query::query_by_id(engine.ndb(), pub_id)
            .unwrap()
            .unwrap();
        assert_eq!(stored["pubkey"], asst_pk, "the stored 30040 is the assistant's");
        assert_eq!(stored["kind"], 30040);
    }

    /// Insertions end to end: the assistant attaches a note after a section
    /// of its own publication, the `#A` pass finds it with its anchor, the
    /// owner's promotion is a new version (same `d`), a stranger's is a
    /// derivative (`p` + `E`). Local store only — no relays.
    #[tokio::test]
    async fn test_insertion_propose_load_and_promote() {
        use crate::identity::{encode_nsec, IdentitySession};
        use crate::publication::insertion::{index_children, InsertionAnchor, Placement};
        const USER_SEC: &str = "0000000000000000000000000000000000000000000000000000000000000005";
        const ASST_SEC: &str = "0000000000000000000000000000000000000000000000000000000000000006";

        let dir = tempfile::tempdir().unwrap();
        let mut engine = crate::engine::Engine::new(dir.path()).unwrap();
        let user = Arc::new(Mutex::new(IdentitySession::new()));
        let user_pk = user
            .lock()
            .unwrap()
            .login_nsec(&encode_nsec(USER_SEC).unwrap())
            .unwrap();
        let asst = Arc::new(Mutex::new(IdentitySession::new()));
        let asst_pk = asst
            .lock()
            .unwrap()
            .login_nsec(&encode_nsec(ASST_SEC).unwrap())
            .unwrap();
        engine.set_user_session(user.clone());
        engine.set_assistant_session(asst.clone());
        engine.set_assistant_signing(crate::signing::SigningController::new(asst));
        let engine = Arc::new(engine);
        std::mem::forget(dir);
        let cx = crate::tools::ToolCx {
            engine: engine.clone(),
            chat: Arc::new(Mutex::new(ChatState::new())),
        };

        // A two-section publication authored by the assistant.
        let saved = crate::tools::dispatch(
            &cx,
            "save_draft",
            json!({ "title": "Fables", "sections": [
                { "title": "The Farmer and the Snake", "content": "one" },
                { "title": "The Wolf and the Crane", "content": "two" }
            ] }),
        )
        .await
        .unwrap();
        let out = crate::tools::dispatch(
            &cx,
            "sign_draft",
            json!({ "draft_id": saved["draft_id"] }),
        )
        .await
        .unwrap();
        let index = crate::query::query_by_id(engine.ndb(), out["publication_id"].as_str().unwrap())
            .unwrap()
            .unwrap();
        let root = crate::publication::insertion::event_coordinate(&index).unwrap();
        let children = index_children(&index);
        assert_eq!(children.len(), 2);
        let first = children[0].clone();

        // Attach a note after §1, as the assistant.
        let prop = crate::tools::dispatch(
            &cx,
            "propose_insertion",
            json!({ "root": root, "parent": first, "placement": "after",
                    "title": "A modern reading", "content": "The fable is narrower…",
                    "format": "org", "context": "I am rightly served" }),
        )
        .await
        .unwrap();
        assert_eq!(prop["signed_as"], "assistant");
        assert_eq!(prop["ingested"], true);
        let ins_coord = prop["coordinate"].as_str().unwrap().to_string();
        let stored = crate::query::query_by_id(engine.ndb(), prop["id"].as_str().unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(stored["kind"], 30041);
        assert_eq!(stored["pubkey"], asst_pk);
        let anchor = InsertionAnchor::from_event(&stored).expect("anchor tags");
        assert_eq!(anchor.root, root);
        assert_eq!(anchor.parent, first);
        assert_eq!(anchor.placement, Placement::After);
        assert!(anchor.parent_event_id.is_some(), "pinned from the local store");
        let tags = crate::publication::insertion::event_tags(&stored);
        assert!(tags.iter().any(|t| t[0] == "format" && t[1] == "org"));
        assert!(tags.iter().any(|t| t[0] == "context"));
        assert!(tags.iter().any(|t| t[0] == "K" && t[1] == "30040"));
        assert!(tags.iter().any(|t| t[0] == "k" && t[1] == "30041"));

        // A bad placement is refused before anything is signed.
        let bad = crate::tools::dispatch(
            &cx,
            "propose_insertion",
            json!({ "root": root, "placement": "sideways", "title": "x", "content": "y" }),
        )
        .await;
        assert!(bad.is_err());

        // The #A pass finds it — nostrdb tag filter on `A`, anchor attached.
        let listed = crate::tools::dispatch(
            &cx,
            "list_insertions",
            json!({ "root": root, "policy": "local_only" }),
        )
        .await
        .unwrap();
        assert_eq!(listed["count"], 1);
        assert_eq!(listed["insertions"][0]["coordinate"], ins_coord);
        assert_eq!(listed["insertions"][0]["parent"], first);
        assert_eq!(listed["insertions"][0]["placement"], "after");
        assert_eq!(listed["query"], format!("A:{root} k:30040 k:30041"));
        // The table's load: counts see the whole root even when the author
        // filter would hide everything; `insertions` is narrowed after.
        let counted = insertions::load_insertions(
            &engine,
            serde_json::from_value(json!({
                "root": root, "policy": "local_only", "authors": [user_pk], "counts": true
            }))
            .unwrap(),
        )
        .await
        .unwrap();
        let counts = counted.counts.as_ref().expect("counts requested");
        assert_eq!(counts.total, 1);
        assert_eq!(counts.by_author.len(), 1);
        assert_eq!(counts.by_author[0].value, asst_pk);
        assert_eq!(counts.by_author[0].count, 1);
        assert_eq!(counts.by_parent.len(), 1);
        assert_eq!(counts.by_parent[0].value, first);
        assert!(counted.insertions.is_empty(), "the filter still applies to the rows");
        assert_eq!(counted.query, format!("A:{root} k:30040 k:30041 by:{user_pk}"));
        // Author filter excludes the user.
        let none = crate::tools::dispatch(
            &cx,
            "list_insertions",
            json!({ "root": root, "policy": "local_only", "authors": [user_pk] }),
        )
        .await
        .unwrap();
        assert_eq!(none["count"], 0);

        // Stranger promotion (the user): a derivative with p + E — computed
        // against the original index, before the owner republishes it.
        let req = insertions::ForkRequest {
            index: root.clone(),
            insertion: ins_coord.clone(),
            slot: None,
            sign_as: Some(SignAs::User),
            broadcast: false,
            relays: None,
            policy: None,
        };
        let fork = insertions::fork_template(&engine, &req, &user_pk).await.unwrap();
        assert!(fork.derivative);
        assert_ne!(fork.d_tag, root.rsplit(':').next().unwrap());
        assert!(fork.event.tags.iter().any(|t| t[0] == "p" && t[1] == asst_pk));
        assert!(fork.event.tags.iter().any(|t| t[0] == "E" && t[3] == asst_pk));
        assert_eq!(fork.copied_tags, crate::publication::insertion::event_tags(&index).len());

        // Owner promotion: same d, spliced right after §1.
        let promoted = crate::tools::dispatch(
            &cx,
            "promote_insertion",
            json!({ "index": root, "insertion": ins_coord }),
        )
        .await
        .unwrap();
        assert_eq!(promoted["derivative"], false);
        assert_eq!(promoted["slot"], 1);
        assert_eq!(promoted["coordinate"], root, "a new version of the same index");
        let new_index = crate::query::query_by_id(engine.ndb(), promoted["id"].as_str().unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(
            index_children(&new_index),
            vec![first.clone(), ins_coord.clone(), children[1].clone()]
        );

        // A note in reply (the ledger's "note in reply ▸"): `reply_to` names
        // the note it answers → a NIP-18 `q` tag; the load pass resolves it
        // back to `reply_to`, and `replies: true` counts kind-1111 comments
        // threaded under each annotation.
        let reply = crate::tools::dispatch(
            &cx,
            "propose_insertion",
            json!({ "root": root, "parent": first, "title": "Re: A modern reading",
                    "content": "The point stands, but it is about the domain.",
                    "reply_to": ins_coord }),
        )
        .await
        .unwrap();
        assert_eq!(reply["reply_to"], ins_coord);
        let reply_ev = crate::query::query_by_id(engine.ndb(), reply["id"].as_str().unwrap())
            .unwrap()
            .unwrap();
        let rtags = crate::publication::insertion::event_tags(&reply_ev);
        let q = rtags.iter().find(|t| t[0] == "q").expect("a q tag");
        assert_eq!(q[1], ins_coord);
        assert_eq!(q[3], asst_pk, "the q row carries the replied note's pubkey");
        // A reply_to outside this publication is refused before signing.
        let foreign = crate::tools::dispatch(
            &cx,
            "propose_insertion",
            json!({ "root": root, "parent": first, "title": "x", "content": "y",
                    "reply_to": format!("30041:{asst_pk}:not-here") }),
        )
        .await;
        assert!(foreign.is_err(), "a reply must stay inside the publication it answers");
        let reply_coord = reply["coordinate"].as_str().unwrap().to_string();
        // One kind-1111 comment threaded under the original note.
        let comment = crate::tools::dispatch(
            &cx,
            "list_insertions",
            json!({ "root": root, "policy": "local_only" }),
        )
        .await
        .unwrap();
        assert_eq!(comment["count"], 2);
        let signed_comment = {
            use crate::signing::Signer as _;
            let t = crate::signing::EventTemplate {
                kind: 1111,
                content: "agreed".into(),
                tags: vec![
                    vec!["A".into(), ins_coord.clone()],
                    vec!["K".into(), "30041".into()],
                    vec!["P".into(), asst_pk.clone()],
                    vec!["a".into(), ins_coord.clone()],
                    vec!["k".into(), "30041".into()],
                    vec!["p".into(), asst_pk.clone()],
                ],
                created_at: super::unix_now_i64(),
                pubkey: Some(user_pk.clone()),
            };
            crate::signing::InProcessSigner::new(user_pk.clone(), USER_SEC.to_string())
                .sign(t)
                .await
                .unwrap()
        };
        engine.ingest_event(&signed_comment.to_string()).unwrap();
        let loaded = insertions::load_insertions(
            &engine,
            serde_json::from_value(json!({ "root": root, "policy": "local_only", "replies": true })).unwrap(),
        )
        .await
        .unwrap();
        let reply_row = loaded.insertions.iter().find(|i| i.coordinate == reply_coord).expect("the reply row");
        assert_eq!(reply_row.reply_to.as_deref(), Some(ins_coord.as_str()));
        let orig_row = loaded.insertions.iter().find(|i| i.coordinate == ins_coord).unwrap();
        assert_eq!(orig_row.reply_to, None);
        let replies = loaded.replies.as_ref().expect("replies requested");
        assert_eq!(replies.get(&ins_coord), Some(&1));
        assert_eq!(replies.get(&reply_coord), None);
    }

    /// Definitions and the glossary (plan Phase 5c step 2): the assistant
    /// owns a publication, writes two definitions with `role: definition`,
    /// the load pass tags them `definition` with their term; promoting one
    /// writes the glossary bundle + a new index version (same d, `a →
    /// glossary` appended); the load pass then says `promoted` with the
    /// glossary coordinate; removing it empties the bundle and drops the `a`.
    #[tokio::test]
    async fn test_definitions_and_per_event_glossary_promotion() {
        use crate::identity::{encode_nsec, IdentitySession};
        use crate::publication::insertion::{index_children, is_glossary};
        const USER_SEC: &str = "0000000000000000000000000000000000000000000000000000000000000009";
        const ASST_SEC: &str = "000000000000000000000000000000000000000000000000000000000000000a";

        let dir = tempfile::tempdir().unwrap();
        let mut engine = crate::engine::Engine::new(dir.path()).unwrap();
        let user = Arc::new(Mutex::new(IdentitySession::new()));
        let user_pk = user.lock().unwrap().login_nsec(&encode_nsec(USER_SEC).unwrap()).unwrap();
        let asst = Arc::new(Mutex::new(IdentitySession::new()));
        let asst_pk = asst.lock().unwrap().login_nsec(&encode_nsec(ASST_SEC).unwrap()).unwrap();
        engine.set_user_session(user.clone());
        engine.set_assistant_session(asst.clone());
        engine.set_assistant_signing(crate::signing::SigningController::new(asst));
        let engine = Arc::new(engine);
        std::mem::forget(dir);
        let cx = crate::tools::ToolCx { engine: engine.clone(), chat: Arc::new(Mutex::new(ChatState::new())) };

        let saved = crate::tools::dispatch(&cx, "save_draft", json!({ "title": "On Method", "sections": [
            { "title": "Against method", "content": "epistemological anarchism …" }
        ] })).await.unwrap();
        let out = crate::tools::dispatch(&cx, "sign_draft", json!({ "draft_id": saved["draft_id"] })).await.unwrap();
        let index = crate::query::query_by_id(engine.ndb(), out["publication_id"].as_str().unwrap()).unwrap().unwrap();
        let root = crate::publication::insertion::event_coordinate(&index).unwrap();
        let sec = index_children(&index)[0].clone();

        // Two definitions, role: definition → t: definition, T from the title.
        let mut coords = Vec::new();
        for term in ["epistemological anarchism", "incommensurability"] {
            let d = crate::tools::dispatch(&cx, "propose_insertion", json!({
                "root": root, "parent": sec, "role": "definition", "title": term,
                "content": format!("{term}, as used here …")
            })).await.unwrap();
            assert_eq!(d["role"], "definition");
            let ev = crate::query::query_by_id(engine.ndb(), d["id"].as_str().unwrap()).unwrap().unwrap();
            let tags = crate::publication::insertion::event_tags(&ev);
            assert!(tags.iter().any(|t| t[0] == "t" && t[1] == "definition"));
            assert!(tags.iter().any(|t| t[0] == "T"));
            coords.push(d["coordinate"].as_str().unwrap().to_string());
        }
        // A bad role never signs.
        assert!(crate::tools::dispatch(&cx, "propose_insertion", json!({
            "root": root, "role": "gloss", "title": "x", "content": "y" })).await.is_err());

        let load = |engine: Arc<crate::engine::Engine>, root: String| async move {
            insertions::load_insertions(&engine, serde_json::from_value(json!({ "root": root, "policy": "local_only" })).unwrap()).await.unwrap()
        };
        let l = load(engine.clone(), root.clone()).await;
        let defs: Vec<&insertions::LoadedInsertion> = l.insertions.iter().filter(|i| i.role == insertions::InsertionRole::Definition).collect();
        assert_eq!(defs.len(), 2);
        assert!(defs.iter().all(|d| !d.promoted && d.glossary.is_none()));
        assert!(defs.iter().any(|d| d.term.as_deref() == Some("incommensurability")));
        let c = insertions::insertion_counts(&l.insertions);
        assert_eq!(c.total, 2, "definitions count as notes");

        // Promote one, as the assistant (the index owner): glossary + index.
        let req = insertions::GlossaryRequest { root: root.clone(), add: vec![coords[0].clone()], ..Default::default() };
        let pv = insertions::glossary_templates(&engine, &req, &asst_pk).await.unwrap();
        assert!(pv.owner);
        assert!(pv.previous.is_empty());
        assert_eq!(pv.promoted, vec![coords[0].clone()]);
        assert_eq!(pv.glossary_coordinate, format!("30040:{asst_pk}:{}-glossary", root.rsplit(':').next().unwrap()));
        let ix = pv.index.clone().expect("the owner's index changes");
        assert_eq!(ix.tags.iter().filter(|t| t[0] == "a").count(), 2);
        assert_eq!(ix.tags.iter().filter(|t| t[0] == "a").last().unwrap()[1], pv.glossary_coordinate, "appendix slot");
        // A stranger only gets the glossary.
        let pv_user = insertions::glossary_templates(&engine, &req, &user_pk).await.unwrap();
        assert!(!pv_user.owner && pv_user.index.is_none() && pv_user.note.is_some());
        // A non-definition (the section itself) is refused.
        let bad = insertions::GlossaryRequest { root: root.clone(), add: vec![sec.clone()], ..Default::default() };
        assert!(insertions::glossary_templates(&engine, &bad, &asst_pk).await.is_err());

        // Sign + store as the owner (what the publish handler does).
        let signer = engine.assistant_signing().unwrap();
        let mut gt = pv.glossary; gt.pubkey = Some(asst_pk.clone());
        let glossary = signer.sign(gt).await.unwrap();
        let mut it = ix; it.pubkey = Some(asst_pk.clone());
        let new_index = signer.sign(it).await.unwrap();
        let _ = finalize_publish(&engine, Some(new_index.clone()), vec![glossary.clone()], false, None, true).await.unwrap();
        assert!(is_glossary(&glossary));
        assert_eq!(index_children(&glossary), vec![coords[0].clone()]);

        let l2 = load(engine.clone(), root.clone()).await;
        let d0 = l2.insertions.iter().find(|i| i.coordinate == coords[0]).unwrap();
        assert!(d0.promoted);
        assert_eq!(d0.glossary.as_deref(), Some(pv.glossary_coordinate.as_str()));
        let d1 = l2.insertions.iter().find(|i| i.coordinate == coords[1]).unwrap();
        assert!(!d1.promoted);
        assert!(l2.insertions.iter().any(|i| i.role == insertions::InsertionRole::Bundle && i.coordinate == pv.glossary_coordinate));

        // Remove it: the base is the stored bundle; the glossary empties and
        // the index drops its `a`.
        let req2 = insertions::GlossaryRequest { root: root.clone(), remove: vec![coords[0].clone()], ..Default::default() };
        let pv2 = insertions::glossary_templates(&engine, &req2, &asst_pk).await.unwrap();
        assert_eq!(pv2.previous, vec![coords[0].clone()]);
        assert!(pv2.promoted.is_empty());
        assert!(!pv2.glossary.tags.iter().any(|t| t[0] == "a"));
        let ix2 = pv2.index.expect("the a → glossary goes");
        assert!(!ix2.tags.iter().any(|t| t[0] == "a" && t[1] == pv.glossary_coordinate));
        assert_eq!(ix2.tags.iter().filter(|t| t[0] == "a").count(), 1);
    }

    /// Relink (plan Phase 5c step 3): the owner's sections get new versions
    /// under the same `d` whose first occurrence of each defined term is a
    /// `{{ref:<definition>|term}}`, with one `a` per definition; a section
    /// with no occurrence is untouched; a stranger sees the diff but may not
    /// publish; a second relink is a no-op because refs are protected spans.
    #[tokio::test]
    async fn test_relink_own_publication_to_definitions() {
        use crate::identity::{encode_nsec, IdentitySession};
        use crate::publication::insertion::{event_tags, index_children};
        const USER_SEC: &str = "000000000000000000000000000000000000000000000000000000000000000b";
        const ASST_SEC: &str = "000000000000000000000000000000000000000000000000000000000000000c";

        let dir = tempfile::tempdir().unwrap();
        let mut engine = crate::engine::Engine::new(dir.path()).unwrap();
        let user = Arc::new(Mutex::new(IdentitySession::new()));
        let user_pk = user.lock().unwrap().login_nsec(&encode_nsec(USER_SEC).unwrap()).unwrap();
        let asst = Arc::new(Mutex::new(IdentitySession::new()));
        let asst_pk = asst.lock().unwrap().login_nsec(&encode_nsec(ASST_SEC).unwrap()).unwrap();
        engine.set_user_session(user.clone());
        engine.set_assistant_session(asst.clone());
        engine.set_assistant_signing(crate::signing::SigningController::new(asst));
        let engine = Arc::new(engine);
        std::mem::forget(dir);
        let cx = crate::tools::ToolCx { engine: engine.clone(), chat: Arc::new(Mutex::new(ChatState::new())) };

        // The assistant owns a two-section index; only §2 uses the terms.
        let saved = crate::tools::dispatch(&cx, "save_draft", json!({ "title": "On Method", "sections": [
            { "title": "The consistency condition", "content": "A new theory must agree with the theories already accepted." },
            { "title": "Against method", "content": "What the textbook calls epistemological anarchism is only the record.\n\nTheir incommensurability is not a failure of care; incommensurability again." }
        ] })).await.unwrap();
        let out = crate::tools::dispatch(&cx, "sign_draft", json!({ "draft_id": saved["draft_id"] })).await.unwrap();
        let index = crate::query::query_by_id(engine.ndb(), out["publication_id"].as_str().unwrap()).unwrap().unwrap();
        let root = crate::publication::insertion::event_coordinate(&index).unwrap();
        let children = index_children(&index);
        let (s1, s2) = (children[0].clone(), children[1].clone());

        let mut coords = Vec::new();
        for term in ["epistemological anarchism", "incommensurability"] {
            let d = crate::tools::dispatch(&cx, "propose_insertion", json!({
                "root": root, "parent": s2, "role": "definition", "title": term, "content": format!("{term}, as used here.")
            })).await.unwrap();
            coords.push(d["coordinate"].as_str().unwrap().to_string());
        }

        // Preview as the owner: §2 changes with two hunks, §1 is unchanged.
        let req = insertions::RelinkRequest { root: root.clone(), ..Default::default() };
        let pv = insertions::relink_templates(&engine, &req, &asst_pk).await.unwrap();
        assert!(pv.owner);
        assert_eq!(pv.definitions.len(), 2, "defaults to every local definition on the root");
        assert_eq!(pv.hunk_count, 2);
        assert_eq!(pv.sections.len(), 1);
        assert_eq!(pv.unchanged, vec![s1.clone()]);
        assert!(pv.skipped.is_empty());
        let sec = &pv.sections[0];
        assert_eq!(sec.coordinate, s2);
        assert_eq!(sec.hunks.len(), 2);
        assert!(sec.hunks[0].line_after.contains(&format!("{{{{ref:{}|epistemological anarchism}}}}", coords[0])));
        assert_eq!(sec.template.content.matches("{{ref:").count(), 2);
        assert_eq!(sec.tags_added.len(), 2);
        assert!(sec.template.tags.iter().any(|t| t[0] == "d"), "same d");
        // A stranger sees the same diff but is told it is not theirs.
        let pv_user = insertions::relink_templates(&engine, &req, &user_pk).await.unwrap();
        assert!(!pv_user.owner && pv_user.note.is_some() && pv_user.hunk_count == 2);
        // Naming a non-definition is refused.
        let bad = insertions::RelinkRequest { root: root.clone(), definitions: Some(vec![s1.clone()]), ..Default::default() };
        assert!(insertions::relink_templates(&engine, &bad, &asst_pk).await.is_err());

        // Sign + store as the owner (what the publish handler does).
        let signer = engine.assistant_signing().unwrap();
        let mut t = pv.sections.into_iter().next().unwrap().template;
        t.pubkey = Some(asst_pk.clone());
        let new_s2 = signer.sign(t).await.unwrap();
        let _ = finalize_publish(&engine, None, vec![new_s2.clone()], false, None, true).await.unwrap();
        let (_, pk, d) = crate::publication::insertion::coord_parts(&s2).unwrap();
        let stored = engine.get_addressable(30041, pk, d, crate::engine::FetchPolicy::LocalOnly).await.unwrap().unwrap();
        assert_eq!(stored["id"], new_s2["id"], "the new version is the newest");
        let content = stored["content"].as_str().unwrap();
        assert_eq!(content.matches("{{ref:").count(), 2);
        assert!(content.contains("care; incommensurability again."), "only the first occurrence is linked");
        let tags = event_tags(&stored);
        for c in &coords {
            assert!(tags.iter().any(|t| t[0] == "a" && &t[1] == c), "a → {c}");
        }
        assert!(tags.iter().any(|t| t[0] == "T" && t[1] == "against-method"));

        // Idempotent: the refs are protected spans.
        let pv2 = insertions::relink_templates(&engine, &req, &asst_pk).await.unwrap();
        assert_eq!(pv2.hunk_count, 0);
        assert!(pv2.sections.is_empty());
        assert_eq!(pv2.unchanged.len(), 2);

        // Glossary in the same call: the index gains a → glossary.
        let req3 = insertions::RelinkRequest {
            root: root.clone(),
            glossary: Some(insertions::RelinkGlossaryEdit { add: vec![coords[1].clone()], remove: vec![] }),
            ..Default::default()
        };
        let pv3 = insertions::relink_templates(&engine, &req3, &asst_pk).await.unwrap();
        assert_eq!(pv3.promoted, vec![coords[1].clone()]);
        assert!(pv3.glossary.is_some());
        let ix = pv3.index.expect("owner's index changes");
        assert_eq!(ix.tags.iter().filter(|t| t[0] == "a").last().unwrap()[1], pv3.glossary_coordinate.clone().unwrap());
    }

    /// A stranger's relink: the diff plus a derivative (index′ + sections′
    /// under their key, `E`/`p` back-pointers) and a kind-818 to the owner
    /// whose `source` is the signed index′; listed open for both sides; the
    /// owner's `+` marks it merged; anyone else reacting is refused.
    #[tokio::test]
    async fn test_relink_foreign_publication_makes_a_derivative_and_an_818() {
        use crate::identity::{encode_nsec, IdentitySession};
        use crate::publication::insertion::{coord_parts, event_tags, index_children};
        use crate::publication::merge_request::MergeStatus;
        const USER_SEC: &str = "000000000000000000000000000000000000000000000000000000000000000d";
        const ASST_SEC: &str = "000000000000000000000000000000000000000000000000000000000000000e";

        let dir = tempfile::tempdir().unwrap();
        let mut engine = crate::engine::Engine::new(dir.path()).unwrap();
        let user = Arc::new(Mutex::new(IdentitySession::new()));
        let user_pk = user.lock().unwrap().login_nsec(&encode_nsec(USER_SEC).unwrap()).unwrap();
        let asst = Arc::new(Mutex::new(IdentitySession::new()));
        let asst_pk = asst.lock().unwrap().login_nsec(&encode_nsec(ASST_SEC).unwrap()).unwrap();
        engine.set_user_session(user.clone());
        engine.set_assistant_session(asst.clone());
        engine.set_assistant_signing(crate::signing::SigningController::new(asst));
        let engine = Arc::new(engine);
        std::mem::forget(dir);
        let signing = crate::signing::SigningController::new(user);
        let cx = crate::tools::ToolCx { engine: engine.clone(), chat: Arc::new(Mutex::new(ChatState::new())) };

        // The assistant (A) owns the index; the user (B) is a stranger to it.
        let saved = crate::tools::dispatch(&cx, "save_draft", json!({ "title": "On Method", "sections": [
            { "title": "The consistency condition", "content": "A new theory must agree with the theories already accepted." },
            { "title": "Against method", "content": "What the textbook calls epistemological anarchism is only the record.\n\nTheir incommensurability is not a failure of care." }
        ] })).await.unwrap();
        let out = crate::tools::dispatch(&cx, "sign_draft", json!({ "draft_id": saved["draft_id"] })).await.unwrap();
        let index = crate::query::query_by_id(engine.ndb(), out["publication_id"].as_str().unwrap()).unwrap().unwrap();
        let index_id = index["id"].as_str().unwrap().to_string();
        let root = crate::publication::insertion::event_coordinate(&index).unwrap();
        let children = index_children(&index);
        let (s1, s2) = (children[0].clone(), children[1].clone());
        let mut coords = Vec::new();
        for term in ["epistemological anarchism", "incommensurability"] {
            let d = crate::tools::dispatch(&cx, "propose_insertion", json!({
                "root": root, "parent": s2, "role": "definition", "title": term, "content": format!("{term}, as used here.")
            })).await.unwrap();
            coords.push(d["coordinate"].as_str().unwrap().to_string());
        }

        // Preview as B: the same diff, owner:false, and the derivative.
        let req = insertions::RelinkRequest {
            root: root.clone(),
            glossary: Some(insertions::RelinkGlossaryEdit { add: vec![coords[0].clone()], remove: vec![] }),
            ..Default::default()
        };
        let pv = insertions::relink_templates(&engine, &req, &user_pk).await.unwrap();
        assert!(!pv.owner && pv.hunk_count == 2 && pv.sections.len() == 1);
        assert!(pv.index.is_none(), "a stranger never gets a new version of the owner's index");
        assert!(pv.glossary.is_some(), "the glossary is the stranger's own bundle for the original root");
        let d = pv.derivative.as_ref().expect("derivative for a non-owner");
        assert_eq!(d.sections.len(), 1);
        let ds = &d.sections[0];
        assert_eq!(ds.original, s2);
        let (dk, dpk, dd) = coord_parts(&ds.coordinate).unwrap();
        assert_eq!((dk, dpk), (30041, user_pk.as_str()));
        assert!(ds.template.tags.iter().any(|t| t[0] == "d" && t[1] == dd), "minted d");
        let s2_id = engine.get_addressable(30041, &asst_pk, coord_parts(&s2).unwrap().2, crate::engine::FetchPolicy::LocalOnly).await.unwrap().unwrap()["id"].as_str().unwrap().to_string();
        assert!(ds.template.tags.iter().any(|t| t[0] == "E" && t[1] == s2_id), "E → the copied section version");
        assert!(ds.template.tags.iter().any(|t| t[0] == "p" && t[1] == asst_pk), "p → its author");
        assert_eq!(ds.template.content.matches("{{ref:").count(), 2, "the relinked content");
        for c in &coords {
            assert!(ds.template.tags.iter().any(|t| t[0] == "a" && &t[1] == c), "a → {c}");
        }
        assert!(ds.template.tags.iter().any(|t| t[0] == "T" && t[1] == "against-method"), "tags verbatim");
        // index′: s1 kept, s2 → s2′, glossary appended, E → the original index
        let ia: Vec<&Vec<String>> = d.index.tags.iter().filter(|t| t[0] == "a").collect();
        assert_eq!(ia.len(), 3);
        assert_eq!(ia[0][1], s1);
        assert_eq!(ia[1][1], ds.coordinate);
        assert_eq!(ia[2][1], pv.glossary_coordinate.clone().unwrap());
        assert!(d.index.tags.iter().any(|t| t[0] == "E" && t[1] == index_id));
        assert!(d.index_coordinate.starts_with(&format!("30040:{user_pk}:")));
        // the 818: a original root · e base · e <placeholder> source · p A
        let mt = &d.merge_request;
        assert_eq!(mt.kind, 818);
        assert!(mt.tags.iter().any(|t| t[0] == "a" && t[1] == root));
        assert!(mt.tags.iter().any(|t| t[0] == "e" && t[1] == index_id && t.len() == 2), "base");
        assert!(mt.tags.iter().any(|t| t[0] == "e" && t[1] == insertions::SOURCE_PLACEHOLDER && t.get(3).map(String::as_str) == Some("source")));
        assert!(mt.tags.iter().any(|t| t[0] == "p" && t[1] == asst_pk));
        assert_eq!(mt.content, "Relink 2 terms to their definitions; add a glossary (1)");
        assert!(!d.destinations.deliverable, "nothing on the wire: no inbox, no provenance");
        assert!(d.destinations.note.is_some());

        // Publish as B (broadcast false): derivative + glossary + 818 land.
        let (pubkey, signer) = resolve_publish_signer(&engine, &signing, SignAs::User).await.unwrap();
        let pv = insertions::relink_templates(&engine, &req, &user_pk).await.unwrap();
        let resp = insertions::relink_publish_derivative(&engine, &req, pv, pubkey, signer, SignAs::User).await.unwrap();
        assert!(!resp.owner && resp.sections.is_empty() && resp.index.is_none());
        let dr = resp.derivative.as_ref().unwrap();
        let mr = resp.merge_request.as_ref().unwrap();
        assert!(mr.destinations_used.is_empty());
        let src = mr.event["tags"].as_array().unwrap().iter().find(|t| t[0] == "e" && t.get(3).map(|m| m == "source").unwrap_or(false)).unwrap();
        assert_eq!(src[1], dr.index["id"], "source = the signed index′");
        assert_eq!(dr.index["pubkey"], user_pk);
        assert_eq!(dr.sections[0].event["pubkey"], user_pk);
        assert!(resp.glossary.as_ref().unwrap()["pubkey"] == user_pk);
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        let stored_ix = engine.get_by_id(dr.index["id"].as_str().unwrap(), crate::engine::FetchPolicy::LocalOnly).await.unwrap();
        assert!(stored_ix.is_some(), "index′ ingested");
        let stored_mr = engine.get_by_id(&mr.id, crate::engine::FetchPolicy::LocalOnly).await.unwrap().unwrap();
        assert_eq!(stored_mr["kind"], 818);
        // the original is untouched: the owner's index is still the same version
        let cur = engine.get_addressable(30040, &asst_pk, coord_parts(&root).unwrap().2, crate::engine::FetchPolicy::LocalOnly).await.unwrap().unwrap();
        assert_eq!(cur["id"], index_id);

        // Both sides list it open.
        let mine = merge_requests::list(&engine, &user_pk, "requester", "open").await.unwrap();
        assert_eq!(mine.requests.len(), 1);
        assert_eq!(mine.requests[0].request.source.as_deref(), dr.index["id"].as_str());
        let theirs = merge_requests::list(&engine, &asst_pk, "owner", "open").await.unwrap();
        assert_eq!(theirs.requests.len(), 1);
        assert_eq!(theirs.requests[0].role, "owner");

        // B cannot answer their own ask; A can.
        let refused = merge_requests::reaction_for(&engine, &mr.id, '+', None, &user_pk).await;
        assert!(matches!(refused, Err(EngineError::Forbidden(_))), "{refused:?}");

        // The review, seen by the owner: one replaced section whose hunks add
        // the refs; the index diff pairs s2 with s2′ and adds the glossary;
        // `next` is the OWNER's version — the owner's own d's, the owner's key.
        use crate::publication::merge_request::DiffKind;
        let rv = merge_requests::review(&engine, &mr.id, &asst_pk).await.unwrap();
        assert_eq!(rv.role, "owner");
        assert_eq!(rv.status, MergeStatus::Open);
        assert_eq!(rv.base.base_id.as_deref(), Some(index_id.as_str()));
        assert_eq!(rv.base.current_id, index_id);
        assert!(!rv.base.moved_on && rv.note.is_none());
        assert_eq!(rv.source.id, dr.index["id"]);
        assert_eq!(rv.sections.len(), 1, "one replaced section");
        let sec = &rv.sections[0];
        assert_eq!(sec.original, s2);
        assert_eq!(sec.derivative, dr.sections[0].coordinate);
        assert!(sec.hunks.iter().flatten().any(|h| h.kind == DiffKind::Added && h.line.contains("{{ref:")), "{:?}", sec.hunks);
        assert!(sec.hunks.iter().flatten().any(|h| h.kind == DiffKind::Removed));
        assert_eq!(sec.tags_added.len(), 2, "both definition a-tags are new to the original");
        assert!(sec.tags_removed.is_empty());
        assert_eq!(sec.next.pubkey.as_deref(), Some(asst_pk.as_str()));
        assert!(sec.next.tags.iter().any(|t| t[0] == "d" && t[1] == coord_parts(&s2).unwrap().2), "same d as the original");
        assert_eq!(sec.next.content.matches("{{ref:").count(), 2);
        assert!(sec.next.tags.iter().filter(|t| t[0] == "a").count() == 2);
        let ix = rv.index.as_ref().expect("an index diff for a 30040 target");
        assert_eq!(ix.diff.replaced.len(), 1);
        assert_eq!((ix.diff.replaced[0].original.as_str(), ix.diff.replaced[0].derivative.as_str()), (s2.as_str(), dr.sections[0].coordinate.as_str()));
        assert_eq!(ix.diff.added.len(), 1);
        assert_eq!(ix.diff.added[0].coordinate, resp.glossary.as_ref().and_then(crate::publication::insertion::event_coordinate).unwrap());
        assert!(ix.diff.removed.is_empty() && ix.diff.moved.is_empty());
        assert_eq!(ix.diff.unchanged, vec![s1.clone()]);
        assert!(ix.next.tags.iter().any(|t| t[0] == "d" && t[1] == coord_parts(&root).unwrap().2), "the owner's index, same d");
        let next_a: Vec<&str> = ix.next.tags.iter().filter(|t| t[0] == "a").map(|t| t[1].as_str()).collect();
        assert_eq!(next_a, vec![s1.as_str(), s2.as_str(), ix.diff.added[0].coordinate.as_str()], "replaced sections stay at their own coordinates; the glossary is appended");
        assert_eq!(rv.definitions.len(), 2);
        assert!(rv.definitions.iter().any(|d| d.coordinate == coords[0] && d.promoted_in_source));
        assert!(rv.definitions.iter().any(|d| d.coordinate == coords[1] && !d.promoted_in_source));
        // the requester may read it too; a stranger may not
        assert_eq!(merge_requests::review(&engine, &mr.id, &user_pk).await.unwrap().role, "requester");
        assert!(matches!(merge_requests::review(&engine, &mr.id, &"c".repeat(64)).await, Err(EngineError::Forbidden(_))));

        // The reader's load pass shows the ask as a card under its target.
        let loaded = insertions::load_insertions(&engine, serde_json::from_value(json!({ "root": root, "policy": "local_only", "counts": true })).unwrap()).await.unwrap();
        let ask = loaded.insertions.iter().find(|i| i.role == insertions::InsertionRole::Ask).expect("an ask row");
        assert_eq!(ask.anchor.parent, root);
        let mrs = ask.merge_request.as_ref().unwrap();
        assert_eq!((mrs.id.as_str(), mrs.status), (mr.id.as_str(), MergeStatus::Open));
        assert_eq!(mrs.pubkey, user_pk);
        let notes = loaded.insertions.iter().filter(|i| !matches!(i.role, insertions::InsertionRole::Ask | insertions::InsertionRole::Request)).count();
        assert_eq!(loaded.counts.as_ref().unwrap().total, notes, "asks are not notes (2 definitions + B's glossary bundle)");
        assert_eq!(notes, 3);

        // Merging: the requester is refused; the owner signs their next
        // versions under their own d's and the + follows.
        let asst_signing = engine.assistant_signing().unwrap().clone();
        assert!(matches!(merge_requests::merge(&engine, &signing, &mr.id, false, None, false).await, Err(EngineError::Forbidden(_))));
        let merged = merge_requests::merge(&engine, &asst_signing, &mr.id, false, None, false).await.unwrap();
        assert!(merged.merged && merged.status == MergeStatus::Merged);
        assert_eq!(merged.sections.len(), 1);
        assert_eq!(merged.sections[0].coordinate, s2, "the owner's own coordinate");
        assert_eq!(merged.sections[0].event["pubkey"], asst_pk);
        assert_eq!(merged.index.as_ref().unwrap()["pubkey"], asst_pk);
        assert_eq!(merged.reaction["content"], "+");
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        let cur2 = engine.get_addressable(30040, &asst_pk, coord_parts(&root).unwrap().2, crate::engine::FetchPolicy::LocalOnly).await.unwrap().unwrap();
        assert_ne!(cur2["id"], index_id, "the owner's index moved to the merged version");
        assert!(index_children(&cur2).iter().any(|c| c == &ix.diff.added[0].coordinate), "glossary in the owner's index");
        let s2_now = engine.get_addressable(30041, &asst_pk, coord_parts(&s2).unwrap().2, crate::engine::FetchPolicy::LocalOnly).await.unwrap().unwrap();
        assert_eq!(s2_now["content"].as_str().unwrap().matches("{{ref:").count(), 2, "the owner's §2 carries the refs");
        // Notifications: the owner's open acts are empty, the ask sits in
        // `done`; the requester's `mine` row says merged.
        let prefs = crate::notifications::Prefs::default();
        let owner_n = notifications::list_notifications(&engine, &asst_pk, &prefs, "open").await.unwrap();
        assert!(owner_n.acts.iter().all(|r| r.key != "818"), "no open 818 left");
        assert_eq!(owner_n.done.len(), 1);
        assert_eq!(owner_n.done[0].status.as_deref(), Some("merged"));
        assert!(owner_n.done[0].verdict.is_some());
        let owner_all = notifications::list_notifications(&engine, &asst_pk, &prefs, "all").await.unwrap();
        assert!(owner_all.acts.iter().any(|r| r.key == "818" && r.status.as_deref() == Some("merged")) && owner_all.done.is_empty());
        let mine_n = notifications::list_notifications(&engine, &user_pk, &prefs, "open").await.unwrap();
        assert_eq!(mine_n.mine.len(), 1);
        assert_eq!(mine_n.mine[0].status.as_deref(), Some("merged"));
        assert!(mine_n.mine[0].summary.ends_with("— merged"));
        assert!(mine_n.acts.iter().any(|r| r.key == "7-on-my-818" && r.status.as_deref() == Some("merged")), "the verdict reaches the requester as an act: {:?}", mine_n.acts.iter().map(|r| r.key.clone()).collect::<Vec<_>>());
        let ask2 = insertions::load_insertions(&engine, serde_json::from_value(json!({ "root": root, "policy": "local_only" })).unwrap()).await.unwrap();
        assert_eq!(ask2.insertions.iter().find(|i| i.role == insertions::InsertionRole::Ask).unwrap().merge_request.as_ref().unwrap().status, MergeStatus::Merged);

        // A fresh 818 (hand-built by B on the owner's index) is declined with a reason.
        let t2 = crate::publication::merge_request::template(&root, Some(cur2["id"].as_str().unwrap()), Some(dr.index["id"].as_str().unwrap()), &asst_pk, "again", &crate::publication::merge_request::MergeHints::default(), unix_now_i64() + 5).unwrap();
        let (_, user_signer) = resolve_publish_signer(&engine, &signing, SignAs::User).await.unwrap();
        let mut t2 = t2;
        t2.pubkey = Some(user_pk.clone());
        let mr2 = user_signer.sign(t2).await.unwrap();
        let _ = finalize_publish(&engine, None, vec![mr2.clone()], false, None, true).await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        let mr2_id = mr2["id"].as_str().unwrap();
        let declined = merge_requests::react_inner(&engine, &asst_signing, mr2_id, '-', Some("not now"), false, None, false).await.unwrap();
        assert_eq!(declined.status, MergeStatus::Declined);
        assert_eq!(declined.reaction["content"], "- not now");
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert_eq!(merge_requests::list(&engine, &user_pk, "requester", "all").await.unwrap().requests.iter().find(|r| r.request.id == mr2_id).unwrap().status, MergeStatus::Declined);
        let (_, mut t) = merge_requests::reaction_for(&engine, &mr.id, '+', Some("thanks"), &asst_pk).await.unwrap();
        t.pubkey = Some(asst_pk.clone());
        let reaction = engine.assistant_signing().unwrap().sign(t).await.unwrap();
        assert_eq!(reaction["content"], "+ thanks");
        let _ = finalize_publish(&engine, None, vec![reaction], false, None, true).await.unwrap();
        let after = merge_requests::list(&engine, &user_pk, "requester", "all").await.unwrap();
        assert_eq!(after.requests.iter().find(|r| r.request.id == mr.id).unwrap().status, MergeStatus::Merged);
        assert!(merge_requests::list(&engine, &asst_pk, "owner", "open").await.unwrap().requests.is_empty(), "merged + declined: nothing open");
        let _ = event_tags(&index);
    }

    /// Requests end to end: an unsigned record → listed open → answered by the
    /// assistant tool (coordinates recorded, no reply event since nothing was
    /// signed); a signed request → a kind-1111 mention of the assistant in the
    /// store → the answer posts the assistant's reply under it.
    #[tokio::test]
    async fn test_annotation_requests_unsigned_and_signed() {
        use crate::identity::{encode_nsec, IdentitySession};
        use crate::requests::{RequestStatus, REQUEST_TAG};
        const USER_SEC: &str = "0000000000000000000000000000000000000000000000000000000000000007";
        const ASST_SEC: &str = "0000000000000000000000000000000000000000000000000000000000000008";

        let dir = tempfile::tempdir().unwrap();
        let mut engine = crate::engine::Engine::new(dir.path()).unwrap();
        let user = Arc::new(Mutex::new(IdentitySession::new()));
        let user_pk = user
            .lock()
            .unwrap()
            .login_nsec(&encode_nsec(USER_SEC).unwrap())
            .unwrap();
        let asst = Arc::new(Mutex::new(IdentitySession::new()));
        let asst_pk = asst
            .lock()
            .unwrap()
            .login_nsec(&encode_nsec(ASST_SEC).unwrap())
            .unwrap();
        engine.set_user_session(user.clone());
        engine.set_assistant_session(asst.clone());
        engine.set_assistant_signing(crate::signing::SigningController::new(asst));
        let engine = Arc::new(engine);
        std::mem::forget(dir);
        let signing = crate::signing::SigningController::new(user);
        let cx = crate::tools::ToolCx {
            engine: engine.clone(),
            chat: Arc::new(Mutex::new(ChatState::new())),
        };

        // A publication to anchor to.
        let saved = crate::tools::dispatch(
            &cx,
            "save_draft",
            json!({ "title": "Data science overviews", "sections": [{ "title": "Linear regression", "content": "y = Xb" }] }),
        )
        .await
        .unwrap();
        let out = crate::tools::dispatch(&cx, "sign_draft", json!({ "draft_id": saved["draft_id"] }))
            .await
            .unwrap();
        let index = crate::query::query_by_id(engine.ndb(), out["publication_id"].as_str().unwrap())
            .unwrap()
            .unwrap();
        let root = crate::publication::insertion::event_coordinate(&index).unwrap();
        let section = crate::publication::insertion::index_children(&index)[0].clone();

        // Unsigned request (the default): a local record, no event, no
        // assistant identity involved.
        let Json(created) = insertions_req_create(&engine, &signing, json!({
            "root": root, "parent": section, "task": "derive it two ways", "scope": ["section", "web"], "output": "kasten"
        }))
        .await;
        assert_eq!(created.request.status, RequestStatus::Open);
        assert!(created.request.event_id.is_none(), "unsigned: no event");
        assert!(created.request.coordinate.is_none());
        assert!(created.request.parent_event_id.is_some(), "parent version pinned from the store");
        assert_eq!(created.request.scope, vec!["section", "web"]);
        assert_eq!(created.request.output, "kasten");

        let listed = crate::tools::dispatch(&cx, "list_requests", json!({ "root": root })).await.unwrap();
        assert_eq!(listed["count"], 1);
        assert_eq!(listed["requests"][0]["id"], created.request.id);

        // The assistant writes a note and closes the record by hand.
        let note = crate::tools::dispatch(
            &cx,
            "propose_insertion",
            json!({ "root": root, "parent": section, "placement": "after", "title": "Closed form", "content": "b = (X'X)^-1 X'y" }),
        )
        .await
        .unwrap();
        let answered = crate::tools::dispatch(
            &cx,
            "answer_request",
            json!({ "request_id": created.request.id, "summary": "One note, closed form.", "coordinates": [note["coordinate"]] }),
        )
        .await
        .unwrap();
        assert_eq!(answered["status"], "answered");
        assert_eq!(answered["answer"]["coordinates"][0], note["coordinate"]);
        assert_eq!(answered["answer"]["by"], asst_pk);
        assert!(answered["answer"].get("reply_event_id").is_none(), "no reply event exists any more");
        let open = crate::tools::dispatch(&cx, "list_requests", json!({})).await.unwrap();
        assert_eq!(open["count"], 0, "answered requests leave the open list");

        // Signed request: a kind-30041 annotation on the section, signed by
        // the USER, kept local — the same shape as the notes that answer it.
        let Json(signed) = insertions_req_create(&engine, &signing, json!({
            "root": root, "parent": section, "task": "history of the method", "context": "y = Xb", "sign": true
        }))
        .await;
        let ev = signed.event.expect("signed event");
        assert_eq!(ev["kind"], 30041);
        assert_eq!(ev["pubkey"], user_pk, "the user signs the ask");
        let tags = crate::publication::insertion::event_tags(&ev);
        // The only `p` is the anchor's parent author (the index was signed
        // by the assistant tool here) — no separate assistant mention.
        assert_eq!(tags.iter().filter(|t| t[0] == "p").count(), 1, "no assistant mention");
        assert!(tags.iter().any(|t| t[0] == "p" && t[1] == index["pubkey"]));
        assert!(tags.iter().any(|t| t[0] == "t" && t[1] == REQUEST_TAG));
        assert!(tags.iter().any(|t| t[0] == "A" && t[1] == root), "rooted at the publication like any insertion");
        assert!(tags.iter().any(|t| t[0] == "a" && t[1] == section), "anchored to the section");
        assert!(tags.iter().any(|t| t[0] == "output" && t[1] == "notes"));
        assert!(tags.iter().any(|t| t[0] == "context" && t[1] == "y = Xb"));
        assert!(tags.iter().any(|t| t[0] == "m" && t[1] == "text/markdown"));
        assert!(tags.iter().any(|t| t[0] == "title" && t[1] == "history of the method"), "title derived from the ask");
        assert_eq!(signed.request.event_id.as_deref(), ev["id"].as_str());
        let coord = signed.request.coordinate.clone().expect("a signed request has a coordinate");
        assert_eq!(coord, crate::publication::insertion::event_coordinate(&ev).unwrap());
        assert!(crate::query::query_by_id(engine.ndb(), ev["id"].as_str().unwrap()).unwrap().is_some());

        // The reader sees it among the insertions as a request, not a note.
        let loaded = insertions::load_insertions(
            &engine,
            serde_json::from_value(json!({ "root": root, "policy": "local_only" })).unwrap(),
        )
        .await
        .unwrap();
        let req_item = loaded
            .insertions
            .iter()
            .find(|i| i.coordinate == coord)
            .expect("the request loads with the insertions");
        assert_eq!(req_item.role, insertions::InsertionRole::Request);
        assert!(req_item.request.is_none());
        let note_item = loaded
            .insertions
            .iter()
            .find(|i| i.coordinate == note["coordinate"])
            .unwrap();
        assert_eq!(note_item.role, insertions::InsertionRole::Note);
        assert!(note_item.request.is_none(), "a note written for no request points nowhere");

        // Open until a note points at it; the record and the event are one
        // entry in the list (deduped by coordinate).
        let open = crate::tools::dispatch(&cx, "list_requests", json!({ "root": root })).await.unwrap();
        assert_eq!(open["count"], 1);
        assert_eq!(open["requests"][0]["id"], signed.request.id);
        assert_eq!(open["requests"][0]["coordinate"], coord);

        // `request` must be a 30041 coordinate.
        let bad = crate::tools::dispatch(
            &cx,
            "propose_insertion",
            json!({ "root": root, "parent": section, "title": "x", "content": "y", "request": signed.request.id }),
        )
        .await;
        assert!(bad.is_err(), "a record id is not a request pointer");

        // The answer: an ordinary insertion that points at the request.
        let answer_note = crate::tools::dispatch(
            &cx,
            "propose_insertion",
            json!({ "root": root, "parent": section, "title": "Gauss and Legendre", "content": "1805, 1809.", "request": coord }),
        )
        .await
        .unwrap();
        assert_eq!(answer_note["request"], coord);
        let answer_ev = crate::query::query_by_id(engine.ndb(), answer_note["id"].as_str().unwrap())
            .unwrap()
            .unwrap();
        let atags = crate::publication::insertion::event_tags(&answer_ev);
        assert!(atags.iter().any(|t| t[0] == "request" && t[1] == coord), "the note carries the pointer");
        let loaded = insertions::load_insertions(
            &engine,
            serde_json::from_value(json!({ "root": root, "policy": "local_only" })).unwrap(),
        )
        .await
        .unwrap();
        let ans_item = loaded
            .insertions
            .iter()
            .find(|i| i.coordinate == answer_note["coordinate"])
            .unwrap();
        assert_eq!(ans_item.role, insertions::InsertionRole::Note);
        assert_eq!(ans_item.request.as_deref(), Some(coord.as_str()), "engine derives the pointer");

        // Answered is derived from the pointer — no answer_request needed.
        let open = crate::tools::dispatch(&cx, "list_requests", json!({ "root": root })).await.unwrap();
        assert_eq!(open["count"], 0, "a pointed-at request is answered");
        let all = crate::tools::dispatch(&cx, "list_requests", json!({ "root": root, "status": "all" })).await.unwrap();
        assert_eq!(all["count"], 2);
        let derived = all["requests"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["id"] == signed.request.id)
            .unwrap();
        assert_eq!(derived["status"], "answered");
        assert_eq!(derived["answer"]["coordinates"][0], answer_note["coordinate"]);
        assert_eq!(derived["answer"]["by"], asst_pk);
        let got = insertions_req::get_request(&engine, &signed.request.id).unwrap();
        assert_eq!(got.status, RequestStatus::Answered);

        // A signed request with no record (the record deleted, or one that
        // arrived from a relay) still lists, from the event alone.
        let store = crate::requests::RequestStore::new(engine.data_dir()).unwrap();
        store.delete(&signed.request.id).unwrap();
        let all = crate::tools::dispatch(&cx, "list_requests", json!({ "root": root, "status": "all" })).await.unwrap();
        assert_eq!(all["count"], 2, "the event stands in for the record");
        let from_event = all["requests"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["coordinate"] == coord)
            .expect("listed from the event");
        assert!(from_event["id"].as_str().unwrap().starts_with("ev_"));
        assert_eq!(from_event["task"], "history of the method");
        assert_eq!(from_event["context"], "y = Xb");
        assert_eq!(from_event["status"], "answered");
        assert_eq!(from_event["parent"], section);
        let ev_id = from_event["id"].as_str().unwrap().to_string();
        assert!(insertions_req::get_request(&engine, &ev_id).is_ok());
        let closed = crate::tools::dispatch(
            &cx,
            "answer_request",
            json!({ "request_id": ev_id, "summary": "x" }),
        )
        .await;
        assert!(closed.is_err(), "no record to close — the notes are the answer");
    }

    async fn insertions_req_create(
        engine: &AppState,
        signing: &crate::signing::SigningController,
        body: Value,
    ) -> Json<insertions_req::RequestResponse> {
        let req: insertions_req::CreateRequest = serde_json::from_value(body).unwrap();
        insertions_req::create_handler(State(engine.clone()), Extension(signing.clone()), Json(req))
            .await
            .unwrap()
    }
    use super::requests as insertions_req;

    #[test]
    fn test_nip46_is_a_config_source_now() {
        use crate::identity::IdentitySource;
        assert!(matches!(
            IdentitySource::from_config_str("nip46"),
            Some(IdentitySource::Nip46 { signer_id: None })
        ));
    }

    #[tokio::test]
    async fn test_context_sets_round_trip() {
        let state = make_state();
        let _ = context_entry_add(State(state.clone()), Json(literal("one", "1")))
            .await
            .unwrap();
        let Json(sum) = context_sets_save(
            State(state.clone()),
            Json(SaveContextSetRequest {
                name: "reading".into(),
            }),
        )
        .await
        .unwrap();
        let Json(list) = context_sets_list(State(state.clone())).await.unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].id, sum.id);
        assert_eq!(list[0].entry_count, 1);
        let _ = context_clear(State(state.clone())).await.unwrap();
        let Json(set) = context_sets_load(State(state.clone()), axum::extract::Path(sum.id.clone()))
            .await
            .unwrap();
        assert_eq!(set.len(), 1);
        let _ = context_sets_delete(State(state.clone()), axum::extract::Path(sum.id.clone()))
            .await
            .unwrap();
        assert!(context_sets_load(State(state), axum::extract::Path(sum.id))
            .await
            .is_err());
    }

    #[tokio::test]
    async fn test_context_tools_write_the_set_directly() {
        use crate::context::ContextOrigin;
        let state = make_state();
        let cx = crate::tools::ToolCx {
            engine: state.engine.clone(),
            chat: state.chat.clone(),
        };
        let v = crate::tools::dispatch(
            &cx,
            "add_to_context",
            json!({ "title": "Idea", "content": "from the model" }),
        )
        .await
        .unwrap();
        assert_eq!(v["type"], "context");
        assert_eq!(v["added"], true);
        {
            let chat = state.chat.lock().unwrap();
            assert_eq!(chat.context.len(), 1);
            assert_eq!(chat.context.entries[0].origin, ContextOrigin::Assistant);
        }
        // Persisted without any web round-trip.
        let store = crate::context::ContextStore::new(state.engine.data_dir()).unwrap();
        assert_eq!(store.load_active().unwrap().unwrap().len(), 1);

        let g = crate::tools::dispatch(&cx, "get_context", json!({})).await.unwrap();
        assert_eq!(g["count"], 1);
        assert!(g["entries"][0].get("content").is_none());
        let g = crate::tools::dispatch(&cx, "get_context", json!({ "full": true }))
            .await
            .unwrap();
        assert_eq!(g["entries"][0]["content"], "from the model");
        let id = g["entries"][0]["id"].as_str().unwrap().to_string();

        let r = crate::tools::dispatch(&cx, "remove_from_context", json!({ "id": id }))
            .await
            .unwrap();
        assert_eq!(r["removed"], true);
        assert!(state.chat.lock().unwrap().context.is_empty());
    }

    /// Notifications: the rules run over the local store for the logged-in
    /// user; asks are fixed, activity follows the preferences, counts split
    /// by `how`, and nothing that names someone else ever appears.
    #[tokio::test]
    async fn test_notifications_list_follows_rules_and_prefs() {
        use crate::identity::{encode_nsec, IdentitySession};
        use crate::notifications::{How, Prefs};
        const ME_SEC: &str = "0000000000000000000000000000000000000000000000000000000000000009";
        const THEM_SEC: &str = "000000000000000000000000000000000000000000000000000000000000000b";

        fn signed(sec: &str, kind: u64, content: &str, tags: Vec<Vec<&str>>, t: u64) -> Value {
            use secp256k1::{PublicKey, Secp256k1, SecretKey};
            use sha2::{Digest, Sha256};
            let secp = Secp256k1::new();
            let sk = SecretKey::from_slice(&hex::decode(sec).unwrap()).unwrap();
            let pk = hex::encode(&PublicKey::from_secret_key(&secp, &sk).serialize()[1..33]);
            let tags: Vec<Vec<String>> = tags.iter().map(|t| t.iter().map(|s| s.to_string()).collect()).collect();
            let serial = serde_json::to_string(&json!([0, pk, t, kind, tags, content])).unwrap();
            let id = hex::encode(Sha256::digest(serial.as_bytes()));
            let sig = crate::identity::sign_event_hash(&id, sec).unwrap();
            json!({ "id": id, "pubkey": pk, "created_at": t, "kind": kind, "tags": tags, "content": content, "sig": sig })
        }

        let dir = tempfile::tempdir().unwrap();
        let mut engine = crate::engine::Engine::new(dir.path()).unwrap();
        let user = Arc::new(Mutex::new(IdentitySession::new()));
        let me = user.lock().unwrap().login_nsec(&encode_nsec(ME_SEC).unwrap()).unwrap();
        engine.set_user_session(user.clone());
        let engine = Arc::new(engine);
        let data_dir = dir.path().to_path_buf();
        std::mem::forget(dir);

        // my publication: an index and one section, signed by me
        let sec = signed(ME_SEC, 30041, "body", vec![vec!["d", "s1"], vec!["title", "Against method"]], 100);
        let sec_coord = format!("30041:{me}:s1");
        let idx = signed(ME_SEC, 30040, "", vec![vec!["d", "pub"], vec!["title", "On Method"], vec!["a", &sec_coord]], 101);
        let root = format!("30040:{me}:pub");
        // theirs: a highlight of my section, a comment on my root, an 818 to me, a reaction to nothing of mine,
        // and a signed annotation request on my publication
        let hl = signed(THEM_SEC, 9802, "the burden is on the newcomer", vec![vec!["a", &sec_coord], vec!["p", &me]], 200);
        let cm = signed(THEM_SEC, 1111, "needs Mill", vec![vec!["A", &root], vec!["K", "30040"], vec!["P", &me]], 201);
        let mr = signed(THEM_SEC, 818, "relink 2 terms", vec![vec!["a", &root], vec!["e", &"1".repeat(64)], vec!["p", &me]], 202);
        let rx = signed(THEM_SEC, 7, "+", vec![vec!["e", &"9".repeat(64)], vec!["p", &"c".repeat(64)]], 203);
        let rq = signed(THEM_SEC, 30041, "define these words in the context of these events: newcomer",
            vec![vec!["d", "rq1"], vec!["title", "Define: newcomer"], vec!["t", "annotation-request"], vec!["A", &root], vec!["a", &sec_coord]], 204);
        for ev in [&sec, &idx, &hl, &cm, &mr, &rx, &rq] {
            engine.ingest_event(&serde_json::to_string(ev).unwrap()).unwrap();
        }
        tokio::time::sleep(std::time::Duration::from_millis(400)).await;

        // defaults: the asks only
        let prefs = Prefs::load(&data_dir);
        let r = notifications::list_notifications(&engine, &me, &prefs, "open").await.unwrap();
        let act_keys: Vec<&str> = r.acts.iter().map(|x| x.key.as_str()).collect();
        assert!(act_keys.contains(&"818"), "the 818 is an ask: {act_keys:?}");
        assert!(act_keys.contains(&"request-on-mine"), "the signed request is an ask: {act_keys:?}");
        assert_eq!(r.acts.len(), 2);
        assert!(r.activity.is_empty(), "9802 / 1111 are off by default");
        assert_eq!(r.counts.acts, 2);
        let mr_row = r.acts.iter().find(|x| x.key == "818").unwrap();
        assert_eq!(mr_row.anchor.root.as_deref(), Some(root.as_str()));
        assert!(mr_row.summary.contains("merge request on On Method"), "{}", mr_row.summary);
        assert_eq!(mr_row.status.as_deref(), Some("open"), "an 818 with no verdict yet is open");
        assert!(mr_row.verdict.is_none());
        assert!(r.done.is_empty());
        assert!(r.mine.is_empty());

        // enable highlights (count) + comments (list): both show, the stray reaction never does
        let mut prefs = Prefs::load(&data_dir);
        prefs.set("9802", Some(true), Some(How::Count)).unwrap();
        prefs.set("1111", Some(true), Some(How::List)).unwrap();
        prefs.save(&data_dir).unwrap();
        let r = notifications::list_notifications(&engine, &me, &Prefs::load(&data_dir), "open").await.unwrap();
        let keys: Vec<&str> = r.activity.iter().map(|x| x.key.as_str()).collect();
        assert_eq!(keys.len(), 2, "{keys:?}");
        assert!(keys.contains(&"9802") && keys.contains(&"1111"));
        assert!(!r.activity.iter().chain(r.acts.iter()).any(|x| x.kind == 7), "a reaction to nothing of mine never appears");
        assert_eq!((r.counts.acts, r.counts.activity_count, r.counts.activity_list), (2, 1, 1));
        let hl_row = r.activity.iter().find(|x| x.key == "9802").unwrap();
        assert!(hl_row.summary.contains("highlighted §Against method of On Method"), "{}", hl_row.summary);
        assert_eq!(hl_row.anchor.parent.as_deref(), Some(sec_coord.as_str()));

        // turning on the generic reaction rule still keeps the unrelated 7 out
        prefs.set("7", Some(true), None).unwrap();
        let r = notifications::list_notifications(&engine, &me, &prefs, "open").await.unwrap();
        assert!(!r.activity.iter().any(|x| x.kind == 7));

        // muted author → nothing from them
        engine.ignore_list().write().await.pubkeys.insert(hl["pubkey"].as_str().unwrap().to_string());
        let r = notifications::list_notifications(&engine, &me, &prefs, "open").await.unwrap();
        assert!(r.acts.is_empty() && r.activity.is_empty(), "the ignore list applies before counting");
    }
}
