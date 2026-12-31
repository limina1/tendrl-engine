//! Core unified query engine
//!
//! Provides a unified interface for querying events from local nostrdb
//! with optional relay backfill based on configurable fetch policies.

use crate::config::{EmbeddingConfig, RelayConfig};
use crate::embedding::{EmbeddingIndex, EmbeddingStatus};
use crate::error::{EngineError, Result};
use crate::network::{self, FetchTrigger, NetworkActivity, NetworkMode};
use crate::relay_store::{RelayStore, RelaySets};
use crate::search::{self, SearchQuery, SearchResponse};
use crate::{query, relay};
use nostrdb::{Config, IngestMetadata, Ndb};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::Path;
use std::sync::Arc;
use tokio::sync::RwLock;
// Separate sync RwLock for relay_config — guards short-lived
// read/write of in-memory URL lists. Never held across .await.
use std::sync::RwLock as StdRwLock;
use tracing::{debug, info, warn};

/// Upper bound on authors fetched in one profile backfill — keeps a
/// large result set from issuing an unwieldy REQ to relays.
pub(crate) const PROFILE_BACKFILL_CAP: usize = 200;

/// nostrdb fetch limit for a query that must be post-filtered in memory
/// (multi-char tag / `has:` / `count:` / keyword). Such constraints are
/// not indexable, so the scan must see every candidate — this bound is
/// "effectively unbounded" for any realistic local DB while staying well
/// inside `i32` (nostrdb's query-limit type).
const EXHAUSTIVE_SCAN_LIMIT: usize = 1_000_000;

/// Max relays a multi-relay read fans out to concurrently. Mirrors the
/// publish path's bounded fanout (relay.rs MAX_CONCURRENT = 16, over
/// relay×event pairs); reads are one socket per relay, so 8 keeps worst-case
/// open sockets modest while collapsing the serial 15s-per-relay stacking.
const READ_FANOUT: usize = 8;

/// How long a section stays on the unreachable skip-list before the
/// background sync retries it — also the fallback cadence for the full
/// missing-sections pass when nothing new was ingested.
const UNREACHABLE_RETRY_TTL: std::time::Duration = std::time::Duration::from_secs(30 * 60);

/// Extract the `d` tag value from an event's tags.
pub(crate) fn event_d_tag(event: &Value) -> Option<&str> {
    event.get("tags").and_then(|v| v.as_array()).and_then(|tags| {
        tags.iter().find_map(|tag| {
            let arr = tag.as_array()?;
            if arr.first()?.as_str()? == "d" {
                arr.get(1)?.as_str()
            } else {
                None
            }
        })
    })
}

/// The text an event contributes to the embedding index: "title\ncontent",
/// degrading to whichever half exists. `None` when there is nothing to embed.
fn event_embed_text(event: &Value) -> Option<String> {
    let content = event.get("content").and_then(|v| v.as_str()).unwrap_or("");
    let title = event
        .get("tags")
        .and_then(|t| t.as_array())
        .and_then(|tags| {
            tags.iter().find_map(|tag| {
                let arr = tag.as_array()?;
                if arr.first()?.as_str()? == "title" {
                    arr.get(1)?.as_str()
                } else {
                    None
                }
            })
        })
        .unwrap_or("");

    let text = if title.is_empty() {
        content.to_string()
    } else if content.is_empty() {
        title.to_string()
    } else {
        format!("{title}\n{content}")
    };
    if text.trim().is_empty() {
        None
    } else {
        Some(text)
    }
}

/// Floor for how many contributing event ids a `count:` histogram bucket
/// carries. The cap normally tracks the query's result limit; this keeps
/// a deliberately tiny `limit:1` from also collapsing the unfold lists.
const MIN_BUCKET_ID_CAP: usize = 50;

/// How long the enumerated kind set stays valid. It only changes when a
/// kind is stored for the first time, and the cost of being briefly
/// stale is that a brand-new kind is missing from one aggregation.
const KNOWN_KINDS_TTL_SECS: u64 = 300;

/// Does this NIP-01 filter give nostrdb something to seek on?
///
/// Ids, kinds, authors, and single-letter tag keys each select a real
/// index. A filter with only `limit`/`since`/`until` selects none, and
/// falls to the created-at plan — the one plan with a truncated start key
/// (see `stats::compute_inventory`), so it under-returns.
fn filter_is_indexable(filter: &Value) -> bool {
    let Some(obj) = filter.as_object() else {
        return false;
    };
    obj.keys()
        .any(|k| matches!(k.as_str(), "ids" | "kinds" | "authors") || k.starts_with('#'))
}

/// How long a local-DB inventory snapshot stays servable. The DB only
/// moves as fast as ingest, and the panel shows the snapshot time, so a
/// minute of staleness costs nothing and saves a full scan per open.
const INVENTORY_TTL_SECS: u64 = 60;

/// Fetch policy determines how the engine retrieves events
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FetchPolicy {
    /// Only query local nostrdb, never fetch from relays
    LocalOnly,
    /// Try local first, fetch from relays if no results (default)
    #[default]
    LocalFirst,
    /// Always fetch from relays, merge with local results
    FetchAlways,
}

impl std::str::FromStr for FetchPolicy {
    type Err = EngineError;

    fn from_str(s: &str) -> Result<Self> {
        match s.to_lowercase().as_str() {
            "local_only" | "localonly" => Ok(FetchPolicy::LocalOnly),
            "local_first" | "localfirst" => Ok(FetchPolicy::LocalFirst),
            "fetch_always" | "fetchalways" => Ok(FetchPolicy::FetchAlways),
            _ => Err(EngineError::InvalidFilter(format!(
                "Unknown fetch policy: {}. Valid values: local_only, local_first, fetch_always",
                s
            ))),
        }
    }
}

/// Source information for query results
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QuerySource {
    /// Number of events from local database
    pub local_count: usize,
    /// Number of events fetched from relays
    pub relay_count: usize,
}

/// Response from a query operation
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueryResponse {
    /// The retrieved events
    pub events: Vec<Value>,
    /// Total count of events
    pub count: usize,
    /// Source breakdown
    pub source: QuerySource,
}

/// Persistent ignore list for hiding events from feed/search
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct IgnoreList {
    /// Event IDs to ignore (hex)
    pub event_ids: std::collections::HashSet<String>,
    /// Pubkeys to ignore (hex) — all events from these authors
    pub pubkeys: std::collections::HashSet<String>,
    /// Addressable coordinates to ignore (`kind:pubkey:d_tag`) — hides a
    /// replaceable publication across every version, so a re-publish under a
    /// new event id stays hidden. `#[serde(default)]` keeps older
    /// `ignored.json` files (which lack this field) loadable.
    #[serde(default)]
    pub coordinates: std::collections::HashSet<String>,
}

impl IgnoreList {
    fn path(data_dir: &Path) -> std::path::PathBuf {
        data_dir.parent().unwrap_or(data_dir).join("ignored.json")
    }

    pub fn load(data_dir: &Path) -> Self {
        let path = Self::path(data_dir);
        if let Ok(data) = std::fs::read_to_string(&path) {
            serde_json::from_str(&data).unwrap_or_default()
        } else {
            Self::default()
        }
    }

    pub fn save(&self, data_dir: &Path) -> Result<()> {
        let path = Self::path(data_dir);
        let data = serde_json::to_string_pretty(self)
            .map_err(|e| EngineError::Database(format!("Failed to serialize ignore list: {e}")))?;
        std::fs::write(&path, data)
            .map_err(|e| EngineError::Database(format!("Failed to write ignore list: {e}")))?;
        Ok(())
    }

    pub fn is_ignored(&self, event_id: &str, pubkey: &str) -> bool {
        self.event_ids.contains(event_id) || self.pubkeys.contains(pubkey)
    }

    /// True if the addressable coordinate (`kind:pubkey:d_tag`) is hidden.
    /// Also honours the legacy convention of stuffing the coordinate into
    /// `event_ids` (pre-`coordinates` builds) so old state keeps working.
    pub fn is_coordinate_ignored(&self, coordinate: &str) -> bool {
        self.coordinates.contains(coordinate) || self.event_ids.contains(coordinate)
    }
}

/// The main Nostr Engine
pub struct Engine {
    /// The nostrdb instance
    ndb: Arc<Ndb>,
    /// Relay configuration (general, publish, fetch sets).
    ///
    /// URL fields are mirrored from `RelayStore` at boot; thereafter the
    /// `RwLock` allows `add_relay`/`remove_relay` to mutate the live copy
    /// at runtime via `&self` (so API handlers can take effect without a
    /// restart). Read sites clone before any `.await`.
    relay_config: StdRwLock<RelayConfig>,
    /// Persistent backing for the working relay sets — writes through
    /// to `<data_dir>/relays.json` on every `add_relay` / `remove_relay`.
    relay_store: RelayStore,
    /// Data directory path
    data_dir: std::path::PathBuf,
    /// Config file path (for saving changes from UI)
    config_path: Option<std::path::PathBuf>,
    /// Live user identity session — source of truth for `by:me` and owner
    /// scoping. Wired once at boot; replaces the former config-seeded pubkey.
    user_session: Option<crate::signing::IdentityHandle>,
    /// Live assistant identity session — source of truth for `by:assistant`.
    assistant_session: Option<crate::signing::IdentityHandle>,
    /// The assistant's signing controller — engine key or a bunker, over the
    /// assistant session. Never the user's controller.
    assistant_signing: Option<crate::signing::SigningController>,
    /// The narrow NIP-42 capability the relay client authenticates with
    /// (kind 22242 only, as the *user*). `None` until `server::start`
    /// wires the `SigningController`; relay auth degrades to "not
    /// authenticated" without it.
    auth_signer: Option<crate::signing::AuthSigner>,
    /// Optional embedding index for semantic search
    embedding: Option<Arc<RwLock<EmbeddingIndex>>>,
    /// Event kinds eligible for embedding. Seeded from
    /// `config.embedding.embed_kinds` in `init_embedding`; mutable at runtime
    /// via `set_embed_kinds` (which also writes through to `config.toml`) so
    /// the UI's Embedding-settings panel takes effect without a restart.
    embed_kinds: StdRwLock<Vec<u16>>,
    /// Whether retrieval (relay fetch) and publishing automatically embed new
    /// events of the configured kinds. When false, embedding only happens via
    /// the manual `/embed/sync` + `/embed/reindex` endpoints. Seeded from
    /// `config.embedding.auto_embed`; toggled at runtime via `set_auto_embed`
    /// (write-through to `config.toml`).
    auto_embed: std::sync::atomic::AtomicBool,
    /// Ignore list for filtering events
    ignore_list: RwLock<IgnoreList>,
    /// Documents folder path
    documents_dir: std::path::PathBuf,
    /// Claude Code sessions directory
    claude_sessions_dir: Option<std::path::PathBuf>,
    /// Network activity tracker (mode + fetch log)
    network: Arc<NetworkActivity>,
    /// The local store's change stream (`store_events.rs`): every ingest
    /// and every request-record change, for the reader's live re-reads.
    store_events: tokio::sync::broadcast::Sender<crate::store_events::StoreEvent>,
    /// NIP-11 relay information cache (process-wide, 1h TTL)
    nip11_cache: crate::nip11::Nip11Cache,
    /// Last local-DB inventory snapshot + the options that produced it.
    /// Computing one is a full note-table scan, so repeated panel opens
    /// are served from here for `INVENTORY_TTL_SECS` (the UI's refresh
    /// button bypasses it).
    inventory_cache:
        std::sync::Mutex<Option<(crate::stats::InventoryOptions, crate::stats::Inventory)>>,
    /// Kinds present in the local DB, and when that was last established.
    /// Enumerating them costs a full walk; the set only changes when a
    /// kind is stored for the first time, so it is cached for
    /// `KNOWN_KINDS_TTL_SECS`. Used to give `count:` aggregations an
    /// exact scan (see `kind_enumerated_filters`).
    known_kinds: std::sync::Mutex<Option<(std::time::Instant, Vec<u32>)>>,
    /// Sections (pubkey, d_tag) that the background sync tried to fetch
    /// and NO configured relay had — mapped to the time we last tried.
    /// Without this, `fetch_missing_sections` recomputes the missing set
    /// from scratch every 60s and re-requests structurally-unreachable
    /// sections from every relay forever. Entries are skipped until the
    /// retry TTL lapses; `add_relay` clears the map so a new relay gets
    /// an immediate shot at previously-unreachable sections.
    unreachable_sections: std::sync::Mutex<std::collections::HashMap<(String, String), std::time::Instant>>,
    /// Event ids of embeddable kinds ingested since the last completed embed
    /// pass. The steady-state `sync_embeddings` drains this instead of
    /// re-scanning (and re-materializing) up to 100k events every 60s tick.
    /// Capped: on overflow it is cleared and `embed_boot_scan_done` is
    /// dropped, falling back to one full reconciliation scan.
    embed_dirty: std::sync::Mutex<std::collections::HashSet<String>>,
    /// Whether a full reconciliation scan has completed since boot (or since
    /// the last reindex / dirty-set overflow). While false, `sync_embeddings`
    /// runs the full store scan; afterwards it trusts the dirty set. A
    /// created_at watermark can't replace the boot scan: events legitimately
    /// arrive with old timestamps (backfills) and nostrdb has no ingest-time
    /// index, so the scan is the one safe reconciler.
    embed_boot_scan_done: std::sync::atomic::AtomicBool,
    /// One `sync_embeddings` pass at a time. The 60s loop and the API's
    /// fire-and-forget spawns (publish / fetch handlers) used to race: both
    /// computed `to_embed` from the same snapshot and paid the ONNX cost
    /// twice per event before the insert dedup absorbed the duplicate.
    embedding_sync_guard: tokio::sync::Mutex<()>,
    /// Per-pass embedding budget (0 = unbounded). Seeded from
    /// `config.embedding.max_per_tick`; the remainder of a capped pass
    /// requeues into `embed_dirty` for later ticks. Mobile sets this low so
    /// a backlog trickles instead of saturating the cores.
    embed_max_per_tick: std::sync::atomic::AtomicUsize,
    /// Set when a 30040/30041 lands in nostrdb; `fetch_missing_sections`'
    /// background wrapper skips the whole pass (100k-index scan included)
    /// while this is false and the periodic full pass isn't due.
    sections_dirty: std::sync::atomic::AtomicBool,
    /// When the last full `fetch_missing_sections` pass ran — the fallback
    /// cadence that retries unreachable sections after their TTL lapses even
    /// when nothing new was ingested.
    last_sections_pass: std::sync::Mutex<Option<std::time::Instant>>,
    /// Wiki topics a relay-reaching lookup failed to resolve, with when.
    /// Mirrors `unreachable_sections`: without it, every resolve pass
    /// re-reached relays for the same permanently-missing topics. Entries
    /// expire after the retry TTL; relay add/reset clears the map; a
    /// user-initiated "resolve everything" (mode_confirm) bypasses it.
    wiki_topic_misses: std::sync::Mutex<std::collections::HashMap<String, std::time::Instant>>,
}

impl Engine {
    /// Create a new Engine with the specified data path
    pub fn new(data_path: &Path) -> Result<Self> {
        Self::with_relay_config(data_path, &RelayConfig::default())
    }

    /// Create a new Engine with a bootstrap relay list (test/back-compat).
    /// The relays are passed in as `initial_relays`; on first boot they
    /// seed all three working sets via the relay store.
    pub fn with_config(data_path: &Path, relays: &[&str], _timeout_ms: u64) -> Result<Self> {
        let config = RelayConfig {
            initial_relays: relays.iter().map(|s| s.to_string()).collect(),
            ..RelayConfig::default()
        };
        Self::with_relay_config(data_path, &config)
    }

    /// Create a new Engine with full relay configuration.
    ///
    /// The TOML-derived `relay_config` provides `initial_relays`, `kinds`
    /// defaults, `authors`, and `timeout_ms`. The live working URL sets
    /// (`general` / `publish` / `fetch`) come from `<data_dir>/relays.json`:
    ///
    /// - First boot (no `relays.json`): seed all three sets from
    ///   `initial_relays`, write the file, and use that as the runtime
    ///   working copy.
    /// - Subsequent boots: load the JSON file; ignore `initial_relays`
    ///   entirely. The file is the source of truth.
    pub fn with_relay_config(data_path: &Path, relay_config: &RelayConfig) -> Result<Self> {
        Self::with_database_config(data_path, relay_config, &crate::config::DatabaseConfig::default())
    }

    /// [`Self::with_relay_config`] plus database tuning — currently the LMDB
    /// mapsize knob, which the mobile host caps (nostrdb's default is a
    /// 32 GiB address-space reservation per boot; fine on desktop, bad VSS
    /// optics under Android's low-memory killer).
    pub fn with_database_config(
        data_path: &Path,
        relay_config: &RelayConfig,
        db: &crate::config::DatabaseConfig,
    ) -> Result<Self> {
        // Ensure the data directory exists
        std::fs::create_dir_all(data_path)?;

        let mut config = Config::new().set_ingester_threads(2);
        if let Some(mb) = db.mapsize_mb {
            config = config.set_mapsize(mb as usize * 1024 * 1024);
        }

        let ndb = Ndb::new(
            data_path
                .to_str()
                .ok_or_else(|| EngineError::Config("Invalid data path encoding".to_string()))?,
            &config,
        )
        .map_err(|e| EngineError::Database(format!("Failed to open nostrdb: {}", e)))?;

        info!("Opened nostrdb at {:?}", data_path);

        let ignore_list = IgnoreList::load(data_path);
        let ignored_count = ignore_list.event_ids.len()
            + ignore_list.pubkeys.len()
            + ignore_list.coordinates.len();
        if ignored_count > 0 {
            info!(
                "Loaded ignore list: {} events, {} pubkeys, {} publications",
                ignore_list.event_ids.len(),
                ignore_list.pubkeys.len(),
                ignore_list.coordinates.len()
            );
        }

        // Layer the persisted relay store on top of the (mostly-empty)
        // TOML-derived RelayConfig. First boot seeds from initial_relays.
        let relay_store = RelayStore::new(data_path)
            .map_err(|e| EngineError::Config(format!("Failed to open relay store: {e}")))?;
        let sets = if relay_store.is_first_boot() {
            info!(
                "No {} found — seeding from initial_relays ({} URLs)",
                relay_store.path().display(),
                relay_config.initial_relays.len()
            );
            let seeded = RelaySets::seed_from_initial(&relay_config.initial_relays);
            relay_store
                .save(&seeded)
                .map_err(|e| EngineError::Config(format!("Failed to seed relay store: {e}")))?;
            seeded
        } else {
            let mut loaded = relay_store
                .load()
                .map_err(|e| EngineError::Config(format!("Failed to load relay store: {e}")))?;
            // Additively merge defaults newer than this file's seed
            // generation (new default relays / resolve claims reach
            // existing installs without touching user edits).
            if loaded.apply_default_upgrades() {
                info!("Merged new default relays into {}", relay_store.path().display());
                relay_store.save(&loaded).map_err(|e| {
                    EngineError::Config(format!("Failed to persist relay upgrade: {e}"))
                })?;
            }
            loaded
        };
        let mut relay_config = relay_config.clone();
        relay_config.apply_persisted(&sets);
        info!(
            "Relays — general: {:?}, fetch: {:?}, publish: {:?}",
            relay_config.general.urls, relay_config.fetch.urls, relay_config.publish.urls
        );

        let network = Arc::new(NetworkActivity::new(NetworkMode::Confirm));
        network.set_bulk_trusted(&relay_config.bulk);

        Ok(Engine {
            ndb: Arc::new(ndb),
            relay_config: StdRwLock::new(relay_config),
            relay_store,
            data_dir: data_path.to_path_buf(),
            config_path: None,
            user_session: None,
            assistant_session: None,
            assistant_signing: None,
            auth_signer: None,
            embedding: None,
            embed_kinds: StdRwLock::new(crate::embedding::DEFAULT_EMBED_KINDS.to_vec()),
            auto_embed: std::sync::atomic::AtomicBool::new(true),
            ignore_list: RwLock::new(ignore_list),
            documents_dir: std::path::PathBuf::from("./docs"),
            claude_sessions_dir: None,
            // Confirm-first by construction: relay fetches stay gated behind
            // the approval modal until something explicitly opts into Auto.
            // main.rs still overrides this from `config.network.mode`, but the
            // pre-config default must be Confirm so a fresh / zero-config / parse-
            // failed boot never auto-fetches (matches config.rs's default_network_mode).
            network,
            store_events: tokio::sync::broadcast::channel(512).0,
            nip11_cache: crate::nip11::Nip11Cache::new(),
            inventory_cache: std::sync::Mutex::new(None),
            known_kinds: std::sync::Mutex::new(None),
            unreachable_sections: std::sync::Mutex::new(std::collections::HashMap::new()),
            embed_dirty: std::sync::Mutex::new(std::collections::HashSet::new()),
            embed_boot_scan_done: std::sync::atomic::AtomicBool::new(false),
            embedding_sync_guard: tokio::sync::Mutex::new(()),
            embed_max_per_tick: std::sync::atomic::AtomicUsize::new(0),
            // Start dirty so the first background pass after boot always runs.
            sections_dirty: std::sync::atomic::AtomicBool::new(true),
            last_sections_pass: std::sync::Mutex::new(None),
            wiki_topic_misses: std::sync::Mutex::new(std::collections::HashMap::new()),
        })
    }

    /// Get a reference to the underlying Ndb instance
    pub fn ndb(&self) -> &Ndb {
        &self.ndb
    }

    /// Snapshot of the current relay configuration. Owns a clone — never
    /// hand back a reference into the lock or callers might block writers.
    pub fn relay_config(&self) -> RelayConfig {
        self.relay_config.read().unwrap().clone()
    }

