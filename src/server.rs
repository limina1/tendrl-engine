//! Embeddable engine boot: the full HTTP server (engine + routers +
//! background sync) behind a single library entry point.
//!
//! The `tendrl-engine` binary is a thin CLI wrapper over [`start`]; an
//! embedding host (the Tauri Android shell) calls it directly with
//! `config.server.port = 0` to bind an ephemeral loopback port and reads
//! the real port back from [`RunningServer::addr`].

use axum::{
    routing::{get, post, put},
    Router,
};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tower_http::cors::{Any, CorsLayer};
use tracing::info;

use crate::{
    api, chat::ChatState, config::Config, engine::Engine, identity::IdentitySession, llm, spell,
    static_assets, tools,
};

/// Everything [`start`] needs. The config must already be fully resolved —
/// CLI/host overrides applied — because load and save must agree on one file.
pub struct ServeOptions {
    pub config: Config,
    /// The path `config` was loaded from; settings persist back to it.
    pub config_path: PathBuf,
    /// Per-boot secret gating `/api/` requests. On Android the loopback
    /// interface is shared by every app on the device, so "it's local" is not
    /// a trust boundary — the Tauri host generates a token each boot and
    /// injects it into the WebView's initial URL; anything on the port without
    /// it gets 401. `None` (the desktop default) adds no middleware at all.
    pub loopback_token: Option<String>,
}

/// A started server. `start` returns only after the listener is bound, so
/// `addr` is immediately connectable (requests queue in the accept backlog
/// even before the serve task is first polled).
pub struct RunningServer {
    /// The actual bound address — with `port = 0` this carries the
    /// kernel-assigned ephemeral port.
    pub addr: SocketAddr,
    /// The serve task; await it to run until shutdown.
    pub handle: tokio::task::JoinHandle<std::io::Result<()>>,
    /// Pause switch for the 60s background loop (section fetch + embed
    /// sync). Mobile hosts flip it on Suspended/Resumed so a backgrounded
    /// app doesn't keep waking the CPU; ticks resume where they left off.
    /// Inert when embeddings are disabled (the loop doesn't exist) and on
    /// desktop (nothing flips it).
    pub background_paused: Arc<std::sync::atomic::AtomicBool>,
    /// Counts `/api/` requests that carried the loopback token — proof that
    /// the SPA's own code is running, which no WebView URL getter gives (a
    /// WebView reports a *pending* load as its URL). An embedding host uses
    /// it to tell a finished hand-off from one that was replaced. Stays 0
    /// when no `loopback_token` is configured.
    pub api_requests: Arc<std::sync::atomic::AtomicU64>,
}

/// Restore a persisted assistant identity from the OS keyring into `session`.
/// Best-effort: a missing/unavailable keyring or a malformed blob just leaves
/// the assistant unset. An ncryptsec restores to a *locked* signer (pubkey
/// hinted so `by:assistant` scopes before unlock); a pubkey-only blob (from a
/// session-only nsec) restores scoping but not signing — re-paste the nsec to
/// sign again.
fn restore_assistant_identity(
    session: &api::IdentityAppState,
    keyring_available: bool,
) -> Option<String> {
    if !keyring_available {
        return None;
    }
    let Ok(blob) = crate::identity::IdentityKeyring::new().get_last_assistant() else {
        return None;
    };
    #[derive(serde::Deserialize)]
    struct Persist {
        pubkey: Option<String>,
        ncryptsec: Option<String>,
    }
    let Ok(p) = serde_json::from_str::<Persist>(&blob) else {
        return None;
    };
    let mut s = session.lock().unwrap();
    if let Some(nc) = p.ncryptsec.as_deref() {
        if s.login_ncryptsec(nc).is_ok() {
            if let Some(pk) = p.pubkey {
                s.set_pubkey_hint(pk);
            }
            info!("Restored assistant identity (locked) from keyring");
            return Some(blob);
        }
    }
    if let Some(pk) = p.pubkey {
        s.set_pubkey_hint(pk);
        info!("Restored assistant pubkey (scope-only) from keyring");
    }
    Some(blob)
}

/// Bind the listener FIRST, then build the engine and every router and
/// spawn the serve loop. Bind-first is load-bearing: a taken port fails
/// before the LMDB environment is opened or any task is spawned, so a
/// caller's port-fallback retry never double-opens the database.
/// Does `req` carry the loopback token? Non-`/api/` paths (the embedded SPA,
/// `/health`) always pass — the app shell itself is not secret, and the boot
/// URL is what *delivers* the token. Accepted carriers, in order: the
/// `X-Tendrl-Token` header, a `tendrl_token` cookie (set once by the SPA from
/// the boot query param — rides on every same-origin fetch *and* EventSource
/// with no per-call-site code), and an `auth_token` query param as the
/// belt-and-braces fallback for contexts where cookies fail.
fn request_has_token(req: &axum::extract::Request, token: &str) -> bool {
    if !req.uri().path().starts_with("/api/") {
        return true;
    }
    if let Some(h) = req.headers().get("x-tendrl-token") {
        if h.to_str().map(|v| v == token).unwrap_or(false) {
            return true;
        }
    }
    if let Some(c) = req.headers().get(axum::http::header::COOKIE) {
        if let Ok(s) = c.to_str() {
            let found = s.split(';').any(|kv| {
                kv.trim()
                    .strip_prefix("tendrl_token=")
                    .map(|v| v == token)
                    .unwrap_or(false)
            });
            if found {
                return true;
            }
        }
    }
    if let Some(q) = req.uri().query() {
        let found = q.split('&').any(|kv| {
            kv.strip_prefix("auth_token=")
                .map(|v| v == token)
                .unwrap_or(false)
        });
        if found {
            return true;
        }
    }
    false
}

/// Wrap `app` in the loopback-token guard.
/// Map an API path to the human fetch reason its handler's relay traffic
/// should carry in the activity log. Prefix matching, most specific first;
/// `None` for paths whose handlers don't reach relays (or aren't worth
/// attributing yet). A handler can still override by nesting its own
/// `with_fetch_reason` — the innermost scope wins.
fn fetch_reason_for_path(path: &str) -> Option<&'static str> {
    const REASONS: &[(&str, &str)] = &[
        ("/api/v1/nostrdown/resolve", "Resolving references"),
        ("/api/v1/search", "Search"),
        ("/api/v1/events/", "Fetching event"),
        ("/api/v1/addressable/", "Fetching document"),
        ("/api/v1/publications", "Loading publication"),
        ("/api/v1/discussions/", "Loading discussions"),
        ("/api/v1/git/", "Loading repository"),
        ("/api/v1/profile/", "Profile lookup"),
        ("/api/v1/profiles/fetch", "Profile lookup"),
        ("/api/v1/highlights/", "Resolving highlights"),
        ("/api/v1/spell/execute", "Running spell"),
    ];
    REASONS
        .iter()
        .find(|(prefix, _)| path.starts_with(prefix))
        .map(|(_, reason)| *reason)
}

