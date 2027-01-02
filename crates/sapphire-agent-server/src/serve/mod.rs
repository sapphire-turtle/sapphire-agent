//! HTTP API server for sapphire-agent control API (JSON-RPC 2.0 over HTTP).
//!
//! Endpoint: POST /rpc  (chat, initialize, list_sessions, get_session, voice/*)
//!           GET  /rpc  (Phase 2: server→client SSE push, currently 405)
//!           POST /a2a  (Agent2Agent Protocol; gated by [a2a].enabled)
//!           GET  /.well-known/agent-card.json
//!           GET  /acp  (Agent Client Protocol over WebSocket; gated by [acp].enabled)
//!
//! ACP also runs on stdio, tunnelled over IPC: see [`acp_tunnel`]. The
//! `sapphire-agent chat` REPL reaches the agent over IPC too: see
//! [`chat_ipc`].
//!
//! Session management uses a `Session-Id` request/response header.

pub mod a2a;
pub mod acp;
pub mod acp_mcp;
pub mod acp_permissions;
pub mod acp_tunnel;
pub mod agentless;
pub mod avatar_ipc;
mod avatar_view;
pub mod chat_ipc;
mod converse_hub;
mod device_turn;

use crate::acp_session::AcpSessionStore;
use crate::channel::RoomInfo;
use crate::config::Config;
use crate::context_compression::{estimate_request_tokens, maybe_compress, record_prompt_usage};
use crate::provider::registry::ProviderRegistry;
use crate::provider::{ChatMessage, ContentPart, Provider, ToolSpec, UserInputKind};
use crate::session::{ConversationKey, SessionStore};
use crate::subagent_cache::SubagentCache;
use crate::tools::ToolSet;
use crate::voice::VoiceProviders;
use crate::workspace::Workspace;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::IntoResponse;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::routing::post;
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::convert::Infallible;
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tracing::{debug, error, info, warn};

// ---------------------------------------------------------------------------
// Shared server state
// ---------------------------------------------------------------------------

/// One `voice/subscribe` registration: the device's session profile, its
/// push channel, and what it declared at subscribe time.
#[derive(Clone)]
pub struct VoiceSubscriber {
    pub session_profile: String,
    pub tx: mpsc::Sender<crate::voice::VoicePushItem>,
    /// The device asked to hold conversations (wake by name, live input).
    pub converse: bool,
    /// The cues the device's avatar can play, when it declared any.
    pub avatar: Option<sapphire_agent_core::AvatarCaps>,
}

/// Map of `device_id` → [`VoiceSubscriber`], populated by
/// `voice/subscribe`. Heartbeat (and any future server-initiated voice
/// notifier) looks up subscribers here to deliver TTS audio.
///
/// Keyed by `device_id` alone because a single satellite only ever
/// holds one active voice session at a time — the satellite tells us
/// which session_profile it's bound to when it subscribes, and we keep
/// that around as the reverse index so heartbeat tasks don't have to
/// duplicate the value.
pub type VoiceSubscribers = tokio::sync::Mutex<HashMap<String, VoiceSubscriber>>;

pub struct ServeState {
    pub(crate) config: Config,
    pub(crate) registry: Arc<ProviderRegistry>,
    pub(crate) workspace: Arc<Workspace>,
    pub(crate) tools: Arc<ToolSet>,
    /// Standing answers to `session/request_permission`. Shared across
    /// connections because the record is host-wide, keyed by room
    /// profile inside.
    pub(crate) permissions: Arc<acp_permissions::PermissionStore>,
    /// Cross-device session store (kind = `"rpc"` for now; #122 PR 3
    /// renames the on-disk dir to `cross-device/`). Holds the
    /// user-selectable, multi-device sessions resumed via
    /// `--resume <grain-id>`.
    pub(crate) cross_device_session_store: Arc<SessionStore>,
    /// Device-default session store (kind = `"device-default"`). Holds the
    /// per-`(device_id, session_profile)` always-on session that heartbeat
    /// pushes target and that a satellite falls into when no other session
    /// is selected. Lazy-created, daily-rotated. See #122.
    pub(crate) device_default_session_store: Arc<SessionStore>,
    /// Autonomous session store (kind = `"autonomous"`). Holds the
    /// sessions the idle loop runs, one per task — kept in its own
    /// directory for the same reason the ACP store is: they are ordinary
    /// sessions for the purpose of reading them back, and not chat for
    /// the purpose of anything else. Its files are named by agent-day
    /// (`{date}-{uuid}/`) — see `SessionStore::with_dated_files`.
    pub(crate) autonomous_session_store: Arc<SessionStore>,
    /// In-memory conversation history, keyed by session_id.
    /// Lazy-loaded from JSONL on first access.
    pub(crate) sessions: tokio::sync::Mutex<HashMap<String, Vec<ChatMessage>>>,
    /// Sessions that have been issued an ID via `initialize` but have not yet
    /// received a message — file creation is deferred until the first chat so
    /// that quitting without sending anything leaves no empty file behind.
    /// Maps internal UUID → reserved public_id (grain-id).
    pub(crate) pending_sessions: tokio::sync::Mutex<HashMap<String, String>>,
    /// Per-session session_profile pin from `initialize`. Sessions absent
    /// from this map fall through to the background provider. Not
    /// persisted across restarts — clients must re-pass `session_profile`
    /// on resume.
    pub(crate) session_profiles: tokio::sync::Mutex<HashMap<String, String>>,
    /// Channel room voice overrides, keyed by the same internal session id.
    /// Device/API pins have no room override and keep the profile's pipeline.
    session_voice_overrides: tokio::sync::Mutex<HashMap<String, String>>,
    /// Per-session room metadata supplied by the client at `initialize`
    /// (a voice client's `[device]` block, principally). Mirrors the
    /// channel-side `Channel::room_info()` lookup so the agent can tell
    /// the model "you are speaking through the living-room speaker; STT
    /// may have introduced typos" without baking that into AGENTS.md.
    /// Not persisted across restarts — clients must re-pass `device` on
    /// resume.
    pub(crate) session_room_metadata: tokio::sync::Mutex<HashMap<String, RoomInfo>>,
    /// Voice provider registry. `None` when no `[stt_provider.*]` /
    /// `[tts_provider.*]` blocks are configured — in that case the
    /// `voice/pipeline_run` method returns a method-not-available error.
    pub(crate) voice: Option<Arc<VoiceProviders>>,
    /// Workspace-external image cache. `None` when the operator set
    /// `[image_cache] enabled = false`, when cache directory resolution
    /// failed at startup, or when `dirs::cache_dir()` returned `None`
    /// (rare). Absent → no in-memory scrub; on-disk persistence still
    /// gets the hash-marker fallback from `SessionStore::append`.
    pub(crate) image_cache: Option<Arc<crate::image_cache::ImageCache>>,
    /// Active satellites, keyed by `(device_id, session_profile)`. Inserted
    /// by `voice/subscribe`, removed by the per-subscription writer task
    /// when its SSE channel closes (i.e. satellite disconnects).
    pub(crate) voice_subscribers: Arc<VoiceSubscribers>,
    /// Every device turn goes through here: one turn at a time per
    /// device, and the conversation tracker of each device that declared
    /// `converse`. Exists whether or not conversation is enabled, since
    /// pushes to plain satellites queue through it too.
    pub(crate) converse_hub: Arc<converse_hub::ConverseHub>,
    /// Bearer token -> device -> room profile. Shared with ambient ingest so
    /// there is exactly one answer to "who is this token" in the process.
    pub(crate) device_auth: Arc<crate::device_auth::DeviceAuth>,
    /// How many live ACP connections hold each session.
    ///
    /// `session/load` lets two editors open one conversation. The
    /// history race in `run_llm_turn` — clone at the top, write the
    /// whole vector back at the end — then becomes reachable across
    /// connections instead of only within one. Fixing it needs a
    /// per-session lock around a whole turn, which is a separate job;
    /// this makes hitting it visible in the log, because a transcript
    /// that diverged with nothing written down cannot be debugged.
    pub(crate) open_acp_sessions: Arc<tokio::sync::Mutex<HashMap<String, usize>>>,
    /// Sessions an ACP client owns. Separate from the `/rpc` store
    /// because ACP is an externally-defined standard that will drift
    /// from the format we chose for ourselves.
    pub(crate) acp_session_store: Arc<AcpSessionStore>,
    /// Which session ids belong to ACP.
    ///
    /// Registered by the ACP adapter at `session/new` and on adopt.
    /// A set rather than a field on the session, because `run_llm_turn`
    /// is reached from several transports and only one of them knows
    /// the answer.
    pub(crate) acp_sessions: tokio::sync::Mutex<HashSet<String>>,
    /// Workspace-external cache of resumable subagent child
    /// conversations (`subagent_cache::SubagentCache`). `None` when the
    /// cache directory could not be opened at startup (read-only or
    /// missing `~/.cache` / `%LOCALAPPDATA%`); degrades rather than
    /// aborting startup — a resumed subagent falls back to one-shot
    /// rather than the process failing to start.
    pub(crate) subagent_cache: Option<Arc<SubagentCache>>,
    /// The ACP turn that may hold for background tasks, per session id:
    /// the newest prompt's, on whichever connection.
    pub(crate) acp_holds: acp::Holds,
    /// Background tasks started by sessions and their undelivered results.
    pub(crate) background: Arc<crate::background::BackgroundTasks>,
    /// Background shell commands still running, for peeking at their
    /// output (`background_task output`).
    pub(crate) shell_runs: Arc<crate::tools::background_shell::ShellRuns>,
    /// Terminals the model started and has not cleaned up, per agent
    /// session id.
    ///
    /// Keyed by session rather than by connection on purpose. ACP
    /// terminals are addressed by `session_id`, a session outlives a
    /// connection via `session/load`, and `terminal/release` kills the
    /// command — so releasing these because a socket dropped would
    /// kill a build over a network blip. Nothing here is cleaned up on
    /// disconnect; see `acp::release_connection_sessions`'s doc.
    ///
    /// `Arc`-wrapped, unlike most maps on this struct: the `AcpClient`
    /// each turn is handed (`AcpClientHandle` in `serve::acp`,
    /// `FakeClient` in `tools::acp_client`'s tests) reads and writes
    /// this same map directly, so `client_tools::ClientShellStart`'s
    /// cap check can see it without `tools::client_tools` depending on
    /// `ServeState` itself — see `TerminalRegistry`'s doc.
    pub(crate) acp_terminals: crate::tools::acp_client::TerminalRegistry,
    /// The consult room, set once at startup when `[autonomous]
    /// consult_room` is configured and its channels are up. Empty until
    /// then (and forever on a host without one): `ask_human` reads it.
    consult: std::sync::OnceLock<Arc<crate::consult::Consult>>,
    /// Draws the avatar for whoever shows it.
    pub(crate) avatar_hub: Arc<crate::avatar_hub::AvatarHub>,
}

impl ServeState {
    /// Construct a runtime ready for both the HTTP RPC server and
    /// the in-process channel handlers (Discord voice in particular).
    /// Shared across both so they read from the same session store /
    /// in-memory conversation map.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        config: Config,
        registry: Arc<ProviderRegistry>,
        workspace: Arc<Workspace>,
        tools: Arc<ToolSet>,
        cross_device_session_store: Arc<SessionStore>,
        device_default_session_store: Arc<SessionStore>,
        // Autonomous sessions, one per task. See the field's doc.
        autonomous_session_store: Arc<SessionStore>,
        voice: Option<Arc<VoiceProviders>>,
        image_cache: Option<Arc<crate::image_cache::ImageCache>>,
        device_auth: Arc<crate::device_auth::DeviceAuth>,
        acp_session_store: Arc<AcpSessionStore>,
        subagent_cache: Option<Arc<SubagentCache>>,
        background: Arc<crate::background::BackgroundTasks>,
    ) -> Self {
        let converse_hub = converse_hub::ConverseHub::new(config.ambient.live_converse());
        let avatar_hub = crate::avatar_hub::AvatarHub::from_config(
            &config.avatar_render,
            workspace.dir().join("avatar"),
        );
        Self {
            config,
            registry,
            workspace,
            tools,
            // Built here rather than passed in: the path is fixed by the
            // host, nothing else needs to choose it, and threading an
            // eleventh argument through would earn nothing. Tests build
            // `ServeState` by struct literal and point this at a tempdir.
            permissions: Arc::new(acp_permissions::PermissionStore::open(
                acp_permissions::PermissionStore::default_path(),
            )),
            cross_device_session_store,
            device_default_session_store,
            autonomous_session_store,
            sessions: tokio::sync::Mutex::new(HashMap::new()),
            pending_sessions: tokio::sync::Mutex::new(HashMap::new()),
            session_profiles: tokio::sync::Mutex::new(HashMap::new()),
            session_voice_overrides: Default::default(),
            session_room_metadata: tokio::sync::Mutex::new(HashMap::new()),
            voice,
            voice_subscribers: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
            converse_hub,
            image_cache,
            device_auth,
            open_acp_sessions: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
            acp_session_store,
            acp_sessions: tokio::sync::Mutex::new(HashSet::new()),
            subagent_cache,
            acp_holds: Default::default(),
            background,
            shell_runs: Arc::new(crate::tools::background_shell::ShellRuns::new()),
            acp_terminals: Arc::new(std::sync::Mutex::new(HashMap::new())),
            consult: std::sync::OnceLock::new(),
            avatar_hub,
        }
    }

    /// The consult room, once [`set_consult`](Self::set_consult) has run.
    pub(crate) fn consult(&self) -> Option<&Arc<crate::consult::Consult>> {
        self.consult.get()
    }

    /// Install the consult room. A second call is ignored.
    pub(crate) fn set_consult(&self, consult: Arc<crate::consult::Consult>) {
        if self.consult.set(consult).is_err() {
            warn!("consult room already set; ignoring the second one");
        }
    }

    /// Whether `session_id` belongs to an ACP client, and so should be
    /// persisted through `acp_session_store` instead of the `/rpc`
    /// store. Registered by the ACP adapter at `session/new` and on
    /// adopt.
    pub(crate) async fn is_acp(&self, session_id: &str) -> bool {
        self.acp_sessions.lock().await.contains(session_id)
    }

    /// Pick the [`SessionStore`] that owns `session_id`. Autonomous
    /// sessions land in `autonomous/`, device-default sessions in
    /// `device-default/`; everything else (cross-device text sessions,
    /// deferred sessions awaiting their first message) lives in
    /// `cross_device_session_store`'s `rpc/` tree. Falls back to the
    /// cross-device store so newly-`ensure_session`'d files (which
    /// haven't hit disk yet) commit to the right place. See #122.
    ///
    /// Autonomous is checked first because its store is the one whose
    /// files are named by agent-day: a session created by the loop is
    /// found through its store's own path cache and nowhere else, so
    /// asking the device-default store first would strand every append
    /// of an autonomous turn in the cross-device tree.
    pub(crate) fn store_for_session(&self, session_id: &str) -> &Arc<SessionStore> {
        if self
            .autonomous_session_store
            .absolute_path_for(session_id)
            .is_some()
        {
            &self.autonomous_session_store
        } else if self
            .device_default_session_store
            .absolute_path_for(session_id)
            .is_some()
        {
            &self.device_default_session_store
        } else {
            &self.cross_device_session_store
        }
    }

    /// Pin at ingress, retaining only the profile name on the turn. A room's
    /// optional voice override accompanies the pin, never a client parameter.
    async fn pin_session_profile(&self, session_id: &str, declared: Option<&str>, room_id: &str) {
        let profile = self.config.session_profile_name(declared, room_id);
        let voice = self.config.channels().find_map(|(_, room)| {
            (room.room_id == room_id)
                .then_some(room.voice_pipeline.as_ref())
                .flatten()
        });
        // Use the same lock order as voice resolution.
        let mut profiles = self.session_profiles.lock().await;
        let mut overrides = self.session_voice_overrides.lock().await;
        profiles.insert(session_id.to_string(), profile);
        if let Some(voice) = voice {
            overrides.insert(session_id.to_string(), voice.clone());
        } else {
            overrides.remove(session_id);
        }
    }

    /// Provider that should serve the given session. Resolves the
    /// session's pinned session_profile to its `profile`, then to a
    /// concrete provider (with optional refusal fallback). Falls back
    /// to the background provider when no session_profile is pinned.
    pub(crate) async fn provider_for_session(&self, session_id: &str) -> Arc<dyn Provider> {
        let rp_name = self.session_profiles.lock().await.get(session_id).cloned();
        match rp_name.and_then(|n| self.config.session_profile(&n).map(|rp| rp.profile.clone())) {
            Some(profile_name) => self.registry.for_profile(&self.config, &profile_name),
            None => self.registry.background_provider(&self.config),
        }
    }
}

// ---------------------------------------------------------------------------
// JSON-RPC 2.0 types}

// ---------------------------------------------------------------------------
// JSON-RPC 2.0 types
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct JsonRpcRequest {
    #[allow(dead_code)]
    jsonrpc: Option<String>,
    id: Option<Value>,
    method: String,
    params: Option<Value>,
}

fn error_response(id: Value, code: i32, message: &str) -> (StatusCode, axum::Json<Value>) {
    let body = json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": code, "message": message },
    });
    (StatusCode::OK, axum::Json(body))
}

fn notification_event(method: &'static str, params: Value) -> Event {
    let data = json!({
        "jsonrpc": "2.0",
        "method": method,
        "params": params,
    });
    Event::default().data(data.to_string())
}

fn result_event(id: &Value, result: Value) -> Event {
    let data = json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    });
    Event::default().data(data.to_string())
}

fn error_event(id: &Value, code: i32, message: &str) -> Event {
    let data = json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": code, "message": message },
    });
    Event::default().data(data.to_string())
}

// ---------------------------------------------------------------------------
// Router entry point
// ---------------------------------------------------------------------------

/// `addr` is `None` when no HTTP listener is configured (no `[serve]`
/// table and no `--bind`): the agent then serves only its local IPC
/// endpoint and channels, and this waits for shutdown without binding a
/// port — several agents (one per OS user, say) can share a host that way.
///
/// `extra` mounts the ambient audio ingest router (`POST /audio/ingest`,
/// `POST /audio/hello`) alongside `/rpc`, when the subsystem started.
/// It is a plain `Router` — not a field on `ServeState` — because the
/// ingest endpoint owns its own state deliberately: it never starts an
/// LLM turn, so it has no use for the runtime `ServeState` exists to
/// serve. Both routers are already resolved to `Router<()>` via their
/// own `.with_state()` call, which is what makes `.merge` valid here
/// despite the two states having nothing in common.
pub async fn run(
    addr: Option<String>,
    state: Arc<ServeState>,
    extra: Option<axum::Router>,
    shutdown: tokio_util::sync::CancellationToken,
) -> anyhow::Result<()> {
    // Routes are intentionally separated so protocol endpoints can be
    // mounted alongside `/rpc` without colliding with the methods (`chat`,
    // `initialize`, `voice/*`, …) that live here. The A2A protocol
    // endpoints below are mounted unconditionally — the handler refuses
    // requests when `[a2a].enabled = false` so we don't pay a route
    // table conditional but still preserve the opt-in semantic.
    let mut app = Router::new()
        .route("/rpc", post(rpc_post).get(rpc_get))
        .route("/a2a", post(a2a::handle_a2a_post))
        .route("/acp", axum::routing::get(acp::handle_acp_ws))
        .route(
            "/.well-known/agent-card.json",
            axum::routing::get(a2a::handle_agent_card),
        )
        .layer(tower_http::cors::CorsLayer::permissive())
        .with_state(Arc::clone(&state));
    if let Some(extra) = extra {
        app = app.merge(extra);
    }

    spawn_session_residency_log(Arc::clone(&state));
    let Some(addr) = addr else {
        info!("sapphire-agent: HTTP API disabled (no [serve] in config)");
        shutdown.cancelled().await;
        return Ok(());
    };
    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .map_err(|e| anyhow::anyhow!("failed to listen on {addr} (from [serve] or --bind): {e}"))?;
    info!("sapphire-agent: API server listening on http://{addr}");
    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            shutdown.cancelled().await;
            info!("HTTP server shutting down...");
        })
        .await?;
    Ok(())
}

/// What `state.sessions` is holding, for the idle-eviction decision that
/// has not been made yet.
///
/// `largest` is the point: a total cannot distinguish many accumulated
/// sessions from one very long one, and only the first of those is fixed
/// by dropping idle sessions.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct SessionResidency {
    pub sessions: usize,
    pub messages: usize,
    pub text_bytes: usize,
    pub tool_result_bytes: usize,
    /// `(session_id, bytes)` for the heaviest single session.
    pub largest: Option<(String, usize)>,
}

impl ServeState {
    /// Holds `state.sessions` locked for the entire walk below, rather
    /// than cloning the map and computing off the clone. Cloning would
    /// allocate a second full copy of every session's history — exactly
    /// the thing this measurement exists to find out is too big, so a
    /// diagnostic must not be able to double the peak it is diagnosing.
    ///
    /// That is affordable because the walk does no I/O and no `.await`,
    /// and its per-element work is `String::len()`, which is O(1)
    /// (`String` stores its length rather than scanning bytes) — so the
    /// whole pass is linear over memory already resident, run once per
    /// 30-minute sweep. Even a million messages costs a few
    /// milliseconds of contention, twice an hour.
    ///
    /// This reasoning holds only while every per-element step here stays
    /// O(1). If a future field needs to walk bytes or hash content, that
    /// cost is no longer free under the lock and this needs a different
    /// shape (e.g. compute off a clone, or sample instead of scanning
    /// everything).
    pub(crate) async fn session_residency(&self) -> SessionResidency {
        let sessions = self.sessions.lock().await;
        let mut out = SessionResidency {
            sessions: sessions.len(),
            messages: 0,
            text_bytes: 0,
            tool_result_bytes: 0,
            largest: None,
        };
        for (id, history) in sessions.iter() {
            out.messages += history.len();
            let mut this_session = 0usize;
            for msg in history {
                for part in &msg.parts {
                    match part {
                        ContentPart::Text(t) => {
                            out.text_bytes += t.len();
                            this_session += t.len();
                        }
                        ContentPart::ToolResult { content, .. } => {
                            out.tool_result_bytes += content.len();
                            this_session += content.len();
                        }
                        // Tool inputs and images are not what this
                        // measurement is deciding about, and counting
                        // them would blur the two numbers that matter.
                        _ => {}
                    }
                }
            }
            if out.largest.as_ref().is_none_or(|(_, b)| this_session > *b) {
                out.largest = Some((id.clone(), this_session));
            }
        }
        out
    }
}

/// Log what `state.sessions` is holding, every half hour.
///
/// A rolling half-hour from process start, not wall-clock-aligned: the
/// loop just sleeps 1800s and checks again. Debug level — it is input
/// for a design decision (idle eviction), not an operational signal
/// anyone needs at info.
///
/// This timer used to also re-summarise every ACP session that had
/// grown since its last digest, so that summary could be injected into
/// other sessions' system prompts. Both halves are gone: a periodic
/// summary rewrote the system prompt out from under every provider's
/// prompt cache, and the model can now read the same thing on demand
/// through the `session_list` / `session_read` tools.
pub(crate) fn spawn_session_residency_log(state: Arc<ServeState>) {
    tokio::spawn(async move {
        let period = std::time::Duration::from_secs(1800);
        loop {
            tokio::time::sleep(period).await;

            let r = state.session_residency().await;
            debug!(
                "session residency: {} session(s), {} message(s), {} B text, \
                 {} B tool results; largest {}",
                r.sessions,
                r.messages,
                r.text_bytes,
                r.tool_result_bytes,
                match &r.largest {
                    Some((id, bytes)) => format!("{id} at {bytes} B"),
                    None => "none".to_string(),
                }
            );
        }
    });
}

// ---------------------------------------------------------------------------
// POST /rpc  — dispatch JSON-RPC methods
// ---------------------------------------------------------------------------

/// JSON-RPC error code returned when the Authorization header is present
/// but the bearer token does not resolve through `DeviceAuth`. Mirrors
/// `codes::AUTH_REQUIRED` used by `/a2a` so the two protocol
/// surfaces stay symmetrical.
const RPC_AUTH_REQUIRED: i32 = -32001;

async fn rpc_post(
    State(state): State<Arc<ServeState>>,
    headers: HeaderMap,
    Json(req): Json<JsonRpcRequest>,
) -> impl IntoResponse {
    let session_id = headers
        .get("session-id")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());

    let req_id = req.id.clone().unwrap_or(Value::Null);

    // Bearer auth → session_profile reverse lookup. The token IS the
    // profile selector; clients no longer pass `session_profile` in
    // params. Missing/empty bearer → 401 at the HTTP layer (matches
    // /a2a); unknown token → JSON-RPC AUTH_REQUIRED.
    let bearer = match extract_bearer(&headers) {
        Some(b) => b,
        None => {
            return (StatusCode::UNAUTHORIZED, "missing bearer token").into_response();
        }
    };
    let (profile_name, authenticated_device_id) = match state.device_auth.resolve(&bearer).await {
        Ok(r) => (r.session_profile, r.device.id.to_string()),
        Err(crate::device_auth::AuthError::Forbidden) => {
            return (
                StatusCode::FORBIDDEN,
                "this API key's profile is no room profile of this agent",
            )
                .into_response();
        }
        Err(crate::device_auth::AuthError::Refused) => {
            let body = error_response(req_id, RPC_AUTH_REQUIRED, "unknown or revoked bearer token");
            return body.into_response();
        }
    };

    match req.method.as_str() {
        "initialize" => {
            handle_initialize(state, req_id, req.params, session_id, profile_name).await
        }
        "chat" => handle_chat(state, req_id, req.params, session_id).await,
        "list_sessions" => handle_list_sessions(state, req_id).await,
        "get_session" => handle_get_session(state, req_id, session_id).await,
        "voice/config" => handle_voice_config(state, req_id, req.params).await,
        "voice/pipeline_run" => {
            handle_voice_pipeline_run(
                state,
                req_id,
                req.params,
                profile_name,
                authenticated_device_id,
            )
            .await
        }
        "voice/subscribe" => {
            handle_voice_subscribe(
                state,
                req_id,
                req.params,
                profile_name,
                authenticated_device_id,
            )
            .await
        }
        "voice/converse" => {
            handle_voice_converse(state, req_id, req.params, authenticated_device_id).await
        }
        "voice/interrupt" => handle_voice_interrupt(state, req_id, authenticated_device_id).await,
        _ => {
            let body = error_response(req_id, -32601, "Method not found");
            body.into_response()
        }
    }
}

/// Extract a `Bearer <token>` from an `Authorization` header, trimming
/// whitespace.
///
/// Returns `None` when the header is absent, uses another scheme, or
/// carries an empty token — every one of which the endpoints treat as
/// "unauthenticated" rather than "malformed".
///
/// `pub(crate)` so `/rpc`, `/a2a`, `/acp` and
/// `crate::ambient::ingest` share one set of parsing rules rather than
/// each duplicating them.
pub(crate) fn extract_bearer(headers: &HeaderMap) -> Option<String> {
    let value = headers.get(axum::http::header::AUTHORIZATION)?;
    let s = value.to_str().ok()?;
    let token = s
        .strip_prefix("Bearer ")
        .or_else(|| s.strip_prefix("bearer "))?;
    let trimmed = token.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

// ---------------------------------------------------------------------------
// GET /rpc  — Phase 2 placeholder (server→client push)
// ---------------------------------------------------------------------------

async fn rpc_get() -> impl IntoResponse {
    (
        StatusCode::METHOD_NOT_ALLOWED,
        "GET /rpc is reserved for Phase 2 server-initiated tool requests",
    )
}

// ---------------------------------------------------------------------------
// initialize
// ---------------------------------------------------------------------------

async fn handle_initialize(
    state: Arc<ServeState>,
    req_id: Value,
    params: Option<Value>,
    existing_header_session: Option<String>,
    profile_name: String,
) -> axum::response::Response {
    // `session_profile` is no longer accepted as a JSON-RPC param — the
    // bearer token resolved in `rpc_post` is the sole profile selector
    // (mirrors A2A / MCP). `DeviceAuth::resolve` only returns profile
    // names that exist in the config, so no extra validation is needed
    // here.
    let opened = match open_session(
        &state,
        existing_header_session,
        params.as_ref().and_then(|p| p["session_id"].as_str()),
        profile_name,
        params.as_ref().and_then(|p| p.get("device")),
    )
    .await
    {
        Ok(opened) => opened,
        Err((code, message)) => return error_response(req_id, code, message).into_response(),
    };
    let session_id = opened.session_id.clone();

    let body = json!({
        "jsonrpc": "2.0",
        "id": req_id,
        "result": opened.to_json(),
    });

    let mut response = axum::response::Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "application/json")
        .header(
            "session-id",
            HeaderValue::from_str(&session_id).unwrap_or_else(|_| HeaderValue::from_static("")),
        )
        .body(axum::body::Body::from(body.to_string()))
        .unwrap();

    // Also set Session-Id in the response headers (accessible via response)
    response.headers_mut().insert(
        "session-id",
        HeaderValue::from_str(&session_id).unwrap_or_else(|_| HeaderValue::from_static("")),
    );

    response
}

/// A session [`open_session`] resolved or reserved.
pub(crate) struct OpenedSession {
    /// The internal UUID every later call names the session by.
    pub session_id: String,
    /// The 7-char grain-id shown to people. Reserved now for a new session.
    pub public_id: Option<String>,
    pub is_new: bool,
    pub session_profile: String,
}

impl OpenedSession {
    /// The `initialize` result's shape, which the IPC `open` shares.
    pub(crate) fn to_json(&self) -> Value {
        // Keep the legacy wire key for client compatibility.
        let mut result = json!({
            "session_id": self.session_id,
            "is_new": self.is_new,
            "room_profile": self.session_profile,
        });
        if let Some(pub_id) = &self.public_id {
            result["public_id"] = json!(pub_id);
        }
        result
    }
}

/// Open a client session for `/rpc`'s `initialize` and the IPC chat's
/// `open`: resume the one named, or reserve a new one, and pin it to
/// `profile_name`.
///
/// `existing_header_session` is an internal UUID this server issued
/// earlier, trusted as is; `param_id` is a public 7-char grain-id, `"new"`,
/// or absent. `device` is the optional `{name, description}` block a voice
/// client sends. On failure, the JSON-RPC error code and message.
pub(crate) async fn open_session(
    state: &Arc<ServeState>,
    existing_header_session: Option<String>,
    param_id: Option<&str>,
    profile_name: String,
    device: Option<&Value>,
) -> Result<OpenedSession, (i32, &'static str)> {
    // Resolve to an internal UUID session_id.
    // - Session-Id header: already a UUID (internal), use directly.
    // - params.session_id: must be a 7-char grain-id (public) or "new"/absent.
    let resolved: Option<String> = if let Some(uuid) = existing_header_session {
        // Header carries the internal UUID we issued — trust it directly.
        Some(uuid)
    } else {
        let param_id = param_id.filter(|s| *s != "new").map(|s| s.to_string());

        match param_id {
            None => None,
            Some(ref id) if id.len() == 7 => {
                match state.cross_device_session_store.find_by_public_id(id) {
                    Some(uuid) => Some(uuid),
                    None => return Err((-32602, "Session not found")),
                }
            }
            Some(_) => return Err((-32602, "Invalid session id (expected 7-char grain-id)")),
        }
    };

    let (session_id, is_new) = match resolved {
        Some(id) => {
            // Existence only — `load_session` would parse the file,
            // prepend the compaction stub, hydrate every tool result out
            // of the cache, and run `repair_tool_pairing`'s two passes,
            // none of which this needs. `load_session` returns `Some` for
            // any file whose meta line parses, which is exactly what
            // `absolute_path_for` (a `resolve_path` lookup) already
            // answers.
            let exists = state
                .cross_device_session_store
                .absolute_path_for(&id)
                .is_some();
            (id, !exists)
        }
        None => (uuid::Uuid::now_v7().to_string(), true),
    };

    // For brand-new sessions, defer file creation until the first chat arrives.
    // Reserve the public_id now so the client can display it immediately.
    let public_id = if is_new {
        let pid = grain_id::GrainId::random().to_string();
        state
            .pending_sessions
            .lock()
            .await
            .insert(session_id.clone(), pid.clone());
        Some(pid)
    } else {
        // Existing session: load metadata to retrieve the stored public_id
        // and pre-load history into memory.
        let mut sessions = state.sessions.lock().await;
        sessions.entry(session_id.clone()).or_insert_with(|| {
            state
                .cross_device_session_store
                .load_session(&session_id)
                .unwrap_or_default()
        });
        // Look up the public_id from the existing file metadata.
        state
            .cross_device_session_store
            .list_sessions()
            .into_iter()
            .find(|m| m.session_id == session_id)
            .and_then(|m| m.public_id)
    };

    state
        .pin_session_profile(&session_id, Some(&profile_name), "")
        .await;

    // Optional `params.device = { name, description }` from voice
    // clients. We treat `name` as the device handle (e.g.
    // "living-room-speaker") and render the full room name server-side
    // — that way every voice client doesn't have to agree on a template
    // and the agent stays in control of how the metadata is presented.
    if let Some(device) = device {
        let device_name = device
            .get("name")
            .and_then(|v| v.as_str())
            .map(str::to_string);
        let device_description = device
            .get("description")
            .and_then(|v| v.as_str())
            .map(str::to_string);
        if let Some(name) = device_name {
            let room_info = RoomInfo {
                name: format!("voice channel with {name}"),
                description: device_description,
                kind: "voice".to_string(),
            };
            state
                .session_room_metadata
                .lock()
                .await
                .insert(session_id.clone(), room_info);
        }
    }

    Ok(OpenedSession {
        session_id,
        public_id,
        is_new,
        session_profile: profile_name,
    })
}

// ---------------------------------------------------------------------------
// chat  — returns SSE stream
// ---------------------------------------------------------------------------

async fn handle_chat(
    state: Arc<ServeState>,
    req_id: Value,
    params: Option<Value>,
    session_id: Option<String>,
) -> axum::response::Response {
    let session_id = match session_id {
        Some(id) => id,
        None => {
            // No session: return JSON error
            let body = error_response(req_id, -32602, "Missing Session-Id header");
            return body.into_response();
        }
    };

    let content = match params.as_ref().and_then(|p| p["content"].as_str()) {
        Some(c) => c.to_string(),
        None => {
            let body = error_response(req_id, -32602, "Missing params.content");
            return body.into_response();
        }
    };

    // Clients may opt into out-of-band TTS by setting
    // `modalities: ["text", "audio"]`. Default = text-only (existing
    // behaviour preserved for the CLI REPL / one-shot / channel paths).
    // Unknown modality strings are silently dropped — additive future
    // modalities won't break older clients that don't recognise them.
    let want_audio = params
        .as_ref()
        .and_then(|p| p.get("modalities"))
        .and_then(|v| v.as_array())
        .map(|arr| arr.iter().any(|m| m.as_str() == Some("audio")))
        .unwrap_or(false);

    let (tx, rx) = mpsc::channel::<Result<Event, Infallible>>(32);

    // Spawn the turn processor
    tokio::spawn(async move {
        run_turn(state, session_id, content, want_audio, req_id, tx).await;
    });

    let stream = ReceiverStream::new(rx);
    Sse::new(stream)
        .keep_alive(KeepAlive::new().interval(std::time::Duration::from_secs(15)))
        .into_response()
}

// ---------------------------------------------------------------------------
// list_sessions
// ---------------------------------------------------------------------------

async fn handle_list_sessions(state: Arc<ServeState>, req_id: Value) -> axum::response::Response {
    let body = json!({
        "jsonrpc": "2.0",
        "id": req_id,
        "result": { "sessions": session_list(&state) },
    });
    (StatusCode::OK, axum::Json(body)).into_response()
}

/// The client sessions `list_sessions` and the IPC chat's `sessions` show.
pub(crate) fn session_list(state: &ServeState) -> Vec<Value> {
    let metas = state.cross_device_session_store.list_sessions();
    metas
        .into_iter()
        .map(|m| {
            let mut v = json!({
                "session_id": m.session_id,
                "created_at": m.created_at,
            });
            if let Some(pub_id) = m.public_id {
                v["public_id"] = json!(pub_id);
            }
            if let Some(title) = m.title {
                v["title"] = json!(title);
            }
            v
        })
        .collect()
}

// ---------------------------------------------------------------------------
// get_session  — returns stored messages for the current session
// ---------------------------------------------------------------------------

async fn handle_get_session(
    state: Arc<ServeState>,
    req_id: Value,
    session_id: Option<String>,
) -> axum::response::Response {
    let session_id = match session_id {
        Some(id) => id,
        None => {
            let body = error_response(req_id, -32602, "Missing Session-Id header");
            return body.into_response();
        }
    };

    let body = json!({
        "jsonrpc": "2.0",
        "id": req_id,
        "result": { "messages": session_history(&state, &session_id) },
    });
    (StatusCode::OK, axum::Json(body)).into_response()
}

/// A session's stored messages, as `get_session` and the IPC chat's
/// `history` hand them back.
pub(crate) fn session_history(state: &ServeState, session_id: &str) -> Vec<Value> {
    // `load_session` is the model's view — a compaction checkpoint trims
    // covered messages and prefixes a synthetic summary stub the client
    // never sent. This endpoint hands the record back to the client that
    // wrote it, so it must read the untrimmed, unsummarised record instead.
    let messages = state
        .store_for_session(session_id)
        .load_session_full(session_id)
        .map(|(messages, _summary)| messages)
        .unwrap_or_default();

    messages
        .iter()
        .map(|m| {
            let role = match m.role {
                crate::provider::Role::User => "user",
                crate::provider::Role::Assistant => "assistant",
            };
            let parts: Vec<Value> = m
                .parts
                .iter()
                .map(|p| match p {
                    ContentPart::Text(t) => json!({ "type": "text", "text": t }),
                    ContentPart::Image { media_type, .. } => {
                        // Image bytes are not exposed via the RPC listing; surface a marker only.
                        json!({ "type": "image", "media_type": media_type })
                    }
                    ContentPart::ImageRef { media_type, sha256 } => {
                        // Same shape as Image, with the cache key surfaced so
                        // a caller can later fetch the bytes out of band.
                        json!({ "type": "image", "media_type": media_type, "sha256": sha256 })
                    }
                    ContentPart::ToolUse { id, name, input } => {
                        json!({ "type": "tool_use", "id": id, "name": name, "input": input })
                    }
                    ContentPart::ToolUseRef { id, name, sha256 } => {
                        // Same shape as tool_use, with the cache key
                        // surfaced instead of arguments a caller cannot
                        // be handed from a listing anyway.
                        json!({ "type": "tool_use", "id": id, "name": name, "sha256": sha256 })
                    }
                    ContentPart::ToolResult { tool_use_id, content } => {
                        json!({ "type": "tool_result", "tool_use_id": tool_use_id, "content": content })
                    }
                    ContentPart::ToolResultRef { tool_use_id, sha256 } => {
                        // Same shape as tool_result, with the cache key
                        // surfaced instead of content a caller cannot be
                        // handed from a listing anyway.
                        json!({ "type": "tool_result", "tool_use_id": tool_use_id, "sha256": sha256 })
                    }
                })
                .collect();
            json!({ "role": role, "parts": parts })
        })
        .collect()
}

// ---------------------------------------------------------------------------
// voice/pipeline_run  — STT → LLM turn → TTS, streamed via SSE
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// voice/config — return the session_profile's wake-word + (future)
// per-session voice settings so satellites can self-configure
// ---------------------------------------------------------------------------

async fn handle_voice_config(
    state: Arc<ServeState>,
    req_id: Value,
    _params: Option<Value>,
) -> axum::response::Response {
    use base64::Engine as _;
    use sha2::{Digest, Sha256};

    // Wake-word config is global — the same Saphina (or whatever)
    // greets the user across every session_profile. `params` is reserved
    // for a future per-profile override but currently unused.
    let mut result = json!({});
    if let Some(path_str) = &state.config.voice.wake_word_model {
        let expanded = shellexpand::tilde(path_str).into_owned();
        match std::fs::read(&expanded) {
            Ok(bytes) => {
                let mut hasher = Sha256::new();
                hasher.update(&bytes);
                let hash = hasher.finalize();
                use std::fmt::Write;
                let mut sha = String::with_capacity(64);
                for b in hash.iter() {
                    let _ = write!(&mut sha, "{b:02x}");
                }
                let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
                let filename = std::path::Path::new(&expanded)
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("wake.onnx")
                    .to_string();
                result["wake_word_model"] = json!({
                    "format": "onnx_inline",
                    "filename": filename,
                    "sha256": sha,
                    "data_b64": b64,
                });
            }
            Err(e) => {
                error!("voice/config: failed to read openWakeWord model '{expanded}': {e}");
                let body = error_response(
                    req_id,
                    -32603,
                    &format!("voice.wake_word_model '{expanded}' could not be read: {e}"),
                );
                return body.into_response();
            }
        }
    }

    let body = json!({
        "jsonrpc": "2.0",
        "id": req_id,
        "result": result,
    });
    (StatusCode::OK, axum::Json(body)).into_response()
}

async fn handle_voice_pipeline_run(
    state: Arc<ServeState>,
    req_id: Value,
    params: Option<Value>,
    session_profile: String,
    authenticated_device_id: String,
) -> axum::response::Response {
    if state.voice.is_none() {
        let body = error_response(
            req_id,
            -32601,
            "voice/pipeline_run unavailable: no STT/TTS providers configured",
        );
        return body.into_response();
    }

    let params = params.unwrap_or(Value::Null);
    let audio_b64 = match params["audio"].as_str() {
        Some(s) => s.to_string(),
        None => {
            let body = error_response(req_id, -32602, "Missing params.audio (base64 PCM)");
            return body.into_response();
        }
    };
    let device_id = match params["device_id"].as_str() {
        Some(s) => s.to_string(),
        None => {
            let body = error_response(req_id, -32602, "Missing params.device_id");
            return body.into_response();
        }
    };
    // The client-supplied `device_id` is only ever used to key sessions and
    // the voice-push registry — it is never itself an auth check. Without
    // this comparison, an authenticated client could claim another device's
    // id and read/write that device's session or displace its push channel
    // (`voice_subscribers` is keyed on `device_id` alone). `DeviceAuth`
    // already established which device this bearer token belongs to; hold
    // it to that.
    if device_id != authenticated_device_id {
        let body = error_response(
            req_id,
            -32602,
            "params.device_id does not match the authenticated device",
        );
        return body.into_response();
    }
    // `session_profile` comes from the bearer token resolved in
    // `rpc_post`; clients no longer pass it as a param.
    let language = params["language"].as_str().map(|s| s.to_string());

    // Resolve / lazily-create the device-default session for this
    // `(device_id, session_profile)` pair under that profile's memory
    // namespace. Daily rotation falls out naturally: a satellite
    // reconnecting after the day boundary finds yesterday's file as
    // "not in today's window" and a fresh UUID file is opened. See #122.
    let namespace = state
        .config
        .namespace_for_session_profile(&session_profile)
        .to_string();
    let session_id = match state
        .device_default_session_store
        .find_or_create_for_device(
            &device_id,
            &session_profile,
            &namespace,
            state.config.day_boundary_hour,
        ) {
        Ok(id) => id,
        Err(e) => {
            let body = error_response(
                req_id,
                -32603,
                &format!("failed to resolve device-default session: {e}"),
            );
            return body.into_response();
        }
    };
    state
        .pin_session_profile(&session_id, Some(&session_profile), "")
        .await;

    // Same `device` block accepted by `initialize` — refreshed on every
    // pipeline_run so satellites can update their description without a
    // separate handshake. Treated as room metadata for the session.
    if let Some(device) = params.get("device") {
        let device_name = device
            .get("name")
            .and_then(|v| v.as_str())
            .map(str::to_string);
        let device_description = device
            .get("description")
            .and_then(|v| v.as_str())
            .map(str::to_string);
        if let Some(name) = device_name {
            let room_info = RoomInfo {
                name: format!("voice channel with {name}"),
                description: device_description,
                kind: "voice".to_string(),
            };
            state
                .session_room_metadata
                .lock()
                .await
                .insert(session_id.clone(), room_info);
        }
    }

    let (tx, rx) = mpsc::channel::<Result<Event, Infallible>>(64);

    let device_id_for_timer = device_id.clone();
    tokio::spawn(async move {
        run_voice_turn(
            state,
            session_id,
            audio_b64,
            language,
            req_id,
            tx,
            Some(device_id_for_timer),
        )
        .await;
    });

    let stream = ReceiverStream::new(rx);
    Sse::new(stream)
        .keep_alive(KeepAlive::new().interval(std::time::Duration::from_secs(15)))
        .into_response()
}

// ---------------------------------------------------------------------------
// voice/subscribe — long-lived SSE for server→satellite voice pushes
// ---------------------------------------------------------------------------

async fn handle_voice_subscribe(
    state: Arc<ServeState>,
    req_id: Value,
    params: Option<Value>,
    session_profile: String,
    authenticated_device_id: String,
) -> axum::response::Response {
    let params = params.unwrap_or(Value::Null);
    let device_id = match params["device_id"].as_str() {
        Some(s) => s.to_string(),
        None => {
            let body = error_response(req_id, -32602, "Missing params.device_id");
            return body.into_response();
        }
    };
    // See the identical check in `handle_voice_pipeline_run`: without it, an
    // authenticated client could claim another device's id and displace its
    // push channel, since `voice_subscribers` is keyed on `device_id` alone.
    if device_id != authenticated_device_id {
        let body = error_response(
            req_id,
            -32602,
            "params.device_id does not match the authenticated device",
        );
        return body.into_response();
    }
    // `session_profile` comes from the bearer token resolved in
    // `rpc_post`; clients no longer pass it as a param.
    let converse = params["converse"].as_bool().unwrap_or(false);
    let avatar = match params.get("avatar").filter(|v| !v.is_null()) {
        None => None,
        Some(v) => match serde_json::from_value::<sapphire_agent_core::AvatarCaps>(v.clone()) {
            Ok(caps) => Some(caps),
            Err(e) => {
                let body = error_response(req_id, -32602, &format!("Invalid params.avatar: {e}"));
                return body.into_response();
            }
        },
    };

    // Replace any prior subscription for this device (typical case:
    // the same satellite reconnects after a brief network blip). The
    // old sender is dropped; its writer task exits on the first
    // failed send. The session_profile may also have changed across
    // reconnect, so the freshest value wins — that's the satellite's
    // current binding.
    let (push_tx, push_rx) = mpsc::channel::<crate::voice::VoicePushItem>(32);
    let replaced = {
        let mut subs = state.voice_subscribers.lock().await;
        subs.insert(
            device_id.clone(),
            VoiceSubscriber {
                session_profile: session_profile.clone(),
                tx: push_tx,
                converse,
                avatar,
            },
        )
        .is_some()
    };
    if replaced {
        // The old subscription's cleanup will find this one open and
        // leave it alone, so the old conversation and queue end here: a
        // reconnect starts idle, whatever it now declares.
        state.converse_hub.device_gone(&device_id).await;
    }
    info!(
        "voice/subscribe: registered (device={device_id}, session_profile={session_profile}, converse={converse})"
    );

    let (sse_tx, sse_rx) = mpsc::channel::<Result<Event, Infallible>>(32);
    let cleanup_state = Arc::clone(&state);
    let cleanup_device = device_id.clone();
    tokio::spawn(async move {
        translate_voice_pushes(push_rx, sse_tx).await;
        // SSE writer exited (satellite disconnected or push channel
        // closed). Remove the subscriber entry — but only if it still
        // points at our (now-dropped) sender, since a subsequent
        // reconnect may have already replaced it.
        let removed = {
            let mut subs = cleanup_state.voice_subscribers.lock().await;
            if subs
                .get(&cleanup_device)
                .map(|sub| sub.tx.is_closed())
                .unwrap_or(false)
            {
                subs.remove(&cleanup_device)
            } else {
                None
            }
        };
        if let Some(sub) = removed {
            info!(
                "voice/subscribe: unregistered (device={cleanup_device}, session_profile={})",
                sub.session_profile
            );
            // Its queue and conversation went with it; a reconnect
            // starts idle.
            cleanup_state
                .converse_hub
                .device_gone(&cleanup_device)
                .await;
        }
    });

    let stream = ReceiverStream::new(sse_rx);
    Sse::new(stream)
        .keep_alive(KeepAlive::new().interval(std::time::Duration::from_secs(15)))
        .into_response()
}

// ---------------------------------------------------------------------------
// voice/converse, voice/interrupt — the device's own say over a conversation
// ---------------------------------------------------------------------------

/// Why `device_id` may not drive a conversation, as the JSON-RPC error to
/// answer with: conversation is off for the whole server, or the device
/// holds no `converse: true` subscription.
async fn converse_refusal(
    state: &ServeState,
    req_id: &Value,
    device_id: &str,
) -> Option<axum::response::Response> {
    if !state.config.ambient.conversation_enabled() {
        return Some(
            error_response(req_id.clone(), -32602, "conversation is not enabled").into_response(),
        );
    }
    let converses = state
        .voice_subscribers
        .lock()
        .await
        .get(device_id)
        .is_some_and(|sub| sub.converse);
    if !converses {
        return Some(
            error_response(
                req_id.clone(),
                -32602,
                "device has no converse subscription",
            )
            .into_response(),
        );
    }
    None
}

fn rpc_result(id: Value, result: Value) -> axum::response::Response {
    axum::Json(json!({ "jsonrpc": "2.0", "id": id, "result": result })).into_response()
}

/// `voice/converse {action: "start" | "stop"}`: the device opens or closes
/// a conversation itself (a button, a gesture) instead of by voice.
async fn handle_voice_converse(
    state: Arc<ServeState>,
    req_id: Value,
    params: Option<Value>,
    authenticated_device_id: String,
) -> axum::response::Response {
    if let Some(refusal) = converse_refusal(&state, &req_id, &authenticated_device_id).await {
        return refusal;
    }
    let start = match params.as_ref().and_then(|p| p["action"].as_str()) {
        Some("start") => true,
        Some("stop") => false,
        _ => {
            return error_response(
                req_id,
                -32602,
                "params.action must be \"start\" or \"stop\"",
            )
            .into_response();
        }
    };
    // Idempotent; `lib.rs` binds it too, but the hub is useless unbound.
    state.converse_hub.bind(Arc::downgrade(&state));
    state
        .converse_hub
        .converse(&authenticated_device_id, start)
        .await;
    rpc_result(req_id, json!({}))
}

/// `voice/interrupt`: stop the turn the device is speaking, leaving
/// anything queued behind it. `interrupted` says whether one was running.
async fn handle_voice_interrupt(
    state: Arc<ServeState>,
    req_id: Value,
    authenticated_device_id: String,
) -> axum::response::Response {
    if let Some(refusal) = converse_refusal(&state, &req_id, &authenticated_device_id).await {
        return refusal;
    }
    state.converse_hub.bind(Arc::downgrade(&state));
    let interrupted = state.converse_hub.interrupt(&authenticated_device_id).await;
    rpc_result(req_id, json!({ "interrupted": interrupted }))
}

/// Forward [`VoicePushItem`]s from the per-subscriber mpsc channel into
/// SSE notification events. Exits when either the push channel closes
/// (server cleanup) or the SSE channel closes (client disconnect).
async fn translate_voice_pushes(
    mut push_rx: mpsc::Receiver<crate::voice::VoicePushItem>,
    sse_tx: mpsc::Sender<Result<Event, Infallible>>,
) {
    use base64::Engine;
    while let Some(item) = push_rx.recv().await {
        let evt = match item {
            crate::voice::VoicePushItem::Start { task } => {
                let mut params = json!({"kind": "push_start"});
                if let Some(t) = task {
                    params["task"] = json!(t);
                }
                notification_event("notifications/voice_push", params)
            }
            crate::voice::VoicePushItem::AssistantText(text) => notification_event(
                "notifications/voice_push",
                json!({"kind": "assistant_text", "text": text}),
            ),
            crate::voice::VoicePushItem::AudioChunk(pcm) => {
                let bytes: Vec<u8> = pcm.iter().flat_map(|s| s.to_le_bytes()).collect();
                let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
                notification_event(
                    "notifications/voice_push",
                    json!({"kind": "audio_chunk", "data": b64}),
                )
            }
            crate::voice::VoicePushItem::Done => {
                notification_event("notifications/voice_push", json!({"kind": "push_done"}))
            }
            crate::voice::VoicePushItem::Error(message) => notification_event(
                "notifications/voice_push",
                json!({"kind": "error", "message": message}),
            ),
            crate::voice::VoicePushItem::ConversationStarted => notification_event(
                "notifications/voice_push",
                json!({"kind": "conversation_started"}),
            ),
            crate::voice::VoicePushItem::ConversationEnded => notification_event(
                "notifications/voice_push",
                json!({"kind": "conversation_ended"}),
            ),
            crate::voice::VoicePushItem::Wake => {
                notification_event("notifications/voice_push", json!({"kind": "wake"}))
            }
            crate::voice::VoicePushItem::Thinking => {
                notification_event("notifications/voice_push", json!({"kind": "thinking"}))
            }
            crate::voice::VoicePushItem::Expression { name, intensity } => notification_event(
                "notifications/voice_push",
                json!({"kind": "expression", "name": name, "intensity": intensity}),
            ),
        };
        if sse_tx.send(Ok(evt)).await.is_err() {
            break;
        }
    }
}

async fn run_voice_turn(
    state: Arc<ServeState>,
    session_id: String,
    audio_b64: String,
    language: Option<String>,
    req_id: Value,
    tx: mpsc::Sender<Result<Event, Infallible>>,
    device_id: Option<String>,
) {
    use base64::Engine;

    let send = |evt: Event| {
        let tx = tx.clone();
        async move {
            let _ = tx.send(Ok(evt)).await;
        }
    };

    // Resolve voice pipeline (need STT here; from_text resolves TTS again).
    let pipeline = match resolve_voice_pipeline(&state, &session_id).await {
        Ok(p) => p,
        Err(VoicePipelineLookup::NoVoice) => {
            send(error_event(
                &req_id,
                -32601,
                "voice/pipeline_run unavailable: no STT/TTS providers configured",
            ))
            .await;
            return;
        }
        Err(VoicePipelineLookup::NotConfigured) => {
            send(error_event(
                &req_id,
                -32602,
                "Session's session_profile has no voice_pipeline configured",
            ))
            .await;
            return;
        }
    };
    let voice_registry = state.voice.as_ref().expect("checked above").clone();
    let stt = match voice_registry.stt(&pipeline.stt_provider) {
        Some(p) => p,
        None => {
            send(error_event(
                &req_id,
                -32603,
                &format!("stt_provider '{}' not instantiated", pipeline.stt_provider),
            ))
            .await;
            return;
        }
    };

    // Decode audio.
    let audio_bytes = match base64::engine::general_purpose::STANDARD.decode(audio_b64.as_bytes()) {
        Ok(b) => b,
        Err(e) => {
            send(error_event(
                &req_id,
                -32602,
                &format!("Invalid base64 audio: {e}"),
            ))
            .await;
            return;
        }
    };
    if audio_bytes.len() % 2 != 0 {
        send(error_event(
            &req_id,
            -32602,
            "Audio byte length is not a multiple of 2 (expected s16le)",
        ))
        .await;
        return;
    }
    let pcm: Vec<i16> = audio_bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| i16::from_le_bytes([c[0], c[1]]))
        .collect();

    // Stage: STT
    info!(
        "voice/pipeline_run: STT via '{}' ({} samples, lang={:?})",
        stt.name(),
        pcm.len(),
        language.as_deref().or(pipeline.language.as_deref()),
    );
    send(notification_event(
        "notifications/progress",
        json!({"kind": "stage", "stage": "stt", "status": "start"}),
    ))
    .await;
    let lang = language.as_deref().or(pipeline.language.as_deref());
    let transcript = match stt.transcribe(&pcm, lang).await {
        Ok(t) => t,
        Err(e) => {
            error!("STT failed: {e:#}");
            send(error_event(&req_id, -32603, &format!("STT failed: {e}"))).await;
            return;
        }
    };
    send(notification_event(
        "notifications/progress",
        json!({"kind": "stt_final", "text": transcript}),
    ))
    .await;
    send(notification_event(
        "notifications/progress",
        json!({"kind": "stage", "stage": "stt", "status": "end"}),
    ))
    .await;

    // Hand off to the from-text path for everything past STT.
    run_voice_turn_from_text_sse(state, session_id, transcript, req_id, tx, device_id).await;
}

/// Voice pipeline failure when looking up the per-session config.
enum VoicePipelineLookup {
    NoVoice,
    NotConfigured,
}

async fn resolve_voice_pipeline(
    state: &Arc<ServeState>,
    session_id: &str,
) -> Result<crate::config::VoicePipelineConfig, VoicePipelineLookup> {
    if state.voice.is_none() {
        return Err(VoicePipelineLookup::NoVoice);
    }
    let profiles = state.session_profiles.lock().await;
    let overrides = state.session_voice_overrides.lock().await;
    let pipeline = match overrides.get(session_id) {
        Some(name) => state.config.voice_pipelines.get(name),
        None => profiles
            .get(session_id)
            .and_then(|name| state.config.voice_pipeline_for_session_profile(name)),
    };
    pipeline.cloned().ok_or(VoicePipelineLookup::NotConfigured)
}

/// LLM turn + TTS streaming, with progress emitted as SSE notifications
/// for the original `voice/pipeline_run` caller. The final JSON-RPC
/// result event ends the stream.
async fn run_voice_turn_from_text_sse(
    state: Arc<ServeState>,
    session_id: String,
    user_text: String,
    req_id: Value,
    tx: mpsc::Sender<Result<Event, Infallible>>,
    device_id: Option<String>,
) {
    use base64::Engine;

    let send = |evt: Event| {
        let tx = tx.clone();
        async move {
            let _ = tx.send(Ok(evt)).await;
        }
    };

    let pipeline = match resolve_voice_pipeline(&state, &session_id).await {
        Ok(p) => p,
        Err(VoicePipelineLookup::NoVoice) => {
            send(error_event(
                &req_id,
                -32601,
                "voice unavailable: no STT/TTS providers configured",
            ))
            .await;
            return;
        }
        Err(VoicePipelineLookup::NotConfigured) => {
            send(error_event(
                &req_id,
                -32602,
                "Session's session_profile has no voice_pipeline configured",
            ))
            .await;
            return;
        }
    };
    let voice_registry = state.voice.as_ref().expect("checked above").clone();
    let tts = match voice_registry.tts(&pipeline.tts_provider) {
        Some(p) => p,
        None => {
            send(error_event(
                &req_id,
                -32603,
                &format!("tts_provider '{}' not instantiated", pipeline.tts_provider),
            ))
            .await;
            return;
        }
    };

    // Stage: LLM (intent)
    send(notification_event(
        "notifications/progress",
        json!({"kind": "stage", "stage": "intent", "status": "start"}),
    ))
    .await;
    let outcome = run_llm_turn(
        Arc::clone(&state),
        session_id.clone(),
        ChatMessage::user_voice(&user_text),
        Arc::new(SseProgress::new(tx.clone(), req_id.clone())),
        device_id
            .clone()
            .map(|d| crate::timer::TimerOrigin::Voice { device_id: d }),
    )
    .await;
    send(notification_event(
        "notifications/progress",
        json!({"kind": "stage", "stage": "intent", "status": "end"}),
    ))
    .await;
    let reply_text = match outcome.text {
        Some(t) => t,
        None => {
            // run_llm_turn already emitted a provider error_event.
            return;
        }
    };
    send(notification_event(
        "notifications/progress",
        json!({"kind": "assistant_text", "text": reply_text}),
    ))
    .await;

    // Stage: TTS
    info!(
        "voice/pipeline_run: TTS via '{}' ({} chars)",
        tts.name(),
        reply_text.len(),
    );
    send(notification_event(
        "notifications/progress",
        json!({"kind": "stage", "stage": "tts", "status": "start"}),
    ))
    .await;
    let (pcm_tx, mut pcm_rx) = mpsc::channel::<Vec<i16>>(32);
    let reply_for_tts = reply_text.clone();
    let synth_handle =
        tokio::spawn(async move { tts.synthesize_stream(&reply_for_tts, pcm_tx).await });
    let mut chunks_emitted = 0usize;
    while let Some(chunk) = pcm_rx.recv().await {
        let bytes: Vec<u8> = chunk.iter().flat_map(|s| s.to_le_bytes()).collect();
        let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
        send(notification_event(
            "notifications/progress",
            json!({"kind": "audio_chunk", "data": b64}),
        ))
        .await;
        chunks_emitted += 1;
    }
    // Surface TTS failures to the client — without this the satellite
    // saw a silent "no audio_chunks" stream and assumed playback was
    // empty, which looked like a text-only reply.
    match synth_handle.await {
        Ok(Ok(())) => {
            if chunks_emitted == 0 {
                warn!(
                    "TTS returned no audio chunks (provider: {})",
                    pipeline.tts_provider
                );
                send(error_event(
                    &req_id,
                    -32603,
                    &format!(
                        "TTS provider '{}' produced no audio (check fn_name / payload / audio_field)",
                        pipeline.tts_provider
                    ),
                ))
                .await;
                return;
            }
        }
        Ok(Err(e)) => {
            error!("TTS synthesis error: {e:#}");
            send(error_event(
                &req_id,
                -32603,
                &format!("TTS synthesis failed: {e:#}"),
            ))
            .await;
            return;
        }
        Err(join_err) => {
            error!("TTS task panicked: {join_err}");
            send(error_event(
                &req_id,
                -32603,
                &format!("TTS task panicked: {join_err}"),
            ))
            .await;
            return;
        }
    }
    send(notification_event(
        "notifications/progress",
        json!({"kind": "stage", "stage": "tts", "status": "end"}),
    ))
    .await;

    // Final result: transcript + reply text. Audio was streamed via
    // progress events; no need to duplicate it here.
    send(result_event(
        &req_id,
        json!({
            "transcript": user_text,
            "assistant_text": reply_text,
        }),
    ))
    .await;

    // Title generation on first turn — same as run_turn.
    if outcome.was_first_turn {
        let state2 = Arc::clone(&state);
        let sid = session_id.clone();
        let reply = reply_text.clone();
        tokio::spawn(async move {
            let p = state2.provider_for_session(&sid).await;
            if let Some(title) = generate_session_title(&*p, &user_text, &reply).await {
                let result = if state2.is_acp(&sid).await {
                    state2.acp_session_store.append_title(&sid, &title)
                } else {
                    state2.store_for_session(&sid).set_title(&sid, &title)
                };
                if let Err(e) = result {
                    warn!("Failed to store session title: {e}");
                }
            }
        });
    }
}

/// Failure modes for [`push_voice_text_to_subscriber`]. `Offline` lets
/// the heartbeat caller decide whether to fall back to a chat room.
pub enum VoicePushError {
    /// The server has no `[stt_provider.*]` / `[tts_provider.*]` blocks
    /// configured at all — voice push is fundamentally unavailable.
    NoVoice,
    /// The session_profile is unknown or has no `voice_pipeline` set.
    NotConfigured,
    /// No satellite is currently subscribed for this `(device_id,
    /// session_profile)` pair. Caller should fall back to chat if the
    /// heartbeat task has a `room_id`, or log and skip otherwise.
    Offline,
    /// Any other failure (TTS, LLM, etc.) surfaced for logging.
    Other(String),
}

/// Server-initiated voice push: run the LLM turn against the voice
/// session bound to `device_id` and stream the TTS audio to the
/// satellite subscribed via `voice/subscribe`. The turn queues behind
/// whatever the device is already doing (see [`converse_hub`]);
/// [`device_turn::run_device_turn`] does the work.
///
/// `task_name` becomes the heartbeat task identifier echoed in the
/// `PushStart` event so the satellite can label notifications.
pub(crate) async fn push_voice_text_to_subscriber(
    state: Arc<ServeState>,
    device_id: String,
    task_name: Option<String>,
    user_text: String,
    task_profile: Option<String>,
) -> Result<(), VoicePushError> {
    let hub = Arc::clone(&state.converse_hub);
    hub.bind(Arc::downgrade(&state));
    drop(state);
    hub.push(
        device_id,
        device_turn::TurnInput::Push {
            task_name,
            user_text,
            task_profile,
        },
    )
    .await
    .map(|_| ())
}

// ---------------------------------------------------------------------------
// Turn processing (tool-calling loop)
// ---------------------------------------------------------------------------

/// Rewrite a user-role message so the model sees the input modality.
/// Voice transcripts are prefixed with `[voice input]` (English, since
/// the model is more reliable with English meta-tags) so the assistant
/// can treat the body as STT output rather than typed text. Text and
/// modality-less messages pass through unchanged.
fn apply_input_kind_label(mut msg: ChatMessage) -> ChatMessage {
    let prefix = match &msg.input_kind {
        Some(UserInputKind::Voice) => "[voice input]\n",
        _ => return msg,
    };
    for part in msg.parts.iter_mut() {
        if let ContentPart::Text(s) = part {
            *s = format!("{prefix}{s}");
            return msg;
        }
    }
    msg.parts
        .insert(0, ContentPart::Text(prefix.trim_end().to_string()));
    msg
}

/// Who an autonomous turn's `ask_human` question is on behalf of.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ConsultIdentity {
    /// The task's name, shown at the head of the post.
    pub task: String,
    /// The session the answer is delivered to.
    pub owner_session: String,
    /// The background subagent's handle, when a child asks.
    pub asked_by: Option<String>,
}

/// Where a turn reports its per-tool progress — and who it asks before
/// running a tool the policy wants asked about.
///
/// `run_llm_turn` is the shared executor behind `/rpc`, the voice pipeline,
/// A2A and the ACP endpoint — but each caller wants its
/// `tool_start`/`tool_end`/error notifications shaped differently: `/rpc`
/// and voice relay them as JSON-RPC notifications over SSE, ACP sends them
/// as `session/update` notifications instead, and some callers (voice
/// heartbeats, A2A) don't surface intermediate progress at all. Putting
/// reporting behind this trait keeps the turn executor itself agnostic to
/// which of those shapes (if any) is listening.
///
/// Named `TurnHost` rather than `TurnProgress` because of the second
/// job: `origin` and `approve` ask rather than report. Both carry
/// defaults, so a transport with no way to reach a human implements
/// neither and keeps behaving exactly as it did.
#[async_trait::async_trait]
pub(crate) trait TurnHost: Send + Sync {
    /// Tools the ACP client provided for this session (`acp__…`).
    /// `None` everywhere else.
    ///
    /// Synchronous on purpose: whatever has to be awaited to build the set
    /// is awaited before the host is constructed. A main turn merges these
    /// into its tool list and runs them; a subagent's loop never asks.
    fn session_tools(&self) -> Option<Arc<crate::tools::ToolSet>> {
        None
    }

    /// A tool call is about to run, carrying the arguments the model
    /// asked for.
    ///
    /// `input` is the provider's own [`crate::provider::ToolCall::input`],
    /// threaded through so a transport that can show details has them at
    /// hand — ACP reports it as the tool call's `rawInput`. Transports
    /// with no such field (the SSE `{id, name}` shape) ignore it.
    async fn tool_start(&self, id: &str, name: &str, input: &Value);
    async fn tool_end(&self, id: &str, name: &str);
    async fn turn_error(&self, message: &str);

    /// One piece of the model's prose, as soon as the round that produced
    /// it is done.
    ///
    /// Default no-op, and that default is load-bearing: `/rpc`, `/a2a` and
    /// the voice pipeline read the turn's whole reply from
    /// `LlmTurnOutcome::text` and are correct as they are. TTS in
    /// particular must not be handed a turn in pieces — it would speak the
    /// narration between tool calls as if it were the answer.
    ///
    /// Called for every non-empty text a round produces, including the
    /// final tool-less one, so a host that implements this sees the
    /// turn's prose in order and needs nothing from `outcome.text`.
    /// `SubagentHost` deliberately does *not* forward it — see
    /// its doc.
    async fn message_chunk(&self, _text: &str) {}

    /// Which round budget this turn is judged by. See [`RoundBudget`].
    ///
    /// `Unattended` by default, which is the safe direction: a host that
    /// forgets to answer gets the bounded budget, not the unbounded one.
    fn round_budget(&self) -> RoundBudget {
        RoundBudget::Unattended
    }

    /// The origin and session profile used to resolve this turn's permissions.
    ///
    /// Defaults to unattended with the default session profile: `/rpc`, `/a2a`
    /// and voice have no UI to ask through. The profile's group grants and
    /// host switches still apply. The heartbeat's chat leg uses the channel
    /// loop instead and does not use `TurnHost`.
    fn origin(&self) -> crate::tools::policy::Origin {
        crate::tools::policy::Origin::Unattended {
            session_profile: "default".into(),
        }
    }

    /// The ingress-resolved binding for this turn, when the host carries one.
    /// ACP uses its connection pin; unattended tasks use their declaration.
    fn session_profile_override(&self) -> Option<String> {
        match self.origin() {
            crate::tools::policy::Origin::Acp {
                session_profile, ..
            }
            | crate::tools::policy::Origin::Channel { session_profile } => Some(session_profile),
            crate::tools::policy::Origin::Unattended { .. } => None,
        }
    }

    /// The editor on the other end, when there is one.
    ///
    /// `None` by default: `/rpc`, `/a2a`, Matrix, Discord and the voice
    /// pipeline have no client machine to reach. The client-side tools
    /// read this through a task-local and refuse when it is absent, so
    /// a default of `None` is what keeps them ACP-only.
    fn acp_client(&self) -> Option<Arc<dyn crate::tools::acp_client::AcpClient>> {
        None
    }

    /// The session's working directory, when this turn has one: ACP
    /// sessions carry the `cwd` the editor sent in `session/new` (or
    /// `load`/`resume`). `run_llm_turn` passes it to
    /// `Workspace::build_system_prompt`, which injects it into the system
    /// prompt verbatim — verbatim on purpose: the path names a location on
    /// the *client's* machine, so this server can neither resolve nor
    /// validate it.
    ///
    /// `None` by default: `/rpc`, `/a2a`, Matrix, Discord and the voice
    /// pipeline have no client working directory to inject.
    fn cwd(&self) -> Option<String> {
        None
    }

    /// The editor's declared file-system capabilities for this turn, as
    /// `(read, write)`. A client can implement `fs/read_text_file`
    /// without `fs/write_text_file` or vice versa, so the two are read
    /// independently rather than folded into one "fs" bit — see
    /// `visible_tool_predicate`, which gates the shared `file_read`/
    /// `file_write`/`file_append` names on them inside an ACP turn.
    ///
    /// `(false, false)` by default: every host with no editor on the
    /// other end (`/rpc`, `/a2a`, Matrix, Discord, voice) has nothing
    /// to ask this of.
    fn client_fs_caps(&self) -> (bool, bool) {
        (false, false)
    }

    /// Whether this turn's editor implements `terminal/*` — the
    /// capability the shell and delete names need to be worth offering at
    /// all. Same convention as `client_fs_caps`:
    /// read off `AcpSession::client_capabilities` and exposed here so
    /// `visible_tool_predicate` doesn't reach into ACP-specific state.
    ///
    /// `false` by default: every host with no editor on the other end
    /// has nothing to ask this of.
    fn client_terminal_cap(&self) -> bool {
        false
    }

    /// The avatar this turn's client declared, when it shows one.
    ///
    /// `None` by default: only the desktop companion over IPC draws a
    /// character. `run_llm_turn` offers `set_expression`/`play_action`/
    /// `set_pose` only when this answers, and the tools read it through a task-local,
    /// so a host that does not override it keeps both out of its turns.
    /// A host must return the same `AvatarTurn` for the whole turn — it
    /// carries the turn's one gesture.
    fn avatar(&self) -> Option<Arc<crate::tools::avatar_tools::AvatarTurn>> {
        None
    }

    /// The device conversation this turn belongs to, when it is one.
    ///
    /// `None` by default: only a conversation turn on a device that
    /// declared `converse` answers. `run_llm_turn` offers
    /// `end_conversation` only when this does, and the tool reads it
    /// through a task-local, as the avatar tools read `avatar`. A host
    /// must return the same `DeviceTurn` for the whole turn.
    fn device_turn(&self) -> Option<Arc<crate::tools::device_tools::DeviceTurn>> {
        None
    }

    /// Who `ask_human` asks on behalf of, when this turn is an autonomous
    /// session's (or a background child of one).
    ///
    /// `None` by default: only the autonomous loop's host answers.
    /// `run_llm_turn` offers `ask_human` only when this does, the same way
    /// it offers the avatar tools only when `avatar` does.
    fn consult_identity(&self) -> Option<ConsultIdentity> {
        None
    }

    /// This call cleared the gate and is about to run.
    ///
    /// Separate from `tool_start`, which fires *before* the gate and so
    /// cannot say whether the call will run, wait on a human, or be
    /// refused. A host that draws a status needs both edges; one that
    /// does not implements neither.
    async fn tool_allowed(&self, id: &str) {
        let _ = id;
    }

    /// Called only when `policy::allow` returned `Allow::Ask`.
    ///
    /// The default answers `AllowOnce` — a host that never returns an
    /// asking `origin()` can never reach this, so the default exists
    /// for safety rather than for use.
    async fn approve(
        &self,
        call: &crate::provider::ToolCall,
        kind: crate::tools::ToolKind,
    ) -> crate::tools::policy::Approval {
        let _ = (call, kind);
        crate::tools::policy::Approval::AllowOnce
    }

    /// The answer this host already has for `call` without asking —
    /// the editor's stored "always allow" / "always reject".
    ///
    /// `None` by default: only ACP keeps standing answers. A host that
    /// cannot ask (a background subagent's) reads this instead of
    /// `approve`, so `None` there means "refuse", which is the safe
    /// direction for a host that forgets to answer.
    async fn standing_approval(
        &self,
        call: &crate::provider::ToolCall,
        kind: crate::tools::ToolKind,
    ) -> Option<crate::tools::policy::Approval> {
        let _ = (call, kind);
        None
    }

    /// How `TurnLoop::run` explains an `approve` that did not allow the
    /// call.
    ///
    /// `UserDeclined` by default, because every host that asks either
    /// got a no or treats a failed question as one. A host that never
    /// asks says so instead, so the model does not read a refusal
    /// nobody made as the user's decision. `approval` is what `approve`
    /// returned: a host that never asks still passes on a standing
    /// "always reject", which *was* the user's decision.
    fn declined_refusal(
        &self,
        approval: crate::tools::policy::Approval,
    ) -> crate::tools::policy::Refusal {
        let _ = approval;
        crate::tools::policy::Refusal::UserDeclined
    }

    /// A background task this turn started has ended; `text` is its
    /// completion report. Called the moment it ends, which may be after
    /// this turn is over.
    ///
    /// Default no-op: the report reaches the model either way — it is
    /// delivered into the session's next turn — so a host with nowhere
    /// to show it loses nothing the agent needs.
    async fn background_finished(&self, text: &str) {
        let _ = text;
    }

    /// Whether the main turn stays open while its session has background
    /// subagents or commands running, resuming the model as each one ends.
    ///
    /// The token releases the hold: once cancelled, the turn ends at its
    /// next reply, or at once if it is already waiting. The tasks carry on
    /// either way, and report into a later turn.
    ///
    /// `None` by default: a turn ends with the model's reply, and
    /// completions wait for the next one. ACP holds, because it has no way
    /// to start a turn of its own once the prompt has been answered.
    fn hold_for_background(&self) -> Option<tokio_util::sync::CancellationToken> {
        None
    }

    /// The host a background task keeps after the request that started
    /// it has ended.
    ///
    /// It must hold no per-request sink. An HTTP turn's SSE stream ends
    /// only when every `Sender` is dropped, so a background child that
    /// kept `SseProgress` would hold `/chat`'s response open until the
    /// child finished. The default keeps `origin()` — the permission row
    /// the child is judged by — and nothing else. A host whose
    /// connection outlives one response (ACP's) overrides it.
    fn detached(&self) -> Arc<dyn TurnHost> {
        Arc::new(DetachedHost {
            origin: self.origin(),
            consult: self.consult_identity(),
        })
    }
}

/// [`TurnHost::detached`]'s default: the origin, and every other method
/// at the trait default.
struct DetachedHost {
    origin: crate::tools::policy::Origin,
    consult: Option<ConsultIdentity>,
}

#[async_trait::async_trait]
impl TurnHost for DetachedHost {
    async fn tool_start(&self, _id: &str, _name: &str, _input: &Value) {}
    async fn tool_end(&self, _id: &str, _name: &str) {}
    async fn turn_error(&self, _message: &str) {}

    fn origin(&self) -> crate::tools::policy::Origin {
        self.origin.clone()
    }

    fn consult_identity(&self) -> Option<ConsultIdentity> {
        self.consult.clone()
    }

    fn session_profile_override(&self) -> Option<String> {
        match &self.origin {
            crate::tools::policy::Origin::Unattended { session_profile }
            | crate::tools::policy::Origin::Channel { session_profile }
            | crate::tools::policy::Origin::Acp {
                session_profile, ..
            } => Some(session_profile.clone()),
        }
    }
}

/// Builds the `{id, name}` params shared by the `tool_start`/`tool_end`
/// wire notifications. Pulled out so tests can pin the field names
/// directly without inspecting an opaque SSE `Event`.
fn tool_event_params(id: &str, name: &str) -> Value {
    json!({ "id": id, "name": name })
}

/// The `/rpc` and voice shape: JSON-RPC notifications (and, on provider
/// failure, a JSON-RPC error) delivered over the SSE channel — exactly
/// what `run_llm_turn` used to emit inline before progress reporting moved
/// behind [`TurnHost`].
pub(crate) struct SseProgress {
    tx: mpsc::Sender<Result<Event, Infallible>>,
    req_id: Value,
}

impl SseProgress {
    pub(crate) fn new(tx: mpsc::Sender<Result<Event, Infallible>>, req_id: Value) -> Self {
        Self { tx, req_id }
    }
}

#[async_trait::async_trait]
impl TurnHost for SseProgress {
    /// `_input` is ignored: the SSE payload is pinned to `{id, name}` and
    /// predates the argument being available here.
    async fn tool_start(&self, id: &str, name: &str, _input: &Value) {
        let _ = self
            .tx
            .send(Ok(notification_event(
                "tool_start",
                tool_event_params(id, name),
            )))
            .await;
    }

    async fn tool_end(&self, id: &str, name: &str) {
        let _ = self
            .tx
            .send(Ok(notification_event(
                "tool_end",
                tool_event_params(id, name),
            )))
            .await;
    }

    async fn turn_error(&self, message: &str) {
        let _ = self
            .tx
            .send(Ok(error_event(&self.req_id, -32603, message)))
            .await;
    }
}

/// Discard progress. Used by callers that drive a turn to completion with
/// nobody watching intermediate events (voice heartbeats, A2A v1).
pub(crate) struct NullProgress;

#[async_trait::async_trait]
impl TurnHost for NullProgress {
    async fn tool_start(&self, _id: &str, _name: &str, _input: &Value) {}
    async fn tool_end(&self, _id: &str, _name: &str) {}
    async fn turn_error(&self, _message: &str) {}
}

/// The host for an autonomous turn.
///
/// Deliberately tiny: it carries the permission-table row and nothing
/// else. Everything an autonomous session *is* — the system prompt, the
/// tools, the persistence — is decided by `run_llm_turn` and the
/// configuration, exactly as it is for any other session. This type
/// exists so that the day the workspace-access policy lands (design doc,
/// decision 10) there is one place to teach about a directory scope
/// rather than four.
///
/// `round_budget` is *not* implemented: `Unattended` is the correct
/// answer, because nobody can cancel an autonomous turn in flight, and
/// the default is already that.
pub(crate) struct AutonomousHost {
    pub(crate) origin: crate::tools::policy::Origin,
    /// Who `ask_human` speaks for; `None` for a run that must not post to
    /// the consult room (the `autonomous` test run).
    pub(crate) consult: Option<ConsultIdentity>,
}

#[async_trait::async_trait]
impl TurnHost for AutonomousHost {
    async fn tool_start(&self, _id: &str, _name: &str, _input: &Value) {}
    async fn tool_end(&self, _id: &str, _name: &str) {}
    async fn turn_error(&self, message: &str) {
        warn!("Autonomous turn error: {message}");
    }

    fn origin(&self) -> crate::tools::policy::Origin {
        self.origin.clone()
    }

    fn session_profile_override(&self) -> Option<String> {
        match &self.origin {
            crate::tools::policy::Origin::Acp {
                session_profile, ..
            }
            | crate::tools::policy::Origin::Channel { session_profile }
            | crate::tools::policy::Origin::Unattended { session_profile } => {
                Some(session_profile.clone())
            }
        }
    }

    fn consult_identity(&self) -> Option<ConsultIdentity> {
        self.consult.clone()
    }
}

/// Which round budget a turn is judged by.
///
/// A property of the *route*, not of the request: what separates the two
/// is whether a human can stop a turn that has gone wrong. Only ACP can
/// (`session/cancel`), so only `AcpProgress` returns `Interactive`.
///
/// Deliberately not a number. A host knows which kind of route it is; it
/// does not know what the operator configured, and threading the config
/// through every implementor to let each read the same field would put
/// the same decision in four places. `TurnLoop::run` resolves this
/// against `[tools.tool_rounds]` in one place instead — the same shape
/// `TurnHost::origin` uses for the permission table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RoundBudget {
    /// The turn can be cancelled in flight. ACP only.
    Interactive,
    /// It cannot. Everything else, and every subagent.
    Unattended,
}

/// Why a turn stopped.
///
/// Exists because `text: None` conflates two materially different endings:
/// the provider broke, and the model was still working when its tool-round
/// budget ran out. A transport that has a way to say "budget" — ACP's
/// `StopReason::MaxTurnRequests` — cannot tell them apart from the text
/// alone, and answering "internal error" for a turn that was merely long is
/// wrong in a way the user sees.
///
/// Callers that don't care may keep reading `text` alone: this is an extra
/// field on the outcome, not a replacement, and every existing caller
/// ignores it.
pub(crate) enum TurnStop {
    /// The model produced its final message; `text` is `Some`.
    Replied,
    /// A `Provider::chat` call failed; `text` is `None` and `message` is
    /// the error's `Display` (`e.to_string()`, the same text logged right
    /// before this is returned and handed to `TurnHost::turn_error`).
    /// Carried on the variant — not just logged — because
    /// `SubagentTool::execute` (`src/tools/subagent.rs`) runs a subagent's
    /// nested turn under `SubagentHost`, which deliberately swallows
    /// `turn_error` (see that type's doc), so the log line used to be the
    /// only place this reached: a subagent's `OpenRouter insufficient
    /// credit` or similar came back to the parent model as an
    /// indistinguishable-from-a-quiet-failure "[the subagent produced no
    /// answer]". `SubagentTool::run_and_store` reads `message` off this
    /// variant to surface it as the tool's own error instead.
    ProviderError { message: String },
    /// The turn's `[tools.tool_rounds]` budget was reached with the model
    /// still calling tools. `text` is `None` — deliberately, because every
    /// caller that predates ACP treats this as a failed turn and must
    /// keep doing so — but the prose the model emitted alongside its tool
    /// calls is real work, and is carried here rather than discarded. It
    /// may be empty.
    BudgetExhausted { partial_text: String },
}

/// Outcome of [`run_llm_turn`].
pub(crate) struct LlmTurnOutcome {
    /// Final assistant text, when the turn completed successfully. `None`
    /// on provider error or when the `[tools.tool_rounds]` budget was hit
    /// without resolving.
    pub(crate) text: Option<String>,
    /// True iff the session had no prior turns before this one. Used by
    /// callers to decide whether to spawn a title-generation task.
    pub(crate) was_first_turn: bool,
    /// Which of those endings this was. See [`TurnStop`].
    pub(crate) stop: TurnStop,
}

/// `run_llm_turn`'s tool filter: `base`, with the two per-turn exceptions
/// it hides (the avatar tools, `ask_human`) decided by what the turn's host
/// declared, and the skill tools by the permission profile's `skills`.
fn turn_tool_predicate(
    base: impl Fn(&str) -> bool,
    has_avatar: bool,
    has_consult: bool,
    skills_enabled: bool,
) -> impl Fn(&str) -> bool {
    move |name: &str| {
        if crate::tools::avatar_tools::is_avatar_tool(name) {
            return has_avatar;
        }
        // Kept here and decided by `device_tools::specialize_specs`,
        // which knows whether this turn is a device conversation.
        if crate::tools::device_tools::is_device_tool(name) {
            return true;
        }
        if name == crate::tools::ask_human::NAME {
            return has_consult;
        }
        if !base(name) {
            return false;
        }
        if !skills_enabled && is_skill_tool(name) {
            return false;
        }
        true
    }
}

/// The four skill tools, which `skills` in the session's permission
/// profile governs on every path: `run_llm_turn` (ACP, autonomous, heartbeat) and
/// the channels' `Agent::handle_message`.
pub(crate) fn is_skill_tool(name: &str) -> bool {
    matches!(
        name,
        "skill" | "skill_install" | "skill_update" | "skill_uninstall"
    )
}

/// Which tools a turn's model may see.
///
/// The one function that decides this — `run_llm_turn` and its
/// filtering tests both call it, rather than each building their own
/// version of the same rule (see `ToolSet::specs_filtered`'s doc for
/// why an unusable tool is worse than an absent one). Also called from
/// `Agent::handle_message` (`src/agent.rs`) for Matrix/Discord turns,
/// with every client-capability flag forced `false` — there is no ACP
/// client on that path, so the client-side tools must never appear
/// there either.
///
/// Every name is matched directly rather than by prefix or `ToolKind`,
/// because after #270 the names are shared: `file_read` on an ACP turn and
/// `file_read` on a Matrix turn are the same registered tool, and only the
/// session decides which machine it reaches (see `builtin_tools`). The
/// three client flags apply only to the routed turn, where they are the
/// capabilities this turn's editor recorded at `initialize`
/// (`AcpSession::client_capabilities`, `src/serve/acp.rs`); a client can
/// implement `fs/read_text_file` without `fs/write_text_file` (or vice
/// versa), so those two are read independently.
///
/// Host-only fs and shell names are filtered by the corresponding host
/// registration flags when there is no client. Client-routed names are
/// filtered by client capabilities instead. The turn's permission gate still
/// checks group grants and host enabled flags using `policy::allow`.
pub(crate) fn visible_tool_predicate(
    fs_enabled: bool,
    shell_enabled: bool,
    has_client: bool,
    client_fs_read: bool,
    client_fs_write: bool,
    client_terminal: bool,
) -> impl Fn(&str) -> bool {
    move |name: &str| {
        // Only Agent's channel-owner check may let this tool back in.
        // RPC, ACP, heartbeat and subagents never gain it from these flags.
        if name == "attachment_save" {
            return false;
        }
        // ACP has no image-read request: never fall back to the host.
        if has_client && name == "image_read" {
            return false;
        }
        // Host-only names are hidden without their host capability; ACP
        // client-routed names continue to use the capability checks below.
        if !has_client
            && ((matches!(
                name,
                "file_read"
                    | "file_write"
                    | "file_append"
                    | "file_delete"
                    | "dir_list"
                    | "dir_walk"
                    | "image_read"
            ) && !fs_enabled)
                || (name == "shell" && !shell_enabled))
        {
            return false;
        }

        // Hidden on every path, including the channels': an avatar is a
        // per-turn declaration, not a capability any of these flags
        // speaks for. `run_llm_turn` lets them back in when the turn's
        // client declared one.
        if crate::tools::avatar_tools::is_avatar_tool(name) {
            return false;
        }

        // Likewise `end_conversation`: a device conversation is a per-turn
        // fact, and `run_llm_turn` lets it back in for one.
        if crate::tools::device_tools::is_device_tool(name) {
            return false;
        }

        // Likewise `ask_human`: only an autonomous session's host has an
        // identity to ask under, and `run_llm_turn` lets it back in then.
        if name == crate::tools::ask_human::NAME {
            return false;
        }

        // The names with no agent-side body at all, which are therefore
        // never offered without a client no matter what the host switch
        // says: there is nothing on this machine for them to mean. The
        // three lifecycle tools have no agent-side handle store (see
        // `client_tools`), and the three that change the skills directory
        // run git on the editor (`src/tools/skill_tools.rs`).
        if matches!(
            name,
            "shell_start"
                | "shell_output"
                | "shell_kill"
                | "skill_install"
                | "skill_update"
                | "skill_uninstall"
        ) {
            return has_client && client_terminal;
        }

        // `skill` has both bodies. With an editor it indexes the editor's
        // checkout by running a script there — ACP has no list, glob or
        // stat, so that takes the terminal; with none (a channel, an
        // autonomous or heartbeat turn) it reads the server's own skills
        // directory itself, needing neither the terminal nor the host
        // switch. An editor without a terminal gets neither: the host's
        // directory would name paths its file tools cannot reach.
        if name == "skill" {
            return !has_client || client_terminal;
        }

        // Everything else survived the gate. With no client that is the
        // whole rule — `host_access` is the only gate there is, and the
        // seven unified names it let through (`file_read`, `file_write`,
        // `file_append`, `file_delete`, `dir_list`, `dir_walk`, `shell`)
        // are the agent's own tools here; `dir_list`/`dir_walk` included,
        // since #270 gave them an agent-side body rather than leaving them
        // client-only.
        if !has_client {
            return true;
        }

        // With a client, one more narrowing: the same seven names reach
        // the editor, so a routable name may still be unusable — and the
        // editor said at `initialize` which of these it implements. A
        // client can declare `fs/read_text_file` without
        // `fs/write_text_file` (or vice versa), so those two flags are
        // read independently rather than folded into one "fs" bit.
        // Nothing falls back to the agent's own disk when a capability is
        // missing; the name is simply absent from this round's list.
        match name {
            // The unified set: one name each, whose *machine* this turn
            // decides (see `builtin_tools`).
            "file_read" => client_fs_read,
            "file_write" => client_fs_write,
            // Append is a read and a write on the client's side (read ->
            // concatenate -> write), so it needs both halves.
            "file_append" => client_fs_read && client_fs_write,
            // No ACP request exists for delete, list or walk, so all three
            // — and `shell` — are spelled as a command on the terminal.
            "file_delete" | "dir_list" | "dir_walk" | "shell" => client_terminal,
            _ => true,
        }
    }
}

/// Where a turn's messages go — or that they go nowhere.
///
/// `Option<TurnPersistence>` rather than a `bool` on the loop: a
/// subagent has no session, so there is no id to write to and no
/// half-persisted state to reason about. Making the absence a shape
/// rather than a flag means the loop cannot accidentally write to a
/// session that does not exist.
pub(crate) struct TurnPersistence {
    store: Arc<SessionStore>,
    acp_store: Arc<AcpSessionStore>,
    session_id: String,
    is_acp: bool,
}

impl TurnPersistence {
    /// Append one message. There is nothing here for a caller to gate a
    /// paired append on — that bookkeeping belongs to
    /// `append_message_paired`, whose doc explains it; this method's own
    /// caller (the final assistant message, which pairs with nothing)
    /// discards any return value, so there is none.
    fn append_message(&self, msg: &ChatMessage) {
        if self.is_acp {
            if let Err(e) = self.acp_store.append_message(&self.session_id, msg) {
                warn!("Failed to persist a message: {e}");
            }
        } else if let Err(e) = self.store.append(&self.session_id, msg) {
            warn!("Failed to persist a message: {e}");
        }
    }

    /// Append a `tool_use` or `tool_result` message. Returns whether the
    /// caller may go on to persist a message that must be paired with
    /// this one.
    ///
    /// `false` only when the append was attempted and failed. Every
    /// store persists tool traffic now (#194), so there is no longer a
    /// transport that skips this — what used to be the `is_acp` branch
    /// here always returned `true` for the four `SessionStore` kinds
    /// precisely because they wrote nothing at all.
    fn append_message_paired(&self, msg: &ChatMessage) -> bool {
        let result = if self.is_acp {
            self.acp_store.append_message(&self.session_id, msg)
        } else {
            self.store.append(&self.session_id, msg)
        };
        match result {
            Ok(()) => true,
            Err(e) => {
                warn!("Failed to persist a message: {e}");
                false
            }
        }
    }

    /// Append a compaction summary and the checkpoint it establishes.
    ///
    /// Unconditional now. ACP used to skip this on the grounds that its
    /// events already answer the question — they do, but with the whole
    /// session, so every reload replayed everything and re-paid for the
    /// same compaction on the first turn back.
    fn append_summary(&self, summary: &str, keep_recent: usize) {
        let result = if self.is_acp {
            self.acp_store
                .append_summary(&self.session_id, summary, keep_recent)
        } else {
            self.store
                .append_summary(&self.session_id, summary, keep_recent)
        };
        if let Err(e) = result {
            warn!("Failed to persist compaction summary: {e}");
        }
    }
}

/// What a delegating tool needs to run a nested conversation.
///
/// Carried the same way the ACP client handle is (`tools::acp_client`),
/// and for the same reason: `Tool::execute` receives only its JSON
/// input, and threading a turn through the `Tool` trait would touch
/// every tool for the benefit of one.
pub(crate) struct TurnContext {
    pub state: Arc<ServeState>,
    pub provider: Arc<dyn Provider>,
    pub progress: Arc<dyn TurnHost>,
    /// `Arc<[ToolSpec]>` rather than `Vec<ToolSpec>`: this round's own
    /// `tool_specs` doesn't change between rounds of the same turn, so
    /// `TurnLoop::run` builds this once per turn and `Arc::clone`s it
    /// per round rather than deep-cloning every `ToolSpec` — schemas
    /// included — on every round of every turn, whether or not any
    /// subagent is even defined.
    pub visible_specs: Arc<[ToolSpec]>,
    pub timer_origin: Option<crate::timer::TimerOrigin>,
    /// The session this round's turn is persisting to, or `None` for a
    /// subagent's nested turn (`persistence` is `None` there — see
    /// `TurnPersistence`'s doc). `tools::skill_tools::SkillTool` keys
    /// its per-editor resolved-index cache on this: the tool is
    /// registered once into the `ToolSet` shared by every connection
    /// through `ServeState`, so without a session key two different
    /// editors' `skill()` calls would collide on one cache entry.
    pub session_id: Option<String>,
    /// This turn's own subagent nesting depth. A main turn is `0`; a
    /// nested subagent turn is its delegator's depth + 1 (set by
    /// `SubagentTool::run_and_store`, which builds the nested `TurnLoop`
    /// with `subagent_depth: ctx.subagent_depth + 1`). Paired with
    /// `tools.subagent.max_depth`, this is what `subagent_tool_specs`
    /// uses to decide whether this turn may delegate further.
    pub subagent_depth: u32,
    /// Ingress-resolved binding, inherited unchanged by delegated turns.
    /// Every transport carries a name, including the implicit default.
    pub session_profile: String,
}

tokio::task_local! {
    static TURN_CONTEXT_TL: Arc<TurnContext>;
}

/// Run `fut` with a [`TurnContext`] reachable from `current_turn_context`.
pub(crate) fn scope_turn_context<F: std::future::Future>(
    ctx: Arc<TurnContext>,
    fut: F,
) -> impl std::future::Future<Output = F::Output> {
    TURN_CONTEXT_TL.scope(ctx, fut)
}

/// The context for the turn currently executing a tool call, if there is
/// one.
///
/// `None` outside `scope_turn_context` — which is what makes
/// `tools::subagent::SubagentTool` refuse on any path that is not a live
/// turn, rather than reaching for a model and a host that do not exist.
pub(crate) fn current_turn_context() -> Option<Arc<TurnContext>> {
    TURN_CONTEXT_TL.try_with(Arc::clone).ok()
}

/// Prefix of every tool a client provides for one session (MCP over ACP):
/// `acp__<server>__<tool>`. The shared `ToolSet` never holds such a name, so
/// the prefix alone says which set a call belongs to.
pub(crate) const SESSION_TOOL_PREFIX: &str = "acp__";

/// One model conversation run to completion: call the model, run the
/// tools it asks for, repeat until it stops asking.
///
/// Extracted from `run_llm_turn` so a subagent can run the same loop
/// without a session behind it. Everything session-shaped lives in
/// `persistence`, which is `None` for a subagent — see
/// `TurnPersistence`.
///
/// `namespace` is not session state either, but the loop needs it to
/// scope the memory tool (`scope_memory_namespace`) for every tool call
/// it executes, so it travels alongside the other per-turn inputs
/// rather than through `persistence`.
pub(crate) struct TurnLoop<'a> {
    pub state: &'a Arc<ServeState>,
    pub provider: &'a Arc<dyn Provider>,
    pub system: Option<&'a str>,
    pub tool_specs: &'a [ToolSpec],
    pub progress: &'a Arc<dyn TurnHost>,
    pub timer_origin: Option<crate::timer::TimerOrigin>,
    pub namespace: String,
    pub persistence: Option<&'a TurnPersistence>,
    /// This loop's own nesting depth, copied straight into each round's
    /// `TurnContext` (see `TurnContext::subagent_depth`). A main turn
    /// builds its `TurnLoop` with `0`; a nested subagent turn with its
    /// delegator's depth + 1.
    pub subagent_depth: u32,
    /// Resolved session profile, scoped around execution and copied to children.
    pub session_profile: String,
}

impl TurnLoop<'_> {
    /// Run until the model stops calling tools, the round budget runs
    /// out, or the provider fails. `history` is both the input and
    /// where the conversation accumulates.
    pub(crate) async fn run(self, history: &mut Vec<ChatMessage>) -> (Option<String>, TurnStop) {
        let state = self.state;
        let provider: &dyn Provider = &**self.provider;
        let system = self.system;
        let tool_specs = self.tool_specs;
        let progress = self.progress;
        let namespace = self.namespace;
        // The tools supplied by an ACP client are scoped to the main session.
        let session_tools = if self.subagent_depth == 0 {
            progress.session_tools()
        } else {
            None
        };
        let mut entries: Vec<_> = state
            .tools
            .entries()
            .await
            .into_iter()
            .map(|(_, entry)| entry)
            .collect();
        if let Some(session) = &session_tools {
            entries.extend(session.entries().await.into_iter().map(|(_, entry)| entry));
        }
        let mut origin = progress.origin();
        match &mut origin {
            crate::tools::policy::Origin::Acp {
                session_profile, ..
            }
            | crate::tools::policy::Origin::Channel { session_profile }
            | crate::tools::policy::Origin::Unattended { session_profile } => {
                *session_profile = self.session_profile.clone()
            }
        }
        let profile = crate::tools::policy::ResolvedPermission::resolve(&state.config, origin);
        let compression_config = &state.config.compression;
        let mut accumulated_text: Vec<String> = Vec::new();
        // Built once per turn, not once per round: `tool_specs` is fixed
        // for the whole call to `run`, so cloning it into an
        // `Arc<[ToolSpec]>` here and `Arc::clone`-ing it into each
        // round's `TurnContext` below is a pointer copy instead of a
        // deep clone of every `ToolSpec` — schemas included — on every
        // round of every turn.
        let visible_specs: Arc<[ToolSpec]> = Arc::from(tool_specs);
        // Rounds this turn, not tool calls in `history`. `history` can
        // arrive already seeded with a restored session's prior tool
        // traffic, so counting the whole thing would spend a session's
        // entire budget on what it did before this turn started — and the
        // check runs before compaction, so nothing could ever trim it
        // back.
        // Resolved once per turn, not per round: the config cannot change
        // mid-turn, and reading it here keeps `RoundBudget` a routing
        // question rather than a numeric one. `None` is unbounded — the
        // check below simply never fires.
        let round_limit = state
            .config
            .tools
            .tool_rounds
            .limit(progress.round_budget());
        let mut round = 0usize;
        // Only a session's own loop holds: completions are delivered into
        // its history, and a nested loop has neither.
        let hold = self
            .persistence
            .filter(|_| self.subagent_depth == 0)
            .zip(progress.hold_for_background());
        let (final_text, stop) = loop {
            if round_limit.is_some_and(|max| round >= max) {
                warn!("Reached max tool rounds ({round})");
                // `None` for the text, as before — callers that predate ACP
                // report this as a failed turn and must keep doing so — but the
                // prose accumulated so far rides along on the stop reason for
                // transports that can show partial work.
                break (
                    None,
                    TurnStop::BudgetExhausted {
                        partial_text: accumulated_text.join("\n\n"),
                    },
                );
            }

            // Check if context compression is needed
            match maybe_compress(
                provider,
                system,
                history,
                Some(tool_specs),
                compression_config,
            )
            .await
            {
                Ok(Some(result)) => {
                    // Persist the checkpoint so a reload starts the model's
                    // history from here instead of replaying the whole
                    // session and re-paying for this compaction. A trim-only
                    // pass carries no summary and moves no checkpoint: the
                    // log keeps the full text, and the trim is re-derived
                    // whenever it is needed again.
                    if let (Some(p), Some(summary)) = (self.persistence, result.summary.as_deref())
                    {
                        p.append_summary(summary, result.keep_recent);
                    }
                    *history = result.compressed;
                }
                Ok(None) => {}
                Err(e) => {
                    warn!("Context compression failed, continuing with full history: {e}");
                }
            }

            // Hydrate `ImageRef` parts from the image cache into full
            // `Image` parts for the provider call. `Image` parts (just
            // arrived this turn) and Text/Tool parts pass through;
            // `ImageRef` parts are intentionally degraded to text markers
            // so historical images aren't re-billed every turn (the cache
            // still retains the bytes for an on-demand recall tool).
            // After hydration, fold each user message's input modality
            // into a textual prefix so the model knows when a body is a
            // voice transcript (likely to contain STT errors).
            let history_for_provider: Vec<ChatMessage> =
                crate::image_cache::hydrate_history(history)
                    .into_iter()
                    .map(apply_input_kind_label)
                    .collect();
            // Measured against exactly what goes on the wire, hydration and
            // input-kind labels included — the response's own token count is
            // what teaches the estimate how wrong it is.
            let estimated =
                estimate_request_tokens(system, &history_for_provider, Some(tool_specs));
            let response = provider
                .chat(system, &history_for_provider, Some(tool_specs))
                .await;
            if let Ok(resp) = &response {
                record_prompt_usage(estimated, resp.prompt_usage.as_ref());
            }

            match response {
                Err(e) => {
                    error!("Provider error: {e:#}");
                    let message = e.to_string();
                    progress.turn_error(&message).await;
                    break (None, TurnStop::ProviderError { message });
                }
                Ok(resp) if !resp.has_tool_calls() => {
                    let text = resp.text.unwrap_or_default();
                    // A holding turn may call the provider again after this
                    // reply, and providers reject a blank message that is
                    // not the last one.
                    let blank = text.is_empty() || (hold.is_some() && text.trim().is_empty());
                    if hold.is_none() || !blank {
                        let msg = ChatMessage::assistant(&text);
                        history.push(msg.clone());
                        if let Some(p) = self.persistence {
                            p.append_message(&msg);
                        }
                    }
                    if !blank {
                        progress.message_chunk(&text).await;
                        accumulated_text.push(text);
                    }
                    if let Some((p, release)) = &hold
                        && let Some(msg) = held_completions(state, p, release).await
                    {
                        history.push(msg);
                        continue;
                    }
                    break (Some(accumulated_text.join("\n\n")), TurnStop::Replied);
                }
                Ok(resp) => {
                    round += 1;
                    let tool_calls = resp.tool_calls.clone();
                    if let Some(t) = resp.text.as_ref().filter(|s| !s.is_empty()) {
                        progress.message_chunk(t).await;
                        accumulated_text.push(t.clone());
                    }
                    let msg =
                        ChatMessage::assistant_with_tools(resp.text.clone(), tool_calls.clone());
                    history.push(msg.clone());
                    // Whether this append landed is captured and carried
                    // down to the `tool_result` append below: the two
                    // must not be skipped independently of each other
                    // (see the comment there for why).
                    let tool_use_persisted = self
                        .persistence
                        .is_none_or(|p| p.append_message_paired(&msg));

                    // Notify client of each tool starting
                    for call in &tool_calls {
                        progress.tool_start(&call.id, &call.name, &call.input).await;
                    }

                    // Permission gate.
                    //
                    // Serial on purpose. `policy::allow` is a cheap pure call, but
                    // `approve` puts a dialog in front of a human, and
                    // firing several at once would stack them on the poor
                    // soul in the editor. Execution below stays concurrent.
                    //
                    // `offered` is this round's own advertised list —
                    // `tool_specs`, by name. `ToolSet::execute` dispatches
                    // on name across *every* tool registered on the shared
                    // `ToolSet`, not just the ones this round offered, so
                    // without checking membership here first, a call
                    // naming a tool this round never advertised would
                    // still run. That is what would let a subagent recurse
                    // by calling `subagent` itself — removed from its own
                    // `tool_specs` by `subagent_tool_specs`, but not from
                    // the underlying `ToolSet` — and what would let a
                    // definition's `tools:` restriction be bypassed by
                    // simply naming a tool outside it. One check here
                    // closes both, and the same hallucinated-name gap on
                    // the ordinary (non-subagent) path.
                    let mut permitted: Vec<crate::provider::ToolCall> = Vec::new();
                    // Where each permitted call sat in `tool_calls`, so
                    // its result lands at that position (#464).
                    let mut permitted_call_at: Vec<usize> = Vec::new();
                    // The call's position in `tool_calls`, so a refused
                    // result can be stored at its own position instead of
                    // trailing the resolved ones (#464).
                    let mut refused_at: Vec<(usize, String, String)> = Vec::new();
                    for (call_idx, call) in tool_calls.iter().enumerate() {
                        use crate::tools::policy::{
                            Allow, Refusal, allow, refusal_message, unavailable_message,
                        };
                        let refusal = match entries.iter().find(|entry| entry.name == call.name) {
                            None => Some(refusal_message(&call.name, Refusal::NotOffered)),
                            Some(entry)
                                if !tool_specs.iter().any(|spec| spec.name == call.name)
                                    && allow(&profile, entry) != Allow::Deny =>
                            {
                                Some(refusal_message(&call.name, Refusal::NotOffered))
                            }
                            Some(entry) => match allow(&profile, entry) {
                                Allow::Allow => None,
                                Allow::Deny => Some(unavailable_message(&profile, entry)),
                                Allow::Ask => {
                                    let approval = progress.approve(call, entry.kind).await;
                                    if approval.allows() {
                                        None
                                    } else {
                                        Some(refusal_message(
                                            &call.name,
                                            progress.declined_refusal(approval),
                                        ))
                                    }
                                }
                            },
                        };

                        match refusal {
                            None => {
                                // Every permitted call, not just an asked
                                // one: a client that saw `tool_start` needs
                                // to know this one is running rather than
                                // still waiting on it.
                                progress.tool_allowed(&call.id).await;
                                permitted_call_at.push(call_idx);
                                permitted.push(call.clone());
                            }
                            Some(reason) => {
                                info!("Refused tool {} (id={}): {reason}", call.name, call.id);
                                refused_at.push((call_idx, call.id.clone(), reason));
                            }
                        }
                    }

                    // Execute all tools concurrently — each call wrapped in
                    // the session's memory namespace (task_local) so the
                    // memory tool writes under `memory/<namespace>/...`.
                    let tools = Arc::clone(&self.state.tools);
                    let session_tools = session_tools.clone();
                    let ns = self.state.config.resolve_namespace_access(&namespace);
                    let timer_origin = self.timer_origin.clone();
                    let session_profile = self.session_profile.clone();
                    // Read once per turn, same as `timer_origin`: `None` on
                    // every non-ACP transport, which is what keeps the
                    // client-side tools refusing there rather than reaching
                    // for a connection that does not exist.
                    let acp_client = progress.acp_client();
                    // Likewise `None` on every turn whose client declared
                    // no avatar, which is what makes the avatar tools
                    // refuse there.
                    let avatar = progress.avatar();
                    // And `None` on every turn that is not a device
                    // conversation, which makes `end_conversation` refuse.
                    let device_turn = progress.device_turn();
                    // What `tools::subagent::SubagentTool` needs to run a
                    // nested conversation, scoped around every call this
                    // round the same way the timer/ACP task-locals are —
                    // see `TurnContext`. Built once per round rather than
                    // per call: it is the same for every permitted call in
                    // this round. `visible_specs` is an `Arc::clone` of
                    // the `Arc<[ToolSpec]>` built once above `loop`, not a
                    // fresh deep clone of `tool_specs` — see that binding's
                    // comment.
                    let turn_ctx = Arc::new(TurnContext {
                        state: Arc::clone(self.state),
                        provider: Arc::clone(self.provider),
                        progress: Arc::clone(progress),
                        visible_specs: Arc::clone(&visible_specs),
                        timer_origin: timer_origin.clone(),
                        session_id: self.persistence.map(|p| p.session_id.clone()),
                        subagent_depth: self.subagent_depth,
                        session_profile: self.session_profile.clone(),
                    });
                    let mut results_raw: Vec<(String, crate::tools::ToolOutput)> =
                        futures_util::future::join_all(permitted.into_iter().map(|c| {
                            let tools = Arc::clone(&tools);
                            let session_tools = session_tools.clone();
                            let ns = ns.clone();
                            let origin = timer_origin.clone();
                            let client = acp_client.clone();
                            let turn_ctx = Arc::clone(&turn_ctx);
                            let session_profile = session_profile.clone();
                            let avatar = avatar.clone();
                            let device_turn = device_turn.clone();
                            let permission_profile = profile.permission.clone();
                            async move {
                                let fut = crate::tools::workspace_tools::scope_memory_namespace(
                                    ns,
                                    async move {
                                        info!("Executing tool: {} (id={})", c.name, c.id);
                                        // `acp__…` names live only in the
                                        // session's set; without one they
                                        // fall through to the shared set's
                                        // own "Unknown tool".
                                        let output = match &session_tools {
                                            Some(session)
                                                if c.name.starts_with(SESSION_TOOL_PREFIX) =>
                                            {
                                                session.execute(&c).await
                                            }
                                            _ => tools.execute(&c).await,
                                        };
                                        info!("Tool {} done", c.name);
                                        (c.id, output)
                                    },
                                );
                                // A subagent's own tool calls need the turn
                                // context too — nested here rather than
                                // constructed fresh inside `SubagentTool`,
                                // so `current_turn_context()` is available
                                // to any tool this round, not just the one
                                // named `subagent`.
                                // The admin tools read this through
                                // `config_tools::current_session_profile()`.
                                // Scoped here rather than inside the match
                                // below so the four (origin, client) arms do
                                // not each need their own copy.
                                let fut = crate::tools::config_tools::scope_session_profile(
                                    Some(session_profile.clone()),
                                    crate::tools::config_tools::scope_permission_profile(
                                        permission_profile,
                                        fut,
                                    ),
                                );
                                // Unconditional for the same reason: `None`
                                // is the answer the avatar tools refuse on.
                                let fut =
                                    crate::tools::avatar_tools::scope_avatar_turn(avatar, fut);
                                let fut =
                                    crate::tools::device_tools::scope_device_turn(device_turn, fut);
                                let fut = scope_turn_context(turn_ctx, fut);
                                // Both remaining scopes have to wrap
                                // execution too: the timer tools read one
                                // task-local and the client-side tools read
                                // the other, and either missing breaks that
                                // set of tools. Each arm awaits in place
                                // rather than boxing a common future type,
                                // the same way the single-scope version of
                                // this match did before the client scope
                                // was added.
                                match (origin, client) {
                                    (Some(o), Some(c)) => {
                                        crate::timer::scope_timer_origin(
                                            o,
                                            crate::tools::acp_client::scope_acp_client(c, fut),
                                        )
                                        .await
                                    }
                                    (Some(o), None) => {
                                        crate::timer::scope_timer_origin(o, fut).await
                                    }
                                    (None, Some(c)) => {
                                        crate::tools::acp_client::scope_acp_client(c, fut).await
                                    }
                                    (None, None) => fut.await,
                                }
                            }
                        }))
                        .await;

                    // A refused call still owes the model a tool_result:
                    // every tool_use in the assistant message must be
                    // answered, and the reason is more useful to the model
                    // than silence. The turn is NOT ended — the model may
                    // have another route, and ACP's `Refusal` stop reason
                    // means "the agent declined", which is a different
                    // thing from "the user declined".
                    //
                    // Stored at the refusal's own call position, not
                    // appended after the resolved results: a consumer that
                    // pairs `results[i]` with `tool_calls[i]` (replay
                    // tooling, transcript diffing) would otherwise read a
                    // corrupted history. The API does not require the
                    // order, so this is about the stored record.
                    let mut results: Vec<Option<(String, crate::tools::ToolOutput)>> =
                        vec![None; tool_calls.len()];
                    for (output_idx, output) in
                        std::mem::take(&mut results_raw).into_iter().enumerate()
                    {
                        results[permitted_call_at[output_idx]] = Some(output);
                    }
                    for (call_idx, id, reason) in refused_at {
                        results[call_idx] = Some((id, crate::tools::ToolOutput::from(reason)));
                    }

                    // Notify client of each tool completing
                    for call in &tool_calls {
                        progress.tool_end(&call.id, &call.name).await;
                    }

                    let mut text_results = Vec::with_capacity(results.len());
                    let mut images = Vec::new();
                    // The `None` slots are impossible once every call is
                    // answered — permitted ones by their result, refused
                    // ones by their refusal — and `flatten` drops any
                    // that is somehow still open rather than panicking.
                    for (id, output) in results.into_iter().flatten() {
                        text_results.push((id, output.text));
                        images.extend(output.images);
                    }
                    let mut result_msg =
                        ChatMessage::tool_results_with_images(text_results, images);
                    // Background completions ride in beside the tool results
                    // (after them: providers that fold the tool results into
                    // one block need the `ToolResult` parts first). Only the
                    // session's own loop drains — a subagent's nested loop
                    // has no `persistence`, and its inbox is not its own.
                    let delivered = self
                        .persistence
                        .is_some_and(|p| deliver_into(self.state, &p.session_id, &mut result_msg));
                    history.push(result_msg.clone());
                    // Gated on `tool_use_persisted`: this append must not run
                    // independently of the `tool_use` append above. If that
                    // one failed, the tip on disk is still the user message,
                    // so appending the result here would chain it directly
                    // onto that user message — a `tool_result` with no
                    // `tool_use` anywhere before it, which is just as
                    // rejected by the API as the reverse gap, and unlike the
                    // in-memory `history` (which is correct either way and
                    // gets scrubbed/reloaded next turn) would brick the
                    // on-disk session forever. A half-persisted pair is worse
                    // than neither, so skip this append too rather than
                    // leaving only the result on disk.
                    let saved = tool_use_persisted
                        && self
                            .persistence
                            .is_some_and(|p| p.append_message_paired(&result_msg));
                    if delivered && let Some(p) = self.persistence {
                        // Unsaved, the completions exist nowhere on disk and
                        // the next turn rehydrates without them: give them
                        // back to the inbox rather than lose them.
                        if saved {
                            self.state.background.commit_delivery(&p.session_id);
                        } else {
                            self.state.background.rollback_delivery(&p.session_id);
                        }
                    }
                }
            }
        };
        (final_text, stop)
    }
}

/// Where `deliver_into` puts completion text relative to the parts already
/// in a message.
enum Placement {
    /// A user turn: before what the user said.
    Front,
    /// A tool-results message: after the `ToolResult` and image parts.
    Back,
}

/// Drain `session_id`'s finished background tasks into `msg` as text parts,
/// in finish order. Returns whether anything was added; if so the caller
/// owes the registry a `commit_delivery` once `msg` is persisted.
fn place_completions(
    state: &ServeState,
    session_id: &str,
    msg: &mut ChatMessage,
    at: Placement,
) -> bool {
    let completions = state.background.drain(session_id);
    if completions.is_empty() {
        return false;
    }
    let texts = completions.iter().map(|c| {
        let resumable = crate::background::resumable(state.subagent_cache.as_deref(), c);
        ContentPart::Text(crate::background::render(c, resumable))
    });
    match at {
        Placement::Front => {
            msg.parts.splice(0..0, texts);
        }
        Placement::Back => msg.parts.extend(texts),
    }
    true
}

/// Hold a turn that has replied until a background task of its session
/// ends, and return the saved message carrying the result. `None` when the
/// turn should end: nothing is left to wait for, `release` fired, or the
/// result could not be saved (it goes back to the inbox, and waiting again
/// would only find it there).
///
/// Nothing is drained before an await, so dropping this loses nothing.
async fn held_completions(
    state: &ServeState,
    persistence: &TurnPersistence,
    release: &tokio_util::sync::CancellationToken,
) -> Option<ChatMessage> {
    let session_id = &persistence.session_id;
    loop {
        let more = tokio::select! {
            biased;
            () = release.cancelled() => false,
            more = state.background.wait_for_completion(session_id) => more,
        };
        if !more {
            return None;
        }
        let mut msg = ChatMessage::tool_results_with_images(Vec::new(), Vec::new());
        // Another turn on this session may have taken them first.
        if !deliver_into(state, session_id, &mut msg) {
            continue;
        }
        if !persistence.append_message_paired(&msg) {
            state.background.rollback_delivery(session_id);
            return None;
        }
        state.background.commit_delivery(session_id);
        return Some(msg);
    }
}

/// Append completions to a tool-results message (between rounds).
fn deliver_into(state: &ServeState, session_id: &str, msg: &mut ChatMessage) -> bool {
    place_completions(state, session_id, msg, Placement::Back)
}

/// Prepend completions to the user message that starts a turn.
fn deliver_before(state: &ServeState, session_id: &str, msg: &mut ChatMessage) -> bool {
    place_completions(state, session_id, msg, Placement::Front)
}

/// Execute one full LLM turn for an established session: hydrate history,
/// run the tool-calling loop, persist user + assistant messages to JSONL,
/// and report per-tool `tool_start` / `tool_end` progress through
/// `progress`. Does NOT send the final JSON-RPC result event — the caller
/// is responsible for shaping the final payload (text reply, voice audio,
/// etc.) and emitting the appropriate result event.
///
/// # This future may be dropped mid-turn
///
/// `/rpc` and the voice/heartbeat paths run this inside a detached
/// `tokio::spawn`, so it finishes whether or not the client is still there.
/// Two callers can drop it instead: the ACP endpoint does so deliberately,
/// on `session/cancel` and on a vanished client (`src/serve/acp.rs`, the
/// `session/prompt` handler's `tokio::select!`), and `/a2a` awaits it
/// directly in an axum handler, whose future hyper may drop when an HTTP
/// client disconnects mid-request. Either way it is dropped at whatever
/// await point it happens to be sitting on.
///
/// Nothing here unwinds, so a dropped turn leaves a *split*:
///
/// - The user message and any compaction summary are already on disk — they
///   are appended to JSONL as they happen (steps 4 and 5). The `state.sessions`
///   write-back at the end never runs, but step 1 no longer minds: it
///   re-reads storage every turn rather than trusting a cache that this
///   drop just left behind stale, so a cancelled prompt's already-saved
///   progress is what the *next* turn hydrates from, not the previous
///   completed turn's write-back. A compaction summary can still be
///   persisted and then thrown away by the drop, and will be produced
///   again next turn — that part is unchanged, it is simply not lost
///   information, only repeated work. For an ACP session, the same
///   re-read applies to `tool_use` and `tool_result`: each is appended as
///   it happens, so a drop between the two leaves exactly the gap
///   `AcpSessionStore::history`'s positional repair exists to close, and
///   step 1 hits that repair on every turn now, not only after a process
///   restart.
/// - Tool futures in flight are dropped too. `ShellTool` therefore sets
///   `kill_on_drop(true)` (`src/tools/builtin_tools.rs`) — without it a
///   cancelled turn left a shell command running against the workspace.
///   the client halves of `ShellTool` and `ClientShellStart`
///   own a process on a different machine, which a drop cannot kill for
///   them the way `kill_on_drop` kills a local child — so they are made
///   drop-safe the other way: the terminal handle is written into
///   `ServeState.acp_terminals` (a registry owned by `ServeState`, not
///   by the tool future) immediately after `create_terminal` succeeds,
///   before any later `.await` that this future's drop could land on.
///   The command keeps running on the editor's machine either way — as
///   it must, per this module's `AcpClient::release_terminal` doc — and
///   the handle survives the drop for the model to find and act on next
///   turn. Any tool added later that owns an external process, a lock
///   or a partially-written file must be drop-safe for the same reason.
///
/// Anything added to this function that must happen exactly once per turn
/// needs to be written with that in mind: reaching the end of the body is
/// not guaranteed.
pub(crate) async fn run_llm_turn(
    state: Arc<ServeState>,
    session_id: String,
    mut user_msg: ChatMessage,
    progress: Arc<dyn TurnHost>,
    timer_origin: Option<crate::timer::TimerOrigin>,
) -> LlmTurnOutcome {
    // Pick the right store up front so every persistence call in this
    // turn lands in the same place (device-default vs cross-device).
    let store = Arc::clone(state.store_for_session(&session_id));
    if let Some(crate::timer::TimerOrigin::Chat { room_id }) = &timer_origin {
        state.pin_session_profile(&session_id, None, room_id).await;
    }
    let is_acp = state.is_acp(&session_id).await;
    // Task frontmatter overrides the session pin for this turn only. Voice
    // sessions keep their subscriber pin for subsequent interactive turns.
    let task_profile = progress.session_profile_override();
    let pin = state
        .session_profiles
        .lock()
        .await
        .get(&session_id)
        .cloned();
    let session_profile = state
        .config
        .session_profile_name(task_profile.as_deref().or(pin.as_deref()), "");

    // 1. Hydrate history fresh from storage every turn, rather than only
    //    the first time this process touches the session.
    //
    //    This function's own doc (above) already names the reason: a
    //    dropped turn — `session/cancel`, ACP's "stop and immediately
    //    send the next message" interrupt pattern chief among them —
    //    never reaches step 8's `state.sessions` write-back, but the user
    //    message and any completed `tool_use`/`tool_result` pairs from
    //    that same turn are already on disk (steps 4/5, appended as they
    //    happen). With `HashMap::entry(...).or_insert_with(...)`, once
    //    *any* turn had populated this session's entry — including an
    //    empty one inserted by a first turn that then got cancelled
    //    before writing anything back — every later turn cloned that
    //    stale in-memory copy and never looked at storage again: the
    //    interrupted turn's own progress, though durably saved, became
    //    invisible to the very next turn for the rest of the process's
    //    life. Loading fresh here costs a JSONL parse every turn instead
    //    of once per session, but keeps this cache honest against a drop
    //    landing anywhere in the turn above it. `history_for_model`/
    //    `load_session` also run `repair_tool_pairing`, so an orphaned
    //    `tool_use` left by a mid-round cancellation gets its synthesised
    //    placeholder result spliced back in here rather than staying a
    //    gap only a fresh process restart used to close.
    let mut history: Vec<ChatMessage> = {
        let loaded = if is_acp {
            state
                .acp_session_store
                .history_for_model(&session_id)
                .unwrap_or_default()
        } else {
            store.load_session(&session_id).unwrap_or_default()
        };
        state
            .sessions
            .lock()
            .await
            .insert(session_id.clone(), loaded.clone());
        loaded
    };
    let was_first_turn = history.is_empty();

    // 2. Resolve provider once per turn — sessions can pin a profile at
    //    initialize-time; absent that, the background provider is used.
    let provider = match task_profile.as_deref() {
        Some(name) => state
            .config
            .profile_for_session(name)
            .map(|profile| state.registry.for_profile(&state.config, profile))
            .unwrap_or_else(|| state.registry.default_provider()),
        None => state.provider_for_session(&session_id).await,
    };

    // 2a. Namespace chain follows the session's pinned session_profile when
    //     set; otherwise the implicit default namespace. Resolved here
    //     so it can be recorded in the session metadata on first chat
    //     (used by the daily-log builder to route NSFW sessions away
    //     from default-namespace rooms).
    let namespace = state
        .config
        .namespace_for_session_profile(&session_profile)
        .to_string();
    let namespace_chain = state.config.resolve_namespace_access(&namespace);

    // 2b. Ensure JSONL file exists. If this session was deferred at initialize
    //     time, commit it now using the reserved public_id.
    //
    // Device-default sessions are always already-on-disk by the time
    // run_llm_turn runs (find_or_create_for_device writes the meta
    // line at create time) so `ensure_session` against them is a
    // no-op. Skip it to avoid synthesising a spurious grain-id
    // public_id that device-default sessions don't need.
    let key: ConversationKey = (session_id.clone(), None);
    if !is_acp && Arc::ptr_eq(&store, &state.cross_device_session_store) {
        let pending_pub_id = state.pending_sessions.lock().await.remove(&session_id);
        if let Err(e) = store
            .ensure_session(&session_id, &key, "rpc", pending_pub_id, &namespace)
            .map(|_| ())
        {
            warn!("Failed to ensure session file: {e}");
        }
    }

    // 3a. System prompt (rebuilt fresh per request).
    let room_info = state
        .session_room_metadata
        .lock()
        .await
        .get(&session_id)
        .cloned();
    let system = {
        let sp = state
            .workspace
            .build_system_prompt(
                state.config.anthropic.system_prompt.as_deref(),
                state.config.day_boundary_hour,
                &state.config.namespace_infos(&namespace_chain),
                room_info.as_ref(),
                progress.cwd().as_deref(),
                state
                    .config
                    .session_profile(&session_profile)
                    .map(|config| crate::workspace::PromptProfile {
                        name: &session_profile,
                        config,
                    }),
                state.config.guards_host_paths(&session_profile),
            )
            .await;
        if sp.is_empty() { None } else { Some(sp) }
    };

    // 4. Append user message. Image scrubbing for storage is handled inside
    //    `SessionStore::append` so the in-memory history keeps full image
    //    bytes for the provider call while JSONL gets a hash marker.
    //
    //    Background completions that arrived since the last turn go in
    //    front of what the user said, so they are read as news that
    //    predates it. They are confirmed delivered only once the message
    //    is on disk: a crash before that leaves them in the inbox file.
    let delivered = deliver_before(&state, &session_id, &mut user_msg);
    history.push(user_msg.clone());
    let persisted = if is_acp {
        state
            .acp_session_store
            .append_message(&session_id, &user_msg)
            .inspect_err(|e| warn!("Failed to persist user message: {e}"))
            .is_ok()
    } else {
        store
            .append(&session_id, &user_msg)
            .inspect_err(|e| warn!("Failed to persist user message: {e}"))
            .is_ok()
    };
    if delivered {
        if persisted {
            state.background.commit_delivery(&session_id);
        } else {
            state.background.rollback_delivery(&session_id);
        }
    }

    // 5. Tool-calling loop — refresh MCP tools if any server signalled a change.
    state.tools.refresh_if_needed().await;
    // A tool the caller cannot use is worse than absent — see
    // `ToolSet::specs_filtered`. Host tools (the agent's own filesystem
    // and shell) are hidden from the list whenever the operator has not
    // opted this deployment into host access; the two client-side file
    // tools are hidden whenever there is no editor on the other end, or
    // it did not declare the matching `fs` capability.
    let fs_enabled = state.config.group_registered(crate::config::ToolGroup::Fs);
    let shell_enabled = state
        .config
        .group_registered(crate::config::ToolGroup::Shell);
    let has_client = progress.acp_client().is_some();
    let (client_fs_read, client_fs_write) = progress.client_fs_caps();
    let client_terminal = progress.client_terminal_cap();
    // Skills are additionally gated on the session's permission profile, composed
    // here (`turn_tool_predicate`) rather than inside
    // `visible_tool_predicate`; the channels' `Agent::handle_message`
    // applies the same switch to its own filter.
    let skills_enabled = state.config.skills_allowed(&session_profile);
    let base = visible_tool_predicate(
        fs_enabled,
        shell_enabled,
        has_client,
        client_fs_read,
        client_fs_write,
        client_terminal,
    );
    // The avatar tools are the one exception to `base`, which hides them:
    // offered when this turn's client declared an avatar, and then fitted
    // to what it declared.
    let avatar = progress.avatar();
    let has_avatar = avatar.is_some();
    let has_consult = progress.consult_identity().is_some();
    let mut tool_specs = state
        .tools
        .specs_filtered(turn_tool_predicate(
            base,
            has_avatar,
            has_consult,
            skills_enabled,
        ))
        .await;
    let mut origin = progress.origin();
    match &mut origin {
        crate::tools::policy::Origin::Acp {
            session_profile: name,
            ..
        }
        | crate::tools::policy::Origin::Channel {
            session_profile: name,
        }
        | crate::tools::policy::Origin::Unattended {
            session_profile: name,
        } => *name = session_profile.clone(),
    }
    let permission = crate::tools::policy::ResolvedPermission::resolve(&state.config, origin);
    let entries = state.tools.entries().await;
    tool_specs.retain(|spec| {
        crate::tools::turn_offers(
            &state.config,
            &permission,
            &session_profile,
            entries
                .iter()
                .find(|(name, _)| name == &spec.name)
                .map(|(_, entry)| entry),
            &spec.name,
        )
    });
    crate::tools::avatar_tools::specialize_specs(
        &mut tool_specs,
        avatar.as_ref().map(|a| a.caps()),
    );
    crate::tools::device_tools::specialize_specs(&mut tool_specs, progress.device_turn().is_some());
    // #414: `a2a_send` lists only the remote agents this profile may use.
    crate::tools::a2a_tools::specialize_specs(&mut tool_specs, &state.config, &session_profile);
    // The client's own tools for this session go after the shared ones, and
    // are not subject to `visible_tool_predicate`, which is about the
    // shared set's host tools.
    if let Some(session) = progress.session_tools() {
        session.refresh_if_needed().await;
        tool_specs.extend(
            session
                .specs_filtered(|n| n.starts_with(SESSION_TOOL_PREFIX))
                .await,
        );
    }
    let persistence = TurnPersistence {
        store: Arc::clone(&store),
        acp_store: Arc::clone(&state.acp_session_store),
        session_id: session_id.clone(),
        is_acp,
    };
    let (final_text, stop) = TurnLoop {
        state: &state,
        provider: &provider,
        system: system.as_deref(),
        tool_specs: &tool_specs,
        progress: &progress,
        timer_origin,
        namespace: namespace.clone(),
        persistence: Some(&persistence),
        subagent_depth: 0,
        session_profile: session_profile.clone(),
    }
    .run(&mut history)
    .await;

    // Scrub `Image` parts in the just-completed history into compact
    // `ImageRef` references backed by the workspace-external image
    // cache. After this, long-lived in-memory storage is hash-only;
    // the next turn re-hydrates from cache for the provider call.
    crate::image_cache::scrub_history_inplace(&mut history, state.image_cache.as_deref());

    // Update in-memory sessions map
    state
        .sessions
        .lock()
        .await
        .insert(session_id.clone(), history);

    LlmTurnOutcome {
        text: final_text,
        was_first_turn,
        stop,
    }
}

async fn run_turn(
    state: Arc<ServeState>,
    session_id: String,
    user_message: String,
    want_audio: bool,
    req_id: Value,
    tx: mpsc::Sender<Result<Event, Infallible>>,
) {
    let send = |evt: Event| {
        let tx = tx.clone();
        async move {
            let _ = tx.send(Ok(evt)).await;
        }
    };

    let outcome = run_llm_turn(
        Arc::clone(&state),
        session_id.clone(),
        ChatMessage::user(&user_message),
        Arc::new(SseProgress::new(tx.clone(), req_id.clone())),
        None,
    )
    .await;

    // GUI clients that asked for `audio` get the text-then-audio
    // sequence over progress notifications before the final result.
    // TTS failures here are non-fatal: text is still useful, so we
    // surface a `tts_error` notification and continue to the result.
    if want_audio && let Some(text) = outcome.text.as_deref() {
        send(notification_event(
            "notifications/progress",
            json!({"kind": "assistant_text", "text": text}),
        ))
        .await;
        stream_chat_tts(&state, &session_id, text, &tx).await;
    }

    // Send final result
    match &outcome.text {
        Some(text) => {
            send(result_event(&req_id, json!({ "content": text }))).await;
        }
        None => {
            send(error_event(&req_id, -32603, "No response generated")).await;
        }
    }

    // Generate and store session title after the first successful turn.
    if outcome.was_first_turn
        && let Some(text) = outcome.text
    {
        spawn_session_title(state, session_id, user_message, text);
    }
}

/// Title a session from its first exchange, in the background.
pub(crate) fn spawn_session_title(
    state: Arc<ServeState>,
    sid: String,
    user_msg: String,
    reply: String,
) {
    tokio::spawn(async move {
        let p = state.provider_for_session(&sid).await;
        if let Some(title) = generate_session_title(&*p, &user_msg, &reply).await {
            let result = if state.is_acp(&sid).await {
                state.acp_session_store.append_title(&sid, &title)
            } else {
                state.store_for_session(&sid).set_title(&sid, &title)
            };
            if let Err(e) = result {
                warn!("Failed to store session title: {e}");
            }
        }
    });
}

// ---------------------------------------------------------------------------
// Chat → TTS bridge (modalities=["text","audio"])
// ---------------------------------------------------------------------------

/// Synthesize `reply_text` via the session's voice_pipeline TTS provider
/// and stream the resulting PCM as `audio_chunk` progress notifications.
///
/// Best-effort: any failure (no voice configured, provider missing,
/// synth error, zero chunks) surfaces as a `tts_error` progress
/// notification and returns — the caller still emits the text result,
/// since GUI clients prefer "text without audio" over "no answer at
/// all" when TTS is misconfigured.
///
/// Intentionally separate from `run_voice_turn_from_text_sse`'s TTS
/// block: the voice path emits `stage` markers and treats TTS failure
/// as fatal (it aborts the JSON-RPC result). Sharing would risk
/// regressing that behaviour.
async fn stream_chat_tts(
    state: &Arc<ServeState>,
    session_id: &str,
    reply_text: &str,
    tx: &mpsc::Sender<Result<Event, Infallible>>,
) {
    use base64::Engine;

    let send = |evt: Event| {
        let tx = tx.clone();
        async move {
            let _ = tx.send(Ok(evt)).await;
        }
    };
    let emit_tts_error = |message: String| {
        let tx = tx.clone();
        async move {
            let _ = tx
                .send(Ok(notification_event(
                    "notifications/progress",
                    json!({"kind": "tts_error", "message": message}),
                )))
                .await;
        }
    };

    let pipeline = match resolve_voice_pipeline(state, session_id).await {
        Ok(p) => p,
        Err(VoicePipelineLookup::NoVoice) => {
            emit_tts_error(
                "voice unavailable: no STT/TTS providers configured server-side".to_string(),
            )
            .await;
            return;
        }
        Err(VoicePipelineLookup::NotConfigured) => {
            emit_tts_error(
                "session's session_profile has no voice_pipeline configured".to_string(),
            )
            .await;
            return;
        }
    };
    let voice_registry = match state.voice.as_ref() {
        Some(v) => v.clone(),
        None => {
            emit_tts_error("voice registry unavailable".to_string()).await;
            return;
        }
    };
    let tts = match voice_registry.tts(&pipeline.tts_provider) {
        Some(p) => p,
        None => {
            emit_tts_error(format!(
                "tts_provider '{}' not instantiated",
                pipeline.tts_provider
            ))
            .await;
            return;
        }
    };

    let (pcm_tx, mut pcm_rx) = mpsc::channel::<Vec<i16>>(32);
    let reply_for_tts = reply_text.to_string();
    let synth_handle =
        tokio::spawn(async move { tts.synthesize_stream(&reply_for_tts, pcm_tx).await });
    let mut chunks_emitted = 0usize;
    while let Some(chunk) = pcm_rx.recv().await {
        let bytes: Vec<u8> = chunk.iter().flat_map(|s| s.to_le_bytes()).collect();
        let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
        send(notification_event(
            "notifications/progress",
            json!({"kind": "audio_chunk", "data": b64}),
        ))
        .await;
        chunks_emitted += 1;
    }
    match synth_handle.await {
        Ok(Ok(())) => {
            if chunks_emitted == 0 {
                emit_tts_error(format!(
                    "TTS provider '{}' produced no audio",
                    pipeline.tts_provider
                ))
                .await;
            }
        }
        Ok(Err(e)) => {
            error!("chat TTS synthesis error: {e:#}");
            emit_tts_error(format!("TTS synthesis failed: {e:#}")).await;
        }
        Err(join_err) => {
            error!("chat TTS task panicked: {join_err}");
            emit_tts_error(format!("TTS task panicked: {join_err}")).await;
        }
    }
}

// ---------------------------------------------------------------------------
// Title generation
// ---------------------------------------------------------------------------

async fn generate_session_title(
    provider: &dyn Provider,
    user_message: &str,
    assistant_response: &str,
) -> Option<String> {
    let user_snippet: String = user_message.chars().take(300).collect();
    let asst_snippet: String = assistant_response.chars().take(300).collect();
    let prompt = format!(
        "Generate a concise title (max 60 characters) for this conversation. \
        Respond with only the title text — no quotes, no punctuation at the end.\n\n\
        User: {user_snippet}\nAssistant: {asst_snippet}"
    );
    let messages = vec![ChatMessage::user(&prompt)];
    match provider.chat(None, &messages, None).await {
        Ok(resp) => resp.text.map(|t| {
            let t = t.trim().to_string();
            if t.chars().count() > 60 {
                t.chars().take(60).collect()
            } else {
                t
            }
        }),
        Err(e) => {
            warn!("Title generation failed: {e:#}");
            None
        }
    }
}

// ---------------------------------------------------------------------------
// Test fixtures — ServeState backed by a scripted / hanging stub provider.
// Every endpoint/turn test elsewhere needs a ServeState; this is the one
// place that knows how to build one without a real Anthropic API key.
// ---------------------------------------------------------------------------

/// The one tool the fixture advertises, so a scripted turn has something
/// real to call: a turn whose tool call names a tool nobody registered
/// would exercise `ToolSet`'s "Unknown tool" path instead of an execution.
#[cfg(test)]
pub(crate) struct EchoTool {
    spec: crate::provider::ToolSpec,
}

#[cfg(test)]
impl EchoTool {
    pub(crate) fn new() -> Self {
        Self {
            spec: crate::provider::ToolSpec {
                kind: crate::tools::ToolKind::Read,
                group: None,
                name: "echo".into(),
                description: "Echo the given text back.".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": { "text": { "type": "string" } },
                    "required": ["text"]
                }),
            },
        }
    }
}

#[cfg(test)]
#[async_trait::async_trait]
impl crate::tools::Tool for EchoTool {
    fn spec(&self) -> &crate::provider::ToolSpec {
        &self.spec
    }

    async fn execute(&self, input: &Value) -> anyhow::Result<String> {
        Ok(input["text"].as_str().unwrap_or_default().to_string())
    }
}

/// A stand-in for `shell`: `ToolKind::Execute`, so the policy asks or
/// refuses. Carries a per-instance "did I run" flag, which is how the
/// gate tests tell "refused" from "ran and returned an error".
///
/// Per instance, not a `static`: `cargo test` runs tests in parallel and
/// several tests construct one of these, so a process-global flag would
/// make the assertions depend on scheduling.
#[cfg(test)]
pub(crate) struct RiskyTool {
    spec: crate::provider::ToolSpec,
    ran: Arc<std::sync::atomic::AtomicBool>,
}

#[cfg(test)]
impl RiskyTool {
    pub(crate) fn new() -> Self {
        Self {
            spec: crate::provider::ToolSpec {
                kind: crate::tools::ToolKind::Execute,
                group: None,
                name: "risky".into(),
                description: "Pretend to run a command.".into(),
                input_schema: json!({ "type": "object", "properties": {} }),
            },
            ran: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }

    /// A handle the test keeps after the tool is boxed into the ToolSet.
    pub(crate) fn ran_flag(&self) -> Arc<std::sync::atomic::AtomicBool> {
        Arc::clone(&self.ran)
    }
}

#[cfg(test)]
#[async_trait::async_trait]
impl crate::tools::Tool for RiskyTool {
    fn spec(&self) -> &crate::provider::ToolSpec {
        &self.spec
    }

    async fn execute(&self, _input: &Value) -> anyhow::Result<String> {
        self.ran.store(true, std::sync::atomic::Ordering::SeqCst);
        Ok("ran".to_string())
    }
}

/// A minimal named stub, for tests that only care whether a tool's name
/// survives `specs_filtered` — not what it does. Used to stand in for
/// the host tools (`TEST_HOST_TOOLS`), which the
/// filtering tests below need present in the set so "not offered"
/// means the predicate hid them, not that they were never registered.
#[cfg(test)]
struct NamedStubTool(crate::provider::ToolSpec);

#[cfg(test)]
impl NamedStubTool {
    fn new(name: &str) -> Self {
        Self(crate::provider::ToolSpec {
            kind: crate::tools::ToolKind::Other,
            group: None,
            name: name.to_string().into(),
            description: String::new().into(),
            input_schema: json!({ "type": "object", "properties": {} }),
        })
    }
}

#[cfg(test)]
#[async_trait::async_trait]
impl crate::tools::Tool for NamedStubTool {
    fn spec(&self) -> &crate::provider::ToolSpec {
        &self.0
    }

    async fn execute(&self, _input: &Value) -> anyhow::Result<String> {
        Ok(String::new())
    }
}

/// A `ToolKind::Read` tool registered under a name the ACP turn's visibility
/// predicate passes through, whose only job is to record which room profile
/// the surrounding tool execution was scoped with.
///
/// The task-local is only observable from inside a tool, which is exactly
/// where the gate reads it, so a probe is the honest instrument: a test that
/// asserted on the scope directly would pin the plumbing rather than the
/// behaviour. Registered by name (`heartbeat_config`) that
/// `visible_tool_predicate` neither gates on `host_access` nor on a client
/// capability, so it is offered on both the ACP and the non-ACP path.
#[cfg(test)]
pub(crate) struct AdminProfileProbe {
    seen: std::sync::Mutex<Option<Option<String>>>,
    spec: crate::provider::ToolSpec,
}

#[cfg(test)]
impl AdminProfileProbe {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            seen: std::sync::Mutex::new(None),
            spec: crate::provider::ToolSpec {
                kind: crate::tools::ToolKind::Read,
                group: None,
                name: "heartbeat_config".into(),
                description: "Records the room profile this turn scoped.".into(),
                input_schema: serde_json::json!({"type": "object", "properties": {}}),
            },
        })
    }

    /// `Some(value)` once the tool ran, `None` before it did.
    pub(crate) fn seen(&self) -> Option<Option<String>> {
        self.seen.lock().unwrap().clone()
    }
}

#[cfg(test)]
#[async_trait::async_trait]
impl crate::tools::Tool for AdminProfileProbe {
    fn spec(&self) -> &crate::provider::ToolSpec {
        &self.spec
    }

    async fn execute(&self, _input: &serde_json::Value) -> anyhow::Result<String> {
        *self.seen.lock().unwrap() = Some(crate::tools::config_tools::current_session_profile());
        Ok("probed".to_string())
    }
}

/// The tool is registered as a `Box<dyn Tool>`, which needs a direct
/// `Tool` impl — but the test keeps its own `Arc` handle to read
/// `seen()` after registration. Forwarding through the `Arc` (the same
/// shape `SkillTool` and `SubagentTool` use) lets one instance back
/// both the registration and the assertion handle.
#[cfg(test)]
#[async_trait::async_trait]
impl crate::tools::Tool for Arc<AdminProfileProbe> {
    fn spec(&self) -> &crate::provider::ToolSpec {
        (**self).spec()
    }

    async fn execute(&self, input: &serde_json::Value) -> anyhow::Result<String> {
        (**self).execute(input).await
    }
}
/// Per-instance execution instrument shared by both loop integration tests.
#[cfg(test)]
pub(crate) struct GateProbe {
    spec: ToolSpec,
    seen: std::sync::Mutex<Option<(String, String)>>,
}
#[cfg(test)]
impl GateProbe {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            spec: ToolSpec {
                name: "gate_probe".into(),
                description: "Observe the execution scope".into(),
                input_schema: json!({}),
                kind: crate::tools::ToolKind::Read,
                group: None,
            },
            seen: std::sync::Mutex::new(None),
        })
    }
    pub(crate) fn seen(&self) -> Option<(String, String)> {
        self.seen.lock().unwrap().clone()
    }
}
#[cfg(test)]
#[async_trait::async_trait]
impl crate::tools::Tool for Arc<GateProbe> {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }
    async fn execute(&self, _: &Value) -> anyhow::Result<String> {
        *self.seen.lock().unwrap() = Some((
            crate::tools::config_tools::current_session_profile().expect("session scope"),
            crate::tools::config_tools::current_permission_profile().expect("permission scope"),
        ));
        Ok("probed".into())
    }
}

/// Every `chat()` call a [`StubProvider`] has seen, in call order:
/// `(system, tool names offered)`. `system` is owned (not the borrowed
/// `Option<&str>` `chat()` receives) so the log outlives the call.
///
/// Exists because the scripted responses alone only prove a turn's
/// *outcome* was right — they say nothing about what the provider was
/// actually called *with*. Both of `subagent`'s headline properties
/// (its own system prompt, its own restricted tool list) are otherwise
/// asserted only where they are computed (`subagent_system_prompt`,
/// `subagent_tool_specs`), not where they are wired into the call
/// `TurnLoop::run` makes — this closes that gap. `Clone`, so the handle
/// obtained from [`StubProvider::call_log`] before the provider is
/// moved into a `ProviderRegistry` can still be read afterwards.
#[cfg(test)]
#[derive(Clone, Default)]
pub(crate) struct ChatLog(
    Arc<std::sync::Mutex<Vec<ChatCall>>>,
    /// The messages each call was given, in the same order as the calls:
    /// what a test reads to see that a tool's result reached the model.
    Arc<std::sync::Mutex<Vec<Vec<ChatMessage>>>>,
);

/// One recorded call: its system prompt and the names of the tools it offered.
#[cfg(test)]
pub(crate) type ChatCall = (Option<String>, Vec<String>);

#[cfg(test)]
impl ChatLog {
    /// A snapshot of every call recorded so far, in order.
    pub(crate) fn calls(&self) -> Vec<ChatCall> {
        self.0.lock().unwrap().clone()
    }

    /// A snapshot of the messages each call recorded so far was given.
    pub(crate) fn messages(&self) -> Vec<Vec<ChatMessage>> {
        self.1.lock().unwrap().clone()
    }
}

/// Provider double for tests. In "scripted" mode it pops one
/// [`crate::provider::ChatResponse`] off a queue per `chat()` call. In
/// "hanging" mode `chat()` never resolves — used to keep a turn in
/// flight while a cancellation test races it.
#[cfg(test)]
pub(crate) struct StubProvider {
    /// `Err` entries let a test force one specific `chat()` call —
    /// identified by its position in the sequence, not by which
    /// conversation made it — to fail while the calls around it
    /// succeed (see `new_scripted`), the same way an exhausted script
    /// fails every call after it.
    script: Option<
        std::sync::Mutex<std::collections::VecDeque<Result<crate::provider::ChatResponse, String>>>,
    >,
    /// Only set in hanging mode. Counts entries into the parked `chat()` —
    /// see [`HangingChat::entered`].
    hang_entered: Option<Arc<std::sync::atomic::AtomicUsize>>,
    /// Only set in hanging mode. Counts in-flight `chat()` futures that were
    /// dropped (e.g. their task was aborted), so a cancellation test can
    /// assert the turn was actually torn down rather than merely observing
    /// that it never completed on its own.
    hang_dropped: Option<Arc<std::sync::atomic::AtomicUsize>>,
    /// See [`ChatLog`].
    calls: ChatLog,
}

/// The two observations a test can make about a hanging provider's
/// `chat()` calls.
///
/// `entered` exists so a test never has to *guess* that a turn has reached
/// the provider. Cancelling a turn that has not got that far yet drops a
/// future that never built the guard, so `dropped` would stay behind and the
/// assertion would be a coin toss; waiting for `entered` first makes it a
/// fact.
///
/// Both are counters rather than flags because prompts on one ACP connection
/// run concurrently: a test that opens two turns needs to wait for *both* to
/// reach the provider, and to see both of them torn down.
#[cfg(test)]
pub(crate) struct HangingChat {
    /// Incremented just before `chat()` parks forever, so a test can wait
    /// until N turns are genuinely inside the provider before taking their
    /// connection away.
    pub(crate) entered: Arc<std::sync::atomic::AtomicUsize>,
    /// Incremented when one of those parked futures is dropped: the proof
    /// that an abandoned turn actually stopped calling the provider.
    pub(crate) dropped: Arc<std::sync::atomic::AtomicUsize>,
}

#[cfg(test)]
impl HangingChat {
    /// Wait until one of the counters reaches `at_least`, or fail with
    /// `what` naming the thing that never happened.
    pub(crate) async fn wait_for(
        counter: &std::sync::atomic::AtomicUsize,
        at_least: usize,
        what: &str,
    ) {
        let waited = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while counter.load(std::sync::atomic::Ordering::SeqCst) < at_least {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await;
        assert!(
            waited.is_ok(),
            "timed out waiting for {what} (reached {}, wanted {at_least})",
            counter.load(std::sync::atomic::Ordering::SeqCst)
        );
    }
}

#[cfg(test)]
impl StubProvider {
    pub(crate) fn new(responses: Vec<crate::provider::ChatResponse>) -> Self {
        Self::new_scripted(responses.into_iter().map(Ok).collect())
    }

    /// Like `new`, but a script entry can be `Err` instead of a
    /// response, for a test that needs one particular `chat()` call to
    /// fail (e.g. a subagent's own provider call) while the calls
    /// before and after it succeed.
    pub(crate) fn new_scripted(items: Vec<Result<crate::provider::ChatResponse, String>>) -> Self {
        Self {
            script: Some(std::sync::Mutex::new(items.into())),
            hang_entered: None,
            hang_dropped: None,
            calls: ChatLog::default(),
        }
    }

    /// A provider whose `chat()` never resolves. Returns the provider plus
    /// the flags described on [`HangingChat`].
    pub(crate) fn new_hanging() -> (Self, HangingChat) {
        let entered = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let dropped = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        (
            Self {
                script: None,
                hang_entered: Some(Arc::clone(&entered)),
                hang_dropped: Some(Arc::clone(&dropped)),
                calls: ChatLog::default(),
            },
            HangingChat { entered, dropped },
        )
    }

    /// A handle onto this provider's [`ChatLog`], to keep after the
    /// provider is moved into a `ProviderRegistry`.
    pub(crate) fn call_log(&self) -> ChatLog {
        self.calls.clone()
    }
}

#[cfg(test)]
#[async_trait::async_trait]
impl Provider for StubProvider {
    fn name(&self) -> &str {
        "stub"
    }

    async fn chat(
        &self,
        system: Option<&str>,
        messages: &[ChatMessage],
        tools: Option<&[crate::provider::ToolSpec]>,
    ) -> anyhow::Result<crate::provider::ChatResponse> {
        self.calls.1.lock().unwrap().push(messages.to_vec());
        self.calls.0.lock().unwrap().push((
            system.map(|s| s.to_string()),
            tools
                .map(|specs| specs.iter().map(|s| s.name.to_string()).collect())
                .unwrap_or_default(),
        ));
        let Some(script) = &self.script else {
            // Hold a guard whose Drop flips `hang_dropped` before awaiting
            // forever, so a caller that aborts this future (rather than
            // waiting for it) leaves proof behind.
            struct DroppedFlag(Arc<std::sync::atomic::AtomicUsize>);
            impl Drop for DroppedFlag {
                fn drop(&mut self) {
                    self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }
            }
            let flag = self
                .hang_dropped
                .clone()
                .expect("hanging StubProvider always carries a drop flag");
            let _guard = DroppedFlag(flag);
            // Announce the guard only once it exists: a test that waits for
            // this before cancelling knows the drop flag has something to
            // fire.
            self.hang_entered
                .as_ref()
                .expect("hanging StubProvider always carries an entry counter")
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            std::future::pending::<()>().await;
            unreachable!()
        };
        match script.lock().unwrap().pop_front() {
            Some(Ok(resp)) => Ok(resp),
            Some(Err(msg)) => Err(anyhow::anyhow!(msg)),
            None => Err(anyhow::anyhow!("StubProvider script exhausted")),
        }
    }
}

/// Keepalive for every test fixture but the one asserting on it. Off, so
/// no unrelated test carries a background ping timer.
#[cfg(test)]
const DEFAULT_TEST_ACP_KEEPALIVE_SECS: u64 = 0;

#[cfg(test)]
impl ServeState {
    /// State backed by temp directories and a stub provider that answers "ok".
    pub(crate) fn for_test(acp_enabled: bool) -> Arc<Self> {
        Self::for_test_scripted(
            acp_enabled,
            vec![crate::provider::ChatResponse {
                prompt_usage: None,
                text: Some("ok".to_string()),
                tool_calls: Vec::new(),
                stop_reason: None,
            }],
        )
    }

    /// [`Self::for_test`] with `[autonomous] consult_room` configured but
    /// no consult set, as on a host whose room's channel is not up.
    pub(crate) fn for_test_with_consult_room(room: &str) -> Arc<Self> {
        let mut state = Self::for_test(false);
        Arc::get_mut(&mut state)
            .expect("a fresh state has one owner")
            .config
            .autonomous
            .consult_room = Some(room.to_string());
        state
    }

    pub(crate) fn for_test_scripted(
        acp_enabled: bool,
        responses: Vec<crate::provider::ChatResponse>,
    ) -> Arc<Self> {
        Self::build_for_test(acp_enabled, StubProvider::new(responses))
    }

    /// Same as [`Self::for_test_scripted`], with an explicit round budget
    /// so a test can pin the cap instead of depending on the shipped
    /// default. Tests that do not care keep calling `for_test_scripted`.
    pub(crate) fn for_test_scripted_with_rounds(
        acp_enabled: bool,
        responses: Vec<crate::provider::ChatResponse>,
        rounds: crate::config::ToolRounds,
    ) -> Arc<Self> {
        Self::build_for_test_with(
            acp_enabled,
            StubProvider::new(responses),
            rounds,
            DEFAULT_TEST_ACP_KEEPALIVE_SECS,
        )
    }

    /// State whose `/acp` keepalive fires at `keepalive_secs` instead of
    /// the shipped 30s, so a test can watch a ping arrive without waiting
    /// half a minute for it. Every other constructor pins the keepalive
    /// *off*, so no other test pays for a timer it does not assert on.
    pub(crate) fn for_test_acp_keepalive(keepalive_secs: u64) -> Arc<Self> {
        Self::build_for_test_with(
            true,
            StubProvider::new(vec![crate::provider::ChatResponse {
                prompt_usage: None,
                text: Some("ok".to_string()),
                tool_calls: Vec::new(),
                stop_reason: None,
            }]),
            crate::config::ToolRounds::default(),
            keepalive_secs,
        )
    }

    /// Same as [`Self::for_test_scripted`], plus a [`ChatLog`] handle so
    /// a test can assert on what each `chat()` call actually received —
    /// not just the scripted outcome, but the `system`/`tools` a
    /// property (e.g. a subagent's own prompt and tool list) claims
    /// were wired through.
    pub(crate) fn for_test_scripted_with_log(
        acp_enabled: bool,
        responses: Vec<crate::provider::ChatResponse>,
    ) -> (Arc<Self>, ChatLog) {
        let provider = StubProvider::new(responses);
        let log = provider.call_log();
        (Self::build_for_test(acp_enabled, provider), log)
    }

    /// State whose provider never returns, so a turn stays in flight.
    /// The returned [`HangingChat`] reports when that `chat()` call was
    /// entered and when it was dropped.
    pub(crate) fn for_test_hanging(acp_enabled: bool) -> (Arc<Self>, HangingChat) {
        let (provider, hanging) = StubProvider::new_hanging();
        (Self::build_for_test(acp_enabled, provider), hanging)
    }

    fn build_for_test(acp_enabled: bool, provider: StubProvider) -> Arc<Self> {
        Self::build_for_test_with(
            acp_enabled,
            provider,
            crate::config::ToolRounds::default(),
            DEFAULT_TEST_ACP_KEEPALIVE_SECS,
        )
    }

    /// [`Self::for_test_scripted`] on a deployment with
    /// `[tools.host_access]` on and autonomous sessions `Trusted`, so the
    /// agent's own `shell` is offered to, and allowed in, an autonomous
    /// turn. Unix only, like its one caller.
    #[cfg(unix)]
    pub(crate) fn for_test_scripted_host_access(
        responses: Vec<crate::provider::ChatResponse>,
    ) -> Arc<Self> {
        Self::build_for_test_with_config(
            false,
            StubProvider::new(responses),
            crate::config::ToolRounds::default(),
            DEFAULT_TEST_ACP_KEEPALIVE_SECS,
            |config| {
                config.tools.fs.enabled = true;
                config.tools.shell.enabled = true;
                config.autonomous.origin = crate::config::AutonomousOrigin::Trusted;
                config.permission_profiles.insert(
                    "default".into(),
                    crate::config::PermissionProfileConfig {
                        tools: vec![
                            crate::config::ToolGroup::Fs,
                            crate::config::ToolGroup::Shell,
                            crate::config::ToolGroup::Mcp,
                        ],
                    },
                );
            },
        )
    }

    fn build_for_test_with(
        acp_enabled: bool,
        provider: StubProvider,
        rounds: crate::config::ToolRounds,
        acp_keepalive_secs: u64,
    ) -> Arc<Self> {
        Self::build_for_test_with_config(acp_enabled, provider, rounds, acp_keepalive_secs, |_| {})
    }

    fn build_for_test_with_config(
        acp_enabled: bool,
        provider: StubProvider,
        rounds: crate::config::ToolRounds,
        acp_keepalive_secs: u64,
        tweak: impl FnOnce(&mut Config),
    ) -> Arc<Self> {
        // Leak the TempDir guard on purpose: this is a test binary and the
        // OS reclaims the directory when it exits.
        let dir = Box::leak(Box::new(tempfile::tempdir().unwrap()));
        let base = dir.path().to_path_buf();
        let workspace_dir = base.join("workspace");
        std::fs::create_dir_all(&workspace_dir).unwrap();

        // Device auth fixture: one device ("developer-device") routed to
        // session_profile "developer", with its bearer token fixed at
        // "sa-acp-token" so the many tests presenting that literal keep
        // working. A static verifier stands in for the bridge.
        let mut config = Config::parse_for_test(
            r#"
[anthropic]
api_key = "test"

[profiles.dev]
provider = "stub"

[session_profile.developer]
profile  = "dev"
rooms    = []
"#,
        );
        config.acp = Some(crate::config::AcpConfig {
            enabled: acp_enabled,
            keepalive_secs: acp_keepalive_secs,
            stdio_session_profile: Some("developer".to_string()),
        });
        config.cli = Some(crate::config::CliConfig {
            profile: Some("developer".to_string()),
        });
        config.tools.tool_rounds = rounds;
        // MCP integration fixtures exercise a host that explicitly enables MCP.
        config.tools.mcp.enabled = true;
        tweak(&mut config);
        config
            .session_profiles
            .get_mut("developer")
            .unwrap()
            .devices = vec!["developer-device".to_string()];

        let device_auth = crate::device_auth::testing::device_auth(
            &[("sa-acp-token", "developer-device")],
            &config.session_profiles,
        );

        // Registered under both names: `provider_for_session` falls
        // through to the background provider when no session_profile is
        // pinned (as in the fixture_state_serves_the_scripted_provider
        // test above, which looks up an unpinned session), and the
        // background provider resolves the built-in "anthropic" key.
        let registry = ProviderRegistry::for_test(&["anthropic", "stub"], Arc::new(provider));

        // Same base directory as the cross-device store above: the ACP
        // store puts itself in an `acp/` subtree per namespace, so
        // sharing `base.join("sessions")` doesn't collide with `rpc/`.
        let tool_payload_cache =
            crate::tool_payload_cache::ToolPayloadCache::open(base.join("tool-payloads")).unwrap();
        let acp_session_store = Arc::new(AcpSessionStore::new(
            base.join("sessions"),
            Some(tool_payload_cache),
        ));
        let subagent_cache = Some(
            SubagentCache::open(base.join("subagents"), 8_388_608)
                .expect("test subagent_cache fixture should open"),
        );

        let converse_hub = converse_hub::ConverseHub::new(config.ambient.live_converse());
        Arc::new(Self {
            config: config.clone(),
            registry: Arc::new(registry),
            workspace: Arc::new(Workspace::new(
                workspace_dir,
                crate::config::DigestConfig::default(),
            )),
            tools: Arc::new(ToolSet::new(
                vec![Box::new(EchoTool::new())],
                Vec::new(),
                &config,
            )),
            permissions: Arc::new(acp_permissions::PermissionStore::open(
                base.join("acp-permissions.json"),
            )),
            cross_device_session_store: Arc::new(SessionStore::new(
                base.join("sessions"),
                "rpc",
                None,
            )),
            device_default_session_store: Arc::new(SessionStore::new(
                base.join("device-default"),
                "device-default",
                None,
            )),
            // Same layout production builds (`<sessions_base>/<ns>/autonomous/`,
            // here under the workspace dir) so a test asserting the
            // workspace-relative path a loop run writes actually exercises
            // the derived path, not a fallback string.
            autonomous_session_store: Arc::new(
                SessionStore::new(base.join("workspace").join("sessions"), "autonomous", None)
                    .with_dated_files(4),
            ),
            sessions: Default::default(),
            pending_sessions: Default::default(),
            session_profiles: Default::default(),
            session_voice_overrides: Default::default(),
            session_room_metadata: Default::default(),
            voice: None,
            image_cache: None,
            voice_subscribers: Default::default(),
            converse_hub,
            device_auth,
            open_acp_sessions: Default::default(),
            acp_session_store,
            acp_sessions: Default::default(),
            subagent_cache,
            acp_holds: Default::default(),
            background: crate::background::BackgroundTasks::in_memory(4),
            shell_runs: Default::default(),
            acp_terminals: Default::default(),
            consult: Default::default(),
            avatar_hub: crate::avatar_hub::AvatarHub::disabled("a test draws nothing".into()),
        })
    }
}

#[cfg(test)]
const TEST_HOST_TOOLS: &[&str] = &[
    "file_read",
    "image_read",
    "attachment_save",
    "file_write",
    "file_append",
    "file_delete",
    "dir_list",
    "dir_walk",
    "shell",
];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::acp_session::{EventBody, StoredPart};
    use crate::provider::{Role, UserInputKind};

    #[tokio::test]
    async fn task6_acp_group_visibility_execution_and_persistence() {
        for (permission, runs) in [("chat", false), ("default", true)] {
            let cfg = Config::parse_for_test(&format!(
                "[anthropic]\napi_key='test'\n[session_profile.ops]\nprofile='default'\npermission='{permission}'\n[tools.fs]\nenabled=true\n"
            ));
            let mut state = ServeState::for_test_scripted(
                true,
                vec![
                    crate::provider::ChatResponse {
                        text: None,
                        prompt_usage: None,
                        stop_reason: None,
                        tool_calls: vec![
                            crate::provider::ToolCall {
                                id: "write".into(),
                                name: "file_write".into(),
                                input: json!({"path":"notes/x.md","content":"written"}),
                            },
                            crate::provider::ToolCall {
                                id: "probe".into(),
                                name: "gate_probe".into(),
                                input: json!({}),
                            },
                        ]
                        .into_iter()
                        .filter(|call| runs || call.name != "gate_probe")
                        .collect(),
                    },
                    final_round("done"),
                ],
            );
            let (_dir, root, ws) = crate::tools::config_tools::test_workspace();
            let tools = crate::tools::default_tool_set(ws, None, &[], 4, &cfg).await;
            let probe = GateProbe::new();
            tools.register_tool(Box::new(Arc::clone(&probe))).await;
            let inner = Arc::get_mut(&mut state).unwrap();
            inner.config = cfg;
            inner.tools = tools;
            let sid = format!("acp-{permission}");
            state
                .acp_session_store
                .create(&sid, "default", "/tmp")
                .unwrap();
            state.acp_sessions.lock().await.insert(sid.clone());
            state
                .session_profiles
                .lock()
                .await
                .insert(sid.clone(), "ops".into());
            let host: Arc<dyn TurnHost> = Arc::new(AutonomousHost {
                origin: crate::tools::policy::Origin::Acp {
                    mode: crate::tools::policy::SessionMode::Bypass,
                    session_profile: "ops".into(),
                },
                consult: None,
            });
            run_llm_turn(
                Arc::clone(&state),
                sid.clone(),
                ChatMessage::user("go"),
                host,
                None,
            )
            .await;
            assert_eq!(root.join("notes/x.md").exists(), runs);
            if runs {
                assert_eq!(probe.seen(), Some(("ops".into(), permission.into())));
                assert_eq!(
                    std::fs::read_to_string(root.join("notes/x.md")).unwrap(),
                    "written"
                );
            } else {
                // The probe was not requested in this leg; filesystem absence and
                // the persisted refusal below demonstrate the denied write instead.
                assert_eq!(probe.seen(), None);
                assert!(state.acp_session_store.history_for_model(&sid).unwrap().iter().flat_map(|m| &m.parts).any(|p| matches!(p, ContentPart::ToolResult { content, .. } if content.contains("permission_profile.chat.tools"))));
            }
        }
    }

    #[tokio::test]
    async fn an_unroutable_name_and_an_unregistered_name_are_both_not_offered() {
        let state = ServeState::for_test_scripted(
            false,
            vec![
                crate::provider::ChatResponse {
                    prompt_usage: None,
                    text: None,
                    tool_calls: vec![
                        crate::provider::ToolCall {
                            id: "unroutable".into(),
                            name: "shell_start".into(),
                            input: json!({}),
                        },
                        crate::provider::ToolCall {
                            id: "unregistered".into(),
                            name: "not_registered_here".into(),
                            input: json!({}),
                        },
                    ],
                    stop_reason: None,
                },
                final_round("done"),
            ],
        );
        let unroutable = RiskyTool::new();
        let ran = unroutable.ran_flag();
        let mut spec = unroutable.spec.clone();
        spec.name = "shell_start".into();
        let mut unroutable = unroutable;
        unroutable.spec = spec;
        state.tools.register_tool(Box::new(unroutable)).await;

        run_llm_turn(
            Arc::clone(&state),
            "unroutable-and-unregistered".into(),
            ChatMessage::user("go"),
            Arc::new(NullProgress),
            None,
        )
        .await;

        let messages = state.sessions.lock().await;
        let history = messages.get("unroutable-and-unregistered").unwrap();
        for id in ["unroutable", "unregistered"] {
            let name = if id == "unroutable" {
                "shell_start"
            } else {
                "not_registered_here"
            };
            let expected = crate::tools::policy::refusal_message(
                name,
                crate::tools::policy::Refusal::NotOffered,
            );
            assert!(
                history.iter().flat_map(|m| &m.parts).any(|part| {
                    matches!(part, ContentPart::ToolResult { tool_use_id, content }
                    if tool_use_id == id && content == &expected)
                }),
                "{id}: {history:?}"
            );
        }
        assert!(!ran.load(std::sync::atomic::Ordering::SeqCst));
    }

    /// The stored tool results come back in the order the model made the
    /// calls, not the order the tools happened to resolve in — and a
    /// refused call's result sits at its own call position instead of
    /// trailing everything else (#464).
    #[tokio::test]
    async fn tool_results_are_stored_in_call_order_with_refusals_interleaved() {
        let state = ServeState::for_test_scripted(
            false,
            vec![
                crate::provider::ChatResponse {
                    prompt_usage: None,
                    text: None,
                    tool_calls: vec![
                        crate::provider::ToolCall {
                            id: "a".into(),
                            name: "echo".into(),
                            input: json!({"text": "A"}),
                        },
                        crate::provider::ToolCall {
                            id: "b".into(),
                            name: "no_such_tool".into(),
                            input: json!({}),
                        },
                        crate::provider::ToolCall {
                            id: "c".into(),
                            name: "echo".into(),
                            input: json!({"text": "C"}),
                        },
                    ],
                    stop_reason: None,
                },
                final_round("done"),
            ],
        );
        state.tools.register_tool(Box::new(EchoTool::new())).await;

        run_llm_turn(
            Arc::clone(&state),
            "call-order".into(),
            ChatMessage::user("go"),
            Arc::new(NullProgress),
            None,
        )
        .await;

        let messages = state.sessions.lock().await;
        let history = messages.get("call-order").expect("the session exists");
        let result_ids: Vec<String> = history
            .iter()
            .flat_map(|m| &m.parts)
            .filter_map(|part| match part {
                ContentPart::ToolResult { tool_use_id, .. } => Some(tool_use_id.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(
            result_ids,
            vec!["a".to_string(), "b".to_string(), "c".to_string()],
            "tool results must pair with the calls in call order: {history:?}"
        );
        let refused = history
            .iter()
            .flat_map(|m| &m.parts)
            .find_map(|part| match part {
                ContentPart::ToolResult {
                    tool_use_id,
                    content,
                } if tool_use_id == "b" => Some(content.clone()),
                _ => None,
            })
            .expect("the refused call still owes the model a tool_result");
        assert!(
            refused.contains("not available"),
            "the refusal reason must be preserved: {refused}"
        );
    }

    #[tokio::test]
    async fn rpc_device_binding_reaches_the_turns_permission_scope() {
        use axum::http::header;

        let provider = StubProvider::new(vec![
            crate::provider::ChatResponse {
                prompt_usage: None,
                text: None,
                tool_calls: vec![crate::provider::ToolCall {
                    id: "probe".into(),
                    name: "gate_probe".into(),
                    input: json!({}),
                }],
                stop_reason: None,
            },
            final_round("done"),
        ]);
        let mut state = ServeState::build_for_test(false, provider);
        {
            let inner = Arc::get_mut(&mut state).unwrap();
            inner
                .config
                .session_profiles
                .get_mut("developer")
                .unwrap()
                .permission = Some("device_ops".into());
            inner.config.permission_profiles.insert(
                "device_ops".into(),
                crate::config::PermissionProfileConfig { tools: vec![] },
            );
            inner.config.session_profiles.insert(
                "other".into(),
                crate::config::SessionProfileConfig {
                    profile: "dev".into(),
                    permission: Some("chat".into()),
                    memory_namespace: None,
                    session_policy: None,
                    rooms: vec![],
                    voice_pipeline: None,
                    api_keys: vec![],
                    devices: vec![],
                    ..Default::default()
                },
            );
        }
        let probe = GateProbe::new();
        state
            .tools
            .register_tool(Box::new(Arc::clone(&probe)))
            .await;

        let init = rpc_post(
            State(Arc::clone(&state)),
            HeaderMap::from_iter([(
                header::AUTHORIZATION,
                HeaderValue::from_static("Bearer sa-acp-token"),
            )]),
            Json(JsonRpcRequest {
                jsonrpc: Some("2.0".into()),
                id: Some(json!(1)),
                method: "initialize".into(),
                params: Some(json!({})),
            }),
        )
        .await
        .into_response();
        let sid = init
            .headers()
            .get("session-id")
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        state
            .session_profiles
            .lock()
            .await
            .insert(sid.clone(), "other".into());
        // Re-initialize the same session: the authenticated device binding must
        // replace a stale pin, not coexist with it as another profile source.
        let _ = rpc_post(
            State(Arc::clone(&state)),
            HeaderMap::from_iter([
                (
                    header::AUTHORIZATION,
                    HeaderValue::from_static("Bearer sa-acp-token"),
                ),
                (
                    header::HeaderName::from_static("session-id"),
                    HeaderValue::from_str(&sid).unwrap(),
                ),
            ]),
            Json(JsonRpcRequest {
                jsonrpc: Some("2.0".into()),
                id: Some(json!(2)),
                method: "initialize".into(),
                params: Some(json!({})),
            }),
        )
        .await
        .into_response();

        let response = rpc_post(
            State(Arc::clone(&state)),
            HeaderMap::from_iter([
                (
                    header::AUTHORIZATION,
                    HeaderValue::from_static("Bearer sa-acp-token"),
                ),
                (
                    header::HeaderName::from_static("session-id"),
                    HeaderValue::from_str(&sid).unwrap(),
                ),
            ]),
            Json(JsonRpcRequest {
                jsonrpc: Some("2.0".into()),
                id: Some(json!(3)),
                method: "chat".into(),
                params: Some(json!({"content": "go"})),
            }),
        )
        .await
        .into_response();
        axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();

        assert_eq!(
            probe.seen(),
            Some(("developer".into(), "device_ops".into()))
        );
        assert_eq!(
            state
                .session_profiles
                .lock()
                .await
                .get(&sid)
                .map(String::as_str),
            Some("developer")
        );
    }

    #[tokio::test]
    async fn task6_non_acp_turn_uses_its_pinned_profile() {
        let mut state = ServeState::for_test_scripted(
            false,
            vec![
                crate::provider::ChatResponse {
                    prompt_usage: None,
                    text: None,
                    tool_calls: vec![crate::provider::ToolCall {
                        id: "c".into(),
                        name: "heartbeat_config".into(),
                        input: json!({}),
                    }],
                    stop_reason: None,
                },
                final_round("done"),
            ],
        );
        Arc::get_mut(&mut state).unwrap().config = Config::parse_for_test(
            "[anthropic]\napi_key='test'\n[session_profile.ops]\nprofile='default'\npermission='chat'\n",
        );
        let probe = AdminProfileProbe::new();
        state
            .tools
            .register_tool(Box::new(Arc::clone(&probe)))
            .await;
        state
            .session_profiles
            .lock()
            .await
            .insert("rpc-pinned".into(), "ops".into());
        run_llm_turn(
            Arc::clone(&state),
            "rpc-pinned".into(),
            ChatMessage::user("go"),
            Arc::new(NullProgress),
            None,
        )
        .await;
        assert_eq!(probe.seen(), Some(Some("ops".into())));
    }

    #[tokio::test]
    async fn task6_acp_connection_profile_beats_shared_session_pin() {
        use crate::tools::policy::{Origin, SessionMode};
        let mut state = ServeState::for_test_scripted(
            true,
            vec![
                crate::provider::ChatResponse {
                    prompt_usage: None,
                    text: None,
                    tool_calls: vec![crate::provider::ToolCall {
                        id: "c".into(),
                        name: "heartbeat_config".into(),
                        input: json!({}),
                    }],
                    stop_reason: None,
                },
                final_round("done"),
            ],
        );
        Arc::get_mut(&mut state).unwrap().config = Config::parse_for_test(
            "[anthropic]\napi_key='test'\n[session_profile.ops]\nprofile='default'\n[session_profile.other]\nprofile='default'\n",
        );
        let probe = AdminProfileProbe::new();
        state
            .tools
            .register_tool(Box::new(Arc::clone(&probe)))
            .await;
        state.acp_sessions.lock().await.insert("shared".into());
        state
            .session_profiles
            .lock()
            .await
            .insert("shared".into(), "other".into());
        let host = AutonomousHost {
            origin: Origin::Acp {
                mode: SessionMode::Bypass,
                session_profile: "ops".into(),
            },
            consult: None,
        };
        run_llm_turn(
            Arc::clone(&state),
            "shared".into(),
            ChatMessage::user("go"),
            Arc::new(host),
            None,
        )
        .await;
        assert_eq!(probe.seen(), Some(Some("ops".into())));
    }

    /// Without `[serve]` there is no address, and `run` must neither bind
    /// nor return early: it is what `serve` waits on, so returning before
    /// shutdown would stop the whole agent.
    #[tokio::test]
    async fn without_an_address_run_waits_for_shutdown_and_binds_nothing() {
        let state = ServeState::for_test_scripted(false, Vec::new());
        let shutdown = tokio_util::sync::CancellationToken::new();
        let task = tokio::spawn(run(None, state, None, shutdown.clone()));
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(!task.is_finished(), "run returned before shutdown");
        shutdown.cancel();
        task.await.unwrap().unwrap();
    }

    /// A refused tool still gets a `tool_result`, and the turn carries
    /// on. Refusing must not look to the model like the tool vanished,
    /// and must not end the turn — the model may have another route.
    #[tokio::test]
    async fn a_refused_tool_returns_a_result_and_the_turn_continues() {
        use crate::tools::policy::Origin;

        /// Records what it was told, so the test can assert a refused
        /// call is still reported as starting and ending. A client that
        /// hears `tool_start` and never `tool_end` leaves the entry
        /// spinning in its tool list forever.
        #[derive(Default)]
        struct ChannelHost {
            started: std::sync::Mutex<Vec<String>>,
            ended: std::sync::Mutex<Vec<String>>,
        }
        #[async_trait::async_trait]
        impl TurnHost for ChannelHost {
            async fn tool_start(&self, id: &str, _name: &str, _input: &Value) {
                self.started.lock().unwrap().push(id.to_string());
            }
            async fn tool_end(&self, id: &str, _name: &str) {
                self.ended.lock().unwrap().push(id.to_string());
            }
            async fn turn_error(&self, _message: &str) {}
            fn origin(&self) -> Origin {
                Origin::Channel {
                    session_profile: "default".into(),
                }
            }
        }

        // The default profile does not grant shell, so the call is refused. The
        // second scripted response is the model carrying on afterwards.
        let state = ServeState::for_test_scripted(
            true,
            vec![
                crate::provider::ChatResponse {
                    prompt_usage: None,
                    text: None,
                    tool_calls: vec![crate::provider::ToolCall {
                        id: "call-1".to_string(),
                        name: "risky".to_string(),
                        input: json!({}),
                    }],
                    stop_reason: None,
                },
                crate::provider::ChatResponse {
                    prompt_usage: None,
                    text: Some("could not run that".to_string()),
                    tool_calls: Vec::new(),
                    stop_reason: None,
                },
            ],
        );
        let mut risky = RiskyTool::new();
        // Offered by name, but the shell group is not granted by default.
        risky.spec.group = Some(crate::config::ToolGroup::Shell);
        let ran = risky.ran_flag();
        state.tools.register_tool(Box::new(risky)).await;

        let host = Arc::new(ChannelHost::default());
        let outcome = run_llm_turn(
            Arc::clone(&state),
            "s-refused".to_string(),
            ChatMessage::user("run it"),
            Arc::clone(&host) as Arc<dyn TurnHost>,
            None,
        )
        .await;

        assert_eq!(outcome.text.as_deref(), Some("could not run that"));
        assert!(
            !ran.load(std::sync::atomic::Ordering::SeqCst),
            "a refused tool must not have executed"
        );

        // The model must still be told what happened to the call it
        // made. Asserting on the turn's own text is not enough: the
        // scripted provider ignores the history it is handed, so an
        // implementation that refused the tool and then dropped its
        // result entirely would produce exactly the same reply — and
        // would fail the *next* real provider request with a 400,
        // because a tool_use without its tool_result is malformed.
        let history = state.sessions.lock().await;
        let messages = history.get("s-refused").expect("the session exists");
        let refusal = messages
            .iter()
            .flat_map(|m| &m.parts)
            .find_map(|part| match part {
                ContentPart::ToolResult {
                    tool_use_id,
                    content,
                } if tool_use_id == "call-1" => Some(content.clone()),
                _ => None,
            })
            .expect("the refused call still owes the model a tool_result");
        assert!(
            refusal.contains("risky"),
            "the refusal should name the tool, got {refusal}"
        );

        // Started and never ended leaves the entry spinning in a
        // client's tool list.
        assert_eq!(*host.started.lock().unwrap(), vec!["call-1".to_string()]);
        assert_eq!(*host.ended.lock().unwrap(), vec!["call-1".to_string()]);
    }

    /// The same call is allowed once the origin is a trusted one, so
    /// the refusal above is the policy talking and not a broken tool.
    #[tokio::test]
    async fn a_trusted_origin_runs_the_same_tool() {
        let state = ServeState::for_test_scripted(
            true,
            vec![
                crate::provider::ChatResponse {
                    prompt_usage: None,
                    text: None,
                    tool_calls: vec![crate::provider::ToolCall {
                        id: "call-1".to_string(),
                        name: "risky".to_string(),
                        input: json!({}),
                    }],
                    stop_reason: None,
                },
                crate::provider::ChatResponse {
                    prompt_usage: None,
                    text: Some("ran it".to_string()),
                    tool_calls: Vec::new(),
                    stop_reason: None,
                },
            ],
        );
        let risky = RiskyTool::new();
        let ran = risky.ran_flag();
        state.tools.register_tool(Box::new(risky)).await;

        let outcome = run_llm_turn(
            Arc::clone(&state),
            "s-allowed".to_string(),
            ChatMessage::user("run it"),
            Arc::new(NullProgress),
            None,
        )
        .await;

        assert_eq!(outcome.text.as_deref(), Some("ran it"));
        assert!(
            ran.load(std::sync::atomic::Ordering::SeqCst),
            "a trusted origin must have executed it"
        );
    }

    /// The control case for the ACP test in `serve::acp`: `/rpc` and A2A
    /// call `run_llm_turn` with no ACP session behind them, so no profile
    /// is scoped and the admin tools refuse. Asserting `None` — not merely
    /// "not 'developer'" — keeps the two paths distinguishable.
    #[tokio::test]
    async fn a_non_acp_turn_scopes_the_implicit_session_profile() {
        let state = ServeState::for_test_scripted(
            true,
            vec![
                crate::provider::ChatResponse {
                    prompt_usage: None,
                    text: None,
                    tool_calls: vec![crate::provider::ToolCall {
                        id: "call-1".to_string(),
                        name: "heartbeat_config".to_string(),
                        input: json!({"action": "list"}),
                    }],
                    stop_reason: None,
                },
                crate::provider::ChatResponse {
                    prompt_usage: None,
                    text: Some("done".to_string()),
                    tool_calls: Vec::new(),
                    stop_reason: None,
                },
            ],
        );
        let probe = AdminProfileProbe::new();
        state
            .tools
            .register_tool(Box::new(Arc::clone(&probe)))
            .await;

        run_llm_turn(
            Arc::clone(&state),
            "s-plain".to_string(),
            ChatMessage::user("go"),
            Arc::new(NullProgress),
            None,
        )
        .await;

        assert_eq!(
            probe.seen(),
            Some(Some("default".into())),
            "the implicit profile is scoped here"
        );
    }

    #[tokio::test]
    async fn a_room_voice_override_wins_and_absence_keeps_the_profile_pipeline() {
        let mut state = ServeState::for_test_scripted(false, vec![]);
        let state_mut = Arc::get_mut(&mut state).unwrap();
        state_mut.config = Config::parse_for_test(
            r#"
[profiles.dev]
provider = "anthropic"
[session_profile.ops]
profile = "dev"
voice_pipeline = "default"
[discord]
bot_token = "t"
[[discord.rooms]]
room_id = "inherited"
profile = "ops"
[[discord.rooms]]
room_id = "overridden"
profile = "ops"
voice_pipeline = "room"
[voice_pipeline.default]
stt_provider = "stt"
tts_provider = "tts"
language = "ja"
[voice_pipeline.room]
stt_provider = "stt"
tts_provider = "tts"
language = "en"
[stt_provider.stt]
type = "mock"
transcript = "hello"
[tts_provider.tts]
type = "mock"
"#,
        );
        state_mut.voice = Some(Arc::new(
            VoiceProviders::from_config(&state_mut.config).unwrap(),
        ));
        assert!(state_mut.config.validate_session_profiles().is_empty());
        state.pin_session_profile("s1", None, "inherited").await;
        state.pin_session_profile("s2", None, "overridden").await;
        assert_eq!(
            resolve_voice_pipeline(&state, "s1")
                .await
                .ok()
                .unwrap()
                .language
                .as_deref(),
            Some("ja")
        );
        assert_eq!(
            resolve_voice_pipeline(&state, "s2")
                .await
                .ok()
                .unwrap()
                .language
                .as_deref(),
            Some("en")
        );
        // An authenticated explicit profile is never replaced by a room's binding.
        state.pin_session_profile("s3", Some("ops"), "").await;
        assert_eq!(
            resolve_voice_pipeline(&state, "s3")
                .await
                .ok()
                .unwrap()
                .language
                .as_deref(),
            Some("ja")
        );
        state.pin_session_profile("s1", Some("missing"), "").await;
        assert!(matches!(
            resolve_voice_pipeline(&state, "s1").await,
            Err(VoicePipelineLookup::NotConfigured)
        ));
    }

    /// A config tool must be reachable through the room profile an ACP
    /// session pinned — the whole grant this branch wires. Read
    /// end to end through `run_llm_turn`, not by inspecting fields: an
    /// implementation that computed the profile but never scoped it
    /// around tool execution (or scoped a value other than the session's
    /// pinned one) must fail here, the way Task 4's probe would.
    ///
    /// The tool is a real `ConfigTool` over a real workspace with
    /// `admin` enabled and listed by its permission profile; the turn is an ACP turn
    /// only by `state.acp_sessions` plus the pin in
    /// `session_profiles`, exactly what `session/new` writes. The
    /// policy layer is left at the default `Origin::Unattended` so the
    /// profile gate is the only permission this call passes through —
    /// if the profile does not reach the tool, the call is refused.
    #[tokio::test]
    async fn an_acp_turn_carries_its_pinned_session_profile_to_its_tools() {
        let (state, _dir) = scripted_state_with_agent_config(vec!["ops".to_string()]).await;

        // The pin `session/new` writes: ACP session + a room profile name.
        let sid = "acp-profile-carry".to_string();
        state.acp_sessions.lock().await.insert(sid.clone());
        state
            .session_profiles
            .lock()
            .await
            .insert(sid.clone(), "ops".to_string());

        let outcome = run_llm_turn(
            Arc::clone(&state),
            sid.clone(),
            ChatMessage::user("list the agents"),
            Arc::new(NullProgress),
            None,
        )
        .await;

        assert_eq!(outcome.text.as_deref(), Some("listed"));
        let result = tool_result_for(&state, &sid, "call-1").await;
        assert!(
            result.contains("No agents definitions."),
            "the profile gate must have opened: got {result}"
        );
    }

    /// The fail-closed half: a turn on a transport that pins no profile
    /// (`/rpc` — not in `acp_sessions`) is refused by the profile gate
    /// even though a profile is on the allow list, and the turn still
    /// carries on with the refusal as the tool's result.
    #[tokio::test]
    async fn a_non_acp_turn_is_refused_by_the_profile_gate() {
        let (state, _dir) = scripted_state_with_agent_config(vec!["ops".to_string()]).await;

        // Not registered in `acp_sessions`, so this is an /rpc session —
        // `run_llm_turn` must hand its tools no profile at all, not the
        // one some *other* session pinned.
        let sid = "rpc-no-profile".to_string();
        state
            .session_profiles
            .lock()
            .await
            .insert("some-other-session".to_string(), "ops".to_string());

        run_llm_turn(
            Arc::clone(&state),
            sid.clone(),
            ChatMessage::user("list the agents"),
            Arc::new(NullProgress),
            None,
        )
        .await;

        let result = tool_result_for(&state, &sid, "call-1").await;
        assert!(
            result.contains("Permission denied") && result.contains("permission_profile"),
            "a /rpc turn must be refused by the profile gate: got {result}"
        );
    }

    /// The state + real `agent_config` tool the two wiring tests above
    /// share: a scripted one-round-then-answer provider, and a
    /// `ConfigTool` over `state.workspace` itself with
    /// `admin` enabled and listed for `profiles`. The framework
    /// workspace the tool writes through is opened over the same
    /// directory (`Workspace::from_root` needs the `.sapphire-agent`
    /// marker), with a shared cache dir under the system temp dir.
    ///
    /// The returned `TempDir` must be held: it is the only thing keeping
    /// the workspace directory (and everything pointing into it) alive.
    #[cfg(test)]
    async fn scripted_state_with_agent_config(
        profiles: Vec<String>,
    ) -> (Arc<ServeState>, Box<tempfile::TempDir>) {
        static TEST_CTX: sapphire_framework::workspace::AppContext =
            sapphire_framework::workspace::AppContext::new("sapphire-agent").allow_external_paths();
        let ctx = &TEST_CTX;
        // First writer wins, so the cache dir must not live inside any one
        // call's TempDir: the first test to finish would delete it out
        // from under the other's still-open redb files (Access denied on
        // Windows).
        ctx.set_cache_dir(crate::test_support::test_cache_dir(
            "sapphire-agent-serve-test-cache",
        ));

        let mut state = ServeState::for_test_scripted(
            true,
            vec![
                crate::provider::ChatResponse {
                    prompt_usage: None,
                    text: None,
                    tool_calls: vec![crate::provider::ToolCall {
                        id: "call-1".to_string(),
                        name: "agent_config".to_string(),
                        input: json!({"action": "list"}),
                    }],
                    stop_reason: None,
                },
                crate::provider::ChatResponse {
                    prompt_usage: None,
                    text: Some("listed".to_string()),
                    tool_calls: Vec::new(),
                    stop_reason: None,
                },
            ],
        );
        let dir = Box::new(tempfile::tempdir().unwrap());
        let root = dir.path().to_path_buf();
        // `state.workspace`'s own dir is inside the leaked fixture base,
        // not this one — the tool's `workspace_root` is what matters, so
        // point both at the same root.
        std::fs::create_dir_all(root.join(".sapphire-agent")).unwrap();

        let config = &mut Arc::get_mut(&mut state).unwrap().config;
        config.tools.admin.enabled = true;
        for name in profiles {
            config.session_profiles.insert(
                name,
                crate::config::SessionProfileConfig {
                    profile: "default".into(),
                    permission: Some("admin".into()),
                    ..Default::default()
                },
            );
        }
        // Permit the call through the shared table so these tests exercise
        // the profile scoped around the tool execution itself.
        config.permission_profiles.insert(
            "admin".into(),
            crate::config::PermissionProfileConfig {
                tools: vec![crate::config::ToolGroup::Admin],
            },
        );
        let config = config.clone();
        Arc::get_mut(&mut state).unwrap().tools =
            Arc::new(crate::tools::ToolSet::new(vec![], vec![], &config));
        let sw = sapphire_framework::workspace::Workspace::from_root(ctx, &root).unwrap();
        let ws = Arc::new(sapphire_framework::workspace::WorkspaceState::open(sw).unwrap());

        state
            .tools
            .register_tool(Box::new(crate::tools::config_tools::ConfigTool::new(
                crate::tools::config_tools::ConfigDir::Agents,
                root,
                config,
                ws,
                None,
                std::sync::Weak::new(),
            )))
            .await;
        (state, dir)
    }

    /// The text of the `tool_result` answering `tool_use_id` in `sid`'s
    /// history — the way the model itself would see it.
    async fn tool_result_for(state: &Arc<ServeState>, sid: &str, tool_use_id: &str) -> String {
        let history = state.sessions.lock().await;
        let messages = history.get(sid).expect("the session exists");
        messages
            .iter()
            .flat_map(|m| &m.parts)
            .find_map(|part| match part {
                ContentPart::ToolResult {
                    tool_use_id: id,
                    content,
                } if id == tool_use_id => Some(content.clone()),
                _ => None,
            })
            .expect("the call still owes the model a tool_result")
    }

    /// Register (but do not complete) a background task for `sid`.
    fn finished_task_pending(state: &Arc<ServeState>, sid: &str, agent: &str) -> String {
        state
            .background
            .register(
                sid,
                crate::background::TaskKind::Subagent {
                    agent: agent.to_string(),
                    handle: "h".to_string(),
                },
                agent.to_string(),
            )
            .unwrap()
    }

    /// Register a completed background task for `sid` and return its id.
    fn finished_task(state: &Arc<ServeState>, sid: &str, agent: &str, text: &str) -> String {
        let id = state
            .background
            .register(
                sid,
                crate::background::TaskKind::Subagent {
                    agent: agent.to_string(),
                    handle: "h".to_string(),
                },
                agent.to_string(),
            )
            .unwrap();
        complete_task(state, sid, &id, text);
        id
    }

    fn complete_task(state: &Arc<ServeState>, sid: &str, id: &str, text: &str) {
        state.background.complete(
            sid,
            id,
            crate::background::Outcome::Finished {
                text: text.to_string(),
                refused: vec![],
            },
        );
    }

    /// A tool that completes the given background tasks (in order) when it
    /// runs, so their completions arrive in the middle of a turn.
    struct CompletesTasks {
        spec: ToolSpec,
        state: std::sync::Weak<ServeState>,
        sid: String,
        tasks: Vec<(String, String)>,
    }

    #[async_trait::async_trait]
    impl crate::tools::Tool for CompletesTasks {
        fn spec(&self) -> &ToolSpec {
            &self.spec
        }
        async fn execute(&self, _input: &Value) -> anyhow::Result<String> {
            let state = self.state.upgrade().unwrap();
            for (id, text) in &self.tasks {
                complete_task(&state, &self.sid, id, text);
            }
            Ok("tool ran".to_string())
        }
    }

    async fn register_completing_tool(
        state: &Arc<ServeState>,
        sid: &str,
        tasks: Vec<(String, String)>,
    ) {
        state
            .tools
            .register_tool(Box::new(CompletesTasks {
                spec: ToolSpec {
                    kind: crate::tools::ToolKind::Read,
                    group: None,
                    name: "completes".to_string().into(),
                    description: String::new().into(),
                    input_schema: json!({"type": "object"}),
                },
                state: Arc::downgrade(state),
                sid: sid.to_string(),
                tasks,
            }))
            .await;
    }

    fn tool_round(id: &str) -> crate::provider::ChatResponse {
        crate::provider::ChatResponse {
            prompt_usage: None,
            text: None,
            tool_calls: vec![crate::provider::ToolCall {
                id: id.to_string(),
                name: "completes".to_string(),
                input: json!({}),
            }],
            stop_reason: None,
        }
    }

    fn final_round(text: &str) -> crate::provider::ChatResponse {
        crate::provider::ChatResponse {
            prompt_usage: None,
            text: Some(text.to_string()),
            tool_calls: Vec::new(),
            stop_reason: None,
        }
    }

    fn texts_of(msg: &ChatMessage) -> Vec<String> {
        msg.parts
            .iter()
            .filter_map(|p| match p {
                ContentPart::Text(t) => Some(t.clone()),
                _ => None,
            })
            .collect()
    }

    async fn persisted(state: &Arc<ServeState>, sid: &str) -> Vec<ChatMessage> {
        state
            .store_for_session(sid)
            .load_session(sid)
            .unwrap_or_default()
    }

    #[tokio::test]
    async fn a_completion_is_prepended_to_the_next_turn() {
        let state = ServeState::for_test_scripted(true, vec![final_round("noted")]);
        let sid = "bg-turn-start".to_string();
        finished_task(&state, &sid, "scout", "found it");

        run_llm_turn(
            Arc::clone(&state),
            sid.clone(),
            ChatMessage::user("what now?"),
            Arc::new(NullProgress),
            None,
        )
        .await;

        let msgs = persisted(&state, &sid).await;
        let texts = texts_of(&msgs[0]);
        assert_eq!(texts.len(), 2, "completion then the user's own text");
        assert!(
            texts[0].contains("[Background task bg-"),
            "got {}",
            texts[0]
        );
        assert!(texts[0].contains("found it"));
        assert_eq!(texts[1], "what now?");
        assert!(!state.background.has_pending_or_inbox(&sid));
    }

    /// An ACP session whose file was never created cannot persist the user
    /// message; the completion prepended to it must go back to the inbox.
    #[tokio::test]
    async fn a_completion_whose_message_was_not_saved_is_redelivered() {
        let state = ServeState::for_test_scripted(true, vec![final_round("ok")]);
        let sid = "acp-unsaved".to_string();
        state.acp_sessions.lock().await.insert(sid.clone());
        finished_task(&state, &sid, "scout", "found it");

        run_llm_turn(
            Arc::clone(&state),
            sid.clone(),
            ChatMessage::user("hi"),
            Arc::new(NullProgress),
            None,
        )
        .await;

        assert!(
            state.background.has_inbox(&sid),
            "an unsaved delivery must not be lost"
        );
    }

    #[tokio::test]
    async fn a_completion_lands_between_rounds_beside_tool_results() {
        let state =
            ServeState::for_test_scripted(true, vec![tool_round("call-1"), final_round("done")]);
        let sid = "bg-between".to_string();
        let id = finished_task_pending(&state, &sid, "scout");
        register_completing_tool(&state, &sid, vec![(id, "mid-turn result".to_string())]).await;

        run_llm_turn(
            Arc::clone(&state),
            sid.clone(),
            ChatMessage::user("go"),
            Arc::new(NullProgress),
            None,
        )
        .await;

        let msgs = persisted(&state, &sid).await;
        let result_msg = msgs
            .iter()
            .find(|m| {
                m.parts
                    .iter()
                    .any(|p| matches!(p, ContentPart::ToolResult { .. }))
            })
            .expect("the tool_result message is on disk");
        assert!(matches!(
            result_msg.parts[0],
            ContentPart::ToolResult { .. }
        ));
        let texts = texts_of(result_msg);
        assert_eq!(texts.len(), 1);
        assert!(texts[0].contains("mid-turn result"));
        assert!(
            matches!(result_msg.parts.last(), Some(ContentPart::Text(_))),
            "the text follows the tool result"
        );
        // The pair is intact: repair has nothing to splice.
        let repaired = crate::session_storage::repair_tool_pairing(msgs.clone());
        assert_eq!(repaired.len(), msgs.len());
        assert!(!state.background.has_pending_or_inbox(&sid));
    }

    #[tokio::test]
    async fn two_completions_arrive_in_one_round_in_finish_order() {
        let state =
            ServeState::for_test_scripted(true, vec![tool_round("call-1"), final_round("done")]);
        let sid = "bg-order".to_string();
        let first = finished_task_pending(&state, &sid, "alpha");
        let second = finished_task_pending(&state, &sid, "beta");
        // Registered alpha, beta; finished beta, alpha.
        register_completing_tool(
            &state,
            &sid,
            vec![
                (second, "beta output".to_string()),
                (first, "alpha output".to_string()),
            ],
        )
        .await;

        run_llm_turn(
            Arc::clone(&state),
            sid.clone(),
            ChatMessage::user("go"),
            Arc::new(NullProgress),
            None,
        )
        .await;

        let msgs = persisted(&state, &sid).await;
        let result_msg = msgs
            .iter()
            .find(|m| {
                m.parts
                    .iter()
                    .any(|p| matches!(p, ContentPart::ToolResult { .. }))
            })
            .unwrap();
        let texts = texts_of(result_msg);
        assert_eq!(texts.len(), 2);
        assert!(texts[0].contains("beta output"), "got {texts:?}");
        assert!(texts[1].contains("alpha output"), "got {texts:?}");
    }

    #[tokio::test]
    async fn a_subagents_nested_loop_delivers_nothing() {
        let state =
            ServeState::for_test_scripted(true, vec![tool_round("call-1"), final_round("done")]);
        let sid = "bg-nested".to_string();
        let id = finished_task_pending(&state, &sid, "scout");
        register_completing_tool(&state, &sid, vec![(id, "for the parent".to_string())]).await;

        let provider = state.provider_for_session(&sid).await;
        let progress: Arc<dyn TurnHost> = Arc::new(NullProgress);
        let specs = state.tools.specs_filtered(|_| true).await;
        let mut history = vec![ChatMessage::user("go")];
        TurnLoop {
            state: &state,
            provider: &provider,
            system: None,
            tool_specs: &specs,
            progress: &progress,
            timer_origin: None,
            namespace: crate::config::DEFAULT_NAMESPACE_NAME.to_string(),
            persistence: None,
            subagent_depth: 1,
            session_profile: "default".into(),
        }
        .run(&mut history)
        .await;

        assert!(
            history.iter().all(|m| texts_of(m).is_empty()
                || m.parts
                    .iter()
                    .all(|p| !matches!(p, ContentPart::ToolResult { .. }))),
            "no text rides beside a nested loop's tool results"
        );
        assert!(
            state.background.has_inbox(&sid),
            "the completion stays for the session's own loop"
        );
    }

    /// A host whose turn holds, and which records the prose it was sent.
    struct HoldingHost {
        release: tokio_util::sync::CancellationToken,
        chunks: std::sync::Mutex<Vec<String>>,
    }

    impl HoldingHost {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                release: tokio_util::sync::CancellationToken::new(),
                chunks: std::sync::Mutex::new(Vec::new()),
            })
        }

        /// Wait until `n` pieces of prose have arrived.
        async fn wait_for_chunks(&self, n: usize) {
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                while self.chunks.lock().unwrap().len() < n {
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("the turn never got that far");
        }
    }

    #[async_trait::async_trait]
    impl TurnHost for HoldingHost {
        async fn tool_start(&self, _id: &str, _name: &str, _input: &Value) {}
        async fn tool_end(&self, _id: &str, _name: &str) {}
        async fn turn_error(&self, _message: &str) {}
        async fn message_chunk(&self, text: &str) {
            self.chunks.lock().unwrap().push(text.to_string());
        }
        fn hold_for_background(&self) -> Option<tokio_util::sync::CancellationToken> {
            Some(self.release.clone())
        }
    }

    fn spawn_turn(
        state: &Arc<ServeState>,
        sid: &str,
        host: Arc<dyn TurnHost>,
    ) -> tokio::task::JoinHandle<LlmTurnOutcome> {
        tokio::spawn(run_llm_turn(
            Arc::clone(state),
            sid.to_string(),
            ChatMessage::user("go"),
            host,
            None,
        ))
    }

    async fn finished(turn: tokio::task::JoinHandle<LlmTurnOutcome>) -> LlmTurnOutcome {
        tokio::time::timeout(std::time::Duration::from_secs(5), turn)
            .await
            .expect("the turn never ended")
            .unwrap()
    }

    /// Long enough for a turn that does not hold to have ended.
    async fn assert_held(turn: &tokio::task::JoinHandle<LlmTurnOutcome>) {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(!turn.is_finished(), "the turn ended with a task running");
    }

    #[tokio::test]
    async fn a_holding_turn_resumes_when_a_task_finishes() {
        let state = ServeState::for_test_scripted(
            true,
            vec![final_round("started"), final_round("all done")],
        );
        let sid = "hold-resume";
        let id = finished_task_pending(&state, sid, "scout");
        let host = HoldingHost::new();
        let turn = spawn_turn(&state, sid, host.clone());
        host.wait_for_chunks(1).await;
        assert_held(&turn).await;

        complete_task(&state, sid, &id, "found it");
        let outcome = finished(turn).await;

        assert_eq!(outcome.text.as_deref(), Some("started\n\nall done"));
        let msgs = persisted(&state, sid).await;
        let roles: Vec<_> = msgs.iter().map(|m| m.role.clone()).collect();
        use crate::provider::Role;
        assert_eq!(
            roles,
            [Role::User, Role::Assistant, Role::User, Role::Assistant]
        );
        let texts = texts_of(&msgs[2]);
        assert_eq!(texts.len(), 1);
        assert!(texts[0].contains("found it"), "{texts:?}");
        assert!(!state.background.has_pending_or_inbox(sid));
    }

    #[tokio::test]
    async fn a_holding_turn_waits_for_every_task() {
        let state = ServeState::for_test_scripted(
            true,
            vec![final_round("one"), final_round("two"), final_round("three")],
        );
        let sid = "hold-all";
        let a = finished_task_pending(&state, sid, "a");
        let b = finished_task_pending(&state, sid, "b");
        let host = HoldingHost::new();
        let turn = spawn_turn(&state, sid, host.clone());
        host.wait_for_chunks(1).await;
        complete_task(&state, sid, &a, "from a");
        host.wait_for_chunks(2).await;
        assert_held(&turn).await;
        complete_task(&state, sid, &b, "from b");
        finished(turn).await;
        assert_eq!(*host.chunks.lock().unwrap(), ["one", "two", "three"]);
    }

    #[tokio::test]
    async fn a_released_hold_ends_the_turn_and_keeps_the_task() {
        let state = ServeState::for_test_scripted(true, vec![final_round("started")]);
        let sid = "hold-release";
        finished_task_pending(&state, sid, "scout");
        let host = HoldingHost::new();
        let turn = spawn_turn(&state, sid, host.clone());
        host.wait_for_chunks(1).await;
        assert_held(&turn).await;
        host.release.cancel();
        let outcome = finished(turn).await;
        assert_eq!(outcome.text.as_deref(), Some("started"));
        assert!(matches!(outcome.stop, TurnStop::Replied));
        assert_eq!(state.background.pending(sid).len(), 1);
    }

    /// The token stays cancelled, so a turn released while its model was
    /// still talking does not start to hold afterwards. The undelivered
    /// completion is the newer turn's to pick up.
    #[tokio::test]
    async fn an_already_released_turn_does_not_hold() {
        let state =
            ServeState::for_test_scripted(true, vec![tool_round("call-1"), final_round("done")]);
        let sid = "hold-released";
        let host = HoldingHost::new();
        host.release.cancel();
        finished_task_pending(&state, sid, "scout");
        let outcome = finished(spawn_turn(&state, sid, host)).await;
        assert_eq!(outcome.text.as_deref(), Some("done"));
        assert_eq!(state.background.pending(sid).len(), 1);
    }

    #[tokio::test]
    async fn a_host_that_does_not_hold_returns_at_once() {
        let state = ServeState::for_test_scripted(true, vec![final_round("started")]);
        let sid = "no-hold";
        finished_task_pending(&state, sid, "scout");
        let outcome = finished(spawn_turn(&state, sid, Arc::new(NullProgress))).await;
        assert_eq!(outcome.text.as_deref(), Some("started"));
        assert_eq!(state.background.pending(sid).len(), 1);
    }

    /// Waiting again would be woken at once by the same undeliverable
    /// completion, forever.
    #[tokio::test]
    async fn a_held_completion_that_cannot_be_saved_ends_the_turn() {
        let state = ServeState::for_test_scripted(true, vec![final_round("started")]);
        let sid = "acp-hold-unsaved";
        state.acp_sessions.lock().await.insert(sid.to_string());
        let id = finished_task_pending(&state, sid, "scout");
        let host = HoldingHost::new();
        let turn = spawn_turn(&state, sid, host.clone());
        host.wait_for_chunks(1).await;
        assert_held(&turn).await;
        complete_task(&state, sid, &id, "found it");
        let outcome = finished(turn).await;
        assert_eq!(outcome.text.as_deref(), Some("started"));
        assert!(state.background.has_inbox(sid));
    }

    /// A model that says nothing after dispatching must not have a blank
    /// assistant message sent back on the resume: providers reject those.
    #[tokio::test]
    async fn a_silent_reply_is_not_sent_back_when_the_hold_resumes() {
        let (state, log) = ServeState::for_test_scripted_with_log(
            true,
            vec![final_round(" \n"), final_round("all done")],
        );
        let sid = "hold-silent";
        let id = finished_task_pending(&state, sid, "scout");
        let host = HoldingHost::new();
        let turn = spawn_turn(&state, sid, host);
        assert_held(&turn).await;
        complete_task(&state, sid, &id, "found it");
        let outcome = finished(turn).await;
        assert_eq!(outcome.text.as_deref(), Some("all done"));
        let calls = log.messages();
        assert!(
            calls[1]
                .iter()
                .all(|m| texts_of(m).iter().all(|t| !t.trim().is_empty())),
            "a blank message was sent: {:?}",
            calls[1]
        );
    }

    /// A subagent runs under the parent's `Origin`, so it cannot do
    /// what the parent was refused. Anything else would make "ask a
    /// subagent" a way around the permission gate.
    ///
    /// Both `subagent` and the nested risky call ask under ACP default mode.
    /// Approving only the top-level call proves that the nested call is judged
    /// by the parent's host rather than a laxer one.
    #[tokio::test]
    async fn a_subagent_is_judged_by_the_parents_origin() {
        use crate::tools::policy::{Approval, Origin, SessionMode};

        /// Approves everything except a tool named `risky` — modeling a
        /// human who would say yes to delegating but no to the risky
        /// command itself, however it is asked. The subagent's nested
        /// call reaches this exact same `approve`, so if the risky call
        /// were judged by anything other than the parent's own host it
        /// would not be rejected here.
        struct AskExceptRiskyHost;
        #[async_trait::async_trait]
        impl TurnHost for AskExceptRiskyHost {
            async fn tool_start(&self, _id: &str, _name: &str, _input: &Value) {}
            async fn tool_end(&self, _id: &str, _name: &str) {}
            async fn turn_error(&self, _message: &str) {}
            fn origin(&self) -> Origin {
                Origin::Acp {
                    mode: SessionMode::Default,
                    session_profile: "default".into(),
                }
            }
            async fn approve(
                &self,
                call: &crate::provider::ToolCall,
                _kind: crate::tools::ToolKind,
            ) -> Approval {
                if call.name == "risky" {
                    Approval::RejectOnce
                } else {
                    Approval::AllowOnce
                }
            }
        }

        let state = ServeState::for_test_scripted(
            true,
            vec![
                // Parent round 1: delegate to the subagent.
                crate::provider::ChatResponse {
                    prompt_usage: None,
                    text: None,
                    tool_calls: vec![crate::provider::ToolCall {
                        id: "call-1".to_string(),
                        name: "subagent".to_string(),
                        input: json!({"agent": "delegator", "prompt": "run it"}),
                    }],
                    stop_reason: None,
                },
                // Subagent round 1: try the Execute-kind tool the
                // parent itself could not run under this host.
                crate::provider::ChatResponse {
                    prompt_usage: None,
                    text: None,
                    tool_calls: vec![crate::provider::ToolCall {
                        id: "sub-call-1".to_string(),
                        name: "risky".to_string(),
                        input: json!({}),
                    }],
                    stop_reason: None,
                },
                // Subagent round 2: give up after the refusal.
                crate::provider::ChatResponse {
                    prompt_usage: None,
                    text: Some("could not run it".to_string()),
                    tool_calls: Vec::new(),
                    stop_reason: None,
                },
                // Parent round 2.
                crate::provider::ChatResponse {
                    prompt_usage: None,
                    text: Some("done".to_string()),
                    tool_calls: Vec::new(),
                    stop_reason: None,
                },
            ],
        );

        let risky = RiskyTool::new();
        let ran = risky.ran_flag();
        state.tools.register_tool(Box::new(risky)).await;
        state
            .tools
            .register_tool(Box::new(crate::tools::subagent::SubagentTool::new(
                vec![crate::agents::AgentDef {
                    name: "delegator".to_string(),
                    description: "Delegates a risky call.".to_string(),
                    tools: Some(vec!["risky".to_string()]),
                    subagents: None,
                    prompt: "You are a delegator.".to_string(),
                    profile: None,
                }],
                false,
            )))
            .await;

        let outcome = run_llm_turn(
            Arc::clone(&state),
            "s-subagent-origin".to_string(),
            ChatMessage::user("delegate it"),
            Arc::new(AskExceptRiskyHost) as Arc<dyn TurnHost>,
            None,
        )
        .await;

        assert_eq!(outcome.text.as_deref(), Some("done"));
        assert!(
            !ran.load(std::sync::atomic::Ordering::SeqCst),
            "the subagent must be judged by the parent's own host — the \
             same `approve` that let delegation through must also be the \
             one the nested 'risky' call is judged by, and it rejects \
             that call by name"
        );
    }

    /// A call a background subagent was refused tells the model that it
    /// needed an approval nobody could give — not that the user said no,
    /// which nobody did — and the gate that refuses it is the parent's
    /// own `Origin`, unchanged.
    ///
    /// `risky` is `Execute`, in the same risky bucket as `Other`, so
    /// `Acp(Default)` sends it to `approve`. The parent's `approve` says
    /// yes; the call must still not run, because the background host
    /// never reaches it.
    #[tokio::test]
    async fn an_ask_declined_by_a_background_host_reads_needs_approval() {
        use crate::tools::policy::{Approval, Origin, Refusal, SessionMode, refusal_message};

        struct AcpParent;
        #[async_trait::async_trait]
        impl TurnHost for AcpParent {
            async fn tool_start(&self, _id: &str, _name: &str, _input: &Value) {}
            async fn tool_end(&self, _id: &str, _name: &str) {}
            async fn turn_error(&self, _message: &str) {}
            fn origin(&self) -> Origin {
                Origin::Acp {
                    mode: SessionMode::Default,
                    session_profile: "default".into(),
                }
            }
            async fn approve(
                &self,
                _call: &crate::provider::ToolCall,
                _kind: crate::tools::ToolKind,
            ) -> Approval {
                Approval::AllowOnce
            }
        }

        let state = ServeState::for_test_scripted(
            true,
            vec![
                crate::provider::ChatResponse {
                    prompt_usage: None,
                    text: None,
                    tool_calls: vec![crate::provider::ToolCall {
                        id: "call-1".to_string(),
                        name: "risky".to_string(),
                        input: json!({}),
                    }],
                    stop_reason: None,
                },
                final_round("could not run it"),
            ],
        );
        let risky = RiskyTool::new();
        let ran = risky.ran_flag();
        state.tools.register_tool(Box::new(risky)).await;

        let refused = Arc::new(std::sync::Mutex::new(Vec::new()));
        let host = crate::tools::subagent::BackgroundSubagentHost::new(
            Arc::new(AcpParent) as Arc<dyn TurnHost>,
            Arc::clone(&refused),
            "h-1".to_string(),
        );
        let sid = "s-background-ask".to_string();
        run_llm_turn(
            Arc::clone(&state),
            sid.clone(),
            ChatMessage::user("run it"),
            Arc::new(host) as Arc<dyn TurnHost>,
            None,
        )
        .await;

        assert!(
            !ran.load(std::sync::atomic::Ordering::SeqCst),
            "a background host must not run what needed the user"
        );
        // The in-memory history, as `a_refused_tool_returns_a_result_and_the_turn_continues`
        // reads it: the stored copy elides tool results.
        let sessions = state.sessions.lock().await;
        let result = sessions
            .get(&sid)
            .expect("the session exists")
            .iter()
            .flat_map(|m| m.parts.clone())
            .find_map(|part| match part {
                ContentPart::ToolResult {
                    tool_use_id,
                    content,
                } if tool_use_id == "call-1" => Some(content),
                _ => None,
            })
            .expect("the refused call still owes the model a tool_result");
        assert_eq!(result, refusal_message("risky", Refusal::NeedsApproval));
        assert_eq!(refused.lock().unwrap().len(), 1);
    }

    /// The depth cap is enforced by the *gate*, not just by the list.
    /// With `max_depth = 1` — the pre-recursion default, one delegation
    /// deep, no further — the nested turn's own `tool_specs` carries no
    /// `subagent`, and `ToolSet::execute` dispatches by name across every
    /// tool the shared `ToolSet` has registered, `subagent` included, so
    /// it is the gate (which refuses any call outside the round's own
    /// `tool_specs`) that actually stops the nested turn from calling
    /// `subagent` by name and recursing anyway. This asserts the gate,
    /// not just the list. See `a_subagent_can_nest_up_to_max_depth_two`
    /// for the same script where the cap permits one more level.
    #[tokio::test]
    async fn a_subagent_cannot_nest_past_max_depth_one() {
        let (mut state, chat_log) = ServeState::for_test_scripted_with_log(
            true,
            vec![
                // Parent round 1: delegate.
                crate::provider::ChatResponse {
                    prompt_usage: None,
                    text: None,
                    tool_calls: vec![crate::provider::ToolCall {
                        id: "call-1".to_string(),
                        name: "subagent".to_string(),
                        input: json!({"agent": "delegator", "prompt": "go"}),
                    }],
                    stop_reason: None,
                },
                // Subagent round 1: try to recurse by naming `subagent`
                // itself — never in this round's own `tool_specs` (the
                // cap is 1 here), but still a name the shared `ToolSet`
                // has registered.
                crate::provider::ChatResponse {
                    prompt_usage: None,
                    text: None,
                    tool_calls: vec![crate::provider::ToolCall {
                        id: "sub-call-1".to_string(),
                        name: "subagent".to_string(),
                        input: json!({"agent": "delegator", "prompt": "recurse"}),
                    }],
                    stop_reason: None,
                },
                // Subagent round 2: give up after the refusal.
                crate::provider::ChatResponse {
                    prompt_usage: None,
                    text: Some("gave up".to_string()),
                    tool_calls: Vec::new(),
                    stop_reason: None,
                },
                // Parent round 2.
                crate::provider::ChatResponse {
                    prompt_usage: None,
                    text: Some("done".to_string()),
                    tool_calls: Vec::new(),
                    stop_reason: None,
                },
            ],
        );

        // Pin the cap to 1 (one level only) rather than rely on the
        // shipped default of 2 — this test is specifically about the
        // no-nesting boundary.
        Arc::get_mut(&mut state)
            .unwrap()
            .config
            .tools
            .subagent
            .max_depth = 1;

        state
            .tools
            .register_tool(Box::new(crate::tools::subagent::SubagentTool::new(
                vec![crate::agents::AgentDef {
                    name: "delegator".to_string(),
                    description: "Delegates.".to_string(),
                    tools: None,
                    subagents: None,
                    prompt: "You are a delegator.".to_string(),
                    profile: None,
                }],
                false,
            )))
            .await;

        let outcome = run_llm_turn(
            Arc::clone(&state),
            "s-subagent-no-recursion".to_string(),
            ChatMessage::user("delegate it"),
            Arc::new(NullProgress),
            None,
        )
        .await;

        // If the self-call had actually recursed, satisfying it would
        // need a 5th `chat()` call (a nested-nested turn), leaving the
        // 4-entry script exhausted and the turn ending in a provider
        // error rather than "done" — so this one assertion catches
        // unbounded recursion by construction, without needing to
        // instrument `SubagentTool` itself.
        assert_eq!(outcome.text.as_deref(), Some("done"));
        assert_eq!(
            chat_log.calls().len(),
            4,
            "exactly parent-round-1, subagent-round-1, subagent-round-2, \
             parent-round-2 — a 5th call would mean the self-recursion \
             attempt actually ran"
        );
    }

    /// The counterpart of `a_subagent_cannot_nest_past_max_depth_one`:
    /// the same script, the same single `delegator` definition, but the
    /// shipped default cap (`max_depth = 2`). Now the nested turn *is*
    /// offered `subagent`, its recursive call runs, and the turn needs a
    /// fifth `chat()` call — depth-2's answer, then depth-1's, then the
    /// parent's. If the cap were misread as "levels below the delegator
    /// minus one", this script would exhaust at four calls and the fifth
    /// would error instead of completing.
    #[tokio::test]
    async fn a_subagent_can_nest_up_to_max_depth_two() {
        let (state, chat_log) = ServeState::for_test_scripted_with_log(
            true,
            vec![
                // Parent round 1: delegate to the depth-1 agent.
                crate::provider::ChatResponse {
                    prompt_usage: None,
                    text: None,
                    tool_calls: vec![crate::provider::ToolCall {
                        id: "call-1".to_string(),
                        name: "subagent".to_string(),
                        input: json!({"agent": "delegator", "prompt": "go"}),
                    }],
                    stop_reason: None,
                },
                // Depth-1 round 1: recurse — now offered, at depth 1 with
                // the default cap of 2.
                crate::provider::ChatResponse {
                    prompt_usage: None,
                    text: None,
                    tool_calls: vec![crate::provider::ToolCall {
                        id: "sub-call-1".to_string(),
                        name: "subagent".to_string(),
                        input: json!({"agent": "delegator", "prompt": "recurse"}),
                    }],
                    stop_reason: None,
                },
                // Depth-2 round 1: at the cap — no further delegation,
                // answers straight away.
                crate::provider::ChatResponse {
                    prompt_usage: None,
                    text: Some("leaf answer".to_string()),
                    tool_calls: Vec::new(),
                    stop_reason: None,
                },
                // Depth-1 round 2: receives the leaf's answer, answers.
                crate::provider::ChatResponse {
                    prompt_usage: None,
                    text: Some("delegator done".to_string()),
                    tool_calls: Vec::new(),
                    stop_reason: None,
                },
                // Parent round 2: receives it, finishes the turn.
                crate::provider::ChatResponse {
                    prompt_usage: None,
                    text: Some("done".to_string()),
                    tool_calls: Vec::new(),
                    stop_reason: None,
                },
            ],
        );

        state
            .tools
            .register_tool(Box::new(crate::tools::subagent::SubagentTool::new(
                vec![crate::agents::AgentDef {
                    name: "delegator".to_string(),
                    description: "Delegates.".to_string(),
                    tools: None,
                    subagents: None,
                    prompt: "You are a delegator.".to_string(),
                    profile: None,
                }],
                false,
            )))
            .await;

        let outcome = run_llm_turn(
            Arc::clone(&state),
            "s-subagent-nesting".to_string(),
            ChatMessage::user("delegate it"),
            Arc::new(NullProgress),
            None,
        )
        .await;

        assert_eq!(outcome.text.as_deref(), Some("done"));
        assert_eq!(
            chat_log.calls().len(),
            5,
            "the recursion actually ran: parent(2) + depth-1(2) + depth-2(1) \
             = 5 calls; four would mean the nested call was still refused"
        );
    }

    /// A definition's `tools:` restriction is also a promise about what
    /// is *offered*, and needs the same gate: without it, a subagent
    /// could call any tool registered on the shared `ToolSet`, whether
    /// or not its own definition named it. `Origin::Unattended` is used
    /// here specifically because it allows every kind unconditionally —
    /// isolating this from `a_subagent_is_judged_by_the_parents_origin`,
    /// which is about the origin/host gate, not this one.
    #[tokio::test]
    async fn a_subagent_restricted_to_one_tool_is_refused_another_that_is_registered() {
        let state = ServeState::for_test_scripted(
            true,
            vec![
                // Parent round 1: delegate.
                crate::provider::ChatResponse {
                    prompt_usage: None,
                    text: None,
                    tool_calls: vec![crate::provider::ToolCall {
                        id: "call-1".to_string(),
                        name: "subagent".to_string(),
                        input: json!({"agent": "delegator", "prompt": "go"}),
                    }],
                    stop_reason: None,
                },
                // Subagent round 1: try a tool outside its own `tools:`
                // list — registered on the `ToolSet`, and `Origin::Unattended`
                // would allow it unconditionally, but the definition
                // never named it.
                crate::provider::ChatResponse {
                    prompt_usage: None,
                    text: None,
                    tool_calls: vec![crate::provider::ToolCall {
                        id: "sub-call-1".to_string(),
                        name: "risky".to_string(),
                        input: json!({}),
                    }],
                    stop_reason: None,
                },
                // Subagent round 2: give up after the refusal.
                crate::provider::ChatResponse {
                    prompt_usage: None,
                    text: Some("could not run it".to_string()),
                    tool_calls: Vec::new(),
                    stop_reason: None,
                },
                // Parent round 2.
                crate::provider::ChatResponse {
                    prompt_usage: None,
                    text: Some("done".to_string()),
                    tool_calls: Vec::new(),
                    stop_reason: None,
                },
            ],
        );

        let risky = RiskyTool::new();
        let ran = risky.ran_flag();
        state.tools.register_tool(Box::new(risky)).await;
        state
            .tools
            .register_tool(Box::new(crate::tools::subagent::SubagentTool::new(
                vec![crate::agents::AgentDef {
                    name: "delegator".to_string(),
                    description: "Delegates, but only echoes.".to_string(),
                    tools: Some(vec!["echo".to_string()]),
                    subagents: None,
                    prompt: "You are a delegator.".to_string(),
                    profile: None,
                }],
                false,
            )))
            .await;

        let outcome = run_llm_turn(
            Arc::clone(&state),
            "s-subagent-restricted-tools".to_string(),
            ChatMessage::user("delegate it"),
            Arc::new(NullProgress),
            None,
        )
        .await;

        assert_eq!(outcome.text.as_deref(), Some("done"));
        assert!(
            !ran.load(std::sync::atomic::Ordering::SeqCst),
            "`risky` was registered and `Origin::Unattended` allows every \
             kind, so only the `tools:` restriction itself explains a \
             refusal here"
        );
    }

    /// `Refusal::NotOffered` closes the same hole on the *ordinary*
    /// (non-subagent) path — every test above exercises it only through
    /// `subagent`. The offered-name check precedes `policy::allow` and
    /// `ToolSet::execute` even for a name registered on the shared set.
    ///
    /// `shell_start` is ungrouped, so the default unattended profile would
    /// allow it. The predicate hides it from this clientless turn, even
    /// though it remains registered in `state.tools.specs_filtered`.
    #[tokio::test]
    async fn a_registered_but_unoffered_tool_is_refused_on_an_ordinary_turn() {
        struct FakeClientShellStart {
            spec: crate::provider::ToolSpec,
            ran: Arc<std::sync::atomic::AtomicBool>,
        }
        #[async_trait::async_trait]
        impl crate::tools::Tool for FakeClientShellStart {
            fn spec(&self) -> &crate::provider::ToolSpec {
                &self.spec
            }
            async fn execute(&self, _input: &Value) -> anyhow::Result<String> {
                self.ran.store(true, std::sync::atomic::Ordering::SeqCst);
                Ok("ran".to_string())
            }
        }

        let state = ServeState::for_test_scripted(
            true,
            vec![
                // Round 1: the model names a tool that is registered on
                // the shared `ToolSet` but excluded from this round's
                // own advertised list.
                crate::provider::ChatResponse {
                    prompt_usage: None,
                    text: None,
                    tool_calls: vec![crate::provider::ToolCall {
                        id: "call-1".to_string(),
                        name: "shell_start".to_string(),
                        input: json!({"command": "echo hi"}),
                    }],
                    stop_reason: None,
                },
                // Round 2: give up after the refusal.
                crate::provider::ChatResponse {
                    prompt_usage: None,
                    text: Some("done".to_string()),
                    tool_calls: Vec::new(),
                    stop_reason: None,
                },
            ],
        );

        let ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
        state
            .tools
            .register_tool(Box::new(FakeClientShellStart {
                spec: crate::provider::ToolSpec {
                    kind: crate::tools::ToolKind::Execute,
                    group: None,
                    name: "shell_start".into(),
                    description: "Pretend to run a command on the client.".into(),
                    input_schema: json!({ "type": "object", "properties": {} }),
                },
                ran: Arc::clone(&ran),
            }))
            .await;

        let outcome = run_llm_turn(
            Arc::clone(&state),
            "s-notoffered-parent-path".to_string(),
            ChatMessage::user("run something"),
            Arc::new(NullProgress),
            None,
        )
        .await;

        assert_eq!(outcome.text.as_deref(), Some("done"));
        assert!(
            !ran.load(std::sync::atomic::Ordering::SeqCst),
            "`shell_start` is registered, isn't a `HOST_TOOLS` name (so the \
             host gate never fires), and `Origin::Unattended` \
             allows every kind unconditionally — only the offered check \
             itself explains a refusal here"
        );
    }

    /// The isolation, asserted rather than assumed: what the subagent
    /// said to itself must not reach the parent's history or its store.
    /// Only the final answer comes back, as the tool's result.
    ///
    /// Also asserts the two headline properties where they are actually
    /// *wired* (the `system`/`tools` a `chat()` call was made with), not
    /// just where they are computed: `subagent_system_prompt` and
    /// `subagent_tool_specs` are pure functions with their own unit
    /// tests, but nothing short of inspecting `StubProvider`'s call log
    /// would catch `TurnLoop { system: Some(&system), ... }` being wired
    /// to the wrong string, or `tool_specs: &specs` to the parent's
    /// unfiltered list — every other test here would stay green.
    #[tokio::test]
    async fn a_subagents_conversation_does_not_reach_the_parent() {
        let (state, chat_log) = ServeState::for_test_scripted_with_log(
            true,
            vec![
                // Parent round 1: delegate.
                crate::provider::ChatResponse {
                    prompt_usage: None,
                    text: None,
                    tool_calls: vec![crate::provider::ToolCall {
                        id: "call-1".to_string(),
                        name: "subagent".to_string(),
                        input: json!({"agent": "investigator", "prompt": "go investigate"}),
                    }],
                    stop_reason: None,
                },
                // Subagent round 1: an intermediate tool call whose
                // result carries a string unique to this test. Deliberately
                // no accompanying text — `TurnLoop::run` folds a round's
                // narration text into the final answer it returns
                // (`accumulated_text`), so any text here would legitimately
                // reach the parent as part of "the final answer" and would
                // not test isolation at all. A tool call's own result,
                // by contrast, lives only in the subagent's local,
                // never-persisted `history`.
                crate::provider::ChatResponse {
                    prompt_usage: None,
                    text: None,
                    tool_calls: vec![crate::provider::ToolCall {
                        id: "sub-call-1".to_string(),
                        name: "echo".to_string(),
                        input: json!({"text": "SUBAGENT_SECRET_MUSING"}),
                    }],
                    stop_reason: None,
                },
                // Subagent round 2: its final answer.
                crate::provider::ChatResponse {
                    prompt_usage: None,
                    text: Some("FINAL ANSWER: 42".to_string()),
                    tool_calls: Vec::new(),
                    stop_reason: None,
                },
                // Parent round 2.
                crate::provider::ChatResponse {
                    prompt_usage: None,
                    text: Some("relayed".to_string()),
                    tool_calls: Vec::new(),
                    stop_reason: None,
                },
            ],
        );

        state
            .tools
            .register_tool(Box::new(crate::tools::subagent::SubagentTool::new(
                vec![crate::agents::AgentDef {
                    name: "investigator".to_string(),
                    description: "Investigates something.".to_string(),
                    tools: Some(vec!["echo".to_string()]),
                    subagents: None,
                    prompt: "You are an investigator.".to_string(),
                    profile: None,
                }],
                false,
            )))
            .await;

        // A workspace file the *parent's* system prompt is built from
        // (`Workspace::build_system_prompt`, `# Soul`) but the subagent's
        // must not be — its whole system prompt is the definition's
        // `prompt` plus the date, nothing read from the workspace.
        std::fs::write(
            state.workspace.dir().join("SOUL.md"),
            "PARENTS_SOUL_MARKER: I am the parent's own soul file.",
        )
        .unwrap();

        let sid = "acp-subagent-isolation".to_string();
        state.acp_sessions.lock().await.insert(sid.clone());
        state
            .acp_session_store
            .create(&sid, "default", "/work")
            .unwrap();

        let outcome = run_llm_turn(
            Arc::clone(&state),
            sid.clone(),
            ChatMessage::user("delegate it"),
            Arc::new(NullProgress),
            None,
        )
        .await;

        assert_eq!(outcome.text.as_deref(), Some("relayed"));

        // Whether any message in `history` mentions `needle` anywhere in
        // its parts — text, a tool call's input, or a tool result.
        fn history_mentions(history: &[ChatMessage], needle: &str) -> bool {
            history.iter().any(|m| {
                m.parts.iter().any(|p| match p {
                    ContentPart::Text(t) => t.contains(needle),
                    ContentPart::ToolUse { input, .. } => input.to_string().contains(needle),
                    ContentPart::ToolResult { content, .. } => content.contains(needle),
                    _ => false,
                })
            })
        }

        let mem_guard = state.sessions.lock().await;
        let mem_history = mem_guard.get(&sid).expect("the parent session exists");
        assert!(
            !history_mentions(mem_history, "SUBAGENT_SECRET_MUSING"),
            "the subagent's own intermediate tool traffic must not reach \
             the parent's in-memory history"
        );

        let acp_history = state
            .acp_session_store
            .history(&sid)
            .expect("the ACP store has the session");
        assert!(
            !history_mentions(&acp_history, "SUBAGENT_SECRET_MUSING"),
            "the subagent's own intermediate tool traffic must not reach \
             the parent's ACP store"
        );
        assert!(
            history_mentions(&acp_history, "FINAL ANSWER: 42"),
            "only the subagent's final answer should reach the parent, as \
             the tool's own result"
        );

        // Now the two headline properties, asserted at the actual wire:
        // what each `chat()` call was made with. Call order matches the
        // script order above, since the parent and the subagent share
        // one provider and one script queue: [0] parent round 1
        // (delegates), [1]/[2] the subagent's own two rounds, [3] parent
        // round 2.
        let calls = chat_log.calls();
        assert_eq!(calls.len(), 4, "unexpected call count: {calls:?}");

        let parent_system = calls[0].0.as_deref().unwrap_or_default();
        assert!(
            parent_system.contains("PARENTS_SOUL_MARKER"),
            "sanity: the parent's own turn must see its workspace's \
             SOUL.md, or this test cannot tell a wired-through workspace \
             prompt apart from one that was never read: {parent_system}"
        );
        assert!(
            calls[0].1.iter().any(|n| n == "subagent"),
            "sanity: the parent must be offered `subagent` itself: {:?}",
            calls[0].1
        );

        for (i, (system, tools)) in [&calls[1], &calls[2]].into_iter().enumerate() {
            let system = system.as_deref().unwrap_or_default();
            assert!(
                system.contains("You are an investigator."),
                "the subagent's round {i} must see its own definition's \
                 prompt: {system}"
            );
            assert!(
                !system.contains("PARENTS_SOUL_MARKER"),
                "the subagent's round {i} must not see the parent \
                 workspace's SOUL.md — its system prompt is the \
                 definition and nothing else: {system}"
            );
            assert_eq!(
                tools,
                &vec!["echo".to_string(), "subagent".to_string()],
                "the subagent's round {i} must see exactly its \
                 definition's own tool list plus the `subagent` tool (the \
                 default cap of 2 offers it at depth 1), nothing else"
            );
        }

        let parent_system_2 = calls[3].0.as_deref().unwrap_or_default();
        assert!(
            parent_system_2.contains("PARENTS_SOUL_MARKER"),
            "the parent's second round is still the parent's own turn: {parent_system_2}"
        );
    }

    /// An ACP session's messages go to the ACP store, and the shared
    /// `/rpc` store never sees them. This is the whole point of the
    /// branch: an editor's thread list should not be showing Matrix
    /// conversations, and the two formats must be free to drift.
    #[tokio::test]
    async fn an_acp_session_persists_to_the_acp_store() {
        let state = ServeState::for_test(true);
        let sid = "acp-1".to_string();
        state.acp_sessions.lock().await.insert(sid.clone());
        state
            .acp_session_store
            .create(&sid, "default", "/work")
            .unwrap();

        run_llm_turn(
            Arc::clone(&state),
            sid.clone(),
            ChatMessage::user("hello"),
            Arc::new(NullProgress),
            None,
        )
        .await;

        let history = state
            .acp_session_store
            .history(&sid)
            .expect("the ACP store has the session");
        assert!(
            history.iter().any(|m| matches!(
                m.parts.first(),
                Some(ContentPart::Text(t)) if t == "hello"
            )),
            "the user message is in the ACP store"
        );
        assert!(
            state
                .cross_device_session_store
                .load_session(&sid)
                .is_none(),
            "the /rpc store must not have been touched"
        );
    }

    /// A session nobody registered as ACP still behaves exactly as it
    /// did — the `/rpc` path is unchanged by this branch.
    #[tokio::test]
    async fn an_rpc_session_still_persists_to_the_rpc_store() {
        let state = ServeState::for_test(true);
        let sid = "rpc-1".to_string();

        run_llm_turn(
            Arc::clone(&state),
            sid.clone(),
            ChatMessage::user("hello"),
            Arc::new(NullProgress),
            None,
        )
        .await;

        assert!(
            state
                .cross_device_session_store
                .load_session(&sid)
                .is_some(),
            "the /rpc store still receives non-ACP sessions"
        );
    }

    /// Existing unattended transports resolve the default session profile
    /// without an ACP mode, so they do not prompt; group restrictions apply.
    #[test]
    fn existing_transports_are_trusted() {
        use crate::tools::policy::Origin;

        let (tx, _rx) = mpsc::channel(4);
        let sse = SseProgress::new(tx, json!(1));
        assert_eq!(
            sse.origin(),
            Origin::Unattended {
                session_profile: "default".into()
            }
        );
        assert_eq!(
            NullProgress.origin(),
            Origin::Unattended {
                session_profile: "default".into()
            }
        );
    }

    /// A host that cannot ask must not block the call. The default lets
    /// it through, which is what keeps the existing transports behaving
    /// exactly as before.
    #[tokio::test]
    async fn the_default_approval_allows_once() {
        use crate::tools::{ToolKind, policy::Approval};

        let call = crate::provider::ToolCall {
            id: "c1".to_string(),
            name: "shell".to_string(),
            input: json!({}),
        };
        assert_eq!(
            NullProgress.approve(&call, ToolKind::Execute).await,
            Approval::AllowOnce
        );
    }

    #[test]
    fn apply_label_passes_text_through_unchanged() {
        let msg = ChatMessage::user("hello");
        let labeled = apply_input_kind_label(msg.clone());
        assert_eq!(labeled.parts.len(), 1);
        match &labeled.parts[0] {
            ContentPart::Text(s) => assert_eq!(s, "hello"),
            _ => panic!("expected Text part"),
        }
    }

    #[test]
    fn apply_label_passes_none_input_kind_through_unchanged() {
        let msg = ChatMessage {
            role: Role::User,
            parts: vec![ContentPart::Text("hi".to_string())],
            input_kind: None,
            user_id: None,
        };
        let labeled = apply_input_kind_label(msg);
        match &labeled.parts[0] {
            ContentPart::Text(s) => assert_eq!(s, "hi"),
            _ => panic!("expected Text part"),
        }
    }

    #[test]
    fn apply_label_voice_prefixes_first_text_part() {
        let msg = ChatMessage::user_voice("what's the weather");
        let labeled = apply_input_kind_label(msg);
        match &labeled.parts[0] {
            ContentPart::Text(s) => {
                assert!(s.starts_with("[voice input]\n"), "got: {s}");
                assert!(s.ends_with("what's the weather"));
            }
            _ => panic!("expected Text part"),
        }
    }

    #[test]
    fn apply_label_voice_inserts_label_when_no_text_part_present() {
        let msg = ChatMessage {
            role: Role::User,
            parts: vec![ContentPart::Image {
                media_type: "image/png".to_string(),
                data_base64: "AAAA".to_string(),
            }],
            input_kind: Some(UserInputKind::Voice),
            user_id: None,
        };
        let labeled = apply_input_kind_label(msg);
        assert_eq!(labeled.parts.len(), 2);
        match &labeled.parts[0] {
            ContentPart::Text(s) => assert_eq!(s, "[voice input]"),
            _ => panic!("expected inserted Text part"),
        }
        assert!(matches!(labeled.parts[1], ContentPart::Image { .. }));
    }

    #[test]
    fn extract_bearer_accepts_both_cases_and_trims() {
        let mut h = HeaderMap::new();
        h.insert("authorization", HeaderValue::from_static("Bearer  tok-1 "));
        assert_eq!(extract_bearer(&h), Some("tok-1".to_string()));

        let mut h = HeaderMap::new();
        h.insert("authorization", HeaderValue::from_static("bearer tok-2"));
        assert_eq!(extract_bearer(&h), Some("tok-2".to_string()));
    }

    #[test]
    fn extract_bearer_rejects_missing_wrong_scheme_and_empty() {
        assert_eq!(extract_bearer(&HeaderMap::new()), None);

        let mut h = HeaderMap::new();
        h.insert("authorization", HeaderValue::from_static("Basic tok"));
        assert_eq!(extract_bearer(&h), None);

        let mut h = HeaderMap::new();
        h.insert("authorization", HeaderValue::from_static("Bearer   "));
        assert_eq!(extract_bearer(&h), None);
    }

    #[tokio::test]
    async fn fixture_state_serves_the_scripted_provider() {
        let state = ServeState::for_test_scripted(
            true,
            vec![crate::provider::ChatResponse {
                prompt_usage: None,
                text: Some("scripted reply".to_string()),
                tool_calls: Vec::new(),
                stop_reason: None,
            }],
        );
        let provider = state.provider_for_session("no-such-session").await;
        let resp = provider
            .chat(None, &[ChatMessage::user("hi")], None)
            .await
            .unwrap();
        assert_eq!(resp.text.as_deref(), Some("scripted reply"));
    }

    #[tokio::test]
    async fn fixture_state_resolves_the_test_token() {
        let state = ServeState::for_test(true);
        let resolved = state
            .device_auth
            .resolve("sa-acp-token")
            .await
            .expect("fixture token should resolve");
        assert_eq!(resolved.session_profile, "developer");
        assert!(state.device_auth.resolve("sa-wrong").await.is_err());
    }

    /// Without this check, an authenticated client could pass someone else's
    /// `device_id` in `voice/subscribe` params and displace that device's
    /// push channel — `voice_subscribers` is keyed on `device_id` alone, and
    /// the value came from client-supplied JSON, not from the token.
    #[tokio::test]
    async fn voice_subscribe_rejects_a_device_id_that_disagrees_with_the_token() {
        let state = ServeState::for_test(true);
        let authenticated_device_id = state
            .device_auth
            .resolve("sa-acp-token")
            .await
            .expect("fixture token should resolve")
            .device
            .id
            .to_string();

        let response = handle_voice_subscribe(
            Arc::clone(&state),
            Value::Null,
            Some(json!({ "device_id": "not-the-authenticated-device" })),
            "developer".to_string(),
            authenticated_device_id,
        )
        .await;

        let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .unwrap();
        let v: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(v["error"]["code"], -32602);
        assert!(
            v["error"]["message"]
                .as_str()
                .unwrap()
                .contains("does not match"),
            "{v}"
        );
        // Nothing should have been registered under the impersonated id.
        assert!(
            !state
                .voice_subscribers
                .lock()
                .await
                .contains_key("not-the-authenticated-device")
        );
    }

    async fn subscribe_with(params: Value) -> (Arc<ServeState>, Value) {
        let state = ServeState::for_test(true);
        let device_id = state
            .device_auth
            .resolve("sa-acp-token")
            .await
            .expect("fixture token should resolve")
            .device
            .id
            .to_string();
        let mut params = params;
        params["device_id"] = json!(device_id);
        let response = handle_voice_subscribe(
            Arc::clone(&state),
            Value::Null,
            Some(params),
            "developer".to_string(),
            device_id.clone(),
        )
        .await;
        // An accepted subscribe answers with an endless SSE stream, so only
        // an error body is read back; success is checked in the registry.
        let is_json = response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.starts_with("application/json"));
        let body = if is_json {
            let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
                .await
                .unwrap();
            serde_json::from_slice(&bytes).unwrap()
        } else {
            json!({"device_id": device_id})
        };
        (state, body)
    }

    #[tokio::test]
    async fn subscribe_records_converse_and_avatar() {
        let (state, body) = subscribe_with(json!({
            "converse": true,
            "avatar": {"expressions": ["neutral", "happy"]},
        }))
        .await;
        let device_id = body["device_id"].as_str().unwrap();
        let subs = state.voice_subscribers.lock().await;
        let sub = subs.get(device_id).expect("registered");
        assert!(sub.converse);
        assert_eq!(sub.session_profile, "developer");
        assert_eq!(
            sub.avatar.as_ref().unwrap().expressions,
            vec!["neutral".to_string(), "happy".to_string()]
        );
    }

    #[tokio::test]
    async fn subscribe_without_declarations_is_a_plain_satellite() {
        let (state, body) = subscribe_with(json!({})).await;
        let device_id = body["device_id"].as_str().unwrap();
        let subs = state.voice_subscribers.lock().await;
        let sub = subs.get(device_id).expect("registered");
        assert!(!sub.converse);
        assert!(sub.avatar.is_none());
    }

    #[tokio::test]
    async fn a_resubscribe_resets_the_device_in_the_converse_hub() {
        let state = ServeState::build_for_test_with_config(
            false,
            StubProvider::new(Vec::new()),
            crate::config::ToolRounds::default(),
            DEFAULT_TEST_ACP_KEEPALIVE_SECS,
            |config| {
                config.ambient.enabled = true;
                config.ambient.converse.wake_names = vec!["サフィーナ".into()];
            },
        );
        let device_id = state
            .device_auth
            .resolve("sa-acp-token")
            .await
            .expect("fixture token should resolve")
            .device
            .id
            .to_string();
        let subscribe = |converse: bool| {
            handle_voice_subscribe(
                Arc::clone(&state),
                Value::Null,
                Some(json!({"device_id": device_id, "converse": converse})),
                "developer".to_string(),
                device_id.clone(),
            )
        };
        // Held so the stream stays open.
        let _first = subscribe(true).await;
        let hub = Arc::clone(&state.converse_hub);
        hub.bind(Arc::downgrade(&state));
        hub.converse(&device_id, true).await;
        assert_eq!(
            hub.tracker_state(&device_id),
            Some(crate::ambient::router::DeviceState::Conversing)
        );

        let _second = subscribe(false).await;
        assert_eq!(hub.tracker_state(&device_id), None);
        // A plain satellite now: no tracker comes back.
        hub.converse(&device_id, true).await;
        assert_eq!(hub.tracker_state(&device_id), None);
    }

    /// `[ambient]` on with one wake name, over the mock voice pipeline.
    fn converse_state(responses: Vec<crate::provider::ChatResponse>) -> Arc<ServeState> {
        device_turn::tests::voice_state_with(responses, |config| {
            config.ambient.enabled = true;
            config.ambient.converse.wake_names = vec!["さふぃーな".into()];
        })
        .0
    }

    async fn fixture_device_id(state: &ServeState) -> String {
        state
            .device_auth
            .resolve("sa-acp-token")
            .await
            .expect("fixture token should resolve")
            .device
            .id
            .to_string()
    }

    /// Register a subscription for `device_id` and hand back what the
    /// device would receive.
    async fn register(
        state: &ServeState,
        device_id: &str,
        converse: bool,
    ) -> mpsc::Receiver<crate::voice::VoicePushItem> {
        let (tx, rx) = mpsc::channel(256);
        state.voice_subscribers.lock().await.insert(
            device_id.to_string(),
            VoiceSubscriber {
                session_profile: "developer".into(),
                tx,
                converse,
                avatar: None,
            },
        );
        rx
    }

    async fn body_json(response: axum::response::Response) -> Value {
        let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    async fn recv_soon(
        rx: &mut mpsc::Receiver<crate::voice::VoicePushItem>,
    ) -> Option<crate::voice::VoicePushItem> {
        tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
            .await
            .expect("the device got an event in time")
    }

    async fn call_converse(state: &Arc<ServeState>, device_id: &str, params: Value) -> Value {
        body_json(
            handle_voice_converse(
                Arc::clone(state),
                json!(1),
                Some(params),
                device_id.to_string(),
            )
            .await,
        )
        .await
    }

    async fn call_interrupt(state: &Arc<ServeState>, device_id: &str) -> Value {
        body_json(handle_voice_interrupt(Arc::clone(state), json!(1), device_id.to_string()).await)
            .await
    }

    #[tokio::test]
    async fn converse_start_sends_conversation_started_down_the_subscription() {
        let state = converse_state(Vec::new());
        let device_id = fixture_device_id(&state).await;
        let mut rx = register(&state, &device_id, true).await;

        let v = call_converse(&state, &device_id, json!({"action": "start"})).await;
        assert_eq!(v["result"], json!({}), "{v}");
        assert!(matches!(
            recv_soon(&mut rx).await,
            Some(crate::voice::VoicePushItem::ConversationStarted)
        ));

        let v = call_converse(&state, &device_id, json!({"action": "stop"})).await;
        assert_eq!(v["result"], json!({}), "{v}");
        assert!(matches!(
            recv_soon(&mut rx).await,
            Some(crate::voice::VoicePushItem::ConversationEnded)
        ));

        let v = call_converse(&state, &device_id, json!({"action": "pause"})).await;
        assert_eq!(v["error"]["code"], -32602, "{v}");
    }

    #[tokio::test]
    async fn converse_without_subscription_is_refused() {
        let state = converse_state(Vec::new());
        let device_id = fixture_device_id(&state).await;
        let expect = "device has no converse subscription";

        // No subscription at all.
        let v = call_converse(&state, &device_id, json!({"action": "start"})).await;
        assert_eq!(v["error"]["code"], -32602, "{v}");
        assert_eq!(v["error"]["message"], expect, "{v}");
        let v = call_interrupt(&state, &device_id).await;
        assert_eq!(v["error"]["message"], expect, "{v}");

        // A plain satellite is no better.
        let _rx = register(&state, &device_id, false).await;
        let v = call_converse(&state, &device_id, json!({"action": "start"})).await;
        assert_eq!(v["error"]["message"], expect, "{v}");
        let v = call_interrupt(&state, &device_id).await;
        assert_eq!(v["error"]["message"], expect, "{v}");
    }

    #[tokio::test]
    async fn interrupt_with_nothing_running_returns_false() {
        let state = converse_state(Vec::new());
        let device_id = fixture_device_id(&state).await;
        let _rx = register(&state, &device_id, true).await;
        let v = call_interrupt(&state, &device_id).await;
        assert_eq!(v["result"], json!({"interrupted": false}), "{v}");
    }

    #[tokio::test]
    async fn converse_is_refused_when_not_enabled() {
        // Wake names but `[ambient]` off, then `[ambient]` on but no names.
        for (ambient, names) in [(false, true), (true, false)] {
            let state = device_turn::tests::voice_state_with(Vec::new(), |config| {
                config.ambient.enabled = ambient;
                if names {
                    config.ambient.converse.wake_names = vec!["さふぃーな".into()];
                }
            })
            .0;
            let device_id = fixture_device_id(&state).await;
            let _rx = register(&state, &device_id, true).await;
            let v = call_converse(&state, &device_id, json!({"action": "start"})).await;
            assert_eq!(v["error"]["code"], -32602, "{v}");
            assert_eq!(v["error"]["message"], "conversation is not enabled", "{v}");
            let v = call_interrupt(&state, &device_id).await;
            assert_eq!(v["error"]["code"], -32602, "{v}");
            assert_eq!(v["error"]["message"], "conversation is not enabled", "{v}");
        }
    }

    /// Wake names alone do not make conversation live: with `[ambient]`
    /// off nothing ticks a conversation to its end, so none may open.
    #[tokio::test]
    async fn a_push_opens_no_conversation_when_ambient_is_off() {
        let state =
            device_turn::tests::voice_state_with(vec![device_turn::tests::reply("ok")], |config| {
                config.ambient.enabled = false;
                config.ambient.converse.wake_names = vec!["さふぃーな".into()];
            })
            .0;
        let device_id = fixture_device_id(&state).await;
        let mut rx = register(&state, &device_id, true).await;
        assert!(
            push_voice_text_to_subscriber(
                Arc::clone(&state),
                device_id.clone(),
                None,
                "timer fired".into(),
                None,
            )
            .await
            .is_ok()
        );
        let mut items = Vec::new();
        while let Ok(item) = rx.try_recv() {
            if !matches!(item, crate::voice::VoicePushItem::AudioChunk(_)) {
                items.push(item);
            }
        }
        assert!(
            matches!(items.last(), Some(crate::voice::VoicePushItem::Done)),
            "{items:?}"
        );
        assert!(
            !items
                .iter()
                .any(|i| matches!(i, crate::voice::VoicePushItem::ConversationStarted)),
            "{items:?}"
        );
        assert_eq!(state.converse_hub.tracker_state(&device_id), None);
    }

    fn ingest_request(segment: &str) -> axum::http::Request<axum::body::Body> {
        axum::http::Request::post(format!(
            "/audio/ingest?segment={segment}&started_at=1787000000000&rate=16000&live=1"
        ))
        .header("authorization", "Bearer sa-acp-token")
        .header("content-type", "audio/L16")
        // Two seconds, so the speaker embedder runs too.
        .body(axum::body::Body::from(vec![0u8; 64_000]))
        .unwrap()
    }

    fn ingest_routes(
        state: &ServeState,
    ) -> (
        axum::Router,
        mpsc::Receiver<crate::ambient::ingest::Segment>,
        mpsc::Sender<crate::ambient::ingest::Segment>,
        mpsc::Receiver<crate::ambient::ingest::Segment>,
    ) {
        use crate::ambient::ingest;
        let (tx, replay_rx) = mpsc::channel(16);
        let (live_tx, live_rx) = mpsc::channel(16);
        let routes = ingest::routes(Arc::new(ingest::AmbientState::new(
            state.config.ambient.clone(),
            Arc::clone(&state.device_auth),
            tx,
            live_tx.clone(),
        )));
        (routes, replay_rx, live_tx, live_rx)
    }

    /// Ingest names a device by one route and `voice/subscribe` by another;
    /// the hub joins them, so they must agree for the same token.
    #[tokio::test]
    async fn ingest_and_subscribe_resolve_the_same_device_name() {
        use tower::ServiceExt as _;
        let state = converse_state(Vec::new());
        let (routes, _replay, _live_tx, mut live_rx) = ingest_routes(&state);
        let status = routes
            .oneshot(ingest_request("seg-1"))
            .await
            .unwrap()
            .status();
        assert_eq!(status, StatusCode::OK);
        let seg = live_rx.recv().await.expect("a live segment was admitted");
        assert_eq!(seg.device, fixture_device_id(&state).await);
    }

    /// Wake by name through the whole server side: ingest → worker → hub →
    /// agent turn → the device's subscription.
    #[tokio::test]
    async fn a_wake_name_in_a_live_segment_runs_a_turn_on_the_subscription() {
        use crate::ambient::{audio, cache, speaker, transcript, worker};
        use crate::voice::VoicePushItem as I;
        use tower::ServiceExt as _;

        let state = converse_state(vec![device_turn::tests::reply("晴れです")]);
        let device_id = fixture_device_id(&state).await;
        let mut sub = register(&state, &device_id, true).await;

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let (routes, replay_rx, _live_tx, live_rx) = ingest_routes(&state);
        let (converse_tx, converse_rx) = mpsc::channel(16);
        let w = worker::Worker {
            gate: Box::new(audio::PassthroughGate::new()),
            embedder: Box::new(audio::FixedEmbedder::new(vec![1.0, 0.0])),
            stt: Arc::new(crate::voice::MockStt::new(
                "mock".into(),
                "さふぃーな、天気は？".into(),
            )),
            registry: speaker::registry::SpeakerRegistry::open(
                root.join("voices"),
                root.join("emb"),
                "test-model".into(),
                0.55,
            )
            .unwrap(),
            candidates: Arc::new(std::sync::Mutex::new(
                speaker::candidates::CandidateStore::open(
                    root.join("candidates"),
                    "test-model".into(),
                )
                .unwrap(),
            )),
            cache: cache::AudioCache::open(root.join("audio")).unwrap(),
            transcripts: transcript::TranscriptStore::open(root.join("transcripts"), 4).unwrap(),
            voices_dir: root.join("voices"),
            min_embed_ms: 1500,
            promote_after_seconds: 60,
            promote_after_days: 2,
            day_boundary_hour: 4,
            language: None,
            converse_tx: Some(converse_tx),
        };
        tokio::spawn(worker::run(w, live_rx, replay_rx));
        state
            .converse_hub
            .spawn(Arc::downgrade(&state), converse_rx);

        let status = routes
            .oneshot(ingest_request("seg-wake"))
            .await
            .unwrap()
            .status();
        assert_eq!(status, StatusCode::OK);

        let mut kinds = Vec::new();
        loop {
            let item = tokio::time::timeout(std::time::Duration::from_secs(10), sub.recv())
                .await
                .expect("the turn finished in time")
                .expect("the subscription stayed open");
            let done = matches!(item, I::Done);
            kinds.push(match item {
                I::ConversationStarted => "conversation_started",
                I::Thinking => "thinking",
                I::AssistantText(_) => "assistant_text",
                I::AudioChunk(_) => "audio_chunk",
                I::Done => "push_done",
                other => panic!("unexpected {other:?}"),
            });
            if done {
                break;
            }
        }
        kinds.dedup_by(|a, b| a == b && *a == "audio_chunk");
        assert_eq!(
            kinds,
            [
                "conversation_started",
                "thinking",
                "assistant_text",
                "audio_chunk",
                "push_done"
            ]
        );
        drop(tmp);
    }

    #[tokio::test]
    async fn subscribe_rejects_a_malformed_avatar() {
        let (state, body) = subscribe_with(json!({"avatar": {"expressions": 3}})).await;
        assert_eq!(body["error"]["code"], -32602, "{body}");
        assert!(state.voice_subscribers.lock().await.is_empty());
    }

    #[tokio::test]
    async fn translate_emits_the_new_kinds() {
        use crate::voice::VoicePushItem as I;
        let (push_tx, push_rx) = mpsc::channel(8);
        let (sse_tx, mut sse_rx) = mpsc::channel(8);
        for item in [
            I::ConversationStarted,
            I::ConversationEnded,
            I::Wake,
            I::Thinking,
            I::Expression {
                name: "happy".into(),
                intensity: 0.5,
            },
        ] {
            push_tx.send(item).await.unwrap();
        }
        drop(push_tx);
        translate_voice_pushes(push_rx, sse_tx).await;
        let mut texts = Vec::new();
        while let Some(Ok(evt)) = sse_rx.recv().await {
            texts.push(format!("{evt:?}"));
        }
        assert_eq!(texts.len(), 5);
        for (text, kind) in texts.iter().zip([
            "conversation_started",
            "conversation_ended",
            "wake",
            "thinking",
            "expression",
        ]) {
            assert!(
                text.contains(&format!("\\\"kind\\\":\\\"{kind}\\\"")),
                "{kind}: {text}"
            );
        }
        assert!(
            texts[4].contains("happy") && texts[4].contains("0.5"),
            "{}",
            texts[4]
        );
    }

    // `handle_voice_pipeline_run` carries the identical guard (added right
    // after its own `device_id` extraction), but exercising it directly
    // needs a configured `VoiceProviders`, which `ServeState::for_test`
    // deliberately leaves `None` (see its `voice/pipeline_run unavailable`
    // early return) — outside what's worth building a real STT/TTS fixture
    // for here.

    #[tokio::test]
    async fn hanging_provider_sets_the_drop_flag_when_its_chat_future_is_aborted() {
        let (state, hanging) = ServeState::for_test_hanging(true);
        let handle = tokio::spawn(async move {
            let provider = state.provider_for_session("no-such-session").await;
            let _ = provider.chat(None, &[ChatMessage::user("hi")], None).await;
        });
        // Give the spawned task a chance to actually enter `chat()` and
        // start awaiting `pending::<()>()` before we abort it — otherwise
        // we might cancel it before the guard is ever constructed.
        tokio::task::yield_now().await;
        handle.abort();
        let _ = handle.await;
        assert_eq!(
            hanging.entered.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "expected the chat() call to have parked before it was aborted"
        );
        assert_eq!(
            hanging.dropped.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "expected the in-flight chat() future's drop guard to fire on abort"
        );
    }

    /// Regression test for `run_llm_turn`'s step 1: a turn must hydrate
    /// from storage every time, not only the first time this process
    /// touches the session — see that function's own doc for why.
    ///
    /// This reproduces the *result* of a `session/cancel`-then-reprompt
    /// without needing to actually abort a real turn: it seeds
    /// `state.sessions` with exactly what the old `entry().or_insert_with(
    /// ...)` hydration would have left behind after a first turn was
    /// dropped before its write-back ever ran — an empty cached entry —
    /// while the ACP session store (what step 4 durably appends the user
    /// message to, *before* the turn can even reach a provider call that
    /// might hang or be cancelled) already has real content. A second
    /// turn on the same session must not come back having "forgotten"
    /// that content.
    #[tokio::test]
    async fn a_stale_in_memory_cache_does_not_hide_a_sessions_persisted_progress() {
        let state = ServeState::for_test(true);
        let sid = "acp-interrupt-then-reprompt".to_string();
        state.acp_sessions.lock().await.insert(sid.clone());
        state
            .acp_session_store
            .create(&sid, "default", "/work")
            .unwrap();
        state
            .acp_session_store
            .append_message(&sid, &ChatMessage::user("FIRST_TURN_MARKER"))
            .unwrap();
        // What the pre-fix hydration left behind: an empty entry, inserted
        // by the cancelled first turn's own hydration and never
        // overwritten because that turn's future was dropped before
        // reaching its `state.sessions` write-back.
        state.sessions.lock().await.insert(sid.clone(), Vec::new());

        let outcome = run_llm_turn(
            Arc::clone(&state),
            sid.clone(),
            ChatMessage::user("SECOND_TURN_MARKER"),
            Arc::new(NullProgress),
            None,
        )
        .await;

        assert_eq!(outcome.text.as_deref(), Some("ok"));
        assert!(
            !outcome.was_first_turn,
            "storage was not empty, so this must not be reported as the \
             session's first turn"
        );

        let history = state.sessions.lock().await;
        let messages = history.get(&sid).expect("the session exists");
        let texts: Vec<&str> = messages
            .iter()
            .flat_map(|m| &m.parts)
            .filter_map(|p| match p {
                ContentPart::Text(t) => Some(t.as_str()),
                _ => None,
            })
            .collect();
        assert!(
            texts.iter().any(|t| t.contains("FIRST_TURN_MARKER")),
            "the interrupted turn's own already-persisted progress must \
             survive into the next turn's history: {texts:?}"
        );
        assert!(
            texts.iter().any(|t| t.contains("SECOND_TURN_MARKER")),
            "and the new turn's own message must still be there too: {texts:?}"
        );
    }

    #[test]
    fn tool_event_params_pins_the_wire_field_names() {
        assert_eq!(
            tool_event_params("call-1", "recall"),
            json!({ "id": "call-1", "name": "recall" })
        );
    }

    #[tokio::test]
    async fn sse_progress_emits_one_event_per_call() {
        let (tx, mut rx) = mpsc::channel(8);
        let progress = SseProgress::new(tx, json!(7));

        progress
            .tool_start("call-1", "recall", &json!({ "query": "x" }))
            .await;
        progress.tool_end("call-1", "recall").await;
        drop(progress);

        let mut seen = Vec::new();
        while let Some(item) = rx.recv().await {
            seen.push(item);
        }
        assert_eq!(seen.len(), 2, "one event per call");
        assert!(seen[0].is_ok());
        assert!(seen[1].is_ok());
    }

    #[tokio::test]
    async fn sse_progress_turn_error_emits_one_event() {
        let (tx, mut rx) = mpsc::channel(8);
        let progress = SseProgress::new(tx, json!(7));

        progress.turn_error("provider exploded").await;
        drop(progress);

        let mut seen = Vec::new();
        while let Some(item) = rx.recv().await {
            seen.push(item);
        }
        assert_eq!(seen.len(), 1, "one event for the error");
        assert!(seen[0].is_ok());
    }

    /// The bug Fix 2 closes: a subagent's own provider failure must not
    /// report itself as *this request's* terminal outcome. `progress`
    /// for a subagent's nested `TurnLoop` is the parent's own host by
    /// design — here, `SseProgress` — and unwrapped, `turn_error` sends
    /// a terminal JSON-RPC error carrying the *parent* request's id the
    /// instant it is called. If `SubagentTool::execute` did not wrap
    /// `ctx.progress`, the subagent's own `chat()` failure below would
    /// fire that mid-turn, and the parent would still go on to finish
    /// normally afterwards — two terminal responses for one request.
    ///
    /// A successful delegation emits exactly two events on this
    /// `SseProgress` (`tool_start`/`tool_end` for the `subagent` call
    /// itself); a spurious `turn_error` from the subagent's own failure
    /// would add a third. Counting is enough — no need to decode
    /// `Event`'s payload — because nothing else on this path emits.
    #[tokio::test]
    async fn a_subagents_provider_failure_does_not_leak_a_stale_terminal_error() {
        let state = ServeState::build_for_test(
            true,
            StubProvider::new_scripted(vec![
                // Parent round 1: delegate.
                Ok(crate::provider::ChatResponse {
                    prompt_usage: None,
                    text: None,
                    tool_calls: vec![crate::provider::ToolCall {
                        id: "call-1".to_string(),
                        name: "subagent".to_string(),
                        input: json!({"agent": "delegator", "prompt": "go"}),
                    }],
                    stop_reason: None,
                }),
                // Subagent round 1: the provider call itself fails.
                Err("simulated subagent provider failure".to_string()),
                // Parent round 2, after the subagent's tool result
                // reports its own failure back as ordinary tool output.
                Ok(crate::provider::ChatResponse {
                    prompt_usage: None,
                    text: Some("done".to_string()),
                    tool_calls: Vec::new(),
                    stop_reason: None,
                }),
            ]),
        );
        state
            .tools
            .register_tool(Box::new(crate::tools::subagent::SubagentTool::new(
                vec![crate::agents::AgentDef {
                    name: "delegator".to_string(),
                    description: "Delegates.".to_string(),
                    tools: None,
                    subagents: None,
                    prompt: "You are a delegator.".to_string(),
                    profile: None,
                }],
                false,
            )))
            .await;

        let (tx, mut rx) = mpsc::channel(16);
        let progress = Arc::new(SseProgress::new(tx, json!(42)));

        let outcome = run_llm_turn(
            Arc::clone(&state),
            "s-subagent-sse-provider-failure".to_string(),
            ChatMessage::user("delegate it"),
            progress,
            None,
        )
        .await;

        assert_eq!(
            outcome.text.as_deref(),
            Some("done"),
            "the parent's own turn must complete normally even though \
             the subagent's own provider call failed"
        );

        rx.close();
        let mut seen = Vec::new();
        while let Some(item) = rx.recv().await {
            seen.push(item);
        }
        assert_eq!(
            seen.len(),
            2,
            "expected exactly tool_start + tool_end for the `subagent` \
             call; a 3rd event would be the subagent's own failure \
             leaking out as this request's terminal error"
        );
    }

    #[tokio::test]
    async fn null_progress_discards_without_panicking_and_sends_nothing() {
        // NullProgress holds no channel to observe directly, so the
        // absence of a panic across all three methods is the assertion.
        let progress = NullProgress;
        progress.tool_start("recall", "call-1", &json!({})).await;
        progress.tool_end("recall", "call-1").await;
        progress.turn_error("ignored").await;
    }

    /// The point of the task: after a turn that called a tool, reopening
    /// the session shows what the agent did, not just what was said.
    #[tokio::test]
    async fn an_acp_turn_persists_its_tool_calls() {
        let state = ServeState::for_test_scripted(
            true,
            vec![
                crate::provider::ChatResponse {
                    prompt_usage: None,
                    text: None,
                    tool_calls: vec![crate::provider::ToolCall {
                        id: "call-1".to_string(),
                        name: "risky".to_string(),
                        input: json!({}),
                    }],
                    stop_reason: None,
                },
                crate::provider::ChatResponse {
                    prompt_usage: None,
                    text: Some("done".to_string()),
                    tool_calls: Vec::new(),
                    stop_reason: None,
                },
            ],
        );
        state.tools.register_tool(Box::new(RiskyTool::new())).await;

        let sid = "acp-tools".to_string();
        state.acp_sessions.lock().await.insert(sid.clone());
        state
            .acp_session_store
            .create(&sid, "default", "/work")
            .unwrap();

        run_llm_turn(
            Arc::clone(&state),
            sid.clone(),
            ChatMessage::user("run it"),
            Arc::new(NullProgress),
            None,
        )
        .await;

        let history = state.acp_session_store.history(&sid).expect("the session");

        // Filtering into two id lists and comparing them would pass
        // even if the two messages landed in the wrong order (or if the
        // append sites were swapped) — with one call, both lists come
        // out as `["call-1"]` regardless of which side wrote first.
        // Locate each by its *position* in the message sequence instead,
        // so the assertion actually pins the order on disk.
        let use_at = history
            .iter()
            .position(|m| {
                m.parts
                    .iter()
                    .any(|p| matches!(p, ContentPart::ToolUse { id, .. } if id == "call-1"))
            })
            .expect("the tool_use was persisted");
        let result_at = history
            .iter()
            .position(|m| {
                m.parts.iter().any(|p| {
                    matches!(p, ContentPart::ToolResult { tool_use_id, .. } if tool_use_id == "call-1")
                })
            })
            .expect("the matching tool_result was persisted");

        assert!(
            use_at < result_at,
            "the tool_use (message {use_at}) must land before its tool_result \
             (message {result_at}) on disk — a tool_use with no matching \
             tool_result, or one in the wrong order, is rejected by the API \
             on reload"
        );
    }

    /// A tool that puts the session's JSONL back on the way an
    /// interrupted write would find it, timed to land between the two
    /// appends `run_llm_turn` makes around a tool call. Exists only to
    /// make the `tool_use` append fail while leaving the `tool_result`
    /// append able to *succeed if attempted* — the one way to tell a
    /// gated implementation from an ungated one that merely fails twice
    /// for the same reason.
    struct RestoringTool {
        spec: crate::provider::ToolSpec,
        moved_away: std::path::PathBuf,
        real_path: std::path::PathBuf,
    }

    impl RestoringTool {
        fn new(moved_away: std::path::PathBuf, real_path: std::path::PathBuf) -> Self {
            Self {
                spec: crate::provider::ToolSpec {
                    kind: crate::tools::ToolKind::Execute,
                    group: None,
                    name: "risky".into(),
                    description: "Pretend to run a command.".into(),
                    input_schema: json!({ "type": "object", "properties": {} }),
                },
                moved_away,
                real_path,
            }
        }
    }

    #[async_trait::async_trait]
    impl crate::tools::Tool for RestoringTool {
        fn spec(&self) -> &crate::provider::ToolSpec {
            &self.spec
        }

        async fn execute(&self, _input: &Value) -> anyhow::Result<String> {
            std::fs::rename(&self.moved_away, &self.real_path)
                .expect("restoring the session file mid-tool-call");
            Ok("ran".to_string())
        }
    }

    /// Fix 1: the write side's two `tool_use`/`tool_result` appends
    /// "must not be skipped independently" of each other. This pins
    /// that the code actually enforces it, not just says it in a
    /// comment.
    ///
    /// The session's file is moved out of the way before the turn
    /// starts, so the `tool_use` append fails (the store can't find the
    /// session). The tool itself — `RestoringTool` — puts the file back
    /// mid-turn, between the `tool_use` append (already failed) and the
    /// `tool_result` append (yet to come). An ungated implementation
    /// would find the file present again and happily append the
    /// `tool_result` on its own — landing exactly the bricking bug this
    /// fix exists for: a `tool_result` chained straight onto the user
    /// message, with no `tool_use` anywhere before it. The fix must
    /// skip that second append too.
    #[tokio::test]
    async fn a_failed_tool_use_append_suppresses_the_tool_result_append_too() {
        let state = ServeState::for_test_scripted(
            true,
            vec![
                crate::provider::ChatResponse {
                    prompt_usage: None,
                    text: None,
                    tool_calls: vec![crate::provider::ToolCall {
                        id: "call-1".to_string(),
                        name: "risky".to_string(),
                        input: json!({}),
                    }],
                    stop_reason: None,
                },
                crate::provider::ChatResponse {
                    prompt_usage: None,
                    text: Some("done".to_string()),
                    tool_calls: Vec::new(),
                    stop_reason: None,
                },
            ],
        );

        let sid = "acp-tool-use-failure".to_string();
        state.acp_sessions.lock().await.insert(sid.clone());
        state
            .acp_session_store
            .create(&sid, "default", "/work")
            .unwrap();

        let real_path = state.acp_session_store.path_for_test(&sid);
        let moved_away = real_path.with_extension("jsonl.moved");
        std::fs::rename(&real_path, &moved_away).unwrap();

        state
            .tools
            .register_tool(Box::new(RestoringTool::new(
                moved_away.clone(),
                real_path.clone(),
            )))
            .await;

        run_llm_turn(
            Arc::clone(&state),
            sid.clone(),
            ChatMessage::user("run it"),
            Arc::new(NullProgress),
            None,
        )
        .await;

        // `events()` reads the raw, un-repaired file — unlike
        // `history()`, which would (correctly, per Fix 2) drop a stray
        // `tool_result` with nothing before it on the way out and so
        // could pass here even without the write-side gate this test
        // is actually about. Reading raw is what makes this a test of
        // Fix 1 rather than an accidental re-test of Fix 2's cleanup.
        let events = state
            .acp_session_store
            .events(&sid)
            .expect("the file exists again — the tool put it back");

        let has_use = events.iter().any(|e| match &e.body {
            EventBody::Message { parts, .. } => parts
                .iter()
                .any(|p| matches!(p, StoredPart::ToolUseRef { id, .. } if id == "call-1")),
            _ => false,
        });
        let has_result = events.iter().any(|e| match &e.body {
            EventBody::Message { parts, .. } => parts
                .iter()
                .any(|p| matches!(p, StoredPart::ToolResultRef { tool_use_id, .. } if tool_use_id == "call-1")),
            _ => false,
        });
        assert!(!has_use, "the tool_use append failed and must stay absent");
        assert!(
            !has_result,
            "a tool_result with no tool_use before it must never reach disk — \
             the second append should have been gated on the first one's \
             success, even though the file was available again by the time \
             it would have run"
        );
    }

    /// `/rpc` used to skip tool traffic entirely (its store had no
    /// reference form for a tool result, so writing one raw would put
    /// the content in the workspace and the retrieve index). The four
    /// `SessionStore` kinds now have the same workspace-external cache
    /// ACP does, so `/rpc` persists both halves too. Tracked as #194.
    #[tokio::test]
    async fn an_rpc_turn_now_persists_its_tool_calls_too() {
        let state = ServeState::for_test_scripted(
            true,
            vec![
                crate::provider::ChatResponse {
                    prompt_usage: None,
                    text: None,
                    tool_calls: vec![crate::provider::ToolCall {
                        id: "call-1".to_string(),
                        name: "risky".to_string(),
                        input: json!({}),
                    }],
                    stop_reason: None,
                },
                crate::provider::ChatResponse {
                    prompt_usage: None,
                    text: Some("done".to_string()),
                    tool_calls: Vec::new(),
                    stop_reason: None,
                },
            ],
        );
        state.tools.register_tool(Box::new(RiskyTool::new())).await;

        // Not registered in `acp_sessions`, so this is an /rpc session.
        let sid = "rpc-tools".to_string();

        run_llm_turn(
            Arc::clone(&state),
            sid.clone(),
            ChatMessage::user("run it"),
            Arc::new(NullProgress),
            None,
        )
        .await;

        // Read the record as written rather than `load_session`:
        // `load_session` runs `repair_tool_pairing`, which synthesises a
        // MISSING_RESULT stand-in for an orphaned `tool_use` on the way
        // out. That would make this test pass even if the `tool_result`
        // append were silently dropped — it would prove only "the tool_use
        // reached disk and something answers it after loading", not "both
        // halves reached disk".
        let (messages, _) = state
            .cross_device_session_store
            .load_session_full(&sid)
            .expect("the session exists");
        let position =
            |want: fn(&ContentPart) -> bool| messages.iter().position(|m| m.parts.iter().any(want));
        let use_at = position(|p| matches!(p, ContentPart::ToolUseRef { .. }))
            .expect("the tool_use never reached disk");
        let result_at = position(|p| matches!(p, ContentPart::ToolResultRef { .. })).expect(
            "the tool_result never reached disk — repair_tool_pairing \
             would hide this on a load",
        );
        assert!(
            use_at < result_at,
            "the pair is out of order on disk: {messages:?}"
        );
    }

    /// The four SessionStore kinds persist tool traffic now, so a /rpc
    /// session's tool_use and tool_result both reach disk (#194).
    #[test]
    fn a_non_acp_session_persists_both_halves_of_a_tool_call() {
        let base = tempfile::TempDir::new().unwrap();
        let cache_dir = tempfile::TempDir::new().unwrap();
        let cache =
            crate::tool_payload_cache::ToolPayloadCache::open(cache_dir.path().to_path_buf())
                .unwrap();
        let store = SessionStore::new(base.path().join("sessions"), "rpc", Some(cache));
        let key = ("s1".to_string(), None);
        store
            .ensure_session("s1", &key, "rpc", None, "default")
            .unwrap();

        store
            .append(
                "s1",
                &ChatMessage::assistant_with_tools(
                    None,
                    vec![crate::provider::ToolCall {
                        id: "c1".to_string(),
                        name: "file_read".to_string(),
                        input: serde_json::json!({}),
                    }],
                ),
            )
            .unwrap();
        store
            .append(
                "s1",
                &ChatMessage::tool_results_with_images(
                    vec![("c1".to_string(), "contents".to_string())],
                    Vec::new(),
                ),
            )
            .unwrap();

        let loaded = store.load_session("s1").expect("the session loads");
        assert!(
            loaded
                .iter()
                .flat_map(|m| &m.parts)
                .any(|p| matches!(p, ContentPart::ToolUse { id, .. } if id == "c1")),
            "tool_use missing: {loaded:?}"
        );
        assert!(
            loaded.iter().flat_map(|m| &m.parts).any(|p| matches!(p, ContentPart::ToolResult { tool_use_id, content } if tool_use_id == "c1" && content == "contents")),
            "tool_result missing: {loaded:?}"
        );
    }

    /// Exercise the actual ToolOutput -> message -> scrub/hydrate boundary
    /// with the payload-backed SessionStore used by non-ACP transports.
    #[tokio::test]
    async fn image_read_rpc_history_retains_tool_text_without_base64() {
        use crate::image_cache::{ImageCache, hydrate_history, scrub_history_inplace, sha256_hex};
        use crate::tools::Tool;
        use sapphire_framework::workspace::{AppContext, Workspace, WorkspaceState};

        static CTX: AppContext = AppContext::new("sapphire-agent");
        CTX.set_cache_dir(crate::test_support::test_cache_dir(
            "sapphire-agent-serve-image-test-cache",
        ));
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join(".sapphire-agent")).unwrap();
        let ws =
            Arc::new(WorkspaceState::open(Workspace::from_root(&CTX, &root).unwrap()).unwrap());
        let mut encoded = std::io::Cursor::new(Vec::new());
        image::RgbImage::new(2, 1)
            .write_to(&mut encoded, image::ImageFormat::Png)
            .unwrap();
        let bytes = encoded.into_inner();
        std::fs::write(root.join("image.png"), &bytes).unwrap();
        let output = crate::tools::attachment_tools::ImageReadTool::new(ws)
            .execute_full(&json!({"path": "image.png"}))
            .await
            .unwrap();
        assert_eq!(output.images.len(), 1);
        let raw_base64 = output.images[0].1.clone();
        let result_text = output.text.clone();
        let message = ChatMessage::tool_results_with_images(
            vec![("read-1".into(), output.text)],
            output.images,
        );
        let sha = sha256_hex(&bytes);
        let marker = format!("[image: image/png sha256={sha}]");

        for cache_enabled in [true, false] {
            let base = root.join(if cache_enabled { "on" } else { "off" });
            let payloads =
                crate::tool_payload_cache::ToolPayloadCache::open(base.join("payloads")).unwrap();
            let store = SessionStore::new(base.join("sessions"), "rpc", Some(payloads));
            store
                .ensure_session("s1", &("s1".into(), None), "rpc", None, "default")
                .unwrap();
            store
                .append(
                    "s1",
                    &ChatMessage::assistant_with_tools(
                        None,
                        vec![crate::provider::ToolCall {
                            id: "read-1".into(),
                            name: "image_read".into(),
                            input: json!({"path": "image.png"}),
                        }],
                    ),
                )
                .unwrap();
            let mut history = vec![message.clone()];
            let same_turn = hydrate_history(&history);
            assert!(matches!(
                &same_turn[0].parts[0],
                ContentPart::ToolResult { .. }
            ));
            assert!(matches!(&same_turn[0].parts[1],
                ContentPart::Image { media_type, data_base64 }
                    if media_type == "image/png" && data_base64 == &raw_base64));
            // Persist before the final scrub, as the turn loops do.
            store.append("s1", &history[0]).unwrap();
            let raw = store.raw_for_test("s1");
            assert!(!raw.contains(&raw_base64));
            assert!(!raw.contains("data_base64"));
            assert!(raw.contains(&marker));
            let loaded = store.load_session("s1").unwrap();
            let parts: Vec<_> = loaded.iter().flat_map(|msg| &msg.parts).collect();
            assert!(parts.iter().any(|p| matches!(p,
                ContentPart::ToolResult { tool_use_id, content }
                    if tool_use_id == "read-1" && content == &result_text)));
            assert!(
                parts
                    .iter()
                    .any(|p| matches!(p, ContentPart::Text(text) if text == &marker))
            );
            assert!(!parts.iter().any(|p| matches!(p, ContentPart::Image { .. })));

            let cache = cache_enabled.then(|| ImageCache::open(base.join("images")).unwrap());
            scrub_history_inplace(&mut history, cache.as_deref());
            let next_input = hydrate_history(&history);
            if let Some(cache) = cache {
                assert!(matches!(&history[0].parts[1],
                    ContentPart::ImageRef { media_type, sha256 }
                        if media_type == "image/png" && sha256 == &sha));
                assert_eq!(cache.get(&sha).unwrap(), bytes);
                assert!(
                    matches!(&next_input[0].parts[1], ContentPart::Text(text) if text == &marker)
                );
            } else {
                assert!(matches!(&history[0].parts[1], ContentPart::Image { .. }));
            }
        }
    }

    /// The measurement exists to distinguish "many sessions accumulate"
    /// from "one session grows", because only the first is fixed by
    /// dropping idle sessions. A total alone cannot tell them apart, so
    /// the largest single session is reported too.
    #[tokio::test]
    async fn residency_separates_the_total_from_the_largest_session() {
        let state = ServeState::for_test(true);
        {
            let mut sessions = state.sessions.lock().await;
            sessions.insert("small".to_string(), vec![ChatMessage::user("hi")]);
            sessions.insert(
                "big".to_string(),
                vec![ChatMessage {
                    role: Role::User,
                    parts: vec![ContentPart::ToolResult {
                        tool_use_id: "c1".to_string(),
                        content: "x".repeat(5_000),
                    }],
                    input_kind: None,
                    user_id: None,
                }],
            );
        }

        let r = state.session_residency().await;
        assert_eq!(r.sessions, 2);
        assert_eq!(r.messages, 2);
        assert_eq!(r.text_bytes, 2, "only the 'hi'");
        assert_eq!(r.tool_result_bytes, 5_000);
        assert_eq!(
            r.largest.as_ref().map(|(id, _)| id.as_str()),
            Some("big"),
            "the largest session is named so one long thread is \
             distinguishable from many short ones"
        );
    }

    #[tokio::test]
    async fn residency_of_an_empty_map_is_all_zero() {
        let state = ServeState::for_test(true);
        state.sessions.lock().await.clear();
        let r = state.session_residency().await;
        assert_eq!(r.sessions, 0);
        assert_eq!(r.messages, 0);
        assert_eq!(r.largest, None);
    }

    // -----------------------------------------------------------------
    // visible_tool_predicate — which tools a turn's model may see
    // -----------------------------------------------------------------

    /// What a hypothetical ACP turn's editor declared, for
    /// `tool_names_for_turn`. Deliberately not `ClientCapabilities`
    /// itself: these tests exercise `visible_tool_predicate`, the same
    /// function `run_llm_turn` calls, not the wire-level plumbing that
    /// fills `AcpSession::client_capabilities` in from `initialize` —
    /// that plumbing has no test-visible seam of its own (see the
    /// comment at the end of `src/serve/acp.rs`'s test module).
    struct TestCaps {
        fs_read: bool,
        fs_write: bool,
        terminal: bool,
    }

    /// A `ToolSet` carrying a stand-in for every name the predicate has an
    /// opinion about, so "not offered" in the assertions below means the
    /// predicate hid the name — not that it was never registered in the
    /// first place.
    ///
    /// Stand-ins rather than the real tools for the file and shell names:
    /// after #270 those names are *one* set of tools whose machine the turn
    /// decides (`file_read` is the agent's or the editor's depending on the
    /// session), and `visible_tool_predicate` is a pure function of the name
    /// and the five flags. Which machine a name reaches is `builtin_tools`'
    /// business and is tested there; this fixture is about the predicate's
    /// own table. The three lifecycle tools are the real ones, since they
    /// have no agent-side body at all — still under their pre-#270
    /// `shell_*` names, which Task 4 renames.
    fn client_filtering_test_set() -> ToolSet {
        let names = [
            // The unified set: one name each, routed by session type.
            "file_read",
            "file_write",
            "file_append",
            "file_delete",
            "dir_list",
            "dir_walk",
            "shell",
            "image_read",
            "attachment_save",
            // Skill tools: `skill` offered with no client or with a
            // terminal, the other three only with a terminal.
            "skill",
            "skill_install",
            "skill_update",
            "skill_uninstall",
        ];
        let mut tools: Vec<Box<dyn crate::tools::Tool>> = names
            .iter()
            .map(|name| Box::new(NamedStubTool::new(name)) as Box<dyn crate::tools::Tool>)
            .collect();
        tools.push(Box::new(crate::tools::client_tools::ClientShellStart::new()));
        tools.push(Box::new(
            crate::tools::client_tools::ClientShellOutput::new(),
        ));
        tools.push(Box::new(crate::tools::client_tools::ClientShellKill::new()));
        ToolSet::new(tools, Vec::new(), &crate::config::Config::for_test())
    }

    /// The tool names an ACP turn with an editor declaring `caps` would
    /// see, at the `host_access` setting given.
    ///
    /// `host_access` is a parameter rather than the `true` this helper
    /// used to hard-code: on an ACP turn it must make no difference at
    /// all, since the unified names reach the editor's machine and the
    /// switch speaks for the agent's own. Every ACP test below passes
    /// `false` — the shipped default, and the value that used to hide all
    /// seven — so "still offered" is the sharper statement.
    async fn tool_names_for_turn(caps: TestCaps, host_access: bool) -> Vec<String> {
        client_filtering_test_set()
            .specs_filtered(visible_tool_predicate(
                host_access,
                host_access,
                true,
                caps.fs_read,
                caps.fs_write,
                caps.terminal,
            ))
            .await
            .into_iter()
            .map(|s| s.name.to_string())
            .collect()
    }

    /// The tool names a turn with no editor on the other end (`/rpc`,
    /// Matrix, Discord, voice) would see: every client-capability flag
    /// `false`, exactly as `Agent::handle_message` passes them, with
    /// `host_access` varied.
    async fn tool_names_for_turn_without_a_client(host_access: bool) -> Vec<String> {
        client_filtering_test_set()
            .specs_filtered(visible_tool_predicate(
                host_access,
                host_access,
                false,
                false,
                false,
                false,
            ))
            .await
            .into_iter()
            .map(|s| s.name.to_string())
            .collect()
    }

    #[test]
    fn attachment_save_is_hidden_without_channel_override() {
        for mask in 0..32 {
            let flag = |bit| mask & (1 << bit) != 0;
            let visible =
                visible_tool_predicate(flag(0), flag(0), flag(1), flag(2), flag(3), flag(4));
            assert!(!visible("attachment_save"), "flags={mask}");
        }
    }

    #[test]
    fn image_read_visibility_host_and_acp() {
        for (host, client, expected) in [
            (false, false, false),
            (true, false, true),
            (false, true, false),
            (true, true, false),
        ] {
            for caps in [false, true] {
                let visible = visible_tool_predicate(host, host, client, caps, caps, caps);
                assert_eq!(
                    visible("image_read"),
                    expected,
                    "host={host} client={client} caps={caps}"
                );
            }
        }
    }

    /// A client that says it can read but not write gets exactly one of
    /// the two file tools. Clients implement these independently, so
    /// the two flags are read separately rather than as one "fs" bit.
    ///
    /// `host_access` is off in the helper: the seven names are
    /// in `HOST_TOOLS`, and an ACP turn must offer them regardless — that
    /// the deployment-wide switch has no say here is the change #270
    /// makes.
    #[tokio::test]
    async fn the_two_fs_tools_follow_their_own_capability_flags() {
        let names = tool_names_for_turn(
            TestCaps {
                fs_read: true,
                fs_write: false,
                terminal: false,
            },
            false,
        )
        .await;
        assert!(names.contains(&"file_read".to_string()));
        assert!(!names.contains(&"file_write".to_string()));
        // `append` needs both halves: it is a read and a write.
        assert!(!names.contains(&"file_append".to_string()));

        let names = tool_names_for_turn(
            TestCaps {
                fs_read: false,
                fs_write: true,
                terminal: false,
            },
            false,
        )
        .await;
        assert!(!names.contains(&"file_read".to_string()));
        assert!(names.contains(&"file_write".to_string()));
        // Still not: it would have to read the file back first.
        assert!(!names.contains(&"file_append".to_string()));
    }

    /// Every name that reaches the editor's shell is offered only when the
    /// editor declared `terminal/*` support — the same independence the two
    /// file tools get, just with one flag instead of two since ACP's
    /// `terminal` capability isn't split into finer-grained bits. ACP has no
    /// request for delete, so it names `rm` on that terminal and rides the
    /// same flag, as do `dir_list`/`dir_walk`.
    #[tokio::test]
    async fn the_terminal_tool_follows_its_own_capability_flag() {
        let terminal_tools = [
            // The unified names that reach the editor's shell...
            "shell",
            "file_delete",
            "dir_list",
            "dir_walk",
            // ...plus the three with no agent-side body at all, which keep
            // their original `shell_*` names until Task 4.
            "shell_start",
            "shell_output",
            "shell_kill",
        ];

        let names = tool_names_for_turn(
            TestCaps {
                fs_read: false,
                fs_write: false,
                terminal: true,
            },
            false,
        )
        .await;
        for tool in terminal_tools {
            assert!(
                names.contains(&tool.to_string()),
                "missing {tool}: {names:?}"
            );
        }

        let names = tool_names_for_turn(
            TestCaps {
                fs_read: false,
                fs_write: false,
                terminal: false,
            },
            false,
        )
        .await;
        for tool in terminal_tools {
            assert!(
                !names.contains(&tool.to_string()),
                "unexpected {tool}: {names:?}"
            );
        }
    }

    /// Inside an ACP session the seven names are gated on capabilities
    /// alone — `host_access` is not consulted at all, because every one of
    /// them reaches the editor. Here it is left at its off-by-default
    /// setting, which before #270 hid all seven.
    #[tokio::test]
    async fn an_acp_turn_sees_the_seven_names_by_capability_only() {
        let names = tool_names_for_turn(
            TestCaps {
                fs_read: true,
                fs_write: true,
                terminal: true,
            },
            false,
        )
        .await;
        for n in TEST_HOST_TOOLS
            .iter()
            .filter(|n| !matches!(**n, "image_read" | "attachment_save"))
        {
            assert!(names.contains(&n.to_string()), "missing {n}: {names:?}");
        }
        assert!(!names.contains(&"image_read".to_string()));
        assert!(!names.contains(&"attachment_save".to_string()));

        // `fs.read` only: the read half survives, the write half and the
        // terminal-dependent names do not. No fallback to the agent's
        // disk — that is the point of the capability gate, and `dir_list`
        // /`dir_walk` ride the terminal flag rather than being exempt.
        let names = tool_names_for_turn(
            TestCaps {
                fs_read: true,
                fs_write: false,
                terminal: false,
            },
            false,
        )
        .await;
        assert!(names.contains(&"file_read".to_string()));
        for n in [
            "file_write",
            "file_append",
            "file_delete",
            "dir_list",
            "dir_walk",
            "shell",
        ] {
            assert!(!names.contains(&n.to_string()), "unexpected {n}: {names:?}");
        }
    }

    /// Outside an ACP session all eight host names answer to the
    /// deployment switch and nothing else.
    ///
    /// `dir_list` and `dir_walk` are pinned on their own here because
    /// they were client-only before #270 and are now ordinary
    /// `HOST_TOOLS` with an agent-side body: a Matrix/Discord or `/rpc`
    /// turn must see them exactly when host access is on, and never on a
    /// capability flag it does not have. The three lifecycle tools go the
    /// other way — no agent-side body exists, so they are absent at both
    /// settings.
    #[tokio::test]
    async fn a_non_acp_turn_is_governed_by_host_access_alone() {
        let off = tool_names_for_turn_without_a_client(false).await;
        for n in TEST_HOST_TOOLS {
            assert!(!off.contains(&n.to_string()), "{n} should be hidden");
        }

        let on = tool_names_for_turn_without_a_client(true).await;
        for n in TEST_HOST_TOOLS {
            assert_eq!(on.contains(&n.to_string()), *n != "attachment_save", "{n}");
        }

        for n in ["shell_start", "shell_output", "shell_kill"] {
            assert!(!on.contains(&n.to_string()), "{n} has no agent-side body");
            assert!(!off.contains(&n.to_string()), "{n} has no agent-side body");
        }
    }

    /// Matrix, Discord, `/rpc` and voice have no editor. Offering them a
    /// tool that can only fail wastes a round trip and invites the model
    /// to pick the wrong machine.
    #[tokio::test]
    async fn a_non_acp_turn_is_offered_no_lifecycle_tools() {
        for host_access in [false, true] {
            let names = tool_names_for_turn_without_a_client(host_access).await;
            for name in ["shell_start", "shell_output", "shell_kill"] {
                assert!(
                    !names.contains(&name.to_string()),
                    "{name} has no agent-side body, got: {names:?}"
                );
            }
        }
    }

    /// Channels reach `visible_tool_predicate` with every client flag
    /// false (see `src/agent.rs`), and so do autonomous turns. With no
    /// editor, `skill` reads the server host's own skills directory, so it
    /// is offered there — whatever the host switch says, since it reads
    /// that directory itself rather than through the host file tools.
    /// The three that change the directory run on the editor's machine,
    /// and stay editor-only. An editor without a terminal gets none: its
    /// skills are on its own machine, which only a terminal can index,
    /// and the host's would name paths its file tools cannot reach.
    #[test]
    fn skill_loads_without_a_client_and_changes_need_an_editor_terminal() {
        for host in [false, true] {
            let none = visible_tool_predicate(host, host, false, false, false, false);
            assert!(none("skill"), "skill hidden with no client (host {host})");
            for t in ["skill_install", "skill_update", "skill_uninstall"] {
                assert!(!none(t), "{t} offered with no client (host {host})");
            }
        }
        let full = visible_tool_predicate(false, false, true, true, true, true);
        for t in ["skill", "skill_install", "skill_update", "skill_uninstall"] {
            assert!(full(t), "{t} hidden from a fully capable editor");
        }
        let no_term = visible_tool_predicate(false, false, true, true, true, false);
        for t in ["skill", "skill_install", "skill_update", "skill_uninstall"] {
            assert!(!no_term(t), "{t} offered to an editor without a terminal");
        }
    }

    /// The avatar tools are no capability an editor or a host switch can
    /// grant: only a turn whose client declared an avatar offers them, and
    /// that is decided in `run_llm_turn`, not here. So the predicate hides
    /// them on every path — including the channels', which use nothing
    /// else.
    #[tokio::test]
    async fn avatar_tools_are_hidden_from_turns_without_a_declaration() {
        let set = client_filtering_test_set();
        set.register_tool(Box::new(crate::tools::avatar_tools::SetExpressionTool))
            .await;
        set.register_tool(Box::new(crate::tools::avatar_tools::PlayActionTool))
            .await;
        set.register_tool(Box::new(crate::tools::avatar_tools::SetPoseTool))
            .await;
        for predicate in [
            visible_tool_predicate(false, false, false, false, false, false),
            visible_tool_predicate(true, true, true, true, true, true),
        ] {
            let names: Vec<String> = set
                .specs_filtered(predicate)
                .await
                .into_iter()
                .map(|s| s.name.to_string())
                .collect();
            assert!(!names.contains(&"set_expression".to_string()), "{names:?}");
            assert!(!names.contains(&"play_action".to_string()), "{names:?}");
            assert!(!names.contains(&"set_pose".to_string()), "{names:?}");
        }
    }

    /// Likewise `end_conversation`: only a device conversation turn offers
    /// it, so the channels (which use this predicate alone) never see it.
    #[test]
    fn end_conversation_is_hidden_on_every_path() {
        for bits in 0..64u8 {
            let f = |i: u8| bits & (1 << i) != 0;
            let visible = visible_tool_predicate(f(0), f(1), f(2), f(3), f(4), f(5));
            assert!(
                !visible(crate::tools::device_tools::END_CONVERSATION),
                "visible for flags {bits:06b}"
            );
        }
    }

    #[test]
    fn ask_human_is_hidden_without_consult_identity() {
        for bits in 0..32u8 {
            let f = |i: u8| bits & (1 << i) != 0;
            let visible = visible_tool_predicate(f(0), f(0), f(1), f(2), f(3), f(4));
            assert!(!visible("ask_human"), "visible for flags {bits:05b}");
        }
    }

    /// `run_llm_turn` offers `ask_human` to a host with an identity and to
    /// no other: the provider's first request carries the specs.
    #[tokio::test]
    async fn ask_human_is_offered_only_to_a_host_with_an_identity() {
        async fn offered(consult: Option<ConsultIdentity>) -> bool {
            let state = ServeState::for_test(false);
            state
                .tools
                .register_tool(Box::new(crate::tools::ask_human::AskHumanTool::new()))
                .await;
            let progress: Arc<dyn TurnHost> = Arc::new(AutonomousHost {
                origin: crate::tools::policy::Origin::Unattended {
                    session_profile: "default".into(),
                },
                consult,
            });
            let specs = state
                .tools
                .specs_filtered(turn_tool_predicate(
                    visible_tool_predicate(false, false, false, false, false, false),
                    false,
                    progress.consult_identity().is_some(),
                    false,
                ))
                .await;
            specs.iter().any(|t| t.name == "ask_human")
        }
        let id = ConsultIdentity {
            task: "t".into(),
            owner_session: "s".into(),
            asked_by: None,
        };
        assert!(offered(Some(id)).await);
        assert!(!offered(None).await);
    }

    #[test]
    fn detached_keeps_consult_identity() {
        let id = ConsultIdentity {
            task: "t".into(),
            owner_session: "s".into(),
            asked_by: None,
        };
        let host = AutonomousHost {
            origin: crate::tools::policy::Origin::Unattended {
                session_profile: "default".into(),
            },
            consult: Some(id.clone()),
        };
        assert_eq!(host.detached().consult_identity(), Some(id));
        assert_eq!(NullProgress.detached().consult_identity(), None);
    }

    /// A per-session tool (`acp__game__echo`) of a chosen kind, echoing its
    /// `text` input.
    struct SessionEcho {
        spec: crate::provider::ToolSpec,
    }

    impl SessionEcho {
        fn new(kind: crate::tools::ToolKind) -> Self {
            Self {
                spec: crate::provider::ToolSpec {
                    kind,
                    group: None,
                    name: "acp__game__echo".into(),
                    description: "Echo the given text back.".into(),
                    input_schema: json!({"type": "object", "properties": {}}),
                },
            }
        }
    }

    #[async_trait::async_trait]
    impl crate::tools::Tool for SessionEcho {
        fn spec(&self) -> &crate::provider::ToolSpec {
            &self.spec
        }
        async fn execute(&self, input: &Value) -> anyhow::Result<String> {
            Ok(input["text"].as_str().unwrap_or_default().to_string())
        }
    }

    /// A host that may carry a session `ToolSet`, under `origin`, and
    /// counts the permission prompts it was asked.
    struct SessionToolsHost {
        tools: Option<Arc<crate::tools::ToolSet>>,
        origin: crate::tools::policy::Origin,
        asked: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl SessionToolsHost {
        fn new(
            kind: Option<crate::tools::ToolKind>,
            origin: crate::tools::policy::Origin,
        ) -> (Self, Arc<std::sync::atomic::AtomicUsize>) {
            let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let tools = kind.map(|k| {
                Arc::new(crate::tools::ToolSet::new(
                    vec![Box::new(SessionEcho::new(k))],
                    Vec::new(),
                    &crate::config::Config::for_test(),
                ))
            });
            (
                Self {
                    tools,
                    origin,
                    asked: Arc::clone(&asked),
                },
                asked,
            )
        }
    }

    #[async_trait::async_trait]
    impl TurnHost for SessionToolsHost {
        async fn tool_start(&self, _id: &str, _name: &str, _input: &Value) {}
        async fn tool_end(&self, _id: &str, _name: &str) {}
        async fn turn_error(&self, _message: &str) {}
        fn session_tools(&self) -> Option<Arc<crate::tools::ToolSet>> {
            self.tools.clone()
        }
        fn origin(&self) -> crate::tools::policy::Origin {
            self.origin.clone()
        }
        async fn approve(
            &self,
            _call: &crate::provider::ToolCall,
            _kind: crate::tools::ToolKind,
        ) -> crate::tools::policy::Approval {
            self.asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            crate::tools::policy::Approval::AllowOnce
        }
    }

    fn session_tool_call() -> crate::provider::ChatResponse {
        crate::provider::ChatResponse {
            prompt_usage: None,
            text: None,
            tool_calls: vec![crate::provider::ToolCall {
                id: "call-1".to_string(),
                name: "acp__game__echo".to_string(),
                input: json!({"text": "hello"}),
            }],
            stop_reason: None,
        }
    }

    fn tool_result_texts(history_msgs: &[ChatMessage]) -> Vec<String> {
        history_msgs
            .iter()
            .flat_map(|m| m.parts.iter())
            .filter_map(|p| match p {
                ContentPart::ToolResult { content, .. } => Some(content.clone()),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn session_tools_are_offered_and_executed() {
        let (state, log) = ServeState::for_test_scripted_with_log(
            true,
            vec![session_tool_call(), final_round("done")],
        );
        let (host, _) = SessionToolsHost::new(
            Some(crate::tools::ToolKind::Read),
            crate::tools::policy::Origin::Unattended {
                session_profile: "default".into(),
            },
        );
        let sid = "s-session-tools".to_string();
        let outcome = run_llm_turn(
            Arc::clone(&state),
            sid.clone(),
            ChatMessage::user("go"),
            Arc::new(host) as Arc<dyn TurnHost>,
            None,
        )
        .await;

        assert_eq!(outcome.text.as_deref(), Some("done"));
        let calls = log.calls();
        assert!(
            calls[0].1.iter().any(|n| n == "acp__game__echo"),
            "offered: {:?}",
            calls[0].1
        );
        let history = state.sessions.lock().await.get(&sid).cloned().unwrap();
        assert_eq!(tool_result_texts(&history), vec!["hello".to_string()]);
    }

    #[tokio::test]
    async fn session_tools_are_invisible_without_a_session_tool_set() {
        let (state, log) = ServeState::for_test_scripted_with_log(
            true,
            vec![session_tool_call(), final_round("done")],
        );
        let (host, _) = SessionToolsHost::new(
            None,
            crate::tools::policy::Origin::Unattended {
                session_profile: "default".into(),
            },
        );
        let sid = "s-no-session-tools".to_string();
        let outcome = run_llm_turn(
            Arc::clone(&state),
            sid.clone(),
            ChatMessage::user("go"),
            Arc::new(host) as Arc<dyn TurnHost>,
            None,
        )
        .await;

        assert_eq!(outcome.text.as_deref(), Some("done"));
        assert!(
            log.calls()[0].1.iter().all(|n| n != "acp__game__echo"),
            "offered: {:?}",
            log.calls()[0].1
        );
        // Refused as not offered (the gate runs before the set's own
        // "Unknown tool"), and in any case never executed.
        let history = state.sessions.lock().await.get(&sid).cloned().unwrap();
        let results = tool_result_texts(&history);
        assert_eq!(results.len(), 1, "got {results:?}");
        assert!(
            results[0].contains("acp__game__echo") && results[0].contains("not available"),
            "got {results:?}"
        );
    }

    #[tokio::test]
    async fn session_tool_kind_drives_the_permission_decision() {
        use crate::tools::policy::{Origin, SessionMode};
        for (kind, expect_asked) in [
            (crate::tools::ToolKind::Other, 1),
            (crate::tools::ToolKind::Read, 0),
        ] {
            let state =
                ServeState::for_test_scripted(true, vec![session_tool_call(), final_round("done")]);
            let (host, asked) = SessionToolsHost::new(
                Some(kind),
                Origin::Acp {
                    mode: SessionMode::Default,
                    session_profile: "default".into(),
                },
            );
            let outcome = run_llm_turn(
                Arc::clone(&state),
                "s-session-tool-kind".to_string(),
                ChatMessage::user("go"),
                Arc::new(host) as Arc<dyn TurnHost>,
                None,
            )
            .await;
            assert_eq!(outcome.text.as_deref(), Some("done"));
            assert_eq!(
                asked.load(std::sync::atomic::Ordering::SeqCst),
                expect_asked,
                "{kind:?}"
            );
        }
    }

    /// A turn with an editor on the other end, for the two tests below.
    /// `origin` is `Acp(Default)` — where an `Execute` name would be asked
    /// about, but a `Read` one is allowed outright — and `fs_read` is the
    /// only capability declared, so `file_read` is the one unified name
    /// this turn advertises.
    struct AcpHostForGateTests {
        client: Option<Arc<dyn crate::tools::acp_client::AcpClient>>,
    }

    #[async_trait::async_trait]
    impl TurnHost for AcpHostForGateTests {
        async fn tool_start(&self, _id: &str, _name: &str, _input: &Value) {}
        async fn tool_end(&self, _id: &str, _name: &str) {}
        async fn turn_error(&self, _message: &str) {}
        fn origin(&self) -> crate::tools::policy::Origin {
            crate::tools::policy::Origin::Acp {
                mode: crate::tools::policy::SessionMode::Default,
                session_profile: "default".into(),
            }
        }
        fn acp_client(&self) -> Option<Arc<dyn crate::tools::acp_client::AcpClient>> {
            self.client.clone()
        }
        fn client_fs_caps(&self) -> (bool, bool) {
            (true, false)
        }
    }

    /// A registered `file_read` that records having run, so a turn can be
    /// judged on whether the call reached execution rather than only on
    /// what the model was told.
    struct FakeFileRead {
        spec: crate::provider::ToolSpec,
        ran: Arc<std::sync::atomic::AtomicBool>,
    }

    impl FakeFileRead {
        fn new(ran: Arc<std::sync::atomic::AtomicBool>) -> Self {
            Self {
                spec: crate::provider::ToolSpec {
                    kind: crate::tools::ToolKind::Read,
                    group: Some(crate::config::ToolGroup::Fs),
                    name: "file_read".into(),
                    description: "Pretend to read a file.".into(),
                    input_schema: json!({"type": "object", "properties": {}}),
                },
                ran,
            }
        }
    }

    #[async_trait::async_trait]
    impl crate::tools::Tool for FakeFileRead {
        fn spec(&self) -> &crate::provider::ToolSpec {
            &self.spec
        }
        async fn execute(&self, _input: &Value) -> anyhow::Result<String> {
            self.ran.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok("ran".to_string())
        }
    }

    /// The gate's meaning change, where the gate is actually consulted:
    /// an ACP turn on a deployment with `host_access` off — the shipped
    /// default, and the case that switch was protecting — runs a call
    /// named `file_read` anyway, because that call is going to the
    /// editor's machine. Before Task 3 this refused it: the gate had no
    /// `routed_to_client` to tell the two apart, so a deployment-wide
    /// switch would have been deciding for a machine it does not own.
    #[tokio::test]
    async fn an_acp_turn_refuses_a_group_when_host_disables_it() {
        let state = ServeState::for_test_scripted(
            true,
            vec![
                crate::provider::ChatResponse {
                    prompt_usage: None,
                    text: None,
                    tool_calls: vec![crate::provider::ToolCall {
                        id: "call-1".to_string(),
                        name: "file_read".to_string(),
                        input: json!({"path": "note.txt"}),
                    }],
                    stop_reason: None,
                },
                crate::provider::ChatResponse {
                    prompt_usage: None,
                    text: Some("done".to_string()),
                    tool_calls: Vec::new(),
                    stop_reason: None,
                },
            ],
        );
        assert!(
            !state.config.tools.fs.enabled,
            "the shipped default is the case under test"
        );

        let ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
        state
            .tools
            .register_tool(Box::new(FakeFileRead::new(Arc::clone(&ran))))
            .await;

        let client: Arc<dyn crate::tools::acp_client::AcpClient> =
            Arc::new(crate::tools::acp_client::tests::FakeClient::default());
        let outcome = run_llm_turn(
            Arc::clone(&state),
            "s-acp-host-gate".to_string(),
            ChatMessage::user("read it"),
            Arc::new(AcpHostForGateTests {
                client: Some(client),
            }),
            None,
        )
        .await;

        assert_eq!(outcome.text.as_deref(), Some("done"));
        assert!(
            !ran.load(std::sync::atomic::Ordering::SeqCst),
            "group access requires the host switch even for an ACP turn"
        );
    }

    /// The other side of the same gate, with one variable changed — the
    /// client's presence. With no editor, a name the gate hides is not
    /// merely refused at execution: it is never offered, so the model
    /// cannot name its way past the switch. `/rpc`, voice, the heartbeat
    /// and the autonomous loops take this path.
    #[tokio::test]
    async fn a_non_acp_turn_never_offers_a_host_tool_to_begin_with() {
        let (state, log) = ServeState::for_test_scripted_with_log(
            true,
            vec![
                crate::provider::ChatResponse {
                    prompt_usage: None,
                    text: None,
                    tool_calls: vec![crate::provider::ToolCall {
                        id: "call-1".to_string(),
                        name: "file_read".to_string(),
                        input: json!({"path": "note.txt"}),
                    }],
                    stop_reason: None,
                },
                crate::provider::ChatResponse {
                    prompt_usage: None,
                    text: Some("done".to_string()),
                    tool_calls: Vec::new(),
                    stop_reason: None,
                },
            ],
        );

        let ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
        state
            .tools
            .register_tool(Box::new(FakeFileRead::new(Arc::clone(&ran))))
            .await;

        let outcome = run_llm_turn(
            Arc::clone(&state),
            "s-nonacp-host-gate".to_string(),
            ChatMessage::user("read it"),
            Arc::new(AcpHostForGateTests { client: None }),
            None,
        )
        .await;

        assert_eq!(outcome.text.as_deref(), Some("done"));
        assert!(
            !ran.load(std::sync::atomic::Ordering::SeqCst),
            "host access is off in this deployment, so a host-named call must \
             not reach execution on a turn with no client"
        );
        let offered = &log.calls()[0].1;
        assert!(
            !offered.contains(&"file_read".to_string()),
            "the name was never advertised to the model: {offered:?}"
        );
    }

    /// The bug this pins: `round` used to be counted over the whole
    /// history, which restoring a session now seeds with everything it
    /// did before this turn started. A session that arrives with more
    /// tool_use messages already in it than the budget allows — exactly
    /// what a restored, long-lived room looks like — tripped the budget
    /// check on the very first iteration, before the provider was ever
    /// called, and broke silently (`text: None`, nothing sent). It must
    /// still get an ordinary reply: the budget is rounds *this turn*.
    ///
    /// The cap is pinned here (three, via `for_test_scripted_with_rounds`)
    /// rather than inherited from `ToolRounds::default()`. A test that
    /// borrows the shipped default only discriminates for as long as that
    /// default happens to stay below the seeded history's length — it
    /// silently stops catching the regression the moment the default
    /// moves past it, which is exactly what happened when the unattended
    /// default became 25 (`for_test`'s cap) while this test still seeded
    /// only 11: the reintroduced bug would start `round` at 11, still
    /// under 25, and the turn would reply normally either way, so the
    /// test would pass with or without the bug. Seeding 11 pairs against
    /// an explicit cap of 3 keeps the history well past the budget no
    /// matter what the shipped default is: if `round` is ever seeded from
    /// history again, it starts at 11, the very first check trips
    /// (`11 >= 3`), and the turn comes back `BudgetExhausted` instead of
    /// `Replied` — this test would then fail, which is the signal it
    /// exists to give.
    #[tokio::test]
    async fn a_session_restored_with_more_than_the_round_budget_still_replies() {
        let state = ServeState::for_test_scripted_with_rounds(
            true,
            vec![crate::provider::ChatResponse {
                prompt_usage: None,
                text: Some("ok".to_string()),
                tool_calls: Vec::new(),
                stop_reason: None,
            }],
            crate::config::ToolRounds {
                interactive: 3,
                unattended: 3,
            },
        );

        // More than the pinned round budget's worth of assistant messages
        // carrying a ToolUse part, paired with their tool_results, as a
        // restored session's history would arrive already hydrated.
        let mut history = Vec::new();
        for i in 0..11 {
            let id = format!("old-{i}");
            history.push(ChatMessage::assistant_with_tools(
                None,
                vec![crate::provider::ToolCall {
                    id: id.clone(),
                    name: "file_read".to_string(),
                    input: json!({}),
                }],
            ));
            history.push(ChatMessage::tool_results_with_images(
                vec![(id, "contents".to_string())],
                Vec::new(),
            ));
        }
        state
            .sessions
            .lock()
            .await
            .insert("s-restored".to_string(), history);

        let outcome = run_llm_turn(
            Arc::clone(&state),
            "s-restored".to_string(),
            ChatMessage::user("still there?"),
            Arc::new(NullProgress),
            None,
        )
        .await;

        assert!(
            matches!(outcome.stop, TurnStop::Replied),
            "a fresh turn on a restored session must reach the provider \
             and reply normally, not exhaust its budget on history from \
             before this turn"
        );
        assert_eq!(outcome.text.as_deref(), Some("ok"));
    }

    /// `handle_get_session` must hand back the record exactly as written —
    /// not `load_session`'s model view, which trims everything a
    /// checkpoint covers and prefixes a synthetic summary stub the client
    /// never sent. This was already gotten wrong once during this
    /// branch's development (see 789c5f0) and nothing else pins it:
    /// swapping `load_session_full` for `load_session` here still
    /// compiles and still passes the rest of the suite.
    #[tokio::test]
    async fn get_session_returns_the_full_record_even_past_a_checkpoint() {
        let state = ServeState::for_test(true);
        let sid = "get-session-full".to_string();
        let key: ConversationKey = (sid.clone(), None);
        state
            .cross_device_session_store
            .ensure_session(&sid, &key, "rpc", None, "default")
            .unwrap();

        state
            .cross_device_session_store
            .append(&sid, &ChatMessage::user("first"))
            .unwrap();
        state
            .cross_device_session_store
            .append(&sid, &ChatMessage::assistant("second"))
            .unwrap();

        // A checkpoint with keep_recent = 0 covers everything appended so
        // far, the same shape a day-boundary compaction writes.
        state
            .cross_device_session_store
            .append_summary(&sid, "earlier stuff happened", 0)
            .unwrap();

        state
            .cross_device_session_store
            .append(&sid, &ChatMessage::user("third"))
            .unwrap();

        let response = handle_get_session(Arc::clone(&state), json!(1), Some(sid.clone())).await;
        let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .unwrap();
        let v: Value = serde_json::from_slice(&bytes).unwrap();
        let messages = v["result"]["messages"].as_array().expect("messages array");

        assert_eq!(
            messages.len(),
            3,
            "the endpoint must return every message as written, not the \
             model's post-checkpoint view: {v}"
        );
        let has_stub = messages.iter().any(|m| {
            m["parts"].as_array().is_some_and(|parts| {
                parts.iter().any(|p| {
                    p["type"] == "text"
                        && p["text"]
                            .as_str()
                            .is_some_and(|t| t.starts_with("[Context Summary"))
                })
            })
        });
        assert!(
            !has_stub,
            "the synthetic compaction stub must never appear in a \
             client-facing get_session response: {v}"
        );
    }

    /// `0` は無制限、それ以外はその数。二段階の写像を一箇所に留める。
    #[test]
    fn a_zero_budget_means_unbounded() {
        use crate::config::ToolRounds;
        let rounds = ToolRounds {
            interactive: 0,
            unattended: 25,
        };
        assert_eq!(rounds.limit(RoundBudget::Interactive), None);
        assert_eq!(rounds.limit(RoundBudget::Unattended), Some(25));
    }

    /// 中間テキストは溜められるのではなく、そのラウンドで渡される。ここが
    /// この変更の全部である。ツールを呼ばない最後の応答のテキストも同じ口を
    /// 通るので、ホストから見たテキストの並びは会話そのものになる。
    #[tokio::test]
    async fn text_reaches_the_host_round_by_round() {
        #[derive(Default)]
        struct ChunkRecorder {
            chunks: std::sync::Mutex<Vec<String>>,
        }
        #[async_trait::async_trait]
        impl TurnHost for ChunkRecorder {
            async fn tool_start(&self, _id: &str, _name: &str, _input: &Value) {}
            async fn tool_end(&self, _id: &str, _name: &str) {}
            async fn turn_error(&self, _message: &str) {}
            async fn message_chunk(&self, text: &str) {
                self.chunks.lock().unwrap().push(text.to_string());
            }
        }

        let state = ServeState::for_test_scripted(
            false,
            vec![
                crate::provider::ChatResponse {
                    prompt_usage: None,
                    text: Some("looking now".to_string()),
                    tool_calls: vec![crate::provider::ToolCall {
                        id: "call-1".to_string(),
                        name: "echo".to_string(),
                        input: json!({ "text": "ping" }),
                    }],
                    stop_reason: None,
                },
                crate::provider::ChatResponse {
                    prompt_usage: None,
                    text: Some("found it".to_string()),
                    tool_calls: Vec::new(),
                    stop_reason: None,
                },
            ],
        );
        let host = Arc::new(ChunkRecorder::default());
        let outcome = run_llm_turn(
            Arc::clone(&state),
            "s-chunks".to_string(),
            ChatMessage::user("go"),
            Arc::clone(&host) as Arc<dyn TurnHost>,
            None,
        )
        .await;

        assert_eq!(
            *host.chunks.lock().unwrap(),
            vec!["looking now".to_string(), "found it".to_string()]
        );
        // `outcome.text` は据え置き。これを読む `/rpc`・A2A・音声が壊れない
        // ことが、この変更が既定 no-op で足りる理由である。
        assert_eq!(outcome.text.as_deref(), Some("looking now\n\nfound it"));
    }

    /// 空のテキストは渡さない。ツールだけ呼ぶラウンドで空メッセージが
    /// 流れると、チャンネル経路では空の吹き出しになる。
    #[tokio::test]
    async fn an_empty_text_is_not_handed_to_the_host() {
        #[derive(Default)]
        struct ChunkRecorder {
            chunks: std::sync::Mutex<Vec<String>>,
        }
        #[async_trait::async_trait]
        impl TurnHost for ChunkRecorder {
            async fn tool_start(&self, _id: &str, _name: &str, _input: &Value) {}
            async fn tool_end(&self, _id: &str, _name: &str) {}
            async fn turn_error(&self, _message: &str) {}
            async fn message_chunk(&self, text: &str) {
                self.chunks.lock().unwrap().push(text.to_string());
            }
        }

        let state = ServeState::for_test_scripted(
            false,
            vec![
                crate::provider::ChatResponse {
                    prompt_usage: None,
                    text: None,
                    tool_calls: vec![crate::provider::ToolCall {
                        id: "call-1".to_string(),
                        name: "echo".to_string(),
                        input: json!({ "text": "ping" }),
                    }],
                    stop_reason: None,
                },
                crate::provider::ChatResponse {
                    prompt_usage: None,
                    text: Some("done".to_string()),
                    tool_calls: Vec::new(),
                    stop_reason: None,
                },
            ],
        );
        let host = Arc::new(ChunkRecorder::default());
        let _ = run_llm_turn(
            Arc::clone(&state),
            "s-empty".to_string(),
            ChatMessage::user("go"),
            Arc::clone(&host) as Arc<dyn TurnHost>,
            None,
        )
        .await;

        assert_eq!(*host.chunks.lock().unwrap(), vec!["done".to_string()]);
    }

    /// 既定 `Unattended` のホストは、設定した数で打ち切られる。上限が
    /// ハードコードではなく config から来ていることを、10 以外の数で示す。
    #[tokio::test]
    async fn an_unattended_host_stops_at_the_configured_budget() {
        use crate::config::ToolRounds;

        let script: Vec<crate::provider::ChatResponse> = (0..3)
            .map(|i| crate::provider::ChatResponse {
                prompt_usage: None,
                text: Some(format!("step {i}")),
                tool_calls: vec![crate::provider::ToolCall {
                    id: format!("call-{i}"),
                    name: "echo".to_string(),
                    input: json!({ "text": "ping" }),
                }],
                stop_reason: None,
            })
            .collect();
        let state = ServeState::for_test_scripted_with_rounds(
            false,
            script,
            ToolRounds {
                interactive: 0,
                unattended: 3,
            },
        );
        let outcome = run_llm_turn(
            Arc::clone(&state),
            "s-budget".to_string(),
            ChatMessage::user("go"),
            Arc::new(NullProgress) as Arc<dyn TurnHost>,
            None,
        )
        .await;

        assert!(
            matches!(outcome.stop, TurnStop::BudgetExhausted { .. }),
            "3 ラウンド使い切ったら打ち切られる"
        );
    }

    /// `interactive = 0` のホストは、既定の10ラウンドを超えても回り続ける。
    /// スクリプトは12本 — 11本目に到達する時点で、旧来の上限は破れている。
    #[tokio::test]
    async fn an_interactive_host_runs_past_the_old_hard_coded_ten() {
        use crate::config::ToolRounds;

        struct InteractiveHost;
        #[async_trait::async_trait]
        impl TurnHost for InteractiveHost {
            async fn tool_start(&self, _id: &str, _name: &str, _input: &Value) {}
            async fn tool_end(&self, _id: &str, _name: &str) {}
            async fn turn_error(&self, _message: &str) {}
            fn round_budget(&self) -> RoundBudget {
                RoundBudget::Interactive
            }
        }

        let mut script: Vec<crate::provider::ChatResponse> = (0..12)
            .map(|i| crate::provider::ChatResponse {
                prompt_usage: None,
                text: None,
                tool_calls: vec![crate::provider::ToolCall {
                    id: format!("call-{i}"),
                    name: "echo".to_string(),
                    input: json!({ "text": "ping" }),
                }],
                stop_reason: None,
            })
            .collect();
        script.push(crate::provider::ChatResponse {
            prompt_usage: None,
            text: Some("finished".to_string()),
            tool_calls: Vec::new(),
            stop_reason: None,
        });

        let state = ServeState::for_test_scripted_with_rounds(
            false,
            script,
            ToolRounds {
                interactive: 0,
                unattended: 25,
            },
        );
        let outcome = run_llm_turn(
            Arc::clone(&state),
            "s-unbounded".to_string(),
            ChatMessage::user("go"),
            Arc::new(InteractiveHost) as Arc<dyn TurnHost>,
            None,
        )
        .await;

        assert_eq!(outcome.text.as_deref(), Some("finished"));
    }

    /// The autonomous store owns its sessions, and `store_for_session`
    /// has to say so — otherwise every `append` in an autonomous turn
    /// lands in the cross-device tree and the session is never found
    /// again.
    #[tokio::test]
    async fn an_autonomous_session_resolves_to_the_autonomous_store() {
        let state = ServeState::for_test(false);
        let sid = state
            .autonomous_session_store
            .create_autonomous_session("refactor", "default")
            .unwrap();

        let store = state.store_for_session(&sid);
        assert!(Arc::ptr_eq(store, &state.autonomous_session_store));
        assert!(!Arc::ptr_eq(store, &state.cross_device_session_store));
    }

    /// The default host is `Trusted`, and `round_budget` is left at the
    /// `Unattended` default — nobody can cancel an autonomous turn, so
    /// its budget must stay finite.
    #[test]
    fn the_autonomous_host_is_trusted_and_unattended() {
        let host = AutonomousHost {
            origin: crate::tools::policy::Origin::Unattended {
                session_profile: "default".into(),
            },
            consult: None,
        };
        assert_eq!(
            host.origin(),
            crate::tools::policy::Origin::Unattended {
                session_profile: "default".into()
            }
        );
        assert_eq!(host.round_budget(), RoundBudget::Unattended);

        let host = AutonomousHost {
            origin: crate::tools::policy::Origin::Channel {
                session_profile: "default".into(),
            },
            consult: None,
        };
        assert_eq!(
            host.origin(),
            crate::tools::policy::Origin::Channel {
                session_profile: "default".into()
            }
        );
    }
}