    /// Get the read relay URLs (owned clone): the `fetch` set plus the
    /// legacy `general` set, which the UI presents as read+write.
    pub fn relays(&self) -> Vec<String> {
        self.relay_config.read().unwrap().read_urls()
    }

    /// Get publish relay URLs (owned clone).
    pub fn publish_relays(&self) -> Vec<String> {
        self.relay_config.read().unwrap().publish.urls.clone()
    }

    /// Get general relay URLs (owned clone).
    pub fn general_relays(&self) -> Vec<String> {
        self.relay_config.read().unwrap().general.urls.clone()
    }

    /// Get broadcast relay URLs (owned clone). Aggregator relays the user
    /// has opted into — NEVER auto-targeted by publish; only via explicit
    /// per-event opt-in once per-kind routing lands. See
    /// `project-relay-classes` memory + T31.
    pub fn broadcast_relays(&self) -> Vec<String> {
        self.relay_config.read().unwrap().broadcast.urls.clone()
    }

    /// Every search relay (owned clone), whatever its search kinds.
    pub fn search_relays(&self) -> Vec<String> {
        self.relay_config.read().unwrap().search.clone()
    }

    /// Every relay's search kinds, keyed by normalized URL (owned clone).
    pub fn relay_search_kinds(&self) -> std::collections::BTreeMap<String, Vec<u64>> {
        self.relay_config.read().unwrap().search_kinds.clone()
    }

    /// The search relays that serve a fetch for `kinds`: those listing
    /// one of them, plus every search relay with no kinds listed.
    /// `None` is a filter naming no kind (an id lookup, a `#e` thread) —
    /// only the unrestricted search relays qualify.
    pub fn search_relays_for_kinds(&self, kinds: Option<&[u64]>) -> Vec<String> {
        self.relay_config
            .read()
            .unwrap()
            .search_relays_for_kinds(kinds)
    }

    /// The relays to ask for `kinds` — **the** relay-selection rule: the
    /// read relays plus the search relays serving those kinds. A union;
    /// nothing is excluded. Session overrides are layered on top where a
    /// fetch actually opens (`NetworkActivity::apply_session`).
    pub fn relays_for_kinds(&self, kinds: Option<&[u64]>) -> Vec<String> {
        let rc = self.relay_config.read().unwrap();
        union_relays(rc.read_urls(), &rc.search_relays_for_kinds(kinds))
    }

    /// [`Self::relays_for_kinds`] over already-built NIP-01 filters: the
    /// read relays plus, per filter, the search relays serving its kinds.
    pub fn relays_for_filters(&self, filters: &[Value]) -> Vec<String> {
        let rc = self.relay_config.read().unwrap();
        let mut out = rc.read_urls();
        for filter in filters {
            let kinds = filter_kinds(filter);
            out = union_relays(out, &rc.search_relays_for_kinds(kinds.as_deref()));
        }
        out
    }

    /// The one-stage composition for a fetch of `filters`: the read
    /// relays and, alongside them, the search relays serving the
    /// filters' kinds (those not already in the read set).
    pub fn compose_for_filters(&self, filters: &[Value]) -> crate::network::CompositionShape {
        use crate::network::{Phase, PhaseStage};
        let read = self.relays();
        let search: Vec<String> = self
            .relays_for_filters(filters)
            .into_iter()
            .filter(|u| !read.contains(u))
            .collect();
        let mut members = vec![(Phase::Read, read)];
        if !search.is_empty() {
            members.push((Phase::Search, search));
        }
        crate::network::CompositionShape {
            phases: vec![PhaseStage {
                label: "primary".into(),
                members,
                start_delay_ms: 0,
            }],
        }
    }

    /// Split already-built filters into the relays that should receive
    /// them, so one resolve pass can send different filters to different
    /// relays (a single REQ each — NIP-01 ORs filters).
    ///
    /// Every filter goes to all of `fallback` (the caller's read set, or
    /// an explicit override) and, in addition, to the search relays
    /// serving its kinds — so a kind-narrowed search relay only ever
    /// sees the filters it was listed for.
    ///
    /// Relay order is first-seen so the confirm modal's composition
    /// reads the way the work was planned.
    pub fn plan_resolve_fetch(
        &self,
        filters: &[Value],
        fallback: &[String],
    ) -> Vec<(String, Vec<Value>)> {
        let mut plan: Vec<(String, Vec<Value>)> = Vec::new();
        let mut push = |relay: &str, filter: &Value| {
            match plan.iter_mut().find(|(r, _)| r == relay) {
                Some((_, fs)) => fs.push(filter.clone()),
                None => plan.push((relay.to_string(), vec![filter.clone()])),
            }
        };
        for filter in filters {
            let kinds = filter_kinds(filter);
            let targets = union_relays(
                fallback.to_vec(),
                &self.search_relays_for_kinds(kinds.as_deref()),
            );
            for relay in &targets {
                push(relay, filter);
            }
        }
        plan
    }

    /// Replace a relay's search kinds and write through to
    /// `relays.json`. An empty slice clears them. Returns whether
    /// anything changed. Kinds only route while the relay has the
    /// search flag, but are stored independently of it.
    pub fn set_relay_search_kinds(&self, url: &str, kinds: &[u64]) -> bool {
        let url = crate::relay_url::normalize_relay_url(url);
        if url.is_empty() {
            return false;
        }
        let (changed, snapshot) = {
            let mut rc = self.relay_config.write().unwrap();
            let before = rc.search_kinds.get(&url).cloned();
            if kinds.is_empty() {
                rc.search_kinds.remove(&url);
            } else {
                let mut k = kinds.to_vec();
                k.sort_unstable();
                k.dedup();
                rc.search_kinds.insert(url.clone(), k);
            }
            let changed = before.as_deref() != rc.search_kinds.get(&url).map(|v| v.as_slice());
            (changed, self.relay_sets_snapshot_locked(&rc))
        };
        if !changed {
            return false;
        }
        if let Err(e) = self.relay_store.save(&snapshot) {
            warn!("Failed to persist search kinds ({url}): {e}");
        }
        // Changed kinds change where fetches look, so sections we'd
        // written off as unreachable (and wiki topics we memoized as
        // missing) deserve another pass.
        if let Ok(mut skip) = self.unreachable_sections.lock() {
            skip.clear();
        }
        if let Ok(mut misses) = self.wiki_topic_misses.lock() {
            misses.clear();
        }
        self.sections_dirty
            .store(true, std::sync::atomic::Ordering::Relaxed);
        true
    }

    /// Execute a multi-phase fetch against a composition. Each phase
    /// fans out across its members concurrently; the next phase only
    /// fires when the previous returned zero events (sequential
    /// fallback). Per-relay `Connecting` / `Eose` / `Error` are
    /// streamed through the SSE channel so the activity-toast +
    /// modal show live status.
    pub async fn fetch_with_composition(
        &self,
        composition: &crate::network::CompositionShape,
        filters: &[Value],
        label: String,
        pattern: crate::network::FetchPattern,
        mode_confirm: bool,
    ) -> Vec<Value> {
        use crate::network::{RequestSummary, RelayStatusValue};

        // Confirm-mode gate, BEFORE the intent. `mode_confirm` means
        // "user-initiated": a background caller (reactive profile
        // prefetch, post-search backfill) must not pop a confirm modal
        // the user never asked for — it resolves local-only silently.
        // User-initiated calls fall through to the intent below, where
        // Confirm mode still gets its approval modal.
        if self.network.is_local() || (!mode_confirm && !self.is_auto()) {
            return Vec::new();
        }

        // Flatten EVERY stage's relays into the Intent's `relays`
        // field — not just the primary stage. The confirm modal builds
        // its per-relay checkboxes from this list, so anything absent
        // here could be contacted (on fallback escalation) without the
        // user ever having seen or been able to deselect it. The
        // structured summary still shows which phase each relay
        // belongs to.
        let mut all_relays: Vec<String> = Vec::new();
        for stage in &composition.phases {
            for (_, urls) in &stage.members {
                for url in urls {
                    if !all_relays.contains(url) {
                        all_relays.push(url.clone());
                    }
                }
            }
        }

        let summary = RequestSummary {
            filters: filters
                .iter()
                .map(crate::network::nip_filter_from_json)
                .collect(),
            composition: composition.clone(),
            dsl: crate::network::dsl_for_composition(filters, composition),
        };

        let op = match self
            .network
            .begin_operation_with_summary(
                pattern,
                label,
                vec![],
                all_relays.clone(),
                Some(summary),
            )
            .await
        {
            Ok(o) => o,
            Err(_) => return Vec::new(),
        };

        // The approved set: in Auto mode this echoes `all_relays`; in
        // Confirm mode it's what survived the modal's checkboxes (and
        // may include relays the user appended by hand).
        let approved: std::collections::HashSet<&str> =
            op.relays().iter().map(|s| s.as_str()).collect();

        let mut all_events: Vec<Value> = Vec::new();

        for stage in &composition.phases {
            // Skip subsequent phases if a prior returned events
            // (fallback semantics: only escalate on zero).
            if !all_events.is_empty() && stage.label != "primary" {
                break;
            }

            let mut stage_events: Vec<Value> = Vec::new();
            for (phase, urls) in &stage.members {
                for relay_url in urls {
                    // Honor the modal's per-relay deselection — a relay
                    // the user unchecked must not be contacted, even on
                    // fallback escalation.
                    if !approved.contains(relay_url.as_str()) {
                        continue;
                    }
                    op.relay_status(relay_url, *phase, RelayStatusValue::Connecting);
                    // `true`, not `mode_confirm`: reaching this point
                    // means consent exists by construction — Auto mode,
                    // or the user approved the intent above. Re-passing
                    // `mode_confirm` here made an approved Confirm-mode
                    // fetch short-circuit to zero events (the inner
                    // gate re-checked a flag the modal had already
                    // satisfied).
                    match self
                        .tracked_fetch_with_options(
                            relay_url,
                            filters,
                            crate::network::FetchTrigger::ProfilePrefetch,
                            true,
                        )
                        .await
                    {
                        Ok(events) => {
                            op.relay_status(
                                relay_url,
                                *phase,
                                RelayStatusValue::Eose {
                                    event_count: events.len(),
                                },
                            );
                            stage_events.extend(events);
                        }
                        Err(e) => {
                            op.relay_status(relay_url, *phase, relay_error_status(e));
                        }
                    }
                }
            }
            all_events.extend(stage_events);
        }

        // Relays the user appended in the confirm modal — approved but
        // not part of any composition stage. Treat them as extra Read
        // sources so the append affordance actually does something on
        // this path.
        for relay_url in op.relays() {
            if all_relays.contains(relay_url) {
                continue;
            }
            op.relay_status(
                relay_url,
                crate::network::Phase::Read,
                RelayStatusValue::Connecting,
            );
            match self
                .tracked_fetch_with_options(
                    relay_url,
                    filters,
                    crate::network::FetchTrigger::ProfilePrefetch,
                    true,
                )
                .await
            {
                Ok(events) => {
                    op.relay_status(
                        relay_url,
                        crate::network::Phase::Read,
                        RelayStatusValue::Eose {
                            event_count: events.len(),
                        },
                    );
                    all_events.extend(events);
                }
                Err(e) => {
                    op.relay_status(relay_url, crate::network::Phase::Read, relay_error_status(e));
                }
            }
        }

        op.complete(all_events.len());
        all_events
    }

    /// Get all named relay sets (NIP-51 kind 30002 groupings). Owned
    /// clone — never hand back a reference into the lock.
    pub fn named_relay_sets(&self) -> Vec<crate::relay_store::NamedRelaySet> {
        self.relay_config.read().unwrap().named_sets.clone()
    }

    /// Create a new empty named set. `d_tag` is the stable identifier
    /// (caller-provided, e.g. a nanoid); `title` is the human label.
    /// Returns false if a set with this d_tag already exists.
    pub fn create_named_set(&self, d_tag: &str, title: &str) -> bool {
        let snapshot = {
            let mut rc = self.relay_config.write().unwrap();
            if rc.named_sets.iter().any(|s| s.d_tag == d_tag) {
                return false;
            }
            rc.named_sets.push(crate::relay_store::NamedRelaySet {
                d_tag: d_tag.to_string(),
                title: title.to_string(),
                urls: Vec::new(),
            });
            self.relay_sets_snapshot_locked(&rc)
        };
        if let Err(e) = self.relay_store.save(&snapshot) {
            warn!("Failed to persist named-set create ({d_tag}): {e}");
        }
        true
    }

    /// Remove a named set by `d_tag`. Returns whether anything was removed.
    pub fn delete_named_set(&self, d_tag: &str) -> bool {
        let snapshot = {
            let mut rc = self.relay_config.write().unwrap();
            let before = rc.named_sets.len();
            rc.named_sets.retain(|s| s.d_tag != d_tag);
            if rc.named_sets.len() == before {
                return false;
            }
            self.relay_sets_snapshot_locked(&rc)
        };
        if let Err(e) = self.relay_store.save(&snapshot) {
            warn!("Failed to persist named-set delete ({d_tag}): {e}");
        }
        true
    }

    /// Rename an existing named set's `title`. Returns whether the title
    /// actually changed.
    pub fn rename_named_set(&self, d_tag: &str, new_title: &str) -> bool {
        let snapshot = {
            let mut rc = self.relay_config.write().unwrap();
            let Some(s) = rc.named_sets.iter_mut().find(|s| s.d_tag == d_tag) else {
                return false;
            };
            if s.title == new_title {
                return false;
            }
            s.title = new_title.to_string();
            self.relay_sets_snapshot_locked(&rc)
        };
        if let Err(e) = self.relay_store.save(&snapshot) {
            warn!("Failed to persist named-set rename ({d_tag}): {e}");
        }
        true
    }

    /// Add a URL to a named set. Idempotent: returns false if already a
    /// member or if the set doesn't exist.
    pub fn add_to_named_set(&self, d_tag: &str, url: &str) -> bool {
        let url = crate::relay_url::normalize_relay_url(url);
        if url.is_empty() {
            return false;
        }
        let snapshot = {
            let mut rc = self.relay_config.write().unwrap();
            let Some(s) = rc.named_sets.iter_mut().find(|s| s.d_tag == d_tag) else {
                return false;
            };
            if s.urls.iter().any(|u| u == &url) {
                return false;
            }
            s.urls.push(url.clone());
            self.relay_sets_snapshot_locked(&rc)
        };
        if let Err(e) = self.relay_store.save(&snapshot) {
            warn!("Failed to persist add-to-named-set ({d_tag}/{url}): {e}");
        }
        true
    }

    /// Remove a URL from a named set. Returns whether anything was removed.
    pub fn remove_from_named_set(&self, d_tag: &str, url: &str) -> bool {
        let url = crate::relay_url::normalize_relay_url(url);
        if url.is_empty() {
            return false;
        }
        let snapshot = {
            let mut rc = self.relay_config.write().unwrap();
            let Some(s) = rc.named_sets.iter_mut().find(|s| s.d_tag == d_tag) else {
                return false;
            };
            let before = s.urls.len();
            s.urls.retain(|u| u != &url);
            if s.urls.len() == before {
                return false;
            }
            self.relay_sets_snapshot_locked(&rc)
        };
        if let Err(e) = self.relay_store.save(&snapshot) {
            warn!("Failed to persist remove-from-named-set ({d_tag}/{url}): {e}");
        }
        true
    }

    /// Helper — build a RelaySets snapshot from the *already locked*
    /// RelayConfig. Internal; callers hold the write lock when they
    /// invoke this and release it after the snapshot is built.
    fn relay_sets_snapshot_locked(&self, rc: &RelayConfig) -> RelaySets {
        RelaySets {
            general: rc.general.urls.clone(),
            fetch: rc.fetch.urls.clone(),
            publish: rc.publish.urls.clone(),
            broadcast: rc.broadcast.urls.clone(),
            auth: rc.auth.urls.clone(),
            bulk: rc.bulk.clone(),
            search: rc.search.clone(),
            legacy_indexer: Vec::new(),
            named: rc.named_sets.clone(),
            search_kinds: rc.search_kinds.clone(),
            inactive: rc.inactive.clone(),
            // Snapshots come from a build that knows the current
            // defaults, so they always carry the current stamp.
            seed_version: crate::relay_store::CURRENT_SEED_VERSION,
        }
    }

    /// Get the data directory path
    pub fn data_dir(&self) -> &std::path::Path {
        &self.data_dir
    }

    /// Wire the live user identity session (set once at boot).
    pub fn set_user_session(&mut self, handle: crate::signing::IdentityHandle) {
        self.user_session = Some(handle);
    }

    /// Live user pubkey (engine secret or external nip07), read from the
    /// session. Replaces the former config-seeded `my_pubkey`; `None` until a
    /// user is logged in.
    pub fn my_pubkey(&self) -> Option<String> {
        let session = self.user_session.as_ref()?.lock().ok()?;
        session.effective_pubkey()
    }

    /// Wire the live assistant identity session (set once at boot).
    pub fn set_assistant_session(&mut self, handle: crate::signing::IdentityHandle) {
        self.assistant_session = Some(handle);
    }

    /// Wire the NIP-42 auth capability (set once at boot, from the
    /// `SigningController`, so external signers are covered too).
    pub fn set_auth_signer(&mut self, signer: crate::signing::AuthSigner) {
        self.auth_signer = Some(signer);
    }

    /// The relay-auth context for the next relay operation: the signer
    /// plus the current opt-in set. Built per operation so a toggle on
    /// the relays screen applies to the very next fetch/publish.
    pub fn relay_auth(&self) -> crate::relay::RelayAuth {
        let allowed = self
            .relay_config
            .read()
            .unwrap()
            .auth
            .urls
            .iter()
            .map(|u| crate::relay_url::normalize_relay_url(u))
            .collect();
        crate::relay::RelayAuth {
            signer: self.auth_signer.clone(),
            allowed,
        }
    }

    pub fn set_assistant_signing(&mut self, controller: crate::signing::SigningController) {
        self.assistant_signing = Some(controller);
    }

    /// The assistant's signing controller: its own session's engine key, or
    /// a bunker (Amber, nsecbunker) paired to the assistant slot. Never the
    /// user's controller. `None` until the server wires it.
    pub fn assistant_signing(&self) -> Option<&crate::signing::SigningController> {
        self.assistant_signing.as_ref()
    }

    /// Live assistant pubkey, read from the assistant session. `None` until an
    /// assistant identity is established.
    pub fn assistant_pubkey(&self) -> Option<String> {
        let session = self.assistant_session.as_ref()?.lock().ok()?;
        session.effective_pubkey()
    }

    /// Get the network activity tracker
    /// NIP-11 cache shared across all consumers (web, eventual Emacs).
    pub fn nip11_cache(&self) -> &crate::nip11::Nip11Cache {
        &self.nip11_cache
    }

    pub fn network(&self) -> &Arc<NetworkActivity> {
        &self.network
    }

    /// True when the engine auto-fetches from relays (Auto mode).
    pub fn is_auto(&self) -> bool {
        self.network.is_auto()
    }

    /// Local mode: the engine contacts no relay (see `NetworkMode::Local`).
    pub fn is_local(&self) -> bool {
        self.network.is_local()
    }

    /// Set the network mode from an explicit user action. Marks the mode as
    /// chosen so the first-run "pick your default" modal never shows again.
    pub fn set_network_mode(&self, mode: NetworkMode) {
        self.network.set_mode(mode);
        self.network.set_mode_chosen(true);
    }

    /// Re-arm the first-run experience: clear the "mode chosen" flag so the
    /// one-time network-mode choice modal shows again on the next load. Used
    /// by the Settings "reset first-run setup" control — for fresh demos and
    /// for users who want to re-pick from scratch. The mode value itself is
    /// left as-is; only the chosen flag is reset.
    pub fn reset_mode_choice(&self) {
        self.network.set_mode_chosen(false);
    }

    /// Open a user-initiated fetch operation — the confirm/auto gate.
    /// In Auto mode returns immediately; in Confirm mode emits an intent
    /// and blocks until the UI approves (or `Err(FetchCancelled)`).
    pub async fn begin_fetch_operation(
        &self,
        pattern: crate::network::FetchPattern,
        label: String,
        steps: Vec<String>,
        relays: Vec<String>,
    ) -> std::result::Result<crate::network::FetchOperation, crate::network::FetchCancelled> {
        self.network
            .begin_operation(pattern, label, steps, relays)
            .await
    }

    /// The provenance round: a fetch aimed only at relays the document was
    /// already served from. Never gated (see
    /// `NetworkActivity::begin_operation_ungated`); the caller passes the
    /// provenance set it computed with `provenance_for`.
    pub fn begin_provenance_fetch(
        &self,
        label: String,
        steps: Vec<String>,
        relays: Vec<String>,
    ) -> crate::network::FetchOperation {
        self.network.begin_operation_ungated(
            crate::network::FetchPattern::Custom,
            label,
            steps,
            relays,
            None,
        )
    }

    /// Run the provenance round: fetch `filters` from `relays` (a set from
    /// `provenance_for`) without gating, store what comes back, and return
    /// the relays asked. Empty `relays` → no-op, `[]`.
    pub async fn provenance_round(&self, label: String, steps: Vec<String>, filters: Vec<Value>, relays: Vec<String>) -> Vec<String> {
        if relays.is_empty() || filters.is_empty() {
            return Vec::new();
        }
        let op = self.begin_provenance_fetch(label, steps, relays.clone());
        match self
            .get_events_with_options(filters, FetchPolicy::FetchAlways, Some(&relays), true)
            .await
        {
            Ok(r) => op.complete(r.events.len()),
            Err(e) => op.fail(e.to_string()),
        }
        relays
    }