fn apply_loopback_guard(
    app: Router,
    token: String,
    api_requests: Arc<std::sync::atomic::AtomicU64>,
) -> Router {
    use axum::response::IntoResponse;
    let token = Arc::new(token);
    app.layer(axum::middleware::from_fn(
        move |req: axum::extract::Request, next: axum::middleware::Next| {
            let token = token.clone();
            let api_requests = api_requests.clone();
            async move {
                if request_has_token(&req, &token) {
                    if req.uri().path().starts_with("/api/") {
                        api_requests.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                    next.run(req).await
                } else {
                    (
                        axum::http::StatusCode::UNAUTHORIZED,
                        axum::Json(serde_json::json!({
                            "error": { "message": "missing or invalid loopback token" }
                        })),
                    )
                        .into_response()
                }
            }
        },
    ))
}

pub async fn start(opts: ServeOptions) -> anyhow::Result<RunningServer> {
    let ServeOptions {
        config,
        config_path,
        loopback_token,
    } = opts;

    info!("Starting nostr-engine v{}", env!("CARGO_PKG_VERSION"));
    info!("Data directory: {}", config.database.data_dir);
    // Keyring entries are scoped to this data dir (see identity.rs).
    crate::identity::set_keyring_namespace(&config.database.data_dir);

    // Bind FIRST — before the engine (and its LMDB environment) exists
    // and before any background task is spawned. A taken port must fail
    // here, with nothing to leak: the pre-bind ordering used to open
    // nostrdb, spawn the background-sync loop (whose Arc<Engine> kept
    // the LMDB env alive past the Err), and only then bind — so the
    // mobile host's port-0 fallback re-ran start() and opened the SAME
    // LMDB environment a second time in one process, which LMDB
    // documents as undefined behavior (lock-table corruption / hangs —
    // the Android quick-relaunch lockup). Bind-first makes the fallback
    // safe: a failed attempt constructs nothing.
    let bind_addr = config.bind_addr();
    let listener = tokio::net::TcpListener::bind(&bind_addr).await?;
    let addr = listener.local_addr()?;
    info!("Bound http://{}", addr);

    // Pass the TOML-derived RelayConfig straight through. The working
    // URL sets are layered in by Engine::with_relay_config from
    // <data_dir>/relays.json (seeded from initial_relays on first boot).
    let relay_config = config.relay.clone();

    // Create the engine
    let data_path = PathBuf::from(&config.database.data_dir);
    let mut engine = Engine::with_database_config(&data_path, &relay_config, &config.database)?;
    // Same path we loaded from — settings persist to and reload from one file.
    engine.set_config_path(config_path.clone());
    engine.set_documents_path(PathBuf::from(&config.documents.path));

    // --- Identity sessions (runtime, never config) -------------------------
    // Identity is no longer seeded from config. The user identity boots at the
    // saved signer source (config keeps only the non-secret `[identity] source`
    // preference, so the engine knows which signer to reattach to); the key is
    // provided at runtime via NIP-07 or a pasted ncryptsec. The assistant
    // identity is restored from the OS keyring if present. Both sessions are
    // wired into the engine so `by:me` / `by:assistant` resolve from the live
    // session rather than a config seed.
    let boot_source = config
        .identity
        .source
        .as_deref()
        .and_then(crate::identity::IdentitySource::from_config_str)
        .unwrap_or(crate::identity::IdentitySource::Engine);
    info!("Saved identity source: {}", boot_source.kind_str());
    let user_session: api::IdentityAppState =
        Arc::new(Mutex::new(IdentitySession::with_source(boot_source)));
    // Honor the saved auto-lock timeout (0 = never) from the first unlock on.
    user_session
        .lock()
        .unwrap()
        .set_timeout_minutes(config.identity.lock_timeout_minutes);

    // The keyring probe + read are synchronous OS round trips (DBus/Secret
    // Service on desktop; a stub returning false on Android) — keep them off
    // the async runtime. No scrypt happens on this path: `login_ncryptsec`
    // stores the blob *locked*; decryption lives in the unlock handlers,
    // which already spawn_blocking it.
    let keyring_available =
        tokio::task::spawn_blocking(|| crate::identity::IdentityKeyring::new().is_available())
            .await
            .unwrap_or(false);
    if !keyring_available {
        tracing::warn!(
            "OS keyring unavailable — assistant identity will not persist across restarts"
        );
    }
    let assistant_session: api::IdentityAppState = Arc::new(Mutex::new(IdentitySession::new()));
    let assistant_blob = {
        let session = assistant_session.clone();
        tokio::task::spawn_blocking(move || {
            restore_assistant_identity(&session, keyring_available)
        })
        .await
        .ok()
        .flatten()
    };

    engine.set_user_session(user_session.clone());
    engine.set_assistant_session(assistant_session.clone());
    // The assistant signs through its own controller — its session's engine
    // key, or a bunker paired to the assistant slot. Never the user's.
    let assistant_signing = crate::signing::SigningController::new(assistant_session.clone());
    engine.set_assistant_signing(assistant_signing.clone());
    if let Some(blob) = assistant_blob.as_deref() {
        api::restore_assistant_bunker(
            &api::AssistantIdentity {
                session: assistant_session.clone(),
                keyring_available,
                signing: assistant_signing.clone(),
            },
            blob,
        );
    }

    // SigningController owns the external-signer registry and routes
    // signing through the active source. Constructed once, before the
    // engine is frozen behind its Arc, because the relay client needs its
    // narrow NIP-42 capability: relay AUTH signs as the *user*, whichever
    // source (engine key / NIP-07 / NIP-55) is active — never as the
    // assistant. Shared below across the sign / signer-register /
    // signer-channel / sign-response handlers.
    let signing_controller = crate::signing::SigningController::new(user_session.clone());
    engine.set_auth_signer(crate::signing::AuthSigner::new(std::sync::Arc::new(
        signing_controller.clone(),
    )));

    // A saved bunker pairing reconnects on boot: the keyring holds the URI and
    // the transport secret; the user's pubkey comes back from the signer.
    if matches!(
        signing_controller.current_source(),
        crate::identity::IdentitySource::Nip46 { .. }
    ) {
        let controller = signing_controller.clone();
        tokio::spawn(async move {
            let saved = tokio::task::spawn_blocking(|| {
                crate::identity::IdentityKeyring::new().get_last_identity().ok()
            })
            .await
            .ok()
            .flatten();
            match saved {
                Some((kind, data)) if kind == "nip46" => {
                    match api::reconnect_saved_bunker(&controller, &data).await {
                        Ok(pk) => info!("Bunker: reconnected, signing as {}…", &pk[..12.min(pk.len())]),
                        Err(e) => tracing::warn!("Bunker: reconnect failed: {e}"),
                    }
                }
                _ => tracing::warn!(
                    "Bunker: [identity] source = nip46 but the keyring has no saved pairing"
                ),
            }
        });
    }

    // Resolve Claude Code sessions directory from cwd
    let cwd = std::env::current_dir().unwrap_or_default();
    let claude_dir = crate::claude_sessions::resolve_claude_dir(&cwd);
    if claude_dir.exists() {
        info!("Claude Code sessions: {}", claude_dir.display());
        engine.set_claude_sessions_dir(Some(claude_dir));
    }

    // Initialize embedding index if enabled
    if config.embedding.enabled {
        if let Err(e) = engine.init_embedding(&config.embedding) {
            tracing::warn!("Failed to initialize embedding index: {}", e);
        }
    }

    // Set initial network mode from config. `mode_chosen` is false on a fresh
    // install, which raises the one-time "choose your default mode" modal in
    // the UI before any relay fetch.
    if let Ok(mode) = config.network.mode.parse::<crate::NetworkMode>() {
        engine.set_initial_network_mode(mode, config.network.mode_chosen);
        info!(
            "Network mode: {} (chosen: {})",
            mode, config.network.mode_chosen
        );
    }

    let state = Arc::new(engine);

    // Configure CORS
    let cors = CorsLayer::new()
        .allow_origin(Any)
        .allow_methods(Any)
        .allow_headers(Any);

    // Chat state + LLM provider
    let ai_policy = match config.ai.enabled_tools.as_deref() {
        Some(names) => tools::ToolPolicy::from_saved(names, config.ai.known_tools.as_deref()),
        None => tools::ToolPolicy::default(),
    };
    let prompt_path = api::resolve_prompt_path(
        Some(&config_path),
        state.data_dir(),
        config.ai.system_prompt_path.as_deref(),
    );
    api::ensure_prompt_file(&prompt_path);
    info!("AI system prompt: {}", prompt_path.display());
    // Seed the chat's system prompt from prompt.md so the UI's System view
    // shows it on load and the agent uses it through the normal message path.
    let mut initial_chat = ChatState::new();
    initial_chat.system_prompt = api::read_system_prompt(&prompt_path);
    // The engine-owned context set survives a restart:
    // <data_dir>/context/active.json (src/context.rs).
    match crate::context::ContextStore::new(state.data_dir()).and_then(|s| s.load_active()) {
        Ok(Some(set)) => {
            info!("Context set: restored {} entries", set.len());
            initial_chat.context = set;
        }
        Ok(None) => {}
        Err(e) => tracing::warn!("Context set: could not restore the active set: {e}"),
    }
    // Paid model services (ppq.ai / routstr) — accounts persist in
    // <data_dir>/providers.json; a corrupt file is reported, not fatal.
    let providers = match crate::providers::ProviderRegistry::new(state.data_dir()) {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!("providers.json: {e}; starting with no paid services");
            crate::providers::ProviderRegistry::new(&std::env::temp_dir().join(format!(
                "tendrl-providers-fallback-{}",
                std::process::id()
            )))
            .expect("fallback provider registry")
        }
    };
    if let Some(kind) = providers.snapshot().active {
        info!("Agent service: {} active", kind.label());
    }
    let fallback: Option<Arc<dyn llm::LLMProvider>> = if config.ai.echo {
        info!("Agent: [ai] echo = true — turns without an active service echo (testing)");
        Some(Arc::new(llm::NoopProvider::echo()))
    } else {
        None
    };
    let chat_state = api::ChatAppState {
        chat: Arc::new(Mutex::new(initial_chat)),
        fallback,
        engine: state.clone(),
        max_tool_turns: config.ai.max_tool_turns,
        policy: Arc::new(std::sync::RwLock::new(ai_policy)),
        system_prompt_path: prompt_path,
        providers: Arc::new(providers),
    };

    // The engine speaks MCP: same catalog, same live policy, token-gated.
    let mcp_routes = if config.mcp.enabled {
        match crate::mcp::load_or_mint_token(state.data_dir(), config.mcp.token.as_deref()) {
            Ok((token, token_path)) => {
                let auth = Arc::new(crate::mcp::McpAuth {
                    token,
                    loopback: loopback_token.clone(),
                    token_path: token_path.clone(),
                    url: format!("http://127.0.0.1:{}/mcp", config.server.port),
                });
                info!(
                    "MCP: {} (token {})",
                    auth.url,
                    token_path
                        .as_ref()
                        .map(|p| format!("in {}", p.display()))
                        .unwrap_or_else(|| "from config".into())
                );
                Some(crate::mcp::routes(chat_state.clone(), auth))
            }
            Err(e) => {
                tracing::warn!("MCP: not served — could not read or mint the token: {e}");
                None
            }
        }
    } else {
        None
    };

    let chat_routes = Router::new()
        .route("/api/v1/chat", get(api::chat_get).delete(api::chat_reset))
        .route("/api/v1/chat/message", post(api::chat_send))
        .route("/api/v1/chat/agent", post(api::chat_agent_handler))
        .route(
            "/api/v1/chat/sessions",
            get(api::session_list).post(api::session_save),
        )
        .route(
            "/api/v1/chat/sessions/:id",
            get(api::session_load).delete(api::session_delete),
        )
        .route(
            "/api/v1/ai/settings",
            get(api::ai_settings_get).post(api::ai_settings_post),
        )
        .route(
            "/api/v1/ai/prompt",
            get(api::ai_prompt_get).put(api::ai_prompt_put),
        )
        .route(
            "/api/v1/chat/edit",
            post(api::chat_enter_edit).put(api::chat_exit_edit),
        )
        .route("/api/v1/chat/system", post(api::chat_set_system))
        .route(
            "/api/v1/context",
            get(api::context_get).delete(api::context_clear),
        )
        .route("/api/v1/context/entries", post(api::context_entry_add))
        .route(
            "/api/v1/context/entries/:id",
            axum::routing::patch(api::context_entry_patch).delete(api::context_entry_delete),
        )
        .route(
            "/api/v1/context/sets",
            get(api::context_sets_list).post(api::context_sets_save),
        )
        .route(
            "/api/v1/context/sets/:id",
            axum::routing::delete(api::context_sets_delete),
        )
        .route("/api/v1/context/sets/:id/load", post(api::context_sets_load))
        .route("/api/v1/chat/load", put(api::chat_load_fragments))
        // Paid model services: accounts, balances, funding, model choice.
        .route("/api/v1/providers", get(crate::providers::handlers::state))
        // Narration: TTS → Blossom → kind-32176 (NKBIP-07) trees bound to a
        // publication; discovery + mirroring for readers.
        .route("/api/v1/narration/models", get(crate::narration::handlers::models))
        .route("/api/v1/narration/voices", get(crate::narration::handlers::voices))
        .route(
            "/api/v1/narration/servers",
            get(crate::narration::handlers::servers_get).post(crate::narration::handlers::servers_set),
        )
        .route("/api/v1/narration/estimate", post(crate::narration::handlers::estimate))
        .route("/api/v1/narration/review", post(crate::narration::handlers::review))
        .route("/api/v1/narration/generate", post(crate::narration::handlers::generate))
        .route("/api/v1/narration/sample", post(crate::narration::handlers::sample))
        .route(
            "/api/v1/narration/for/:pubkey/:d_tag",
            get(crate::narration::handlers::discover),
        )
        .route("/api/v1/narration/mirror", post(crate::narration::handlers::mirror))
        .route(
            "/api/v1/narration/node/:kind/:pubkey/:d_tag",
            get(crate::narration::handlers::discover_node),
        )
        .route(
            "/api/v1/narration/event/:pubkey/:d_tag",
            get(crate::narration::handlers::open),
        )
        // Events attached to a document (comments, highlights, narrations,
        // the containing index) — the event menu's attached row.
        .route("/api/v1/attached", get(crate::attached::handlers::get))
        // Broadcast: the connected set around a document / event, and
        // re-sending a picked subset of those (already-signed) events to
        // picked relays — in any mode, local included (the pick is the approval).
        .route("/api/v1/broadcast/plan", get(crate::broadcast::handlers::plan))
        .route("/api/v1/broadcast/send", post(crate::broadcast::handlers::send))
        // …and the same pick as NIP-09 deletion requests (own events only).
        .route("/api/v1/broadcast/delete", post(crate::broadcast::handlers::delete))
        // Reading / listening history: local "where was I" per publication.
        .route(
            "/api/v1/history",
            get(crate::history::handlers::list).post(crate::history::handlers::update),
        )
        .route("/api/v1/history/remove", post(crate::history::handlers::remove))
        .route("/api/v1/providers/select", post(crate::providers::handlers::select))
        .route("/api/v1/providers/ceiling", post(crate::providers::handlers::ceiling))
        .route("/api/v1/providers/self-test", post(crate::providers::handlers::self_test))
        .route("/api/v1/providers/ppq/setup", post(crate::providers::handlers::ppq_setup))
        .route("/api/v1/providers/ppq/adopt", post(crate::providers::handlers::ppq_adopt))
        .route("/api/v1/providers/ppq/fund", post(crate::providers::handlers::ppq_fund))
        .route(
            "/api/v1/providers/ppq/fund/:id",
            get(crate::providers::handlers::ppq_fund_status),
        )
        .route(
            "/api/v1/providers/routstr/discover",
            post(crate::providers::handlers::routstr_discover),
        )
        .route(
            "/api/v1/providers/routstr/probe",
            post(crate::providers::handlers::routstr_probe),
        )
        .route(
            "/api/v1/providers/routstr/inspect",
            post(crate::providers::handlers::routstr_inspect),
        )
        .route(
            "/api/v1/providers/routstr/create",
            post(crate::providers::handlers::routstr_create),
        )
        .route(
            "/api/v1/providers/routstr/adopt",
            post(crate::providers::handlers::routstr_adopt),
        )
        .route(
            "/api/v1/providers/routstr/topup",
            post(crate::providers::handlers::routstr_topup),
        )
        .route(
            "/api/v1/providers/routstr/refund",
            post(crate::providers::handlers::routstr_refund),
        )
        .route(
            "/api/v1/providers/:provider/models",
            get(crate::providers::handlers::models),
        )
        .route(
            "/api/v1/providers/:provider/ledger",
            get(crate::providers::handlers::ledger),
        )
        .route(
            "/api/v1/providers/:provider/refresh",
            post(crate::providers::handlers::refresh),
        )
        .route(
            "/api/v1/providers/:provider/reveal",
            post(crate::providers::handlers::reveal),
        )
        .route(
            "/api/v1/providers/:provider",
            axum::routing::delete(crate::providers::handlers::forget),
        )
        .with_state(chat_state);

    // The assistant slot accepts the same direct external signers as the user
    // (NIP-55 Amber on the phone, NIP-07): identical handlers, its own
    // controller + session. Amber can hold both keys — account A signs as the
    // user, account B as the assistant — each through its own chokepoint.
    let assistant_signer_routes = Router::new()
        .route(
            "/api/v1/assistant-identity/signer-register",
            post(api::signer_register_handler),
        )
        .route(
            "/api/v1/assistant-identity/signer-channel",
            get(api::signer_channel_handler),
        )
        .route(
            "/api/v1/assistant-identity/sign-response",
            post(api::sign_response_handler),
        )
        .with_state(assistant_signing.clone());
    let assistant_source_routes = Router::new()
        .route(
            "/api/v1/assistant-identity/use",
            post(api::identity_use_source_handler),
        )
        .with_state(assistant_session.clone());

    // Identity routes operate on the user session created above (boot source +
    // auto-lock timeout already applied). The session source honors
    // `[identity] source` so a nip07 user reattaches without the modeline
    // flickering to "engine" on every restart.
    let identity_routes = Router::new()
        .route("/api/v1/identity", get(api::identity_status_handler))
        .route("/api/v1/identity/login", post(api::identity_login_handler))
        .route(
            "/api/v1/identity/login-npub",
            post(api::identity_npub_login_handler),
        )
        .route(
            "/api/v1/identity/unlock",
            post(api::identity_unlock_handler),
        )
        .route("/api/v1/identity/lock", post(api::identity_lock_handler))
        .route(
            "/api/v1/identity/lock-timeout",
            post(api::identity_lock_timeout_handler),
        )
        .route(
            "/api/v1/identity/logout",
            post(api::identity_logout_handler),
        )
        .route(
            "/api/v1/identity/use",
            post(api::identity_use_source_handler),
        )
        .with_state(user_session.clone());

    let signing_routes = Router::new()
        .route("/api/v1/identity/sign", post(api::identity_sign_handler))
        .route(
            "/api/v1/identity/signer-register",
            post(api::signer_register_handler),
        )
        .route(
            "/api/v1/identity/signer-channel",
            get(api::signer_channel_handler),
        )
        .route(
            "/api/v1/identity/sign-response",
            post(api::sign_response_handler),
        )
        .route(
            "/api/v1/identity/bunker",
            get(api::identity_bunker_status_handler),
        )
        .route(
            "/api/v1/identity/bunker/connect",
            post(api::identity_bunker_connect_handler),
        )
        .route(
            "/api/v1/identity/bunker/disconnect",
            post(api::identity_bunker_disconnect_handler),
        )
        .route(
            "/api/v1/identity/bunker/reconnect",
            post(api::identity_bunker_reconnect_handler),
        )
        .with_state(signing_controller.clone());

    // Assistant identity routes — a second session, paste-to-establish
    // (nsec/ncryptsec), persisted in the OS keyring. Publish-as-assistant is
    // intentionally NOT exposed here: the signing capability stays gated until
    // an explicit, confirmed publish path exists.
    let assistant_routes = Router::new()
        .route(
            "/api/v1/assistant-identity",
            get(api::assistant_identity_status_handler),
        )
        .route(
            "/api/v1/assistant-identity/login",
            post(api::assistant_identity_login_handler),
        )
        .route(
            "/api/v1/assistant-identity/unlock",
            post(api::assistant_identity_unlock_handler),
        )
        .route(
            "/api/v1/assistant-identity/logout",
            post(api::assistant_identity_logout_handler),
        )
        .route(
            "/api/v1/assistant-identity/bunker",
            get(api::assistant_bunker_status_handler),
        )
        .route(
            "/api/v1/assistant-identity/bunker/connect",
            post(api::assistant_bunker_connect_handler),
        )
        .route(
            "/api/v1/assistant-identity/bunker/reconnect",
            post(api::assistant_bunker_reconnect_handler),
        )
        .route(
            "/api/v1/assistant-identity/bunker/disconnect",
            post(api::assistant_bunker_disconnect_handler),
        )
        .with_state(api::AssistantIdentity {
            session: assistant_session.clone(),
            keyring_available,
            signing: assistant_signing.clone(),
        });

    // Config endpoint — only the data dir now. Identity pubkeys come from the
    // live /identity and /assistant-identity status endpoints, not config.
    let config_data_dir = state.data_dir().to_string_lossy().to_string();
    let config_handler = move || async move {
        axum::Json(serde_json::json!({
            // Expose the data dir so the Settings/Purge confirm can show
            // exactly which path is about to be wiped before the user clicks OK.
            "data_dir": config_data_dir,
        }))
    };

    // Build router
    let app = Router::new()
        // Core endpoints
        .route("/health", get(api::health_handler))
        .route("/api/v1/config", get(config_handler))
        .route("/api/v1/query", post(api::query_handler))
        .route("/api/v1/events/:id", get(api::get_event_handler))
        .route(
            "/api/v1/addressable/:kind/:pubkey/:d_tag",
            get(api::get_addressable_handler),
        )
        // Search endpoint
        .route("/api/v1/search", post(api::search_handler))
        // NIP-19 decode
        .route("/api/v1/decode", post(api::decode_handler))
        // NIP-19 encode
        .route("/api/v1/encode", post(api::encode_handler))
        // NIP-84 highlight resolution
        .route(
            "/api/v1/highlights/resolve",
            post(api::resolve_highlights_handler),
        )
        // Nostrdown {{ }} reference resolution
        .route(
            "/api/v1/nostrdown/resolve",
            post(api::resolve_nostrdown_handler),
        )
        .route("/api/v1/nostrdown/parse", post(api::parse_nostrdown_handler))
        .route(
            "/api/v1/nostrdown/normalize",
            post(api::normalize_nostrdown_handler),
        )
        .route(
            "/api/v1/nostrdown/fetch-entity",
            post(api::fetch_nostrdown_entity_handler),
        )
        // Documents
        .route("/api/v1/documents", get(api::list_documents_handler))
        .route("/api/v1/documents/parse", post(api::parse_document_handler))
        .route(
            "/api/v1/documents/:name",
            axum::routing::delete(api::delete_document_handler),
        )
        .route("/api/v1/import", post(api::import_document_handler))
        // EPUB → AsciiDoc publication for the composer (a distinct path from
        // `/api/v1/import`; axum matches routes exactly, no prefix overlap)
        .route(
            "/api/v1/import/publication",
            post(api::import_publication_handler),
        )
        // Profile + relay config + fetch
        .route("/api/v1/profile/:pubkey", get(api::profile_handler))
        .route("/api/v1/profiles/fetch", post(api::fetch_profiles_handler))
        .route("/api/v1/pull-user-data", post(api::pull_user_data_handler))
        .route("/api/v1/relays", get(api::relay_config_handler))
        .route("/api/v1/relay/info", get(api::relay_nip11_handler))
        .route("/api/v1/config/update", post(api::config_update_handler))
        .route(
            "/api/v1/config/snapshot",
            post(api::config_snapshot_handler),
        )
        .route("/api/v1/config/export", get(api::config_export_handler))
        .route("/api/v1/settings", get(api::settings_handler))
        // Local database inventory (totals / kind + author histograms)
        .route("/api/v1/stats/inventory", get(api::inventory_handler))
        .route("/api/v1/fetch", post(api::fetch_relay_handler))
        .route("/api/v1/fetch/authors", post(api::fetch_authors_handler))
        .route("/api/v1/fetch/sections", post(api::fetch_sections_handler))
        // Network mode
        .route("/api/v1/network/status", get(api::network_status_handler))
        .route("/api/v1/network/mode", post(api::set_network_mode_handler))
        .route(
            "/api/v1/network/fetch-kill",
            post(api::network_fetch_kill_handler),
        )
        .route(
            "/api/v1/network/publish-cancel",
            post(api::network_publish_cancel_handler),
        )
        .route(
            "/api/v1/network/reset-mode-choice",
            post(api::reset_mode_choice_handler),
        )
        .route(
            "/api/v1/network/fetch-events",
            get(api::fetch_events_handler),
        )
        .route(
            "/api/v1/network/session/reset",
            post(api::reset_session_relays_handler),
        )
        .route(
            "/api/v1/network/fetch-confirm",
            post(api::fetch_confirm_handler),
        )
        // Ignore list + purge
        .route(
            "/api/v1/ignore",
            get(api::ignore_list_handler)
                .post(api::ignore_add_handler)
                .delete(api::ignore_remove_handler),
        )
        .route("/api/v1/purge", post(api::purge_handler))
        // Export, publish & ingest endpoints
        .route("/api/v1/export", get(api::export_handler))
        .route("/api/v1/export/manifest", get(api::export_manifest_handler))
        // Drafts — local unsigned-publication storage (DraftStore)
        .route(
            "/api/v1/drafts",
            post(api::save_draft_handler).get(api::list_drafts_handler),
        )
        .route("/api/v1/drafts/diff", post(api::draft_diff_handler))
        .route(
            "/api/v1/drafts/:id",
            get(api::get_draft_handler).delete(api::delete_draft_handler),
        )
        .route("/api/v1/publish", post(api::publish_handler))
        .route(
            "/api/v1/publish/preview",
            post(api::publish_preview_handler),
        )
        .route(
            "/api/v1/compose/defaults",
            post(api::compose_defaults_handler),
        )
        .route("/api/v1/publish/blocks", post(api::publish_blocks_handler))
        .route(
            "/api/v1/publish/blocks/preview",
            post(api::publish_blocks_preview_handler),
        )
        .route(
            "/api/v1/publish/republish-diff",
            post(api::republish_diff_handler),
        )
        .route(
            "/api/v1/relays/publish-diff",
            post(api::relay_list_diff_handler),
        )
        .route("/api/v1/publish/diff", post(api::diff_published_handler))
        .route("/api/v1/broadcast", post(api::broadcast_handler))
        .route("/api/v1/ingest", post(api::ingest_handler))
        // Embedding endpoints
        .route("/api/v1/embed/status", get(api::embed_status_handler))
        .route("/api/v1/embed/sync", post(api::embed_sync_handler))
        .route("/api/v1/embed/reindex", post(api::embed_reindex_handler))
        .route("/api/v1/embed/prefetch", post(api::embed_prefetch_handler))
        .route("/api/v1/embed/config", post(api::embed_config_handler))
        .route("/api/v1/embed/delete-index", post(api::embed_delete_index_handler))
        .route("/api/v1/embed/delete-model", post(api::embed_delete_model_handler))
        // Claude Code sessions
        .route(
            "/api/v1/claude-sessions",
            get(api::list_claude_sessions_handler),
        )
        .route(
            "/api/v1/claude-sessions/:id",
            get(api::get_claude_session_handler),
        )
        .route(
            "/api/v1/claude-sessions/:id/message",
            post(api::append_claude_session_handler),
        )
        // Publication endpoints
        .route("/api/v1/publications", get(api::list_publications_handler))
        .route(
            "/api/v1/feed/kinds",
            get(api::feed_kinds_get_handler).put(api::feed_kinds_put_handler),
        )
        .route(
            "/api/v1/media/prefs",
            get(api::media_prefs_get_handler).put(api::media_prefs_put_handler),
        )
        .route("/api/v1/publications/relays", get(api::feed_relays_handler))
        .route("/api/v1/bookshelf", get(api::bookshelf_handler))
        .route("/api/v1/bookshelf/all", get(api::bookshelves_handler))
        .route("/api/v1/bookshelf/template", post(api::bookshelf_template_handler))
        .route("/api/v1/bookshelf/save", post(api::bookshelf_save_handler))
        .route("/api/v1/git/repos", get(api::git_repos_handler))
        .route("/api/v1/git/repo/:pubkey/:d_tag", get(api::git_repo_handler))
        .route("/api/v1/git/issue", post(api::git_issue_handler))
        .route("/api/v1/git/issue/preview", post(api::git_issue_preview_handler))
        .route("/api/v1/git/status", post(api::git_status_handler))
        .route(
            "/api/v1/publications/:pubkey/:d_tag",
            get(api::get_publication_handler),
        )
        .route(
            "/api/v1/publications/:pubkey/:d_tag/stream",
            get(api::stream_publication_handler),
        )
        .route(
            "/api/v1/publications/:pubkey/:d_tag/sections/metadata",
            post(api::load_sections_metadata_handler),
        )
        .route(
            "/api/v1/publications/:pubkey/:d_tag/sections",
            post(api::load_sections_handler),
        )
        .route(
            "/api/v1/publications/:pubkey/:d_tag/backfill",
            post(api::backfill_publication_handler),
        )
        .route(
            "/api/v1/publications/:pubkey/:d_tag/broadcast",
            post(api::broadcast_publication_handler),
        )
        .route(
            "/api/v1/publications/:pubkey/:d_tag/sections/:index",
            get(api::get_section_handler),
        )
        .route(
            "/api/v1/sections/:pubkey/:d_tag/versions",
            get(api::get_section_versions_handler),
        )
        .route(
            "/api/v1/discussions/counts",
            post(api::discussion_counts_handler),
        )
        .route(
            "/api/v1/discussions/list",
            post(api::discussions_list_handler),
        )
        .route(
            "/api/v1/discussions/comment",
            post(api::discussion_comment_handler),
        )
        .route(
            "/api/v1/discussions/highlight",
            post(api::discussion_highlight_handler),
        )
        .route(
            "/api/v1/discussions/highlight/preview",
            post(api::discussion_highlight_preview_handler),
        )
        .route(
            "/api/v1/discussions/highlight/restyle",
            post(api::discussion_highlight_restyle_handler),
        )
        .route(
            "/api/v1/discussions/highlight/restyle/preview",
            post(api::discussion_highlight_restyle_preview_handler),
        )
        .route("/api/v1/highlighters", get(api::highlighters_handler))
        .route("/api/v1/highlights/attached", post(api::highlights_attached_handler))
        .route("/api/v1/highlights/annotate", post(api::highlight_annotate_handler))
        .route(
            "/api/v1/discussions/delete",
            post(api::discussion_delete_handler),
        )
        .route("/api/v1/section-edit/preview", post(api::section_edit::preview_handler))
        .route("/api/v1/section-edit/publish", post(api::section_edit::publish_handler))
        .route(
            "/api/v1/insertions",
            post(api::insertions::insertion_publish_handler),
        )
        .route(
            "/api/v1/insertions/preview",
            post(api::insertions::insertion_preview_handler),
        )
        .route(
            "/api/v1/insertions/bundle",
            post(api::insertions::bundle_publish_handler),
        )
        .route(
            "/api/v1/insertions/bundle/preview",
            post(api::insertions::bundle_preview_handler),
        )
        .route(
            "/api/v1/insertions/load",
            post(api::insertions::insertions_load_handler),
        )
        .route(
            "/api/v1/notifications",
            get(api::notifications::list_handler),
        )
        .route(
            "/api/v1/notifications/prefs",
            get(api::notifications::prefs_get_handler).put(api::notifications::prefs_put_handler),
        )
        .route(
            "/api/v1/notifications/fetch",
            post(api::notifications::fetch_handler),
        )
        .route(
            "/api/v1/notifications/dismiss",
            post(api::notifications::dismiss_handler),
        )
        .route(
            "/api/v1/insertions/glossary",
            post(api::insertions::glossary_publish_handler),
        )
        .route(
            "/api/v1/insertions/glossary/preview",
            post(api::insertions::glossary_preview_handler),
        )
        .route(
            "/api/v1/merge-requests",
            get(api::merge_requests::list_handler),
        )
        .route(
            "/api/v1/merge-requests/destinations",
            post(api::merge_requests::destinations_handler),
        )
        .route(
            "/api/v1/merge-requests/react",
            post(api::merge_requests::react_handler),
        )
        .route(
            "/api/v1/merge-requests/:id/diff",
            get(api::merge_requests::review_handler),
        )
        .route(
            "/api/v1/merge-requests/:id/merge",
            post(api::merge_requests::merge_handler),
        )
        .route(
            "/api/v1/merge-requests/:id/decline",
            post(api::merge_requests::decline_handler),
        )
        .route(
            "/api/v1/merge-requests/:id/review",
            get(api::merge_requests::agent_review_handler),
        )
        .route(
            "/api/v1/publication/fork",
            post(api::insertions::fork_publish_handler),
        )
        .route(
            "/api/v1/publication/fork/preview",
            post(api::insertions::fork_preview_handler),
        )
        .route(
            "/api/v1/publication/relink",
            post(api::insertions::relink_publish_handler),
        )
        .route(
            "/api/v1/publication/relink/preview",
            post(api::insertions::relink_preview_handler),
        )
        .route(
            "/api/v1/annotations/requests",
            get(api::requests::list_handler).post(api::requests::create_handler),
        )
        .route(
            "/api/v1/annotations/requests/preview",
            post(api::requests::preview_handler),
        )
        .route(
            "/api/v1/annotations/requests/:id",
            get(api::requests::get_handler).delete(api::requests::delete_handler),
        )
        .route(
            "/api/v1/annotations/requests/:id/answer",
            post(api::requests::answer_handler),
        )
        .route(
            "/api/v1/annotations/requests/:id/reopen",
            post(api::requests::reopen_handler),
        )
        .route("/api/v1/store/events", get(api::store_events_handler))
        .route(
            "/api/v1/styles",
            get(api::styles::list_handler).post(api::styles::create_handler),
        )
        .route("/api/v1/event/templates", get(api::event_templates_handler))
        .route("/api/v1/event/mint-d", get(api::event_mint_d_handler))
        .route("/api/v1/event/preview", post(api::event_preview_handler))
        .route("/api/v1/event/publish", post(api::event_publish_handler))
        .route("/api/v1/spell/inspect", post(spell::inspect_handler))
        .route("/api/v1/spell/execute", post(spell::execute_handler))
        .route("/api/v1/spell/list", post(spell::list_handler))
        .route("/api/v1/spell/compose", post(spell::compose_handler))
        .route("/api/v1/spell/book", post(spell::book_handler))
        .route(
            "/api/v1/spell/book/template",
            post(spell::book_template_handler),
        )
        .route("/api/v1/spell/book/save", post(spell::book_save_handler))
        .with_state(state.clone())
        .merge(chat_routes)
        .merge(mcp_routes.unwrap_or_default())
        .merge(identity_routes)
        .merge(signing_routes)
        .merge(assistant_signer_routes)
        .merge(assistant_source_routes)
        .merge(assistant_routes)
        // Serve the embedded SPA for everything that is not an API route.
        .fallback(static_assets::static_handler)
        .layer(axum::Extension(user_session.clone()))
        .layer(axum::Extension(signing_controller.clone()))
        .layer(axum::extract::DefaultBodyLimit::max(50 * 1024 * 1024)) // 50MB for JSONL import
        // Fetch-cause attribution: scope a task-local reason over each request
        // so every relay fetch the handler performs carries WHY it ran (shown
        // in the activity center). One layer instead of per-handler plumbing.
        .layer(axum::middleware::from_fn(
            |req: axum::extract::Request, next: axum::middleware::Next| async move {
                match fetch_reason_for_path(req.uri().path()) {
                    Some(reason) => {
                        crate::network::with_fetch_reason(reason, next.run(req)).await
                    }
                    None => next.run(req).await,
                }
            },
        ))
        .layer(cors);

    // Loopback auth: added only when a token is configured, so the desktop
    // flow (no token) is byte-identical.
    // (fetch_reason_for_path lives at module scope below.)
    let api_requests = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let app = match loopback_token {
        Some(token) => {
            info!("Loopback token auth enabled for /api");
            apply_loopback_guard(app, token, api_requests.clone())
        }
        None => app,
    };

    // Background sync — fetch missing sections and embed new events
    let background_paused = Arc::new(std::sync::atomic::AtomicBool::new(false));
    if config.embedding.enabled {
        let state = state.clone();
        let paused = background_paused.clone();
        tokio::spawn(async move {
            // Let startup settle before the first background pass. The ONNX
            // model loads in-process on first embed (no sidecar to wait for).
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(60));
            loop {
                interval.tick().await;

                // Foreground gate: skip the whole pass while the host says
                // we're backgrounded (mobile). Cheap check per tick.
                if paused.load(std::sync::atomic::Ordering::Relaxed) {
                    continue;
                }

                if state.is_auto() {
                    match crate::network::with_fetch_reason(
                        "Background sync (missing sections)",
                        // Dirty-gated: idle ticks skip the pass (and its
                        // 100k-index scan) entirely; ingest of a 30040/30041
                        // or the TTL fallback re-arms it.
                        state.fetch_missing_sections_if_dirty(),
                    )
                    .await
                    {
                        Ok((_, missing, fetched)) => {
                            if fetched > 0 {
                                info!(
                                    "Background section fetch: {} fetched ({} were missing)",
                                    fetched, missing
                                );
                            }
                        }
                        Err(e) => {
                            tracing::debug!("Background section fetch error: {}", e);
                        }
                    }
                }

                // Embed any unembedded events (runs regardless of online/offline,
                // but only when auto-embed is on — otherwise embedding is manual).
                if state.auto_embed() && state.embedding_index().is_some() {
                    // The background loop must NEVER be what triggers the
                    // one-time model download (~90 MB) — that belongs to an
                    // explicit user action (settings Download button / manual
                    // sync). Skip quietly until the model is on disk.
                    let model_ready = match state.embedding_index() {
                        Some(idx) => idx.read().await.model_ready(),
                        None => false,
                    };
                    if !model_ready {
                        tracing::debug!(
                            "Background embed sync skipped: model not downloaded yet"
                        );
                        continue;
                    }
                    // Spawn-isolated so a panic inside the ONNX stack (e.g. a
                    // failed dlopen on mobile) can't silently kill this whole
                    // loop — observed on-device: the task died with no log
                    // line and no further ticks.
                    let pass = {
                        let state = state.clone();
                        tokio::spawn(async move { state.sync_embeddings().await })
                    };
                    match pass.await {
                        Ok(Ok(status)) => {
                            if status.indexed_count < status.total_events {
                                info!(
                                    "Background embed sync: {}/{} indexed",
                                    status.indexed_count, status.total_events
                                );
                            }
                        }
                        Ok(Err(e)) => {
                            tracing::debug!("Background embed sync error: {}", e);
                        }
                        Err(e) => {
                            tracing::warn!("Background embed pass panicked: {e}");
                        }
                    }
                }
            }
        });
    }

    // The listener was bound at the very top of start() — see the
    // bind-first comment there. From here we only start serving on it.
    info!("Listening on http://{}", addr);

    let handle = tokio::spawn(async move { axum::serve(listener, app).await });

    Ok(RunningServer {
        addr,
        handle,
        background_paused,
        api_requests,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt;

    const TOKEN: &str = "sekrit";

    /// Bind-first regression test for the Android quick-relaunch lockup:
    /// when the preferred port is taken, `start` must fail BEFORE the
    /// engine exists — no LMDB environment opened (the data dir is never
    /// even created), nothing spawned holding an Arc<Engine> — so the
    /// caller's port-0 fallback on the SAME data dir opens the database
    /// for the first (and only) time. Pre-fix, the failed attempt left
    /// an open LMDB env behind and the fallback's second open was UB.
    #[tokio::test]
    async fn occupied_port_fails_before_engine_exists() {
        let blocker = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let taken_port = blocker.local_addr().unwrap().port();

        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("db");
        let mut config = crate::config::Config::default();
        config.database.data_dir = data_dir.to_string_lossy().into_owned();
        config.embedding.enabled = false;
        config.server.host = "127.0.0.1".into();
        config.server.port = taken_port;

        let failed = start(ServeOptions {
            config: config.clone(),
            config_path: tmp.path().join("config.toml"),
            loopback_token: None,
        })
        .await;
        assert!(failed.is_err(), "occupied port must fail start()");
        assert!(
            !data_dir.exists(),
            "bind must fail before the engine opens (or creates) the data dir"
        );

        // The fallback the mobile host performs: same data dir, port 0.
        config.server.port = 0;
        let server = start(ServeOptions {
            config,
            config_path: tmp.path().join("config.toml"),
            loopback_token: None,
        })
        .await
        .expect("port-0 fallback on the same data dir must boot cleanly");
        assert_ne!(server.addr.port(), taken_port);
        server.handle.abort();
        drop(blocker);
    }

    /// A tiny router standing in for the real app: one /api route, one open
    /// route — enough to exercise the guard without booting an Engine.
    fn guarded_app() -> Router {
        guarded_app_counting(Default::default())
    }

    fn guarded_app_counting(seen: Arc<std::sync::atomic::AtomicU64>) -> Router {
        let app = Router::new()
            .route("/api/v1/ping", get(|| async { "pong" }))
            .route("/health", get(|| async { "ok" }));
        apply_loopback_guard(app, TOKEN.to_string(), seen)
    }

    async fn status_of(req: Request<Body>) -> StatusCode {
        guarded_app().oneshot(req).await.unwrap().status()
    }

    #[tokio::test]
    async fn api_without_token_is_401() {
        let req = Request::get("/api/v1/ping").body(Body::empty()).unwrap();
        assert_eq!(status_of(req).await, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn api_with_header_token_passes() {
        let req = Request::get("/api/v1/ping")
            .header("x-tendrl-token", TOKEN)
            .body(Body::empty())
            .unwrap();
        assert_eq!(status_of(req).await, StatusCode::OK);
    }

    #[tokio::test]
    async fn api_with_cookie_token_passes() {
        let req = Request::get("/api/v1/ping")
            .header("cookie", format!("foo=bar; tendrl_token={TOKEN}"))
            .body(Body::empty())
            .unwrap();
        assert_eq!(status_of(req).await, StatusCode::OK);
    }

    #[tokio::test]
    async fn api_with_query_token_passes() {
        let req = Request::get(format!("/api/v1/ping?auth_token={TOKEN}"))
            .body(Body::empty())
            .unwrap();
        assert_eq!(status_of(req).await, StatusCode::OK);
    }

    #[tokio::test]
    async fn api_with_wrong_token_is_401() {
        let req = Request::get("/api/v1/ping")
            .header("x-tendrl-token", "wrong")
            .header("cookie", "tendrl_token=wrong")
            .body(Body::empty())
            .unwrap();
        assert_eq!(status_of(req).await, StatusCode::UNAUTHORIZED);
    }

    /// The count is the mobile host's proof that the SPA is running: only an
    /// authenticated API call may move it — not the HTML/asset loads (an
    /// aborted navigation makes those too), not another app on the port.
    #[tokio::test]
    async fn only_authenticated_api_requests_are_counted() {
        let seen = Arc::new(std::sync::atomic::AtomicU64::new(0));
        for (path, token, expect) in [
            ("/health", Some(TOKEN), 0),
            ("/api/v1/ping", None, 0),
            ("/api/v1/ping", Some("wrong"), 0),
            ("/api/v1/ping", Some(TOKEN), 1),
        ] {
            let mut req = Request::get(path);
            if let Some(t) = token {
                req = req.header("x-tendrl-token", t);
            }
            let _ = guarded_app_counting(seen.clone())
                .oneshot(req.body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(
                seen.load(std::sync::atomic::Ordering::Relaxed),
                expect,
                "{path} {token:?}"
            );
        }
    }

    #[tokio::test]
    async fn non_api_paths_stay_open() {
        let req = Request::get("/health").body(Body::empty()).unwrap();
        assert_eq!(status_of(req).await, StatusCode::OK);
    }
}