    /// Relays a document is known to live on: the provenance of the newest
    /// local event at `coord`, plus — for a publication index — the
    /// provenance of every section and nested index it lists. Normalized,
    /// deduped, `local`/empty dropped. Empty when nothing local has relay
    /// provenance (a draft signed here, never accepted anywhere).
    pub fn provenance_for(&self, coord: &str) -> Vec<String> {
        let Some(addr) = crate::publication::NAddr::from_a_tag(coord) else {
            return Vec::new();
        };
        let mut out: Vec<String> = Vec::new();
        let mut push_relays = |ev: &Value| {
            for r in ev.get("relays").and_then(Value::as_array).into_iter().flatten() {
                let Some(u) = r.as_str() else { continue };
                let n = crate::nip11::normalize_relay_url(u);
                if n.is_empty() || n == "local" || out.iter().any(|x| x == &n) {
                    continue;
                }
                out.push(n);
            }
        };
        let newest = |events: Vec<Value>| -> Option<Value> {
            events.into_iter().max_by_key(|e| e.get("created_at").and_then(Value::as_u64).unwrap_or(0))
        };
        let own = self
            .query_local_only(&[json!({"kinds": [addr.kind], "authors": [addr.pubkey], "#d": [addr.d_tag], "limit": 5})])
            .ok()
            .and_then(|r| newest(r.events));
        let Some(own) = own else { return out };
        push_relays(&own);
        if addr.kind != crate::publication::KIND_PUBLICATION_INDEX {
            return out;
        }
        // Children: group by (kind, pubkey) so one filter covers a run of
        // sections by the same author.
        let mut groups: std::collections::BTreeMap<(u64, String), Vec<String>> = Default::default();
        for tag in own.get("tags").and_then(Value::as_array).into_iter().flatten() {
            let Some(arr) = tag.as_array() else { continue };
            if arr.first().and_then(Value::as_str) != Some("a") || arr.get(3).and_then(Value::as_str) == Some("fork") {
                continue;
            }
            let Some(child) = arr.get(1).and_then(Value::as_str).and_then(crate::publication::NAddr::from_a_tag) else {
                continue;
            };
            groups.entry((child.kind, child.pubkey)).or_default().push(child.d_tag);
        }
        let filters: Vec<Value> = groups
            .into_iter()
            .map(|((kind, pk), ds)| json!({"kinds": [kind], "authors": [pk], "#d": ds, "limit": ds.len().max(1) * 3}))
            .collect();
        if filters.is_empty() {
            return out;
        }
        if let Ok(r) = self.query_local_only(&filters) {
            for ev in &r.events {
                push_relays(ev);
            }
        }
        out
    }

    /// The relays nostrdb recorded for one event id (fetched from or
    /// broadcast to). Empty for an event written locally and never sent.
    pub fn provenance_of_id(&self, id: &str) -> Vec<String> {
        let Ok(r) = self.query_local_only(&[json!({"ids": [id], "limit": 1})]) else { return Vec::new() };
        let mut out: Vec<String> = Vec::new();
        for ev in &r.events {
            for u in ev.get("relays").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str) {
                let n = crate::nip11::normalize_relay_url(u);
                if !n.is_empty() && n != "local" && !out.contains(&n) {
                    out.push(n);
                }
            }
        }
        out
    }

    /// `pubkey`'s NIP-65 inbox: the read relays of their newest kind 10002.
    /// Local first; `policy` above `LocalOnly` asks the relays serving
    /// kind 10002 when nothing is cached (Confirm-gated when
    /// `mode_confirm`, resolved local-only otherwise in Confirm mode).
    pub async fn inbox_relays_for(&self, pubkey: &str, policy: FetchPolicy, mode_confirm: bool) -> Result<Vec<String>> {
        let filter = json!({ "kinds": [10002], "authors": [pubkey], "limit": 1 });
        let mut events = self.query_local_only(std::slice::from_ref(&filter))?.events;
        if events.is_empty() && policy != FetchPolicy::LocalOnly {
            events = self.get_events_with_options(vec![filter], policy, None, mode_confirm).await?.events;
        }
        let Some(ev) = events.into_iter().max_by_key(|e| e.get("created_at").and_then(Value::as_i64).unwrap_or(0)) else {
            return Ok(Vec::new());
        };
        let tags: Vec<Vec<String>> = crate::publication::event_util::event_tags(&ev);
        let list = crate::user_data::RelayList::from_event_tags(&tags, ev.get("created_at").and_then(Value::as_u64).unwrap_or(0));
        Ok(list.read_relays().into_iter().map(String::from).collect())
    }

    /// Variant of `begin_fetch_operation` that carries a structured
    /// `RequestSummary` on the emitted `Intent`. Callers that have
    /// already built filters + composition (e.g. the feed-init path
    /// in `list_root_publications`) pass it through so the confirm
    /// modal can render the formal-language sentence + filters block
    /// + composition block instead of falling back to the flat relay
    /// list.
    pub async fn begin_fetch_operation_with_summary(
        &self,
        pattern: crate::network::FetchPattern,
        label: String,
        steps: Vec<String>,
        relays: Vec<String>,
        summary: Option<crate::network::RequestSummary>,
    ) -> std::result::Result<crate::network::FetchOperation, crate::network::FetchCancelled> {
        self.network
            .begin_operation_with_summary(pattern, label, steps, relays, summary)
            .await
    }

    /// Open a publish operation. Same shape as `begin_fetch_operation`
    /// — emits a `PublishIntent` that the UI renders as a pending toast,
    /// gates on Confirm mode, returns a `PublishOperation` handle the
    /// caller drives through `relay_status` / `complete` / `fail`.
    pub async fn begin_publish_operation(
        &self,
        label: String,
        relays: Vec<String>,
        event_ids: Vec<String>,
        summary: Option<crate::network::RequestSummary>,
        manifest: Option<crate::network::PublishManifest>,
    ) -> std::result::Result<crate::network::PublishOperation, crate::network::FetchCancelled>
    {
        self.network
            .begin_publish_operation(label, relays, event_ids, summary, manifest)
            .await
    }

    /// Subscribe to the fetch-event stream (one receiver per SSE client).
    pub fn subscribe_fetch_events(
        &self,
    ) -> tokio::sync::broadcast::Receiver<crate::network::FetchEvent> {
        self.network.subscribe_fetch_events()
    }

    /// Resolve a pending confirm intent with the UI's decision.
    pub async fn resolve_fetch_confirm(&self, decision: crate::network::ConfirmDecision) -> bool {
        self.network.resolve_confirm(decision).await
    }

    /// Get the ignore list
    pub fn ignore_list(&self) -> &RwLock<IgnoreList> {
        &self.ignore_list
    }

    /// Add an event ID to the ignore list
    pub async fn ignore_event(&self, event_id: &str) -> Result<()> {
        let mut list = self.ignore_list.write().await;
        list.event_ids.insert(event_id.to_string());
        list.save(&self.data_dir)
    }

    /// Add a pubkey to the ignore list
    pub async fn ignore_pubkey(&self, pubkey: &str) -> Result<()> {
        let mut list = self.ignore_list.write().await;
        list.pubkeys.insert(pubkey.to_string());
        list.save(&self.data_dir)
    }

    /// Remove an event ID from the ignore list
    pub async fn unignore_event(&self, event_id: &str) -> Result<()> {
        let mut list = self.ignore_list.write().await;
        list.event_ids.remove(event_id);
        list.save(&self.data_dir)
    }

    /// Remove a pubkey from the ignore list
    pub async fn unignore_pubkey(&self, pubkey: &str) -> Result<()> {
        let mut list = self.ignore_list.write().await;
        list.pubkeys.remove(pubkey);
        list.save(&self.data_dir)
    }

    /// Add an addressable coordinate (`kind:pubkey:d_tag`) to the ignore list —
    /// hides a replaceable publication across all of its versions.
    pub async fn ignore_coordinate(&self, coordinate: &str) -> Result<()> {
        let mut list = self.ignore_list.write().await;
        list.coordinates.insert(coordinate.to_string());
        list.save(&self.data_dir)
    }

    /// Remove an addressable coordinate from the ignore list. Also clears any
    /// legacy copy stored in `event_ids` so an old-style hide fully lifts.
    pub async fn unignore_coordinate(&self, coordinate: &str) -> Result<()> {
        let mut list = self.ignore_list.write().await;
        list.coordinates.remove(coordinate);
        list.event_ids.remove(coordinate);
        list.save(&self.data_dir)
    }

    /// Check if an event is ignored
    pub async fn is_ignored(&self, event_id: &str, pubkey: &str) -> bool {
        let list = self.ignore_list.read().await;
        list.is_ignored(event_id, pubkey)
    }

    /// Set the config file path (for saving changes from UI)
    pub fn set_config_path(&mut self, path: std::path::PathBuf) {
        self.config_path = Some(path);
    }

    /// Get the config file path
    pub fn config_path(&self) -> Option<&std::path::Path> {
        self.config_path.as_deref()
    }

    /// Add a relay URL to a working set. Mutates the in-memory `RelayConfig`
    /// and writes through to `<data_dir>/relays.json` so the change survives
    /// a restart.
    ///
    /// `set` accepts both flat names (`"general"`, `"publish"`, `"fetch"`,
    /// `"broadcast"`) and dotted discovery-class names (`"search.default"`,
    /// `"search.fallback"`, `"indexer.default"`, `"indexer.fallback"`).
    /// For discovery classes, the per-URL mutex applies: adding to one
    /// tier strips the URL from the other tier of the same class.
    ///
    /// Silently ignores unknown set names so the API endpoint can stay lax
    /// about user-supplied input (matching the previous behaviour). A
    /// write-through failure is surfaced as a `tracing::warn!` rather than
    /// an `Err` because the in-memory mutation still succeeded — callers
    /// don't currently check a Result here.
    /// Park (`active=false`) or unpark (`active=true`) a relay across
    /// ALL working sets — the persistent form of the confirm modal's
    /// per-operation uncheck. The URL and its role memberships survive
    /// parking (see `RelaySets::set_active`); every engine consumer
    /// skips a parked relay because it simply isn't in the sets.
    pub fn set_relay_active(&self, url: &str, active: bool) -> bool {
        let url = crate::relay_url::normalize_relay_url(url);
        if url.is_empty() {
            return false;
        }
        let snapshot = {
            let mut rc = self.relay_config.write().unwrap();
            let mut sets = self.relay_sets_snapshot_locked(&rc);
            if !sets.set_active(&url, active) {
                return false;
            }
            rc.apply_persisted(&sets);
            sets
        };
        if let Err(e) = self.relay_store.save(&snapshot) {
            warn!("Failed to persist relay active-toggle ({url}): {e}");
        }
        self.persist_relay_sets_to_config();
        if active {
            // A reactivated relay may carry sections we'd written off as
            // unreachable — retry them on the next sync (same as add).
            if let Ok(mut skip) = self.unreachable_sections.lock() {
                skip.clear();
            }
            self.sections_dirty
                .store(true, std::sync::atomic::Ordering::Relaxed);
        }
        true
    }

    pub fn add_relay(&self, set: &str, url: &str) -> bool {
        let url = crate::relay_url::normalize_relay_url(url);
        if url.is_empty() {
            return false;
        }
        // Mutate in-memory first; release the write lock before disk I/O.
        let snapshot = {
            let mut rc = self.relay_config.write().unwrap();
            // Adding a parked URL to any set unparks it first (restoring
            // its recorded memberships) — a member of a working set must
            // never simultaneously be inactive.
            if rc.inactive.contains_key(&url) {
                let mut sets = self.relay_sets_snapshot_locked(&rc);
                sets.set_active(&url, true);
                rc.apply_persisted(&sets);
            }
            let urls = match rc.urls_mut(set) {
                Some(urls) => urls,
                None => return false,
            };
            if urls.iter().any(|u| u == &url) {
                return false;
            }
            urls.push(url.clone());
            self.relay_sets_snapshot_locked(&rc)
        };
        if let Err(e) = self.relay_store.save(&snapshot) {
            warn!("Failed to persist relay add ({set}/{url}): {e}");
        }
        self.persist_relay_sets_to_config();
        // A new relay may carry sections we'd written off as unreachable —
        // clear the skip map (and arm the dirty flag so the gated background
        // pass actually runs) so the next sync retries them.
        if let Ok(mut skip) = self.unreachable_sections.lock() {
            skip.clear();
        }
        if let Ok(mut misses) = self.wiki_topic_misses.lock() {
            misses.clear();
        }
        self.sections_dirty
            .store(true, std::sync::atomic::Ordering::Relaxed);
        true
    }

    /// Remove a relay URL from a working set. Mirror of `add_relay` —
    /// accepts the same set names; mutates the
    /// in-memory config and writes through to `relays.json`.
    pub fn remove_relay(&self, set: &str, url: &str) -> bool {
        let url = crate::relay_url::normalize_relay_url(url);
        if url.is_empty() {
            return false;
        }
        let snapshot = {
            let mut rc = self.relay_config.write().unwrap();
            let urls = match rc.urls_mut(set) {
                Some(urls) => urls,
                None => return false,
            };
            let before = urls.len();
            urls.retain(|u| u != &url);
            if urls.len() == before {
                return false;
            }
            self.relay_sets_snapshot_locked(&rc)
        };
        if let Err(e) = self.relay_store.save(&snapshot) {
            warn!("Failed to persist relay remove ({set}/{url}): {e}");
        }
        self.persist_relay_sets_to_config();
        true
    }

    /// Reset the relay working sets to their first-boot default
    /// configuration: general/fetch/publish re-seeded from the config's
    /// bootstrap `initial_relays`, broadcast emptied, the search set and
    /// search kinds back to the engine's well-known defaults.
    /// Named sets are PRESERVED — they're user-curated groupings, not
    /// functional configuration. Local-only like every relay mutation:
    /// writes through to `relays.json`, never touches published lists.
    pub fn reset_relays_to_defaults(&self) {
        let snapshot = {
            let mut rc = self.relay_config.write().unwrap();
            let mut sets =
                crate::relay_store::RelaySets::seed_from_initial(&rc.initial_relays);
            sets.named = rc.named_sets.clone();
            rc.general.urls = sets.general.clone();
            rc.fetch.urls = sets.fetch.clone();
            rc.publish.urls = sets.publish.clone();
            rc.broadcast.urls = sets.broadcast.clone();
            // Auth opt-ins are local consent, not functional routing —
            // a reset drops them like broadcast.
            rc.auth.urls = sets.auth.clone();
            // Bulk trust is consent too — dropped with the rest.
            rc.bulk = sets.bulk.clone();
            rc.search = sets.search.clone();
            // Search kinds are functional routing config: a reset returns
            // them to the seeded defaults, dropping any user-added ones —
            // unlike named sets, which are user-curated groupings and
            // survive. Mirror the seeded map into the live config so
            // memory matches disk.
            rc.search_kinds = sets.search_kinds.clone();
            sets
        };
        if let Err(e) = self.relay_store.save(&snapshot) {
            warn!("Failed to persist relay reset: {e}");
        }
        self.persist_relay_sets_to_config();
        // The reset may (re)introduce relays that carry sections we'd
        // written off as unreachable — retry them on the next sync.
        if let Ok(mut skip) = self.unreachable_sections.lock() {
            skip.clear();
        }
        if let Ok(mut misses) = self.wiki_topic_misses.lock() {
            misses.clear();
        }
        self.sections_dirty
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }

    /// Mirror the live general/fetch/publish working sets into config.toml as
    /// per-set `[relay.<name>].urls` tables. relays.json stays the runtime
    /// store; this keeps config.toml a complete, exportable source of truth for
    /// relays (and, later, importable). Best-effort: warns rather than failing
    /// the mutation, matching `add_relay`'s write-through philosophy.
    fn persist_relay_sets_to_config(&self) {
        // Every relay mutation lands here: keep the publish gate's copy
        // of the bulk-trusted set current.
        self.network
            .set_bulk_trusted(&self.relay_config.read().unwrap().bulk);
        let Some(path) = self.config_path.clone() else {
            return;
        };
        let (general, fetch, publish) = {
            let rc = self.relay_config.read().unwrap();
            (
                rc.general.urls.clone(),
                rc.fetch.urls.clone(),
                rc.publish.urls.clone(),
            )
        };
        let content = match std::fs::read_to_string(&path) {
            Ok(c) => c,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => {
                warn!("Mirror relays → config: read failed: {e}");
                return;
            }
        };
        let mut doc: toml::Table = match toml::from_str(&content) {
            Ok(d) => d,
            Err(e) => {
                warn!("Mirror relays → config: parse failed: {e}");
                return;
            }
        };
        let relay = doc
            .entry("relay")
            .or_insert_with(|| toml::Value::Table(toml::Table::new()));
        let toml::Value::Table(relay_t) = relay else {
            warn!("Mirror relays → config: [relay] is not a table");
            return;
        };
        for (name, urls) in [("general", &general), ("fetch", &fetch), ("publish", &publish)] {
            let arr = urls.iter().cloned().map(toml::Value::String).collect();
            let mut set_t = toml::Table::new();
            set_t.insert("urls".into(), toml::Value::Array(arr));
            relay_t.insert(name.into(), toml::Value::Table(set_t));
        }
        match toml::to_string_pretty(&doc) {
            Ok(out) => {
                if let Err(e) = std::fs::write(&path, out) {
                    warn!("Mirror relays → config: write failed: {e}");
                }
            }
            Err(e) => warn!("Mirror relays → config: serialize failed: {e}"),
        }
    }

    /// Add an author to the follow list
    pub fn add_author(&mut self, author: &str) {
        let mut rc = self.relay_config.write().unwrap();
        if !rc.authors.contains(&author.to_string()) {
            rc.authors.push(author.to_string());
        }
    }

    /// Remove an author from the follow list
    pub fn remove_author(&mut self, author: &str) {
        self.relay_config.write().unwrap().authors.retain(|a| a != author);
    }

    /// Get the documents folder path
    pub fn documents_path(&self) -> &std::path::Path {
        &self.documents_dir
    }

    /// Set the documents folder path
    pub fn set_documents_path(&mut self, path: std::path::PathBuf) {
        self.documents_dir = path;
    }

    /// Get the Claude Code sessions directory
    pub fn claude_sessions_dir(&self) -> Option<&std::path::Path> {
        self.claude_sessions_dir.as_deref()
    }

    /// Set the Claude Code sessions directory
    pub fn set_claude_sessions_dir(&mut self, path: Option<std::path::PathBuf>) {
        self.claude_sessions_dir = path;
    }

    /// Set the initial network mode (called during startup from config).
    /// `chosen` carries the persisted `[network] mode_chosen` flag so a
    /// returning user who already picked never re-sees the first-run modal,
    /// while a fresh install (chosen=false) does.
    pub fn set_initial_network_mode(&self, mode: NetworkMode, chosen: bool) {
        self.network.set_mode(mode);
        self.network.set_mode_chosen(chosen);
    }

    /// Fetch from a single relay with activity tracking.
    /// Returns empty vec if engine is offline.
    pub async fn tracked_fetch(
        &self,
        relay_url: &str,
        filters: &[Value],
        trigger: FetchTrigger,
    ) -> Result<Vec<Value>> {
        self.tracked_fetch_with_options(relay_url, filters, trigger, false)
            .await
    }

    /// Variant of `tracked_fetch` that can bypass the offline-mode
    /// short-circuit. Reserved for explicit, user-initiated relay
    /// fetches — e.g. the profile-page refresh modal where the user
    /// has selected which relays to hit. Background pollers must
    /// continue using `tracked_fetch` so offline mode actually
    /// silences automatic traffic.
    pub async fn tracked_fetch_with_options(
        &self,
        relay_url: &str,
        filters: &[Value],
        trigger: FetchTrigger,
        mode_confirm: bool,
    ) -> Result<Vec<Value>> {
        if self.network.is_local() || (!mode_confirm && !self.is_auto()) {
            return Ok(vec![]);
        }
        // A relay the user turned off this session is not contacted by
        // any fetch — every relay read funnels through here, so this
        // covers background passes too. (A confirm decision that
        // re-checks the relay clears the override before its fetch runs.)
        if self.network.session_excludes(relay_url) {
            return Ok(vec![]);
        }
        let summary = network::summarize_filters(filters);
        let guard = self.network.begin_fetch(relay_url, summary, trigger);
        // Every relay fetch funnels through here, so this select IS the kill
        // switch: POST /network/fetch-kill cancels the guard's token and the
        // in-flight relay work is dropped. A killed fetch yields no events
        // (not an error) so LocalFirst callers just keep their local results.
        let auth = self.relay_auth();
        let result = tokio::select! {
            r = relay::fetch_with_filters(&self.ndb, relay_url, filters, &auth) => r,
            _ = guard.cancelled() => {
                guard.fail("killed".to_string());
                return Ok(vec![]);
            }
        };
        match result {
            Ok(relay::FetchOutcome {
                events,
                authenticated,
            }) => {
                let count = events.len();
                guard.complete_with(count, authenticated);
                // Every relay fetch ingests inline, so this is the single
                // funnel that keeps the background loop's dirty sets fed.
                self.note_ingest_batch(&events);
                Ok(events)
            }
            Err(e) => {
                let msg = e.to_string();
                guard.fail(msg);
                Err(e)
            }
        }
    }

    /// Drop topics under a fresh negative memo (a relay-reaching wiki lookup
    /// already failed for them within the TTL); expires stale entries.
    pub(crate) fn filter_fresh_wiki_misses(&self, topics: Vec<String>) -> Vec<String> {
        let now = std::time::Instant::now();
        let mut misses = self.wiki_topic_misses.lock().unwrap();
        misses.retain(|_, t| now.duration_since(*t) < UNREACHABLE_RETRY_TTL);
        topics
            .into_iter()
            .filter(|t| !misses.contains_key(t))
            .collect()
    }

    /// Record topics a relay-reaching wiki lookup failed to resolve.
    pub(crate) fn record_wiki_misses(&self, topics: &[String]) {
        if topics.is_empty() {
            return;
        }
        let now = std::time::Instant::now();
        let mut misses = self.wiki_topic_misses.lock().unwrap();
        for t in topics {
            misses.insert(t.clone(), now);
        }
    }

    /// Feed the background loop's dirty state from freshly ingested events:
    /// embeddable ids queue for the next embed pass; a 30040/30041 arms the
    /// missing-sections pass. Cheap and lock-short — called on every ingest.
    fn note_ingest_batch(&self, events: &[Value]) {
        /// Past this the set is dropped in favor of one full rescan — bounds
        /// memory if the loop is starved (e.g. embeddings paused for days).
        const EMBED_DIRTY_CAP: usize = 10_000;
        if events.is_empty() {
            return;
        }
        // Tell the UI what landed, so views re-read their local query
        // instead of waiting on the request that triggered the fetch.
        {
            /// Cap on the kind-0 author list carried by one announcement.
            const PROFILE_CAP: usize = 256;
            let mut kinds: Vec<u64> = Vec::new();
            let mut profiles: Vec<String> = Vec::new();
            for event in events {
                let Some(kind) = event.get("kind").and_then(|v| v.as_u64()) else {
                    continue;
                };
                if !kinds.contains(&kind) {
                    kinds.push(kind);
                }
                if kind == 0 && profiles.len() < PROFILE_CAP {
                    if let Some(pk) = event.get("pubkey").and_then(|v| v.as_str()) {
                        if !profiles.iter().any(|p| p == pk) {
                            profiles.push(pk.to_string());
                        }
                    }
                }
            }
            kinds.sort_unstable();
            self.network.notify_ingested(kinds, events.len(), profiles);
        }
        let embed_kinds = self.embed_kinds();
        let mut dirty = self.embed_dirty.lock().unwrap();
        for event in events {
            let Some(kind) = event.get("kind").and_then(|v| v.as_u64()) else {
                continue;
            };
            if kind == 30040 || kind == 30041 {
                self.sections_dirty
                    .store(true, std::sync::atomic::Ordering::Relaxed);
            }
            if !embed_kinds.contains(&(kind as u16)) {
                continue;
            }
            let Some(id) = event.get("id").and_then(|v| v.as_str()) else {
                continue;
            };
            if dirty.len() >= EMBED_DIRTY_CAP && !dirty.contains(id) {
                dirty.clear();
                self.embed_boot_scan_done
                    .store(false, std::sync::atomic::Ordering::Relaxed);
                continue;
            }
            dirty.insert(id.to_string());
        }
    }

    /// Fetch from multiple relays with activity tracking.
    /// Each relay gets its own FetchRecord in the activity log.
    pub async fn tracked_fetch_multiple(
        &self,
        relays: &[String],
        filters: &[Value],
        trigger: FetchTrigger,
    ) -> Result<Vec<Value>> {
        self.tracked_fetch_multiple_with_options(relays, filters, trigger, false)
            .await
    }

    /// Bypass-aware variant of `tracked_fetch_multiple`. The
    /// search-with-relays CTA + discussions/list pass `bypass=true` so
    /// explicit user actions reach the network even when global
    /// network mode is offline. Background syncs keep using
    /// `tracked_fetch_multiple` (delegates with bypass=false).
    pub async fn tracked_fetch_multiple_with_options(
        &self,
        relays: &[String],
        filters: &[Value],
        trigger: FetchTrigger,
        mode_confirm: bool,
    ) -> Result<Vec<Value>> {
        if self.network.is_local() || (!mode_confirm && !self.is_auto()) {
            return Ok(vec![]);
        }
        // Concurrent fanout, bounded: the serial version stacked each relay's
        // 15s worst-case timeout end-to-end (the read-side mirror of the
        // sequential-publish incident fixed in relay.rs). Each relay still
        // gets its own FetchRecord/guard, so the activity log and the kill
        // switch behave exactly as before; dedup happens on collect.
        use futures::stream::StreamExt;
        let results: Vec<Result<Vec<Value>>> = futures::stream::iter(relays.iter().cloned())
            .map(|relay_url| {
                let trigger = trigger.clone();
                async move {
                    let r = self
                        .tracked_fetch_with_options(&relay_url, filters, trigger, mode_confirm)
                        .await;
                    if let Err(e) = &r {
                        debug!("Relay {} error: {}", relay_url, e);
                    }
                    r
                }
            })
            .buffer_unordered(READ_FANOUT)
            .collect()
            .await;

        let mut all_events = Vec::new();
        let mut seen_ids = std::collections::HashSet::new();
        for events in results.into_iter().flatten() {
            for event in events {
                if let Some(id) = event.get("id").and_then(|v| v.as_str()) {
                    if seen_ids.insert(id.to_string()) {
                        all_events.push(event);
                    }
                }
            }
        }
        Ok(all_events)
    }

    /// Initialize the embedding index from config
    pub fn init_embedding(&mut self, config: &EmbeddingConfig) -> Result<()> {
        if !config.enabled {
            return Ok(());
        }

        // Seed the live embed-kinds set from config (deduped). Custom kinds
        // beyond the canonical menu are allowed — the menu is just the default
        // and the checkbox list the UI offers.
        let seeded = Self::sanitize_embed_kinds(&config.embed_kinds);
        *self.embed_kinds.write().unwrap() = seeded;
        self.auto_embed
            .store(config.auto_embed, std::sync::atomic::Ordering::Relaxed);
        // 0 = unbounded (the desktop default).
        self.embed_max_per_tick.store(
            config.max_per_tick.unwrap_or(0),
            std::sync::atomic::Ordering::Relaxed,
        );

        let index_dir = config
            .index_path
            .as_deref()
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| {
                self.data_dir
                    .parent()
                    .unwrap_or(&self.data_dir)
                    .to_path_buf()
            });

        // Give fastembed (onnx backend) a stable model cache next to the index
        // so the model downloads once, not re-fetched per working directory —
        // its default is a CWD-relative `.fastembed_cache`. Honors an explicit
        // user override. This is also the path `scripts/fetch-embedding-model.sh`
        // pre-seeds to skip fastembed's slow built-in downloader.
        if std::env::var_os("FASTEMBED_CACHE_DIR").is_none() {
            std::env::set_var("FASTEMBED_CACHE_DIR", index_dir.join("fastembed_cache"));
        }

        let index = EmbeddingIndex::load(&index_dir, config)?;
        info!(
            "Embedding index: {} vectors, model={}",
            index.len(),
            index.model()
        );
        self.embedding = Some(Arc::new(RwLock::new(index)));
        Ok(())
    }

    /// Get the embedding index (for API handlers)
    pub fn embedding_index(&self) -> Option<&Arc<RwLock<EmbeddingIndex>>> {
        self.embedding.as_ref()
    }

    /// The kinds present in the local DB, cached for
    /// `KNOWN_KINDS_TTL_SECS`. `None` if enumeration failed — callers
    /// treat that as "no kind constraint available" and carry on.
    fn known_kinds(&self) -> Option<Vec<u32>> {
        if let Ok(cache) = self.known_kinds.lock() {
            if let Some((at, kinds)) = cache.as_ref() {
                if at.elapsed().as_secs() < KNOWN_KINDS_TTL_SECS {
                    return Some(kinds.clone());
                }
            }
        }

        let kinds = match crate::stats::known_kinds(&self.ndb) {
            Ok(k) => k,
            Err(e) => {
                warn!("Kind enumeration failed: {}", e);
                return None;
            }
        };
        if let Ok(mut cache) = self.known_kinds.lock() {
            *cache = Some((std::time::Instant::now(), kinds.clone()));
        }
        Some(kinds)
    }

    /// Fill in kind-0 display names on `count:by` histogram buckets, whose
    /// values are bare hex pubkeys.
    ///
    /// Author resolution is engine-side by the same rule that puts kind-0
    /// parsing here (the web renders the name it is given).
    pub(crate) fn label_author_buckets(&self, buckets: &mut [search::TagValueCount]) {
        let keys: Vec<[u8; 32]> = buckets
            .iter()
            .map(|b| query::parse_hex_pubkey(&b.value).unwrap_or([0u8; 32]))
            .collect();
        for (bucket, name) in buckets
            .iter_mut()
            .zip(crate::stats::display_names(&self.ndb, &keys))
        {
            bucket.label = name;
        }
    }

    /// Aggregate inventory of the local database — totals, kind and author
    /// histograms, archive span, disk cost.
    ///
    /// A full note-table scan, so it runs on a blocking thread and the
    /// result is cached for `INVENTORY_TTL_SECS`. `refresh` forces a
    /// rescan; a cached snapshot taken with different options (notably
    /// without relay provenance) never answers a request that wants them.
    /// Relay provenance of every local kind-`kind` coordinate — the
    /// candidate per-relay timelines for the feed picker. Blocking scan
    /// (holds the nostrdb read lock), so it runs on the blocking pool.
    pub async fn relay_provenance(&self, kind: u32) -> Result<crate::stats::RelayProvenance> {
        let ndb = self.ndb.clone();
        tokio::task::spawn_blocking(move || crate::stats::relay_provenance(&ndb, kind))
            .await
            .map_err(|e| EngineError::Other(format!("provenance scan panicked: {e}")))?
    }

    pub async fn inventory(
        &self,
        opts: crate::stats::InventoryOptions,
        refresh: bool,
    ) -> Result<crate::stats::Inventory> {
        if !refresh {
            if let Some(hit) = self.cached_inventory(&opts) {
                return Ok(hit);
            }
        }

        let ndb = self.ndb.clone();
        let data_dir = self.data_dir.clone();
        let mut inventory = tokio::task::spawn_blocking(move || {
            crate::stats::compute_inventory(&ndb, &data_dir, opts)
        })
        .await
        .map_err(|e| EngineError::Other(format!("inventory scan panicked: {e}")))??;

        // Vector count lives on the embedding index, not in nostrdb — read
        // it here so the panel can show coverage against the event total.
        if let Some(index) = &self.embedding {
            inventory.embedded_events = Some(index.read().await.len());
        }

        if let Ok(mut cache) = self.inventory_cache.lock() {
            *cache = Some((opts, inventory.clone()));
        }
        Ok(inventory)
    }

    /// A cached snapshot, if one is fresh enough and was computed with at
    /// least the dimensions this request asks for.
    fn cached_inventory(
        &self,
        opts: &crate::stats::InventoryOptions,
    ) -> Option<crate::stats::Inventory> {
        let cache = self.inventory_cache.lock().ok()?;
        let (cached_opts, inventory) = cache.as_ref()?;
        if opts.include_relays && !cached_opts.include_relays {
            return None;
        }
        if cached_opts.top_authors < opts.top_authors || cached_opts.top_relays < opts.top_relays {
            return None;
        }
        let age = crate::stats::now_secs().saturating_sub(inventory.generated_at);
        (age < INVENTORY_TTL_SECS).then(|| inventory.clone())
    }

    /// The event kinds currently eligible for embedding (deduped clone).
    pub fn embed_kinds(&self) -> Vec<u16> {
        self.embed_kinds.read().unwrap().clone()
    }

    /// Whether retrieval/publishing auto-embeds new events of the configured
    /// kinds. Gates the automatic `sync_embeddings` calls; manual sync/reindex
    /// ignore it.
    pub fn auto_embed(&self) -> bool {
        self.auto_embed.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Dedupe a kind list, preserving first-occurrence order. Custom kinds
    /// (outside `DEFAULT_EMBED_KINDS`) are allowed — the canonical set is only
    /// the default + the UI's checkbox menu, not an allow-list.
    fn sanitize_embed_kinds(kinds: &[u16]) -> Vec<u16> {
        let mut seen = std::collections::HashSet::new();
        kinds.iter().copied().filter(|k| seen.insert(*k)).collect()
    }

    /// Replace the live embed-kinds set and persist it to `config.toml`'s
    /// `[embedding] embed_kinds`. The in-memory update takes effect immediately
    /// (next `sync_embeddings` / status read); the file write makes it survive
    /// a restart. The list is deduped but otherwise accepted as-is.
    pub fn set_embed_kinds(&self, kinds: Vec<u16>) -> Result<()> {
        let clean = Self::sanitize_embed_kinds(&kinds);
        *self.embed_kinds.write().unwrap() = clean.clone();
        self.persist_embedding_setting(
            "embed_kinds",
            toml::Value::Array(clean.iter().map(|k| toml::Value::Integer(*k as i64)).collect()),
        )
    }

    /// Toggle auto-embed (retrieval + publishing) and persist to
    /// `config.toml`'s `[embedding] auto_embed`. Applies immediately to the
    /// background loop and the post-fetch / post-publish hooks.
    pub fn set_auto_embed(&self, enabled: bool) -> Result<()> {
        self.auto_embed
            .store(enabled, std::sync::atomic::Ordering::Relaxed);
        self.persist_embedding_setting("auto_embed", toml::Value::Boolean(enabled))
    }

    /// Write a single key into the `[embedding]` table of `config.toml`,
    /// preserving the rest of the file. Mirrors the read→toml::Table→write
    /// pattern used for author edits in `api::config_update_handler`. No-op if
    /// no config path is set (e.g. tests).
    fn persist_embedding_setting(&self, key: &str, value: toml::Value) -> Result<()> {
        let Some(path) = self.config_path.as_deref() else {
            return Ok(());
        };
        let content = match std::fs::read_to_string(path) {
            Ok(c) => c,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(EngineError::Config(format!("Failed to read config: {e}"))),
        };
        let mut doc: toml::Table = toml::from_str(&content)
            .map_err(|e| EngineError::Config(format!("Failed to parse config: {e}")))?;
        let embedding = doc
            .entry("embedding")
            .or_insert_with(|| toml::Value::Table(toml::Table::new()));
        if let toml::Value::Table(tbl) = embedding {
            tbl.insert(key.to_string(), value);
        }
        let serialized = toml::to_string_pretty(&doc)
            .map_err(|e| EngineError::Config(format!("Failed to serialize config: {e}")))?;
        std::fs::write(path, serialized)
            .map_err(|e| EngineError::Config(format!("Failed to write config: {e}")))?;
        Ok(())
    }

    /// Sync embeddings: find unembedded events, embed them, update index
    /// Download + load the embedding model if it isn't cached yet, without
    /// requiring anything to embed. The download is blocking (network +
    /// disk), so it runs on the blocking pool; the HTTP caller stays pending
    /// for the whole download, which is what gives the UI a real "downloading"
    /// window to show.
    pub async fn prefetch_embedding_model(&self) -> Result<()> {
        let emb = self
            .embedding
            .as_ref()
            .ok_or_else(|| EngineError::Config("Embedding not enabled".into()))?
            .clone();
        tokio::task::spawn_blocking(move || emb.blocking_read().ensure_model_loaded())
            .await
            .map_err(|e| EngineError::Database(format!("spawn_blocking: {e}")))?
    }

    /// Force the next `sync_embeddings` to run the full reconciliation scan,
    /// then run it. The manual "/embed/sync" button keeps its historical
    /// "find anything unembedded" semantics through this; the fire-and-forget
    /// spawns after publish/fetch use plain `sync_embeddings` (dirty-set).
    pub async fn sync_embeddings_full(&self) -> Result<EmbeddingStatus> {
        self.embed_boot_scan_done
            .store(false, std::sync::atomic::Ordering::Relaxed);
        self.sync_embeddings().await
    }

    pub async fn sync_embeddings(&self) -> Result<EmbeddingStatus> {
        let emb = self
            .embedding
            .as_ref()
            .ok_or_else(|| EngineError::Config("Embedding not enabled".into()))?;

        // One pass at a time: the 60s loop and the API's fire-and-forget
        // spawns can overlap, and two passes over the same snapshot embed the
        // same events twice (the insert dedup only saves the index, not the
        // ONNX cost) and race the vectors.idx write.
        let Ok(_pass_guard) = self.embedding_sync_guard.try_lock() else {
            let index = emb.read().await;
            return Ok(EmbeddingStatus {
                enabled: true,
                indexed_count: index.len(),
                total_events: index.len(),
                embedding_available: true,
                model: Some(index.model().to_string()),
            });
        };

        let boot_scan = !self
            .embed_boot_scan_done
            .load(std::sync::atomic::Ordering::Relaxed);

        let (total_events, to_embed) = if boot_scan {
            // Full reconciliation: scan the store for anything unembedded.
            // Runs once per boot (and after reindex / dirty-set overflow);
            // the steady-state ticks below never re-scan.
            let ndb = Arc::clone(&self.ndb);
            let embed_kinds = self.embed_kinds();
            let indexed_ids: std::collections::HashSet<String> = {
                let index = emb.read().await;
                index.all_ids().into_iter().collect()
            };
            tokio::task::spawn_blocking(move || {
                let filter = serde_json::json!({"kinds": embed_kinds, "limit": 100000});
                let all_events = query::query_local(&ndb, &[filter]).unwrap_or_default();
                let total_events = all_events.len();

                let mut to_embed: Vec<(String, String)> = Vec::new();
                for event in &all_events {
                    let event_id = event.get("id").and_then(|v| v.as_str()).unwrap_or("");
                    if event_id.is_empty() || indexed_ids.contains(event_id) {
                        continue;
                    }
                    if let Some(text) = event_embed_text(event) {
                        to_embed.push((event_id.to_string(), text));
                    }
                }

                (total_events, to_embed)
            })
            .await
            .map_err(|e| EngineError::Database(format!("spawn_blocking: {e}")))?
        } else {
            // Steady state: only what ingest queued since the last pass.
            let drained: Vec<String> = {
                let mut dirty = self.embed_dirty.lock().unwrap();
                dirty.drain().collect()
            };
            let candidates: Vec<String> = if drained.is_empty() {
                Vec::new()
            } else {
                let index = emb.read().await;
                drained.into_iter().filter(|id| !index.contains(id)).collect()
            };
            if candidates.is_empty() {
                let index = emb.read().await;
                return Ok(EmbeddingStatus {
                    enabled: true,
                    indexed_count: index.len(),
                    total_events: index.len(),
                    embedding_available: true,
                    model: Some(index.model().to_string()),
                });
            }
            let ndb = Arc::clone(&self.ndb);
            let to_embed = tokio::task::spawn_blocking(move || {
                let mut out: Vec<(String, String)> = Vec::new();
                for chunk in candidates.chunks(500) {
                    let filter = serde_json::json!({"ids": chunk, "limit": chunk.len()});
                    let events = query::query_local(&ndb, &[filter]).unwrap_or_default();
                    for event in &events {
                        let Some(id) = event.get("id").and_then(|v| v.as_str()) else {
                            continue;
                        };
                        if let Some(text) = event_embed_text(event) {
                            out.push((id.to_string(), text));
                        }
                    }
                }
                out
            })
            .await
            .map_err(|e| EngineError::Database(format!("spawn_blocking: {e}")))?;
            // No store scan on this path; report the post-pass index size as
            // the total so callers' "indexed < total" logging stays quiet.
            (0, to_embed)
        };

        if to_embed.is_empty() {
            if boot_scan {
                self.embed_boot_scan_done
                    .store(true, std::sync::atomic::Ordering::Relaxed);
            }
            let index = emb.read().await;
            let n = index.len();
            let model = index.model().to_string();
            return Ok(EmbeddingStatus {
                enabled: true,
                indexed_count: n,
                total_events: if boot_scan { total_events } else { n },
                embedding_available: true,
                model: Some(model),
            });
        }

        // Per-pass budget: embed at most `max_per_tick` now, requeue the
        // rest into the dirty set for later ticks (the boot flag still flips
        // below — the queued remainder IS the tracked backlog). Turns a
        // fresh install's saturate-until-done pass into a trickle on hosts
        // that cap it (mobile).
        let budget = self
            .embed_max_per_tick
            .load(std::sync::atomic::Ordering::Relaxed);
        let mut to_embed = to_embed;
        if budget > 0 && to_embed.len() > budget {
            let deferred = to_embed.split_off(budget);
            let mut dirty = self.embed_dirty.lock().unwrap();
            for (id, _) in &deferred {
                dirty.insert(id.clone());
            }
            info!(
                "Embedding budget: {} this pass, {} queued for later ticks",
                to_embed.len(),
                deferred.len()
            );
        }

        info!("Embedding {} new events", to_embed.len());

        // Batch embed — release lock between batches so status polling works.
        // Kept small: fastembed sub-batches at 8, but this also bounds the
        // texts + vectors held per iteration (mobile RAM).
        let batch_size = 32;
        // Save on a threshold rather than per batch: each save rewrites the
        // whole vectors.idx + id map, so per-32 saves made a big pass O(N·M)
        // in disk writes. 512 keeps the OOM-kill-progress insurance at 1/16
        // the write cost; a final save below covers the tail.
        let save_threshold = 512usize;
        let mut inserted_since_save = 0usize;
        let mut unsaved = false;

        for chunk in to_embed.chunks(batch_size) {
            let texts: Vec<String> = chunk.iter().map(|(_, t)| t.clone()).collect();
            let ids: Vec<String> = chunk.iter().map(|(id, _)| id.clone()).collect();

            // Embed on the blocking pool — ONNX inference is CPU-bound and
            // synchronous; running it on a tokio worker starved the HTTP
            // server (and on mobile, the UI's own requests) for the whole
            // batch. blocking_read: we're off-runtime inside spawn_blocking.
            let emb_infer = std::sync::Arc::clone(emb);
            let vectors = tokio::task::spawn_blocking(move || {
                emb_infer.blocking_read().embed_texts(&texts)
            })
            .await
            .map_err(|e| EngineError::Database(format!("spawn_blocking: {e}")))?;

            match vectors {
                Ok(vectors) => {
                    {
                        // Insert with write lock
                        let mut index = emb.write().await;
                        for (id, vec) in ids.iter().zip(vectors.iter()) {
                            if let Err(e) = index.insert(id, vec) {
                                warn!("Failed to insert embedding for {}: {}", id, e);
                            }
                        }
                        inserted_since_save += ids.len();
                        unsaved = true;
                    }
                    if inserted_since_save >= save_threshold {
                        let index = emb.read().await;
                        if let Err(e) = index.save() {
                            warn!("Failed to save embeddings mid-pass: {}", e);
                        } else {
                            inserted_since_save = 0;
                            unsaved = false;
                        }
                    }
                }
                Err(e) => {
                    warn!("Batch embedding failed: {}", e);
                    // Requeue so the next tick retries instead of forgetting
                    // the chunk (the dirty set is drained by then).
                    let mut dirty = self.embed_dirty.lock().unwrap();
                    for id in ids {
                        dirty.insert(id);
                    }
                    continue;
                }
            }
        }

        if unsaved {
            let index = emb.read().await;
            index.save()?;
        }
        if boot_scan {
            self.embed_boot_scan_done
                .store(true, std::sync::atomic::Ordering::Relaxed);
        }

        let index = emb.read().await;
        let model = index.model().to_string();
        let indexed_count = index.len();

        Ok(EmbeddingStatus {
            enabled: true,
            indexed_count,
            total_events: if boot_scan { total_events } else { indexed_count },
            embedding_available: true,
            model: Some(model),
        })
    }

    /// Background-loop wrapper for [`fetch_missing_sections`]: skips the
    /// whole pass — including its 100k-index scan — unless a 30040/30041
    /// was ingested since the last pass (the dirty flag) or the periodic
    /// full pass is due (so unreachable sections whose TTL lapsed get their
    /// retry). Manual triggers call `fetch_missing_sections` directly and
    /// always run.
    pub async fn fetch_missing_sections_if_dirty(&self) -> Result<(usize, usize, usize)> {
        if !self.is_auto() {
            // Don't consume the dirty flag while offline — the pass after
            // the user flips back to Auto should still see it.
            return Ok((0, 0, 0));
        }
        let dirty = self
            .sections_dirty
            .swap(false, std::sync::atomic::Ordering::Relaxed);
        let due = {
            let last = self.last_sections_pass.lock().unwrap();
            last.is_none_or(|t| t.elapsed() >= UNREACHABLE_RETRY_TTL)
        };
        if !dirty && !due {
            return Ok((0, 0, 0));
        }
        self.fetch_missing_sections().await
    }

    /// Fetch missing 30041 sections for all locally known 30040 indexes
    pub async fn fetch_missing_sections(&self) -> Result<(usize, usize, usize)> {
        use serde_json::json;
        use std::collections::{HashMap, HashSet};

        if !self.is_auto() {
            return Ok((0, 0, 0));
        }
        *self.last_sections_pass.lock().unwrap() = Some(std::time::Instant::now());

        // CPU-heavy part: query indexes, extract tags, check missing — offload to blocking pool
        let ndb = Arc::clone(&self.ndb);
        let (needed_count, missing) = tokio::task::spawn_blocking(move || {
            let filter = json!({"kinds": [30040], "limit": 100000});
            let indexes = query::query_local(&ndb, &[filter]).unwrap_or_default();

            let mut needed: HashSet<(String, String)> = HashSet::new();
            for event in &indexes {
                if let Some(tags) = event.get("tags").and_then(|v| v.as_array()) {
                    for tag in tags {
                        if let Some(arr) = tag.as_array() {
                            if arr.first().and_then(|v| v.as_str()) == Some("a") {
                                if let Some(addr_str) = arr.get(1).and_then(|v| v.as_str()) {
                                    let parts: Vec<&str> = addr_str.splitn(3, ':').collect();
                                    if parts.len() == 3 && parts[0] == "30041" {
                                        needed.insert((parts[1].to_string(), parts[2].to_string()));
                                    }
                                }
                            }
                        }
                    }
                }
            }

            // Existence check batched per author (50 d-tags per filter) —
            // this used to be one locked point query per referenced
            // coordinate, i.e. hundreds of queries per tick on a real store.
            let mut by_author: HashMap<String, Vec<String>> = HashMap::new();
            for (pubkey, d_tag) in &needed {
                by_author
                    .entry(pubkey.clone())
                    .or_default()
                    .push(d_tag.clone());
            }
            let mut missing: Vec<(String, String)> = Vec::new();
            for (pubkey, d_tags) in &by_author {
                for chunk in d_tags.chunks(50) {
                    let check = json!({
                        "kinds": [30041],
                        "authors": [pubkey],
                        "#d": chunk,
                        "limit": chunk.len() * 2
                    });
                    let found = query::query_local(&ndb, &[check]).unwrap_or_default();
                    let have: HashSet<&str> =
                        found.iter().filter_map(event_d_tag).collect();
                    for d_tag in chunk {
                        if !have.contains(d_tag.as_str()) {
                            missing.push((pubkey.clone(), d_tag.clone()));
                        }
                    }
                }
            }

            (needed.len(), missing)
        })
        .await
        .map_err(|e| EngineError::Database(format!("spawn_blocking: {e}")))?;

        // Skip sections we already tried against the current relay set and
        // found nowhere within the retry window. Without this, the 60s
        // background loop recomputes `missing` from scratch and re-requests
        // structurally-unreachable sections from every relay forever (the
        // within-call taper below only helps when a *later* relay in the
        // same fan-out has the section). `add_relay` clears the map so a
        // newly added relay retries previously-unreachable sections at once.
        let now = std::time::Instant::now();
        let missing: Vec<(String, String)> = {
            let mut skip = self.unreachable_sections.lock().unwrap();
            // Expire stale entries so they get another chance.
            skip.retain(|_, t| now.duration_since(*t) < UNREACHABLE_RETRY_TTL);
            missing
                .into_iter()
                .filter(|key| !skip.contains_key(key))
                .collect()
        };

        if missing.is_empty() {
            return Ok((needed_count, 0, 0));
        }

        debug!(
            "fetch_missing_sections: {} referenced, {} missing",
            needed_count,
            missing.len()
        );

        // 4. Batch fetch from relays
        let mut by_pubkey: HashMap<String, Vec<String>> = HashMap::new();
        for (pubkey, d_tag) in &missing {
            by_pubkey
                .entry(pubkey.clone())
                .or_default()
                .push(d_tag.clone());
        }

        let relays = self.relays_for_kinds(Some(&[30041]));
        let mut total_fetched = 0usize;

        // Per-chunk: ask the first relay, ingest, then re-check the
        // d-tags LOCALLY and only keep asking for what's still missing.
        // The previous loop broke on `!events.is_empty()` even when the
        // relay returned events that didn't match our `#d` filter (some
        // relays silently widen the filter and return the cap of recent
        // 30041s) — so unreachable d-tags stayed marked missing and got
        // re-queried every cycle, forever. Verifying after each fetch
        // means the still-pending list strictly shrinks; chunks that
        // converge to zero short-circuit the rest of the relay fan-out.
        let ndb_for_check = Arc::clone(&self.ndb);
        let mut tried_empty: HashSet<(String, String)> = HashSet::new();
        for (pubkey, d_tags) in &by_pubkey {
            for chunk in d_tags.chunks(50) {
                let mut remaining: Vec<String> = chunk.to_vec();
                for relay_url in &relays {
                    if remaining.is_empty() {
                        break;
                    }
                    let filter = json!({
                        "kinds": [30041],
                        "authors": [pubkey],
                        "#d": remaining,
                        "limit": remaining.len() * 2
                    });
                    match self
                        .tracked_fetch(
                            relay_url,
                            &[filter],
                            FetchTrigger::BackgroundSync,
                        )
                        .await
                    {
                        Ok(events) => {
                            if !events.is_empty() {
                                debug!(
                                    "Fetched {} sections from {} (verifying d-tag matches)",
                                    events.len(),
                                    relay_url
                                );
                                total_fetched += events.len();
                            }
                        }
                        Err(e) => {
                            debug!(
                                "Failed to fetch sections from {}: {}",
                                relay_url, e
                            );
                            continue;
                        }
                    }
                    // Re-check LOCALLY which of the remaining d-tags
                    // landed in nostrdb — one batched query, not one per
                    // d-tag. Drop the ones now present; the rest get tried
                    // against the next relay.
                    let pubkey_s = pubkey.clone();
                    let pending: Vec<String> = remaining.clone();
                    let ndb_clone = Arc::clone(&ndb_for_check);
                    let still_missing = tokio::task::spawn_blocking(move || {
                        let f = json!({
                            "kinds": [30041],
                            "authors": [&pubkey_s],
                            "#d": &pending,
                            "limit": pending.len() * 2
                        });
                        let found =
                            query::query_local(&ndb_clone, &[f]).unwrap_or_default();
                        let have: std::collections::HashSet<String> = found
                            .iter()
                            .filter_map(|e| event_d_tag(e).map(String::from))
                            .collect();
                        pending
                            .into_iter()
                            .filter(|d| !have.contains(d))
                            .collect::<Vec<String>>()
                    })
                    .await
                    .map_err(|e| {
                        EngineError::Database(format!("spawn_blocking: {e}"))
                    })?;
                    remaining = still_missing;
                }
                // What's left after every relay was tried stays missing
                // — record it so the next cycle's logging can show how
                // much of the work is structurally unreachable on the
                // current relay set (the user can then prune or add
                // relays). Recompute happens at the top of the next
                // call, so this is informational only.
                for d in remaining {
                    tried_empty.insert((pubkey.clone(), d));
                }
            }
        }

        // Remember what stayed unreachable so the next cycle skips it
        // until the TTL lapses (or a relay is added) — this is what stops
        // the every-60s re-request storm.
        if !tried_empty.is_empty() {
            let mut skip = self.unreachable_sections.lock().unwrap();
            for key in tried_empty.iter() {
                skip.insert(key.clone(), now);
            }
        }

        info!(
            "fetch_missing_sections: fetched {} of {} missing sections \
             ({} still unreachable on current relay set)",
            total_fetched,
            missing.len(),
            tried_empty.len()
        );
        Ok((needed_count, missing.len(), total_fetched))
    }

    /// Clear and rebuild the entire embedding index
    pub async fn reindex_embeddings(&self) -> Result<EmbeddingStatus> {
        let emb = self
            .embedding
            .as_ref()
            .ok_or_else(|| EngineError::Config("Embedding not enabled".into()))?;

        {
            let mut index = emb.write().await;
            index.clear()?;
        }
        // The dirty set is meaningless against an empty index.
        self.embed_dirty.lock().unwrap().clear();

        self.sync_embeddings_full().await
    }

    /// Take the embed-pass guard for a destructive maintenance action, or
    /// refuse while a pass runs: a pass mid-flight would save the old vectors
    /// back (delete index) or re-download the model on its next batch
    /// (delete model).
    fn embed_maintenance_guard(&self) -> Result<tokio::sync::MutexGuard<'_, ()>> {
        self.embedding_sync_guard.try_lock().map_err(|_| {
            EngineError::BadRequest(
                "An embedding pass is running — try again when it finishes".into(),
            )
        })
    }

    /// Delete the embedding index: empty it in memory and remove its files.
    /// Returns the bytes freed. Nothing rebuilds it on its own afterwards —
    /// the boot reconciliation scan is marked done, so only events ingested
    /// from now on (with auto-embed on) or an explicit Sync / Reindex embed
    /// again.
    pub async fn delete_embedding_index(&self) -> Result<u64> {
        let emb = self
            .embedding
            .as_ref()
            .ok_or_else(|| EngineError::Config("Embedding not enabled".into()))?;
        let _guard = self.embed_maintenance_guard()?;
        let freed = emb.write().await.delete_files()?;
        self.embed_dirty.lock().unwrap().clear();
        self.embed_boot_scan_done
            .store(true, std::sync::atomic::Ordering::Relaxed);
        Ok(freed)
    }

    /// Unload the embedding model and delete its downloaded files. Returns
    /// the bytes freed. The background loop skips while the model is absent
    /// (it never triggers the download), so this stays deleted until the user
    /// downloads it again, runs a `~:` search, or syncs.
    pub async fn delete_embedding_model(&self) -> Result<u64> {
        let emb = self
            .embedding
            .as_ref()
            .ok_or_else(|| EngineError::Config("Embedding not enabled".into()))?;
        let _guard = self.embed_maintenance_guard()?;
        // The write lock waits out any in-flight embed / download holding a
        // read lock on the index.
        let mut index = emb.write().await;
        index.delete_model()
    }

    /// Query events using NIP-01 filters with the specified fetch policy
    pub async fn get_events(
        &self,
        filters: Vec<Value>,
        policy: FetchPolicy,
        override_relays: Option<&[String]>,
    ) -> Result<QueryResponse> {
        self.get_events_with_options(filters, policy, override_relays, false)
            .await
    }

    /// Variant of `get_events` that can bypass the offline-mode policy
    /// downgrade. Use sparingly — this is for explicit, user-initiated
    /// fetches (e.g. "Refresh discussions" buttons) where the user has
    /// asked for a relay round-trip despite the engine being offline.
    /// Automatic / background callers should keep using `get_events`.
    pub async fn get_events_with_options(
        &self,
        filters: Vec<Value>,
        policy: FetchPolicy,
        override_relays: Option<&[String]>,
        mode_confirm: bool,
    ) -> Result<QueryResponse> {
        // Snapshot the fetch URLs once so the lock is released before
        // any .await. `override_relays` keeps borrowed semantics; the
        // local Vec lives long enough for the downstream call.
        // With no override the engine composes the set itself: the read
        // relays plus the search relays serving these filters' kinds,
        // with this session's overrides on top.
        let owned_fetch: Vec<String>;
        let relays: &[String] = if let Some(o) = override_relays {
            o
        } else {
            owned_fetch = self
                .network
                .apply_session(self.relays_for_filters(&filters));
            &owned_fetch
        };
        let policy = if mode_confirm || self.is_auto() {
            policy
        } else {
            FetchPolicy::LocalOnly
        };

        match policy {
            FetchPolicy::LocalOnly => self.query_local_only(&filters),
            FetchPolicy::LocalFirst => {
                self.query_local_first_with_options(&filters, relays, mode_confirm)
                    .await
            }
            FetchPolicy::FetchAlways => {
                self.query_fetch_always_with_options(&filters, relays, mode_confirm)
                    .await
            }
        }
    }

    /// Get a single event by its ID
    pub async fn get_by_id(&self, event_id: &str, policy: FetchPolicy) -> Result<Option<Value>> {
        self.get_by_id_with_options(event_id, policy, None, false)
            .await
    }

    /// Variant of `get_by_id` that can bypass the offline-mode policy
    /// downgrade — same contract as `get_events_with_options`: pass
    /// `mode_confirm = true` only for explicit user-initiated fetches
    /// (the caller is expected to have opened a fetch operation, so the
    /// Confirm-mode intent/approval flow has already run).
    pub async fn get_by_id_with_options(
        &self,
        event_id: &str,
        policy: FetchPolicy,
        override_relays: Option<&[String]>,
        mode_confirm: bool,
    ) -> Result<Option<Value>> {
        let filters = vec![json!({ "ids": [event_id], "limit": 1 })];
        let response = self
            .get_events_with_options(filters, policy, override_relays, mode_confirm)
            .await?;
        Ok(response
            .events
            .into_iter()
            .find(|e| e.get("id").and_then(|v| v.as_str()) == Some(event_id)))
    }

    /// Relay hints for a target — every `ws(s)://` URL that locally stored
    /// events attach to a reference to it: NIP-22 `E`/`e` and NIP-18 `q`
    /// for an event id, `A`/`a` for a coordinate (`[name, target, relay,
    /// …]`). Derived from the store on demand, no cache: the case that
    /// matters is a comment the user is already reading whose root/parent
    /// live on relays outside the configured set — the comment itself
    /// says where. Callers union the hints into the fetch set.
    pub fn relay_hints_for_target(&self, target: &str) -> Vec<String> {
        let is_id = target.len() == 64 && target.bytes().all(|b| b.is_ascii_hexdigit());
        let names: &[&str] = if is_id { &["e", "E", "q"] } else { &["a", "A"] };
        let filters: Vec<Value> = names
            .iter()
            .map(|n| {
                let mut f = serde_json::Map::new();
                f.insert(format!("#{n}"), json!([target]));
                f.insert("limit".into(), json!(50));
                Value::Object(f)
            })
            .collect();
        match self.query_local_only(&filters) {
            Ok(resp) => relay_hints_in_events(&resp.events, names, target),
            Err(e) => {
                debug!("relay hint lookup for {target} failed: {e}");
                Vec::new()
            }
        }
    }

    /// Get an addressable event by kind, pubkey, and d-tag
    pub async fn get_addressable(
        &self,
        kind: u64,
        pubkey: &str,
        d_tag: &str,
        policy: FetchPolicy,
    ) -> Result<Option<Value>> {
        self.get_addressable_with_options(kind, pubkey, d_tag, policy, None, false)
            .await
    }

    /// Variant of `get_addressable` that can bypass the offline-mode
    /// policy downgrade (see `get_by_id_with_options`).
    pub async fn get_addressable_with_options(
        &self,
        kind: u64,
        pubkey: &str,
        d_tag: &str,
        policy: FetchPolicy,
        override_relays: Option<&[String]>,
        mode_confirm: bool,
    ) -> Result<Option<Value>> {
        // A plain replaceable kind carries no `d` to match.
        let filters = if d_tag.is_empty() && (10_000..20_000).contains(&kind) {
            vec![json!({"kinds": [kind], "authors": [pubkey], "limit": 1})]
        } else {
            vec![json!({
                "kinds": [kind],
                "authors": [pubkey],
                "#d": [d_tag],
                "limit": 1
            })]
        };
        // No override → `get_events` composes the set from the filter's
        // kind (read relays + the search relays serving it). An explicit
        // override wins (the caller said where — a `relay:` token or an
        // entity's own TLV hint).
        let relays = override_relays;
        let response = self
            .get_events_with_options(filters, policy, relays, mode_confirm)
            .await?;
        // LocalFirst merges local before relay events, so the requested
        // version may not be first — addressables resolve latest-wins.
        Ok(response
            .events
            .into_iter()
            .max_by_key(|e| e.get("created_at").and_then(|v| v.as_i64()).unwrap_or(0)))
    }

    /// Ingest a raw event JSON string into nostrdb
    ///
    /// The event_json should be a raw event object `{...}`. This function wraps it
    /// in the client message format `["EVENT", {...}]` that nostrdb expects for client events.
    ///
    /// Uses `client(true)` to skip signature verification for locally-created events.
    /// This allows storing unsigned/placeholder-signed events created by the compose flow.
    pub fn ingest_event(&self, event_json: &str) -> Result<()> {
        // Client events use format: ["EVENT", {...event...}] (no subscription ID)
        // Relay events use format: ["EVENT", "subid", {...event...}] (with subscription ID)
        let wrapped = format!(r#"["EVENT",{}]"#, event_json);
        debug!("Ingesting event: {}", &wrapped[..wrapped.len().min(200)]);
        self.ndb
            .process_event_with(&wrapped, IngestMetadata::new().client(true))
            .map_err(|e| {
                debug!("Ingest failed: {}", e);
                EngineError::Database(format!("Failed to ingest event: {}", e))
            })?;
        debug!("Ingest succeeded");
        if let Ok(ev) = serde_json::from_str::<Value>(event_json) {
            self.note_ingest_batch(std::slice::from_ref(&ev));
            if let Some(handle) = crate::store_events::StoreEvent::ingested(&ev) {
                self.emit_store_event(handle);
            }
        }
        Ok(())
    }

    /// Subscribe to the local store's change stream.
    pub fn subscribe_store_events(
        &self,
    ) -> tokio::sync::broadcast::Receiver<crate::store_events::StoreEvent> {
        self.store_events.subscribe()
    }

    /// Announce a change on the store stream (no listeners = no-op).
    pub fn emit_store_event(&self, ev: crate::store_events::StoreEvent) {
        let _ = self.store_events.send(ev);
    }

    /// Record that `event_json` (a raw signed event object `{...}`) has been
    /// seen on / broadcast to `relay_url`.
    ///
    /// Re-ingests the event with relay provenance metadata so `note.relays()`
    /// reflects it — this is how a locally-authored publication stops showing
    /// as "local-only" once it has actually been published. nostrdb dedups by
    /// event id and simply appends the relay to the existing note's relay set.
    /// The event must carry a valid signature (relay-form ingest verifies it).
    pub fn record_event_relay(&self, event_json: &str, relay_url: &str) -> Result<()> {
        // Normalize so two URLs differing in trailing slash / case /
        // default port collapse to a single chip in the provenance UI.
        let normalized = crate::relay_url::normalize_relay_url(relay_url);
        let tag_url = if normalized.is_empty() {
            relay_url
        } else {
            normalized.as_str()
        };
        let wrapped = format!(r#"["EVENT","tendrl-relay-meta",{}]"#, event_json);
        self.ndb
            .process_event_with(
                &wrapped,
                IngestMetadata::new().client(false).relay(tag_url),
            )
            .map_err(|e| EngineError::Database(format!("Failed to record relay metadata: {e}")))
    }

    /// Search for events using a structured search query.
    ///
    /// Compiles the query to NIP-01 filters, fetches events, applies text
    /// post-filtering, and builds SearchResult objects. When a `~:` semantic
    /// filter is present, queries the HNSW index for nearest neighbors.
    pub async fn search(
        &self,
        query: &SearchQuery,
        policy: FetchPolicy,
        override_relays: Option<&[String]>,
    ) -> Result<SearchResponse> {
        self.search_with_options(query, policy, override_relays, false)
            .await
    }

    /// Variant of `search` that can bypass the offline-mode policy
    /// downgrade. The web's "No events in local DB — search relays?"
    /// CTA passes `mode_confirm=true` so the engine actually performs
    /// the relay round-trip even when offline mode is set.
    pub async fn search_with_options(
        &self,
        query: &SearchQuery,
        policy: FetchPolicy,
        override_relays: Option<&[String]>,
        mode_confirm: bool,
    ) -> Result<SearchResponse> {
        let limit = query.limit.unwrap_or(100);

        // Semantic search path
        if query.needs_semantic() {
            return self.semantic_search(query, policy, override_relays).await;
        }

        let mut filters = query.to_nip01_filters();
        let has_multi_char_tag = query
            .tag_filters
            .iter()
            .any(|tf| tf.tag_name.chars().count() > 1);
        let has_has_tags = !query.has_tags.is_empty();
        let has_count_tags = !query.count_tags.is_empty() || !query.count_dims.is_empty();
        // A multi-char tag / `has:` / `count:` / keyword query carries a
        // constraint nostrdb cannot index — it is post-filtered in memory
        // by `query::filter_by_tags` / `filter_by_text` after the DB read.
        // For the result to be complete the scan must see *every*
        // candidate, not just a recent window. Any single-letter tag /
        // kind / author in the same query still narrows the scan via the
        // nostrdb index.
        let has_text_filter = query.text_filter.is_some();
        let needs_broad_fetch =
            has_multi_char_tag || has_has_tags || has_count_tags || has_text_filter;

        // An exhaustive scan is inherently local — a relay cannot answer a
        // multi-char-tag / keyword constraint. Run it against nostrdb only;
        // an explicit relay search (`mode_confirm`) instead keeps its given
        // policy with a bounded limit.
        let exhaustive = needs_broad_fetch && !mode_confirm;
        let (scan_policy, scan_limit) = if exhaustive {
            (FetchPolicy::LocalOnly, EXHAUSTIVE_SCAN_LIMIT)
        } else if needs_broad_fetch {
            (policy, limit.max(500))
        } else {
            (policy, limit)
        };

        // Stamp the scan limit onto every filter — or synthesize a bare
        // filter when the query had nothing NIP-01-indexable at all.
        if filters.is_empty() {
            filters = vec![serde_json::json!({ "limit": scan_limit })];
        } else {
            for f in &mut filters {
                if let Some(obj) = f.as_object_mut() {
                    obj.insert("limit".to_string(), serde_json::json!(scan_limit));
                }
            }
        }

        // A filter carrying nothing but a limit routes nostrdb to its
        // created-at plan, which silently skips ~0.4% of the database (see
        // `stats::compute_inventory` for the truncated-key detail). A
        // keyword search never notices; an aggregate must, because there
        // the number IS the answer. So a `count:` scan names every kind
        // instead, which routes to the exact kind index — and, unlike a
        // limited search, an aggregate reads the whole result set, so the
        // kind-major return order costs nothing.
        if has_count_tags && exhaustive {
            if let Some(kinds) = self.known_kinds().filter(|k| !k.is_empty()) {
                for f in &mut filters {
                    if !filter_is_indexable(f) {
                        if let Some(obj) = f.as_object_mut() {
                            obj.insert("kinds".to_string(), serde_json::json!(kinds));
                        }
                    }
                }
            }
        }

        // A keyword/exact query runs its exhaustive scan through
        // `query_local_text`, which applies the text match at the
        // nostrdb-note level so only matches pay `note_to_json` — the
        // difference between a sub-second search and a multi-second one.
        // Other exhaustive scans (multi-char tag / has: / count:) keep
        // the generic path.
        let response = match (exhaustive, &query.text_filter) {
            (true, Some(text_filter)) => {
                let events = query::query_local_text(&self.ndb, &filters, text_filter, limit)?;
                let count = events.len();
                QueryResponse {
                    events,
                    count,
                    source: QuerySource {
                        local_count: count,
                        relay_count: 0,
                    },
                }
            }
            _ => {
                self.get_events_with_options(filters, scan_policy, override_relays, mode_confirm)
                    .await?
            }
        };

        // Whether this search actually reached relays — mirrors the gates
        // get_events_with_options applies (network mode + policy), plus
        // LocalFirst's local-hit short-circuit (it only fans out when the
        // local read came up short of the requested limit). The exhaustive
        // text path above is local-only by construction (scan_policy is
        // LocalOnly there).
        let relays_queried = (mode_confirm || self.is_auto())
            && match scan_policy {
                FetchPolicy::LocalOnly => false,
                FetchPolicy::FetchAlways => true,
                FetchPolicy::LocalFirst => response.source.local_count < scan_limit,
            };

        // Multi-char tag filters (e.g. `author:Claude`) are applied here —
        // NIP-01 only indexes single-letter keys at the DB layer.
        let tag_filtered = if has_multi_char_tag {
            query::filter_by_tags(&response.events, &query.tag_filters)
        } else {
            response.events
        };

        // `has:NAME` tag-presence filters — also post-filter only.
        let has_filtered = if has_has_tags {
            query::filter_by_has_tags(&tag_filtered, &query.has_tags)
        } else {
            tag_filtered
        };

        let mut filtered = if let Some(text_filter) = &query.text_filter {
            query::filter_by_text(&has_filtered, text_filter)
        } else {
            has_filtered
        };

        // Newest-first. nostrdb returns notes recency-ordered already,
        // but a LocalFirst relay backfill appends its events unsorted —
        // and an addressable (naddr) lookup must list every stored
        // version most-recent first. Sort explicitly so order is
        // guaranteed regardless of source.
        filtered.sort_by(|a, b| {
            let ta = a.get("created_at").and_then(|v| v.as_u64()).unwrap_or(0);
            let tb = b.get("created_at").and_then(|v| v.as_u64()).unwrap_or(0);
            tb.cmp(&ta)
        });

        // `count:NAME` runs AFTER all filtering so histograms reflect the
        // user's narrowing. Empty by default when no count: was requested.
        // Bucket id lists are bounded by the result window: the UI unfolds
        // a bucket by looking its ids up in `results`, so ids past the
        // limit are unrenderable weight. An unfiltered `count:kind` over a
        // large database would otherwise ship one id per event.
        let bucket_id_cap = limit.max(MIN_BUCKET_ID_CAP);

        let mut tag_counts = if !query.count_tags.is_empty() {
            query::count_tag_values(&filtered, &query.count_tags, bucket_id_cap)
        } else {
            std::collections::HashMap::new()
        };

        // Field histograms (`count:kind` / `count:by`) share the map — the
        // reserved key can't collide with a tag name, since a tag called
        // `kind`/`by` is routed to the field dimension at parse time.
        for dim in &query.count_dims {
            let mut buckets = query::count_dimension(&filtered, *dim, bucket_id_cap);
            if *dim == search::CountDimension::Author {
                self.label_author_buckets(&mut buckets);
            }
            tag_counts.insert(dim.key().to_string(), buckets);
        }

        let results = search::build_search_results(&filtered, limit);

        // Filter ignored events (check event_id, pubkey, and a-tag format)
        let ignore = self.ignore_list.read().await;
        let results: Vec<_> = results
            .into_iter()
            .filter(|r| {
                if ignore.is_ignored(&r.event_id, &r.author) {
                    return false;
                }
                // Also check a-tag format (used when hiding publications from feed)
                if let Some(ref addr) = r.addr {
                    let a_tag = format!("{}:{}:{}", addr.kind, addr.pubkey, addr.d_tag);
                    if ignore.event_ids.contains(&a_tag) {
                        return false;
                    }
                }
                true
            })
            .collect();
        let count = results.len();

        // A bucket's ids exist so the UI can unfold it into rows it already
        // holds; an id outside the result window renders as a dead "not in
        // results" placeholder. Keep only the ids that resolve, and let the
        // bucket's (exact) count carry the rest — the UI says how many were
        // left out rather than listing them.
        if !tag_counts.is_empty() {
            let visible: std::collections::HashSet<&str> =
                results.iter().map(|r| r.event_id.as_str()).collect();
            for buckets in tag_counts.values_mut() {
                for bucket in buckets.iter_mut() {
                    bucket.event_ids.retain(|id| visible.contains(id.as_str()));
                }
            }
        }

        Ok(SearchResponse {
            results,
            profiles: vec![],
            count,
            local_count: response.source.local_count,
            relay_count: response.source.relay_count,
            relays_queried,
            doc_results: vec![],
            tag_counts,
        })
    }

    /// Search local kind-0 profiles for an author match — the "people"
    /// half of search's fan-out (see `docs/search-architecture.org`).
    /// Local-only for now; the NIP-50 relay path is a later phase.
    /// Profiles whose pubkey is on the ignore list are dropped.
    pub async fn search_profiles(&self, term: &str) -> Vec<search::ProfileResult> {
        let profiles = query::find_profiles_matching(&self.ndb, term);
        let ignore = self.ignore_list.read().await;
        profiles
            .into_iter()
            .filter(|p| !ignore.pubkeys.contains(&p.pubkey))
            .collect()
    }

    /// True if a kind-0 profile for `pubkey` is already cached locally.
    /// Lets callers piggyback a kind-0 fetch only for authors still
    /// missing a profile — e.g. the publication backfill folds the
    /// missing ones into its confirm-gated REQ.
    pub fn has_cached_profile(&self, pubkey: &str) -> bool {
        query::profile_exists(&self.ndb, pubkey)
    }

    /// Ensure a kind-0 profile is cached for each of `pubkeys` — fetch
    /// the ones missing locally in a single batched REQ across every
    /// configured relay. Best-effort; returns the count of profile
    /// events ingested. Meant to run after a search/fetch pulls in
    /// events, so the authors of freshly-seen events get their metadata
    /// cached. Logs its outcome at `info` so the backfill is visible.
    ///
    /// `mode_confirm` carries the search's relay authorization: when
    /// the accompanying search was allowed to reach relays despite
    /// offline mode, the backfill rides along on the same okay.
    pub async fn backfill_missing_profiles(
        &self,
        pubkeys: Vec<String>,
        mode_confirm: bool,
    ) -> usize {
        let considered = pubkeys.len();
        // Distinct, well-formed pubkeys with no kind-0 cached locally —
        // ONE query for the whole set. The per-author `profile_exists`
        // this replaces took the process-wide nostrdb lock once per
        // author, on a runtime thread, before any network work started.
        let mut missing = query::profiles_missing(&self.ndb, &pubkeys);
        missing.truncate(PROFILE_BACKFILL_CAP);
        if missing.is_empty() {
            debug!(
                "Profile backfill: all {} result authors already cached",
                considered
            );
            return 0;
        }

        if self.network.is_local() || (!mode_confirm && !self.is_auto()) {
            info!(
                "Profile backfill: {} author(s) missing a kind-0, but the engine is offline — skipped",
                missing.len()
            );
            return 0;
        }

        // Profiles come from the read relays plus the search relays
        // serving kind 0 (purplepag.es and friends by default), with
        // this session's overrides on top.
        let relays = self
            .network
            .apply_session(self.relays_for_kinds(Some(&[0])));
        if relays.is_empty() {
            warn!(
                "Profile backfill: {} author(s) missing a kind-0, but no relays are configured",
                missing.len()
            );
            return 0;
        }

        info!(
            "Profile backfill: fetching {} missing author profile(s) from {} relay(s)",
            missing.len(),
            relays.len()
        );
        let filter = serde_json::json!({
            "kinds": [0],
            "authors": missing,
            "limit": missing.len(),
        });
        // Identical filter per relay — a pure fanout, bounded-concurrent
        // like every other multi-relay read.
        use futures::stream::StreamExt;
        let fanout = |relays: Vec<String>, filter: serde_json::Value| async move {
            futures::stream::iter(relays.into_iter())
                .map(|relay_url| {
                    let filter = filter.clone();
                    async move {
                        match self
                            .tracked_fetch_with_options(
                                &relay_url,
                                std::slice::from_ref(&filter),
                                FetchTrigger::ProfilePrefetch,
                                mode_confirm,
                            )
                            .await
                        {
                            Ok(events) => events.len(),
                            Err(e) => {
                                debug!("Profile backfill from {} failed: {}", relay_url, e);
                                0
                            }
                        }
                    }
                })
                .buffer_unordered(READ_FANOUT)
                .fold(0usize, |acc, n| async move { acc + n })
                .await
        };
        let fetched = fanout(relays, filter).await;

        info!(
            "Profile backfill: ingested {} kind-0 event(s) for {} missing author(s)",
            fetched,
            missing.len()
        );
        fetched
    }

    /// Semantic search: embed query, search HNSW, fetch events, merge scores
    async fn semantic_search(
        &self,
        query: &SearchQuery,
        _policy: FetchPolicy,
        _override_relays: Option<&[String]>,
    ) -> Result<SearchResponse> {
        let emb = self.embedding.as_ref().ok_or_else(|| {
            EngineError::Config("Semantic search requires [embedding] enabled in config".into())
        })?;

        let semantic = query.semantic_filter.as_ref().unwrap();
        let k = semantic.k;

        // Over-fetch from HNSW: the index contains both events and doc pages,
        // and kind/author/text post-filters may discard many matches.
        let has_post_filters = query.kind_filter.is_some()
            || query.author_filter.is_some()
            || query.text_filter.is_some();
        let fetch_k = if has_post_filters { k * 10 } else { k * 5 };

        // Fail fast while the ~90 MB model isn't on disk. The first `~:` on
        // a fresh install used to run the whole download inline on a tokio
        // worker while holding the index read lock (blocking every embed
        // write behind it). A search IS an explicit user action, so kick the
        // download in the background and tell the caller to retry.
        {
            let index = emb.read().await;
            if !index.model_ready() {
                drop(index);
                let emb_dl = std::sync::Arc::clone(emb);
                tokio::task::spawn_blocking(move || {
                    if let Err(e) = emb_dl.blocking_read().ensure_model_loaded() {
                        warn!("Embedding model download failed: {e}");
                    }
                });
                return Err(EngineError::Config(
                    "Embedding model is still downloading (~90 MB, started now) — \
                     retry the ~: search in a moment"
                        .into(),
                ));
            }
        }

        // Embed the query on the blocking pool (CPU-bound ONNX; may also pay
        // the one-time model load from disk).
        let emb_q = std::sync::Arc::clone(emb);
        let query_text = semantic.query.clone();
        let query_vec = tokio::task::spawn_blocking(move || {
            emb_q.blocking_read().embed_query(&query_text)
        })
        .await
        .map_err(|e| EngineError::Database(format!("spawn_blocking: {e}")))??;

        // Search HNSW
        let index = emb.read().await;
        let matches = index.search(&query_vec, fetch_k)?;
        drop(index);

        debug!(
            "HNSW returned {} matches for k={}, fetch_k={}",
            matches.len(),
            k,
            fetch_k
        );

        if matches.is_empty() {
            return Ok(SearchResponse {
                results: vec![],
                profiles: vec![],
                count: 0,
                local_count: 0,
                relay_count: 0,
                // Semantic search runs against the local HNSW index only.
                relays_queried: false,
                doc_results: vec![],
                tag_counts: std::collections::HashMap::new(),
            });
        }

        // Split matches into event results and doc page results
        let ignore = self.ignore_list.read().await;
        let mut results = Vec::new();
        let mut doc_results = Vec::new();
        let mut lookup_failures = 0usize;

        for (match_id, score) in matches {
            if match_id.starts_with("doc:") {
                // Document page: doc:filename:page_num
                let parts: Vec<&str> = match_id.splitn(3, ':').collect();
                if parts.len() == 3 {
                    let filename = parts[1].to_string();
                    let page_num: usize = parts[2].parse().unwrap_or(0);

                    // Load page content from the docs folder
                    let doc_path = self.documents_dir.join(&filename);
                    let content = if let Ok(pages) = self.load_doc_page(&doc_path, page_num) {
                        pages
                    } else {
                        format!("[Page {} of {}]", page_num, filename)
                    };

                    doc_results.push(search::DocPageResult {
                        filename,
                        page_num,
                        title: None,
                        content,
                        semantic_score: score,
                    });
                }
            } else {
                // Nostr event — check ignore list
                if ignore.is_ignored(&match_id, "") {
                    continue;
                }
                let event = match query::query_by_id(&self.ndb, &match_id) {
                    Ok(Some(e)) => e,
                    Ok(None) => {
                        lookup_failures += 1;
                        continue;
                    }
                    Err(e) => {
                        debug!(
                            "query_by_id error for {}: {}",
                            &match_id[..16.min(match_id.len())],
                            e
                        );
                        lookup_failures += 1;
                        continue;
                    }
                };
                let author = event.get("pubkey").and_then(|v| v.as_str()).unwrap_or("");
                if ignore.pubkeys.contains(author) {
                    continue;
                }
                if let Some(kinds) = &query.kind_filter {
                    let event_kind = event.get("kind").and_then(|v| v.as_u64()).unwrap_or(0);
                    if !kinds.contains(&event_kind) {
                        continue;
                    }
                }
                if let Some(search::AuthorFilter::Pubkeys(pks)) = &query.author_filter {
                    if !pks.iter().any(|pk| pk == author) {
                        continue;
                    }
                }
                if let Some(text_filter) = &query.text_filter {
                    if query::filter_by_text(&[event.clone()], text_filter).is_empty() {
                        continue;
                    }
                }
                let mut sr = search::build_search_results(&[event], 1);
                if let Some(mut r) = sr.pop() {
                    r.semantic_score = Some(score);
                    results.push(r);
                }
            }
        }

        if lookup_failures > 0 {
            warn!(
                "Semantic search: {} event ID lookups failed (stale index?)",
                lookup_failures
            );
        }
        debug!(
            "Semantic search: {} event results, {} doc results from HNSW matches",
            results.len(),
            doc_results.len()
        );

        results.sort_by(|a, b| {
            b.semantic_score
                .partial_cmp(&a.semantic_score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        results.truncate(k);
        doc_results.sort_by(|a, b| {
            b.semantic_score
                .partial_cmp(&a.semantic_score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        doc_results.truncate(k);

        let count = results.len();

        Ok(SearchResponse {
            results,
            profiles: vec![],
            count,
            local_count: count,
            relay_count: 0,
            // Semantic search runs against the local HNSW index only.
            relays_queried: false,
            doc_results,
            tag_counts: std::collections::HashMap::new(),
        })
    }

    /// Delete one file from the documents folder and its `doc:<name>:<page>`
    /// vectors from the index. `name` is a bare basename (the caller strips
    /// directory parts). Returns how many vectors were dropped.
    pub async fn delete_document(&self, name: &str) -> Result<usize> {
        let path = self.documents_dir.join(name);
        if !path.is_file() {
            return Err(EngineError::NotFound(format!("No document named {name}")));
        }
        std::fs::remove_file(&path)
            .map_err(|e| EngineError::Database(format!("Failed to delete {name}: {e}")))?;

        let Some(emb) = self.embedding.as_ref() else {
            return Ok(0);
        };
        let prefix = format!("doc:{name}:");
        let mut index = emb.write().await;
        let keys: Vec<String> = index
            .all_ids()
            .into_iter()
            .filter(|k| k.starts_with(&prefix))
            .collect();
        for k in &keys {
            index.remove(k)?;
        }
        if !keys.is_empty() {
            index.save()?;
        }
        Ok(keys.len())
    }

    /// Sync document embeddings: parse all docs, embed pages not yet in HNSW
    pub async fn sync_doc_embeddings(&self) -> Result<usize> {
        let emb = self
            .embedding
            .as_ref()
            .ok_or_else(|| EngineError::Config("Embedding not enabled".into()))?;

        let docs_dir = &self.documents_dir;
        if !docs_dir.exists() {
            return Ok(0);
        }

        let mut total_embedded = 0;

        let entries: Vec<_> = std::fs::read_dir(docs_dir)
            .map_err(|e| EngineError::Database(format!("Failed to read docs dir: {e}")))?
            .filter_map(|e| e.ok())
            .filter(|e| e.path().is_file())
            .collect();

        for entry in entries {
            let path = entry.path();
            let filename = path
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
                "pdf", "docx", "epub", "html", "htm", "txt", "md", "org", "adoc",
            ];
            if !supported.contains(&ext.as_str()) {
                continue;
            }

            // Check if first page is already embedded (quick check)
            let first_key = format!("doc:{}:1", filename);
            {
                let index = emb.read().await;
                if index.contains(&first_key) {
                    continue;
                }
            }

            // Parse in-process (no sidecar)
            let file_bytes = match std::fs::read(&path) {
                Ok(b) => b,
                Err(_) => continue,
            };

            let parsed = match crate::document::parse_document(&filename, &file_bytes) {
                Ok(p) => p,
                Err(e) => {
                    warn!("Failed to parse {}: {}", filename, e);
                    continue;
                }
            };

            // Embed each page
            let mut texts = Vec::new();
            let mut keys = Vec::new();

            for page in &parsed.pages {
                let page_num = page.page_num;
                let content = page.content.as_str();
                let title = page.title.as_deref().unwrap_or("");

                if content.trim().is_empty() {
                    continue;
                }

                let key = format!("doc:{}:{}", filename, page_num);
                let text = if title.is_empty() {
                    content.to_string()
                } else {
                    format!("{}\n{}", title, content)
                };

                let index = emb.read().await;
                if index.contains(&key) {
                    continue;
                }
                drop(index);

                keys.push(key);
                texts.push(text);
            }

            if texts.is_empty() {
                continue;
            }

            // Batch embed
            for chunk in texts.chunks(64) {
                let chunk_keys: Vec<&str> =
                    keys[..chunk.len()].iter().map(|s| s.as_str()).collect();
                let chunk_texts: Vec<String> = chunk.to_vec();

                // Blocking pool — same contract as the event sync pass.
                let emb_infer = std::sync::Arc::clone(emb);
                let vectors = tokio::task::spawn_blocking(move || {
                    emb_infer.blocking_read().embed_texts(&chunk_texts)
                })
                .await
                .map_err(|e| EngineError::Database(format!("spawn_blocking: {e}")))?;

                match vectors {
                    Ok(vecs) => {
                        let mut index = emb.write().await;
                        for (key, vec) in chunk_keys.iter().zip(vecs.iter()) {
                            if let Err(e) = index.insert(key, vec) {
                                warn!("Failed to insert doc embedding {}: {}", key, e);
                            } else {
                                total_embedded += 1;
                            }
                        }
                    }
                    Err(e) => {
                        warn!("Doc embedding batch failed: {}", e);
                        break;
                    }
                }
            }
        }

        if total_embedded > 0 {
            let index = emb.read().await;
            index.save()?;
            info!("Embedded {} document pages", total_embedded);
        }

        Ok(total_embedded)
    }

    /// Load a specific page's content from a parsed document (in-process)
    fn load_doc_page(&self, doc_path: &std::path::Path, page_num: usize) -> Result<String> {
        let file_bytes = std::fs::read(doc_path)
            .map_err(|e| EngineError::Database(format!("Failed to read doc: {e}")))?;
        let filename = doc_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("unknown");

        let parsed = crate::document::parse_document(filename, &file_bytes)?;

        parsed
            .pages
            .into_iter()
            .find(|page| page.page_num as usize == page_num)
            .map(|page| page.content)
            .ok_or_else(|| EngineError::Database(format!("Page {} not found", page_num)))
    }

    // ---- Private helper methods ----

    fn query_local_only(&self, filters: &[Value]) -> Result<QueryResponse> {
        let events = query::query_local(&self.ndb, filters)?;
        let count = events.len();

        Ok(QueryResponse {
            events,
            count,
            source: QuerySource {
                local_count: count,
                relay_count: 0,
            },
        })
    }

    async fn query_local_first_with_options(
        &self,
        filters: &[Value],
        relays: &[String],
        mode_confirm: bool,
    ) -> Result<QueryResponse> {
        // Try local first
        let local_events = query::query_local(&self.ndb, filters)?;
        let local_count = local_events.len();

        // Extract the requested limit from filters (use first filter's limit, default to 50)
        let requested_limit = filters
            .first()
            .and_then(|f| f.get("limit"))
            .and_then(|v| v.as_u64())
            .unwrap_or(50) as usize;

        // If we have enough local results, return them
        if local_count >= requested_limit {
            debug!(
                "Found {} local results (requested {}), returning local only",
                local_count, requested_limit
            );
            return Ok(QueryResponse {
                events: local_events,
                count: local_count,
                source: QuerySource {
                    local_count,
                    relay_count: 0,
                },
            });
        }

        // Not enough local results, fetch from relays and merge
        debug!(
            "Found {} local results (requested {}), fetching from relays",
            local_count, requested_limit
        );
        let relay_events = self
            .tracked_fetch_multiple_with_options(
                relays,
                filters,
                FetchTrigger::LocalFirst,
                mode_confirm,
            )
            .await?;
        let relay_count = relay_events.len();

        // Merge and deduplicate by event ID
        let mut seen_ids = std::collections::HashSet::new();
        let mut merged = Vec::new();

        // Add local events first
        for event in local_events {
            if let Some(id) = event.get("id").and_then(|v| v.as_str()) {
                if seen_ids.insert(id.to_string()) {
                    merged.push(event);
                }
            }
        }

        // Add relay events — but only those that actually satisfy the
        // filters. Relays can echo back more than was asked (e.g. when
        // they don't honour an uppercase `#A` root-scope tag filter);
        // trusting raw over-returns here leaked unrelated events.
        for event in relay_events {
            if !query::event_matches_filters(&event, filters) {
                continue;
            }
            if let Some(id) = event.get("id").and_then(|v| v.as_str()) {
                if seen_ids.insert(id.to_string()) {
                    merged.push(event);
                }
            }
        }

        let count = merged.len();
        Ok(QueryResponse {
            events: merged,
            count,
            source: QuerySource {
                local_count,
                relay_count,
            },
        })
    }

    async fn query_fetch_always_with_options(
        &self,
        filters: &[Value],
        relays: &[String],
        mode_confirm: bool,
    ) -> Result<QueryResponse> {
        // Fetch from relays first (this also ingests into nostrdb)
        let relay_events = self
            .tracked_fetch_multiple_with_options(
                relays,
                filters,
                FetchTrigger::FetchAlways,
                mode_confirm,
            )
            .await?;
        let relay_count = relay_events.len();

        // Now query local (which includes freshly ingested events)
        let local_events = query::query_local(&self.ndb, filters)?;
        let local_count = local_events.len();

        // Merge and deduplicate (local results may include more than relay returned due to limits)
        let mut seen_ids = std::collections::HashSet::new();
        let mut merged = Vec::new();

        // Add local events first (they're from the DB, so authoritative)
        for event in local_events {
            if let Some(id) = event.get("id").and_then(|v| v.as_str()) {
                if seen_ids.insert(id.to_string()) {
                    merged.push(event);
                }
            }
        }

        // Add any relay events not in local (edge case: just fetched but
        // not yet queryable). Only those that satisfy the filters —
        // relays can over-return (e.g. ignoring an uppercase `#A` tag
        // filter), and those raw events must not leak into the result.
        for event in relay_events {
            if !query::event_matches_filters(&event, filters) {
                continue;
            }
            if let Some(id) = event.get("id").and_then(|v| v.as_str()) {
                if seen_ids.insert(id.to_string()) {
                    merged.push(event);
                }
            }
        }

        let count = merged.len();

        Ok(QueryResponse {
            events: merged,
            count,
            source: QuerySource {
                local_count,
                relay_count,
            },
        })
    }
}


/// Scan `[name, target, relay, …]` tags for relay URLs pointing at `target`.
/// Only `ws://`/`wss://` values count (some clients write a pubkey or a
/// marker in the relay slot); URLs are normalized and deduped, first
/// occurrence wins.
pub fn relay_hints_in_events(events: &[Value], names: &[&str], target: &str) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for ev in events {
        let tags = ev.get("tags").and_then(Value::as_array);
        for tag in tags.into_iter().flatten() {
            let Some(arr) = tag.as_array() else { continue };
            if arr.len() < 3 {
                continue;
            }
            let name = arr[0].as_str().unwrap_or("");
            if !names.contains(&name) || arr[1].as_str() != Some(target) {
                continue;
            }
            let Some(relay) = arr[2].as_str() else { continue };
            let relay = relay.trim();
            if !(relay.starts_with("wss://") || relay.starts_with("ws://")) {
                continue;
            }
            let url = crate::nip11::normalize_relay_url(relay);
            if seen.insert(url.clone()) {
                out.push(url);
            }
        }
    }
    out
}

/// The kinds a NIP-01 filter names, or `None` when it names none (an id
/// lookup, a `#e` thread) — the input to the search-kinds rule.
pub fn filter_kinds(filter: &Value) -> Option<Vec<u64>> {
    let kinds: Vec<u64> = filter
        .get("kinds")?
        .as_array()?
        .iter()
        .filter_map(Value::as_u64)
        .collect();
    (!kinds.is_empty()).then_some(kinds)
}

/// `base` followed by every `extra` not already present (normalized
/// comparison, original spelling of `base` kept).
pub fn union_relays(base: Vec<String>, extra: &[String]) -> Vec<String> {
    let mut seen: std::collections::HashSet<String> = base
        .iter()
        .map(|u| crate::nip11::normalize_relay_url(u))
        .collect();
    let mut out = base;
    for u in extra {
        if seen.insert(crate::nip11::normalize_relay_url(u)) {
            out.push(u.clone());
        }
    }
    out
}

/// Map a per-relay fetch error onto the status the activity stream shows.
/// An `auth-required` refusal is a status of its own (the user decides on
/// the relays screen; nothing prompts), everything else is `Error`.
pub(crate) fn relay_error_status(e: EngineError) -> crate::network::RelayStatusValue {
    use crate::network::RelayStatusValue;
    match e {
        EngineError::RelayAuthRequired { msg, .. } => RelayStatusValue::AuthRequired { msg },
        other => RelayStatusValue::Error {
            msg: other.to_string(),
        },
    }
}

/// Test helper (crate-wide): a real signed event with the given kind,
/// content, tags and timestamp, as JSON.
#[cfg(test)]
pub(crate) fn build_test_event(kind: u64, content: &str, tags: Vec<Vec<&str>>, created_at: u64) -> String {
    use secp256k1::{PublicKey, Secp256k1, SecretKey};
    use sha2::{Digest, Sha256};

    let secret_hex = "e698fdd6e2e780b7d9800266bfc02d56630835856a0146969cc984bb21b068c6";
    let secret_bytes = hex::decode(secret_hex).unwrap();
    let secp = Secp256k1::new();
    let secret_key = SecretKey::from_slice(&secret_bytes).unwrap();
    let public_key = PublicKey::from_secret_key(&secp, &secret_key);
    let pubkey = hex::encode(&public_key.serialize()[1..33]);

    let tags_json: Vec<Vec<String>> = tags
        .iter()
        .map(|t| t.iter().map(|s| s.to_string()).collect())
        .collect();

    let serial = serde_json::json!([0, pubkey, created_at, kind, tags_json, content]);
    let serial_str = serde_json::to_string(&serial).unwrap();

    let mut hasher = Sha256::new();
    hasher.update(serial_str.as_bytes());
    let hash = hasher.finalize();
    let id_hex = hex::encode(&hash);

    let sig = crate::identity::sign_event_hash(&id_hex, secret_hex).unwrap();

    serde_json::to_string(&serde_json::json!({
        "id": id_hex,
        "pubkey": pubkey,
        "created_at": created_at,
        "kind": kind,
        "tags": tags_json,
        "content": content,
        "sig": sig
    }))
    .unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relay_hints_come_from_referencing_tags_only() {
        let root = "00".repeat(32);
        let other = "11".repeat(32);
        let comment = json!({
            "kind": 1111,
            "tags": [
                ["E", root, "wss://hbr.coracle.social/", "97c7"],
                ["K", "1"],
                ["e", other, "wss://nos.lol/"],
                ["p", "97c7", "wss://relay.damus.io/"],
                ["e", root, "not-a-url"],
                ["q", root, "wss://HBR.coracle.social"]
            ]
        });
        let hints = relay_hints_in_events(&[comment], &["e", "E", "q"], &root);
        assert_eq!(hints, vec!["wss://hbr.coracle.social".to_string()]);
        let none = relay_hints_in_events(&[json!({"tags": []})], &["e"], &root);
        assert!(none.is_empty());

        let merged = union_relays(
            vec!["wss://relay.damus.io".into()],
            &["wss://relay.damus.io/".into(), "wss://hbr.coracle.social".into()],
        );
        assert_eq!(
            merged,
            vec!["wss://relay.damus.io".to_string(), "wss://hbr.coracle.social".to_string()]
        );
    }

    use tempfile::tempdir;

    #[test]
    fn test_fetch_policy_parsing() {
        assert_eq!(
            "local_only".parse::<FetchPolicy>().unwrap(),
            FetchPolicy::LocalOnly
        );
        assert_eq!(
            "local_first".parse::<FetchPolicy>().unwrap(),
            FetchPolicy::LocalFirst
        );
        assert_eq!(
            "fetch_always".parse::<FetchPolicy>().unwrap(),
            FetchPolicy::FetchAlways
        );
        assert_eq!(
            "LocalFirst".parse::<FetchPolicy>().unwrap(),
            FetchPolicy::LocalFirst
        );
        assert!("invalid".parse::<FetchPolicy>().is_err());
    }

    #[test]
    fn test_fetch_policy_serde() {
        let policy = FetchPolicy::LocalFirst;
        let json = serde_json::to_string(&policy).unwrap();
        assert_eq!(json, "\"local_first\"");

        let parsed: FetchPolicy = serde_json::from_str("\"fetch_always\"").unwrap();
        assert_eq!(parsed, FetchPolicy::FetchAlways);
    }

    #[tokio::test]
    async fn test_ingest_valid_signed_event() {
        use nostrdb::FilterBuilder;

        let dir = tempdir().unwrap();
        let engine = Engine::with_config(dir.path(), &[], 1000).unwrap();

        // Use a known-valid event from nostrdb tests (kind 1 with valid signature)
        let event_json = r#"{"id": "702555e52e82cc24ad517ba78c21879f6e47a7c0692b9b20df147916ae8731a3","pubkey": "32bf915904bfde2d136ba45dde32c88f4aca863783999faea2e847a8fafd2f15","created_at": 1702675561,"kind": 1,"tags": [],"content": "hello, world","sig": "2275c5f5417abfd644b7bc74f0388d70feb5d08b6f90fa18655dda5c95d013bfbc5258ea77c05b7e40e0ee51d8a2efa931dc7a0ec1db4c0a94519762c6625675"}"#;

        // Subscribe BEFORE ingesting (nostrdb processes asynchronously)
        let filter = FilterBuilder::new().kinds([1]).build();
        let sub = engine.ndb.subscribe(&[filter]).expect("subscription");

        // Ingest the event
        let result = engine.ingest_event(event_json);
        assert!(result.is_ok(), "Ingest failed: {:?}", result.err());

        // Wait for the event to be processed (with timeout)
        let note_keys = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            engine.ndb.wait_for_notes(sub, 1),
        )
        .await
        .expect("timeout waiting for notes")
        .expect("waiting for notes");

        println!("Got {} note keys after ingest", note_keys.len());
        assert!(!note_keys.is_empty(), "No notes received from subscription");
    }

    #[tokio::test]
    async fn test_ingest_signed_event() {
        use nostrdb::FilterBuilder;

        let dir = tempdir().unwrap();
        let engine = Engine::with_config(dir.path(), &[], 1000).unwrap();

        // Use the EXACT known-working event from nostrdb tests but change kind to 30040
        // First, let's verify the original kind 1 event works with our ingest
        let valid_event = r#"{"id": "702555e52e82cc24ad517ba78c21879f6e47a7c0692b9b20df147916ae8731a3","pubkey": "32bf915904bfde2d136ba45dde32c88f4aca863783999faea2e847a8fafd2f15","created_at": 1702675561,"kind": 1,"tags": [],"content": "hello, world","sig": "2275c5f5417abfd644b7bc74f0388d70feb5d08b6f90fa18655dda5c95d013bfbc5258ea77c05b7e40e0ee51d8a2efa931dc7a0ec1db4c0a94519762c6625675"}"#;

        // Subscribe BEFORE ingesting
        let filter = FilterBuilder::new().kinds([1]).build();
        let sub = engine.ndb.subscribe(&[filter]).expect("subscription");

        // Ingest the event
        let result = engine.ingest_event(valid_event);
        assert!(result.is_ok(), "Ingest failed: {:?}", result.err());

        // Wait for the event with timeout
        let note_keys_result = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            engine.ndb.wait_for_notes(sub, 1),
        )
        .await;

        match note_keys_result {
            Ok(Ok(keys)) => {
                println!("SUCCESS: Got {} note keys for signed event", keys.len());
                assert!(!keys.is_empty(), "No notes received");
            }
            Ok(Err(e)) => {
                panic!("Subscription error: {:?}", e);
            }
            Err(_) => {
                panic!("TIMEOUT: Signed event was not processed");
            }
        }
    }

    #[tokio::test]
    async fn test_build_and_ingest_signed_publication() {
        use crate::publication::build_signed_publication_events;
        use crate::publication::compose::ComposeState;
        use nostrdb::FilterBuilder;

        let dir = tempdir().unwrap();
        let engine = Engine::with_config(dir.path(), &[], 1000).unwrap();

        // Use the known test secret from identity tests
        let secret_hex = "e698fdd6e2e780b7d9800266bfc02d56630835856a0146969cc984bb21b068c6";

        // Derive the pubkey
        use secp256k1::{PublicKey, Secp256k1, SecretKey};
        let secret_bytes = hex::decode(secret_hex).unwrap();
        let secp = Secp256k1::new();
        let secret_key = SecretKey::from_slice(&secret_bytes).unwrap();
        let public_key = PublicKey::from_secret_key(&secp, &secret_key);
        let serialized = public_key.serialize();
        let pubkey = hex::encode(&serialized[1..33]);

        println!("Derived pubkey: {}", pubkey);

        // Create a simple publication
        use crate::publication::compose::SectionCompose;
        let mut compose = ComposeState::new();
        compose.title = "Test Publication".to_string();
        compose.sections.push(SectionCompose {
            title: "Section 1".to_string(),
            content: "Hello, world!".to_string(),
            ..Default::default()
        });

        // Build signed events
        let (pub_event, section_events) =
            build_signed_publication_events(&mut compose, &pubkey, secret_hex);

        println!(
            "Publication event: {}",
            serde_json::to_string_pretty(&pub_event).unwrap()
        );
        println!(
            "Section event: {}",
            serde_json::to_string_pretty(&section_events[0]).unwrap()
        );

        // Subscribe BEFORE ingesting
        let filter = FilterBuilder::new().kinds([30040, 30041]).build();
        let sub = engine.ndb.subscribe(&[filter]).expect("subscription");

        // Ingest section event first
        let section_json = serde_json::to_string(&section_events[0]).unwrap();
        let result = engine.ingest_event(&section_json);
        assert!(result.is_ok(), "Section ingest failed: {:?}", result.err());

        // Ingest publication event
        let pub_json = serde_json::to_string(&pub_event).unwrap();
        let result = engine.ingest_event(&pub_json);
        assert!(
            result.is_ok(),
            "Publication ingest failed: {:?}",
            result.err()
        );

        // Wait for the events with timeout
        let note_keys_result = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            engine.ndb.wait_for_notes(sub, 2),
        )
        .await;

        match note_keys_result {
            Ok(Ok(keys)) => {
                println!("SUCCESS: Got {} note keys for signed events", keys.len());
                assert!(
                    keys.len() >= 1,
                    "Expected at least 1 note, got {}",
                    keys.len()
                );
            }
            Ok(Err(e)) => {
                panic!("Subscription error: {:?}", e);
            }
            Err(_) => {
                panic!("TIMEOUT: Signed events were not processed");
            }
        }
    }

    #[tokio::test]
    async fn test_events_persist_across_restart() {
        use crate::publication::build_signed_publication_events;
        use crate::publication::compose::ComposeState;
        use nostrdb::FilterBuilder;

        // Use a non-temp directory so we can reopen it
        let test_dir = std::path::PathBuf::from("target/testdbs/persistence_test");
        let _ = std::fs::remove_dir_all(&test_dir);
        std::fs::create_dir_all(&test_dir).unwrap();

        // Known test secret
        let secret_hex = "e698fdd6e2e780b7d9800266bfc02d56630835856a0146969cc984bb21b068c6";

        // Derive pubkey
        use secp256k1::{PublicKey, Secp256k1, SecretKey};
        let secret_bytes = hex::decode(secret_hex).unwrap();
        let secp = Secp256k1::new();
        let secret_key = SecretKey::from_slice(&secret_bytes).unwrap();
        let public_key = PublicKey::from_secret_key(&secp, &secret_key);
        let serialized = public_key.serialize();
        let pubkey = hex::encode(&serialized[1..33]);

        let event_id: String;

        // PHASE 1: Create engine, ingest event, drop engine
        {
            let engine = Engine::with_config(&test_dir, &[], 1000).unwrap();

            // Create a publication
            use crate::publication::compose::SectionCompose;
            let mut compose = ComposeState::new();
            compose.title = "Persistence Test".to_string();
            compose.sections.push(SectionCompose {
                title: "Section 1".to_string(),
                content: "This should persist!".to_string(),
                ..Default::default()
            });

            let (pub_event, _section_events) =
                build_signed_publication_events(&mut compose, &pubkey, secret_hex);
            event_id = pub_event.get("id").unwrap().as_str().unwrap().to_string();

            println!("Created event with ID: {}", event_id);

            // Subscribe and ingest
            let filter = FilterBuilder::new().kinds([30040]).build();
            let sub = engine.ndb.subscribe(&[filter]).expect("subscription");

            let pub_json = serde_json::to_string(&pub_event).unwrap();
            engine.ingest_event(&pub_json).expect("ingest should work");

            // Wait for processing
            let keys = tokio::time::timeout(
                std::time::Duration::from_secs(2),
                engine.ndb.wait_for_notes(sub, 1),
            )
            .await
            .expect("timeout")
            .expect("wait_for_notes");

            println!("Phase 1: Ingested and got {} note keys", keys.len());
            assert!(!keys.is_empty(), "Event not processed in phase 1");

            // Drop engine (should flush to disk)
            drop(engine);
            println!("Phase 1: Engine dropped");
        }

        // Small delay to ensure filesystem sync
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;

        // PHASE 2: Reopen engine, query for the event
        {
            let engine = Engine::with_config(&test_dir, &[], 1000).unwrap();
            println!("Phase 2: Engine reopened");

            // Query for the event
            let filter = serde_json::json!({
                "kinds": [30040],
                "limit": 10
            });
            let events = query::query_local(&engine.ndb, &[filter]).unwrap();

            println!("Phase 2: Found {} events", events.len());

            // Check if our event is there
            let found = events
                .iter()
                .any(|e| e.get("id").and_then(|v| v.as_str()) == Some(&event_id));

            if !found {
                println!(
                    "Events found: {:?}",
                    events.iter().map(|e| e.get("id")).collect::<Vec<_>>()
                );
            }

            assert!(found, "Event {} not found after restart!", event_id);
            println!("SUCCESS: Event persisted across restart!");
        }

        // Cleanup
        let _ = std::fs::remove_dir_all(&test_dir);
    }

    use super::build_test_event;

    /// Helper: ingest events and wait for processing
    async fn ingest_and_wait(engine: &Engine, events: &[String]) {
        use nostrdb::FilterBuilder;

        let filter = FilterBuilder::new().limit(events.len() as u64 + 10).build();
        let sub = engine.ndb.subscribe(&[filter]).expect("subscription");

        for event_json in events {
            engine.ingest_event(event_json).expect("ingest");
        }

        // Not wait_for_notes: that returns as soon as ANY of them are stored.
        let _ = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            engine.ndb.wait_for_all_notes(sub, events.len() as u32),
        )
        .await;
    }

    #[tokio::test]
    async fn test_search_by_tag() {
        let dir = tempdir().unwrap();
        let engine = Engine::with_config(dir.path(), &[], 1000).unwrap();

        let events = vec![
            build_test_event(
                30041,
                "Python tutorial",
                vec![vec!["t", "python"], vec!["d", "s1"]],
                1700000001,
            ),
            build_test_event(
                30041,
                "Rust guide",
                vec![vec!["t", "rust"], vec!["d", "s2"]],
                1700000002,
            ),
        ];
        ingest_and_wait(&engine, &events).await;

        let query = SearchQuery::parse("t:python").unwrap();
        let response = engine
            .search(&query, FetchPolicy::LocalOnly, None)
            .await
            .unwrap();

        assert!(
            !response.results.is_empty(),
            "Should find python-tagged events"
        );
        assert!(response.results.iter().all(|r| {
            r.tags.iter().any(|t| {
                t.get(0).map(|s| s.as_str()) == Some("t")
                    && t.get(1).map(|s| s.as_str()) == Some("python")
            })
        }));
    }

    #[tokio::test]
    async fn feed_profile_check_never_hides_a_configured_author() {
        use crate::publication::{FeedListOptions, PublicationEngine};
        let event = build_test_event(30023, "body", vec![vec!["d", "a"], vec!["title", "A"]], 1700000001);
        let pubkey = serde_json::from_str::<serde_json::Value>(&event).unwrap()["pubkey"].as_str().unwrap().to_string();
        let opts = FeedListOptions { kinds: vec![30023], require_profile: true };
        for (authors, relay, listed) in [(vec![], None, 0), (vec![pubkey.clone()], None, 1), (vec![], Some("local"), 1)] {
            let dir = tempdir().unwrap();
            let config = RelayConfig { authors: authors.clone(), ..RelayConfig::default() };
            let engine = Engine::with_relay_config(dir.path(), &config).unwrap();
            ingest_and_wait(&engine, &[event.clone()]).await;
            let feed = PublicationEngine::new(&engine)
                .list_feed(FetchPolicy::LocalOnly, 10, None, true, relay, &opts)
                .await
                .unwrap();
            assert_eq!(feed.roots.len(), listed, "authors {authors:?}, timeline {relay:?}");
            assert_eq!(feed.unprofiled, vec![pubkey.clone()], "still named, so its profile is pulled");
        }
    }

    #[tokio::test]
    async fn test_search_by_text_keyword() {
        let dir = tempdir().unwrap();
        let engine = Engine::with_config(dir.path(), &[], 1000).unwrap();

        let events = vec![
            build_test_event(1, "neural network training", vec![], 1700000001),
            build_test_event(1, "hello world", vec![], 1700000002),
        ];
        ingest_and_wait(&engine, &events).await;

        let query = SearchQuery::parse("neural").unwrap();
        let response = engine
            .search(&query, FetchPolicy::LocalOnly, None)
            .await
            .unwrap();

        assert_eq!(response.results.len(), 1);
        assert!(response.results[0].preview.contains("neural"));
    }

    #[tokio::test]
    async fn test_search_by_kind() {
        let dir = tempdir().unwrap();
        let engine = Engine::with_config(dir.path(), &[], 1000).unwrap();

        let events = vec![
            build_test_event(30041, "A section", vec![vec!["d", "sec1"]], 1700000001),
            build_test_event(1, "A note", vec![], 1700000002),
        ];
        ingest_and_wait(&engine, &events).await;

        let query = SearchQuery::parse("k:30041").unwrap();
        let response = engine
            .search(&query, FetchPolicy::LocalOnly, None)
            .await
            .unwrap();

        assert!(response.results.iter().all(|r| r.kind == 30041));
    }

    #[tokio::test]
    async fn test_search_by_id_finds_local_event() {
        // The `id:` / nevent path end-to-end: ingest an event, then look
        // it up by its event id against the local DB only.
        let dir = tempdir().unwrap();
        let engine = Engine::with_config(dir.path(), &[], 1000).unwrap();

        let event = build_test_event(1, "find me by id", vec![], 1700000001);
        let id = serde_json::from_str::<Value>(&event).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();
        ingest_and_wait(&engine, &[event]).await;

        let query = SearchQuery::parse(&format!("id:{}", id)).unwrap();
        let response = engine
            .search(&query, FetchPolicy::LocalOnly, None)
            .await
            .unwrap();

        assert_eq!(response.results.len(), 1, "id: should find the event");
        assert_eq!(response.results[0].event_id, id);
    }

    #[tokio::test]
    async fn test_search_empty_results() {
        let dir = tempdir().unwrap();
        let engine = Engine::with_config(dir.path(), &[], 1000).unwrap();

        let query = SearchQuery::parse("t:nonexistent").unwrap();
        let response = engine
            .search(&query, FetchPolicy::LocalOnly, None)
            .await
            .unwrap();

        assert_eq!(response.count, 0);
        assert!(response.results.is_empty());
    }

    #[tokio::test]
    async fn test_search_respects_limit() {
        let dir = tempdir().unwrap();
        let engine = Engine::with_config(dir.path(), &[], 1000).unwrap();

        let events: Vec<String> = (0..10)
            .map(|i| build_test_event(1, &format!("note {}", i), vec![], 1700000000 + i))
            .collect();
        ingest_and_wait(&engine, &events).await;

        let mut query = SearchQuery::parse("note").unwrap();
        query.limit = Some(3);
        let response = engine
            .search(&query, FetchPolicy::LocalOnly, None)
            .await
            .unwrap();

        assert!(response.results.len() <= 3);
    }

    /// Addressables resolve latest-wins: with two ingested versions of
    /// the same kind:pubkey:d coordinate, `get_addressable` must return
    /// the newer one regardless of local result ordering.
    #[tokio::test]
    async fn test_get_addressable_returns_latest_version() {
        let dir = tempdir().unwrap();
        let engine = Engine::with_config(dir.path(), &[], 1000).unwrap();

        let old = build_test_event(
            30023,
            "first draft",
            vec![vec!["d", "my-article"]],
            1_700_000_000,
        );
        let new = build_test_event(
            30023,
            "revised article",
            vec![vec!["d", "my-article"]],
            1_700_000_100,
        );
        let pubkey = serde_json::from_str::<Value>(&old).unwrap()["pubkey"]
            .as_str()
            .unwrap()
            .to_string();
        ingest_and_wait(&engine, &[old, new]).await;

        let event = engine
            .get_addressable(30023, &pubkey, "my-article", FetchPolicy::LocalOnly)
            .await
            .unwrap()
            .expect("addressable event found");
        assert_eq!(event["content"].as_str(), Some("revised article"));
        assert_eq!(event["created_at"].as_i64(), Some(1_700_000_100));
    }

    /// In Confirm mode (the default), a fetch without `mode_confirm`
    /// consent must downgrade to a local-only read — a missing id
    /// resolves to `Ok(None)` without a relay attempt, even under
    /// `FetchAlways`.
    #[tokio::test]
    async fn test_get_by_id_downgrades_without_confirm_consent() {
        let dir = tempdir().unwrap();
        let engine = Engine::with_config(dir.path(), &[], 1000).unwrap();
        assert!(!engine.is_auto(), "fresh engine should be in Confirm mode");

        let missing = "f".repeat(64);
        let result = engine
            .get_by_id_with_options(&missing, FetchPolicy::FetchAlways, None, false)
            .await
            .unwrap();
        assert!(result.is_none());
        // The downgrade means no fetch was ever recorded in the activity log.
        assert!(engine.network.status().recent.is_empty());
    }

    /// `record_event_relay` must persist the source relay against the event
    /// id so `note.relays(txn)` (surfaced as the `relays` field on
    /// `GET /api/v1/events/:id`) reflects it. Re-attributing the same event
    /// from a second relay appends rather than replacing — the per-event
    /// set is append-only and survives nostrdb's dedup.
    ///
    /// Mocking a real WebSocket relay round-trip would be heavy; the audit
    /// invariant is satisfied by exercising `record_event_relay` directly,
    /// since `relay.rs:fetch_with_filters` funnels every inbound EVENT
    /// through the same `IngestMetadata::relay(url)` write path.
    #[tokio::test]
    async fn test_record_event_relay_persists_provenance() {
        use nostrdb::FilterBuilder;

        let dir = tempdir().unwrap();
        let engine = Engine::with_config(dir.path(), &[], 1000).unwrap();

        // A signed kind-1 event (built the same way as the other tests).
        let event_json =
            build_test_event(1, "relay provenance probe", vec![], 1_700_000_001);
        let event_value: serde_json::Value = serde_json::from_str(&event_json).unwrap();
        let event_id = event_value["id"].as_str().unwrap().to_string();

        // Subscribe before writing so we can await processing.
        let filter = FilterBuilder::new().kinds([1]).build();
        let sub = engine.ndb.subscribe(&[filter]).expect("subscription");

        // Record from relay A.
        engine
            .record_event_relay(&event_json, "wss://relay.example/")
            .expect("record relay A");
        let _ = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            engine.ndb.wait_for_notes(sub, 1),
        )
        .await
        .expect("ndb timeout")
        .expect("wait_for_notes");

        let value = crate::query::query_by_id(&engine.ndb, &event_id)
            .expect("query")
            .expect("event present");
        let relays: Vec<String> = value["relays"]
            .as_array()
            .expect("relays array")
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect();
        // record_event_relay normalizes the URL (strips the trailing slash)
        // before tagging the note, so provenance reflects the canonical form.
        assert!(
            relays.iter().any(|r| r == "wss://relay.example"),
            "expected relay A in provenance, got {:?}",
            relays
        );

        // Re-attribute via a second relay. The same event id must now carry
        // both — nostrdb's per-event relay set is append-only.
        engine
            .record_event_relay(&event_json, "wss://relay.other/")
            .expect("record relay B");
        // Give nostrdb a moment to process the second ingest.
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;

        let value = crate::query::query_by_id(&engine.ndb, &event_id)
            .expect("re-query")
            .expect("event still present");
        let relays: Vec<String> = value["relays"]
            .as_array()
            .expect("relays array")
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect();
        assert!(
            relays.iter().any(|r| r == "wss://relay.example")
                && relays.iter().any(|r| r == "wss://relay.other"),
            "expected both relays after second attribution, got {:?}",
            relays
        );
    }

    /// `engine.add_relay` / `remove_relay` mutate the live in-memory
    /// `RelayConfig` (not just `relays.json`) so API-driven edits take
    /// effect for the running process without a restart. Locks in the
    /// fix that previously made the relays buffer's toggles look like
    /// they worked while the engine kept fetching from the old set.
    #[tokio::test]
    async fn test_add_and_remove_relay_mutates_in_memory_and_disk() {
        let temp_dir = tempdir().expect("temp dir");
        // Boot with no initial_relays so we can observe each add cleanly.
        let cfg = RelayConfig {
            initial_relays: Vec::new(),
            ..RelayConfig::default()
        };
        let engine = Engine::with_relay_config(temp_dir.path(), &cfg).expect("engine");

        assert!(engine.publish_relays().is_empty(), "publish should start empty");
        assert!(engine.relays().is_empty(), "fetch should start empty");

        // Add through &self (this is the API-handler path).
        assert!(engine.add_relay("publish", "wss://target.relay"));
        assert!(engine.add_relay("fetch", "wss://reader.relay"));

        // In-memory view reflects the add immediately — no restart.
        assert_eq!(engine.publish_relays(), vec!["wss://target.relay".to_string()]);
        assert_eq!(engine.relays(), vec!["wss://reader.relay".to_string()]);

        // Disk file also reflects the add — open a fresh store and read.
        let store = crate::relay_store::RelayStore::new(temp_dir.path()).expect("store");
        let sets = store.load().expect("load");
        assert_eq!(sets.publish, vec!["wss://target.relay".to_string()]);
        assert_eq!(sets.fetch, vec!["wss://reader.relay".to_string()]);

        // Duplicate add is a no-op (returns false).
        assert!(!engine.add_relay("publish", "wss://target.relay"));

        // Remove through &self mirrors add.
        assert!(engine.remove_relay("publish", "wss://target.relay"));
        assert!(engine.publish_relays().is_empty());
        let sets = store.load().expect("reload");
        assert!(sets.publish.is_empty());

        // Remove of a missing relay is a no-op.
        assert!(!engine.remove_relay("publish", "wss://never-added"));
    }

    /// `reset_relays_to_defaults` restores the first-boot seed (general/
    /// fetch/publish from `initial_relays`, broadcast empty, discovery
    /// back to built-ins) while PRESERVING user-curated named sets, in
    /// memory and on disk.
    #[tokio::test]
    async fn test_reset_relays_to_defaults_reseeds_and_keeps_named_sets() {
        let temp_dir = tempdir().expect("temp dir");
        let cfg = RelayConfig {
            initial_relays: vec!["wss://seed.relay".to_string()],
            ..RelayConfig::default()
        };
        let engine = Engine::with_relay_config(temp_dir.path(), &cfg).expect("engine");

        // Drift away from the defaults: extra relays, a broadcast target,
        // a curated named set.
        assert!(engine.add_relay("publish", "wss://extra.relay"));
        assert!(engine.add_relay("broadcast", "wss://cast.relay"));
        assert!(engine.remove_relay("fetch", "wss://seed.relay"));
        assert!(engine.create_named_set("research", "Research"));
        assert!(engine.add_to_named_set("research", "wss://curated.relay"));

        engine.reset_relays_to_defaults();

        // Working sets are back to the seed…
        assert_eq!(engine.relays(), vec!["wss://seed.relay".to_string()]);
        assert_eq!(engine.publish_relays(), vec!["wss://seed.relay".to_string()]);

        // …on disk too, with broadcast cleared, discovery re-defaulted,
        // and the named set intact.
        let store = crate::relay_store::RelayStore::new(temp_dir.path()).expect("store");
        let sets = store.load().expect("load");
        assert_eq!(sets.general, vec!["wss://seed.relay".to_string()]);
        assert!(sets.broadcast.is_empty());
        assert!(
            sets.search.contains(&"wss://purplepag.es".to_string()),
            "built-in profile relays restored as search relays"
        );
        assert_eq!(sets.named.len(), 1);
        assert_eq!(sets.named[0].d_tag, "research");
        assert_eq!(sets.named[0].urls, vec!["wss://curated.relay".to_string()]);
    }

    /// The batched existence check agrees with the per-author one it
    /// replaced: authors with a cached kind-0 drop out, everyone else is
    /// reported missing, input order and dedup preserved, malformed
    /// pubkeys dropped (they can't be fetched either).
    #[tokio::test]
    async fn test_profiles_missing_matches_per_author_check() {
        let dir = tempdir().unwrap();
        let engine = Engine::with_config(dir.path(), &[], 1000).unwrap();

        let profile = build_test_event(0, r#"{"name":"ada"}"#, vec![], 1_700_000_000);
        let known = serde_json::from_str::<Value>(&profile).unwrap()["pubkey"]
            .as_str()
            .unwrap()
            .to_string();
        ingest_and_wait(&engine, &[profile]).await;

        let unknown = "b".repeat(64);
        let asked = vec![
            known.clone(),
            unknown.clone(),
            unknown.clone(), // duplicate
            "not-a-pubkey".to_string(),
        ];

        let missing = crate::query::profiles_missing(engine.ndb(), &asked);
        assert_eq!(missing, vec![unknown.clone()]);
        // …and it agrees with the point query on each author.
        assert!(engine.has_cached_profile(&known));
        assert!(!engine.has_cached_profile(&unknown));
    }

    /// Drop the seeded search relays so a test starts from read relays
    /// only.
    fn clear_search_relays(engine: &Engine) {
        for url in engine.search_relays() {
            engine.remove_relay("search", &url);
        }
    }

    /// With no search relays, planning is the identity: every filter to
    /// every read relay.
    #[tokio::test]
    async fn test_plan_resolve_fetch_is_the_read_set_without_search_relays() {
        let temp_dir = tempdir().expect("temp dir");
        let cfg = RelayConfig {
            initial_relays: vec!["wss://a.relay".to_string(), "wss://b.relay".to_string()],
            ..RelayConfig::default()
        };
        let engine = Engine::with_relay_config(temp_dir.path(), &cfg).expect("engine");
        clear_search_relays(&engine);

        let filters = vec![
            json!({ "kinds": [30818], "#d": ["ada-lovelace"] }),
            json!({ "kinds": [30041], "authors": ["abc"] }),
        ];
        let read = engine.relays();
        let plan = engine.plan_resolve_fetch(&filters, &read);

        assert_eq!(plan.len(), 2, "one entry per read relay");
        for (_, fs) in &plan {
            assert_eq!(fs.len(), 2, "every relay still receives every filter");
        }
        assert_eq!(engine.relays_for_kinds(Some(&[30818])), read);
    }

    /// Search kinds are a union with the read set: a search relay joins
    /// for the kinds it lists and sees only those filters, while the
    /// read relays keep receiving everything.
    #[tokio::test]
    async fn test_search_kinds_join_the_read_set() {
        let temp_dir = tempdir().expect("temp dir");
        let cfg = RelayConfig {
            initial_relays: vec!["wss://a.relay".to_string(), "wss://b.relay".to_string()],
            ..RelayConfig::default()
        };
        let engine = Engine::with_relay_config(temp_dir.path(), &cfg).expect("engine");
        clear_search_relays(&engine);

        // Kinds alone route nothing — the search flag is what counts.
        assert!(engine.set_relay_search_kinds("wss://docs.example", &[30818]));
        assert_eq!(engine.relays_for_kinds(Some(&[30818])), engine.relays());
        assert!(engine.add_relay("search", "wss://docs.example"));
        // An unrestricted search relay serves any kind, and kindless filters.
        assert!(engine.add_relay("search", "wss://any.example"));

        assert_eq!(
            engine.relays_for_kinds(Some(&[30818])),
            vec![
                "wss://a.relay".to_string(),
                "wss://b.relay".to_string(),
                "wss://docs.example".to_string(),
                "wss://any.example".to_string(),
            ]
        );
        assert_eq!(
            engine.relays_for_kinds(None),
            vec![
                "wss://a.relay".to_string(),
                "wss://b.relay".to_string(),
                "wss://any.example".to_string(),
            ]
        );

        let wiki = json!({ "kinds": [30818], "#d": ["ada-lovelace"] });
        let section = json!({ "kinds": [30041], "authors": ["abc"] });
        let by_id = json!({ "ids": ["deadbeef"] });
        let read = engine.relays();
        let filters = [wiki.clone(), section.clone(), by_id.clone()];
        let plan = engine.plan_resolve_fetch(&filters, &read);

        let for_relay = |url: &str| -> Vec<Value> {
            plan.iter()
                .find(|(r, _)| r == url)
                .map(|(_, fs)| fs.clone())
                .unwrap_or_default()
        };
        assert_eq!(for_relay("wss://docs.example"), vec![wiki.clone()]);
        let all = vec![wiki, section, by_id];
        assert_eq!(for_relay("wss://a.relay"), all);
        assert_eq!(for_relay("wss://b.relay"), all);
        assert_eq!(for_relay("wss://any.example"), all);
        // The whole-operation set is the same union.
        assert_eq!(engine.relays_for_filters(&filters).len(), 4);

        // The composition shows the search relays as their own member.
        let comp = engine.compose_for_filters(&filters[..1]);
        assert_eq!(comp.phases.len(), 1);
        assert_eq!(comp.phases[0].members[0].0, crate::network::Phase::Read);
        assert_eq!(
            comp.phases[0].members[1],
            (
                crate::network::Phase::Search,
                vec!["wss://docs.example".to_string(), "wss://any.example".to_string()]
            )
        );

        // Parking the search relay takes it out of every fetch.
        assert!(engine.set_relay_active("wss://docs.example", false));
        assert!(!engine
            .relays_for_kinds(Some(&[30818]))
            .contains(&"wss://docs.example".to_string()));
    }

    /// Anything entering the store is announced on the fetch-events
    /// stream, so views re-read locally instead of waiting on a request.
    #[tokio::test]
    async fn test_ingest_announces_kinds_and_profile_authors() {
        use crate::network::FetchEvent;
        let dir = tempdir().unwrap();
        let engine = Engine::with_config(dir.path(), &[], 1000).unwrap();
        let mut rx = engine.subscribe_fetch_events();

        let events = vec![
            json!({ "kind": 30040, "pubkey": "aa" }),
            json!({ "kind": 0, "pubkey": "bb" }),
            json!({ "kind": 0, "pubkey": "bb" }),
            json!({ "kind": 30040, "pubkey": "cc" }),
        ];
        engine.note_ingest_batch(&events);
        match rx.try_recv().expect("an ingest announcement") {
            FetchEvent::Ingested {
                kinds,
                count,
                profiles,
            } => {
                assert_eq!(kinds, vec![0, 30040]);
                assert_eq!(count, 4);
                assert_eq!(profiles, vec!["bb".to_string()]);
            }
            other => panic!("unexpected event: {other:?}"),
        }
        // An empty batch announces nothing.
        engine.note_ingest_batch(&[]);
        assert!(rx.try_recv().is_err());
    }
}
