use crate::config_layer::{self, Layer};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Config {
    /// Matrix channel configuration. Any of `matrix`, `discord` and
    /// `telegram` may be configured at once — when set, all run concurrently
    /// in the same `serve` process. All may also be omitted, in which case
    /// the agent serves only the HTTP API.
    #[serde(default)]
    pub matrix: Option<MatrixConfig>,
    /// Discord channel configuration. May coexist with `matrix` and `telegram`.
    #[serde(default)]
    pub discord: Option<DiscordConfig>,
    /// Telegram channel configuration. May coexist with `matrix` and `discord`.
    #[serde(default)]
    pub telegram: Option<TelegramConfig>,
    /// The built-in Anthropic provider. Optional: it is registered only
    /// when an API key resolves (here or in `ANTHROPIC_API_KEY`), and a
    /// deployment that runs entirely on `[providers.<n>]` can leave the
    /// table out. See `ProviderRegistry::from_config`.
    #[serde(default)]
    pub anthropic: AnthropicConfig,
    /// Context compression configuration.
    #[serde(default)]
    pub compression: CompressionConfig,
    /// Tool configuration (search APIs, etc.).
    #[serde(default)]
    pub tools: ToolsConfig,
    /// HTTP API server configuration.
    #[serde(default)]
    pub serve: Option<ServeConfig>,
    /// A2A (Agent2Agent Protocol) server configuration. Mounted on the
    /// same axum app as `serve`; `enabled = false` (or absent) leaves
    /// the `/a2a` and `/.well-known/agent-card.json` routes off.
    #[serde(default)]
    pub a2a: Option<A2aConfig>,
    /// ACP (Agent Client Protocol) endpoint configuration. Mounted on the
    /// same axum app as `serve`; `enabled = false` (or absent) leaves the
    /// `GET /acp` route off. Host-local — see [`AcpConfig`].
    #[serde(default)]
    pub acp: Option<AcpConfig>,
    /// `[cli]` — the local chat clients (`sapphire-agent chat`, the desktop)
    /// that reach the running agent over its IPC endpoint. Host-local — see
    /// [`CliConfig`].
    #[serde(default)]
    pub cli: Option<CliConfig>,
    /// Workspace-external image cache. Holds raw bytes for vision
    /// inputs by SHA-256 so in-memory `ChatMessage` history and JSONL
    /// session files only carry compact references. When unset, the
    /// cache uses `dirs::cache_dir() / "sapphire-agent" / "images"`.
    /// Set `enabled = false` to fall back to the PR1 text-marker shape
    /// (no re-display of past images, but no cache directory either).
    #[serde(default)]
    pub image_cache: ImageCacheConfig,
    /// Directory containing AGENT.md and MEMORY.md.
    /// Defaults to the config file's parent directory.
    pub workspace_dir: Option<String>,
    /// Directory for persisted JSONL sessions.
    /// Defaults to `<workspace_dir>/sessions`.
    pub sessions_dir: Option<String>,
    /// Hour (0–23, local time) at which a new "day" begins.
    /// Used for session resets and daily log generation. Default: 0 (midnight).
    #[serde(default)]
    pub day_boundary_hour: u8,
    /// Default session policy applied at the day boundary when no room
    /// profile sets its own policy. Default: `reset` (back-compat).
    #[serde(default)]
    pub session_policy: SessionPolicy,
    /// Additional LLM providers beyond the built-in `anthropic` one.
    /// Keyed by user-chosen name (e.g. `"local"`, `"openai"`).
    #[serde(default)]
    pub providers: HashMap<String, ProviderConfig>,
    /// Named profiles that bind a use-case (e.g. `"casual"`, `"opus"`,
    /// `"local"`) to a provider name and optional refusal-fallback
    /// provider. A profile is a *pure* LLM preset — it does **not**
    /// know about memory namespaces or rooms; pairing happens via
    /// `[session_profile.<n>]`.
    #[serde(default)]
    pub profiles: HashMap<String, ProfileConfig>,
    /// Session profiles: bundle a chat profile + memory namespace +
    /// session policy + the permission profile that governs the session's
    /// turns. Each room_id still appears in at most one session profile (the
    /// `rooms` lists move to the declaration side in Task 2).
    #[serde(default, rename = "session_profile")]
    pub session_profiles: HashMap<String, SessionProfileConfig>,
    /// `[remote_agent.<n>]`: other agents reachable over A2A. A session
    /// profile lists the ones it may talk to in `remote_agents`. Host-only.
    #[serde(default, rename = "remote_agent")]
    pub remote_agents: HashMap<String, RemoteAgentConfig>,
    /// Retired room profiles, retained to report migration errors.
    #[serde(default, rename = "room_profile")]
    pub legacy_room_profiles: HashMap<String, LegacyRoomProfile>,
    /// Permission profiles: which tool groups a session may use. Named by a
    /// session profile's `permission`; an operator section of the same name wins
    /// over the built-in preset (see [`BUILT_IN_PERMISSION_PROFILES`]).
    #[serde(default, rename = "permission_profile")]
    pub permission_profiles: HashMap<String, PermissionProfileConfig>,
    /// Memory namespaces. Each namespace owns its own subtree under
    /// `memory/<namespace>/` (daily/weekly/monthly/yearly logs and
    /// MEMORY.md). Profiles pin their writes to one namespace, and
    /// rooms reading the system prompt also pull in the parent
    /// namespaces declared via `include`.
    ///
    /// The `"default"` namespace is implicitly present (with `include = []`)
    /// even when no `[memory_namespace.*]` block is configured, so that
    /// every config has a valid root.
    #[serde(default, rename = "memory_namespace")]
    pub memory_namespaces: HashMap<String, MemoryNamespaceConfig>,
    /// Whether to generate a daily log at the day boundary. Default: true.
    #[serde(default = "default_true")]
    pub daily_log_enabled: bool,
    /// Whether to compact MEMORY.md at the day boundary. Default: true.
    #[serde(default = "default_true")]
    pub memory_compaction_enabled: bool,
    /// Whether to enable heartbeat (day-boundary + cron) tasks. Default: true.
    /// Set to false in test environments to avoid duplicate heartbeat tasks
    /// when both test and production instances share the same config.
    #[serde(default = "default_true")]
    pub heartbeat_enabled: bool,
    /// How often the agent re-indexes the workspace, in minutes. Unset or
    /// `0` disables the periodic re-index entirely. Each tick runs
    /// `WorkspaceState::sync`, an mtime-based refresh of the retrieve
    /// cache — this is what picks up files edited outside the agent.
    ///
    /// There is no git leg any more: the framework removed local-workspace
    /// auto-sync, so nothing is committed or pushed on this cadence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sync_interval_minutes: Option<u32>,
    /// Removed in the sapphire-framework `main` migration. Retained only so an
    /// existing config that still sets it fails loudly instead of silently
    /// coming up as a second active agent: cold standby was the primary's
    /// config with this flag flipped, so ignoring it would start duplicate
    /// channel listeners and race on MEMORY.md in a shared workspace.
    #[serde(default)]
    pub standby_mode: Option<bool>,
    /// Periodic log digest configuration (weekly / monthly / yearly).
    #[serde(default)]
    pub digest: DigestConfig,
    /// Workspace-external cache of resumable subagent child
    /// conversations. See `subagent_cache::SubagentCache`'s module doc
    /// for why this lives outside the workspace rather than in the
    /// session store.
    #[serde(default)]
    pub subagent_cache: SubagentCacheConfig,
    /// Autonomous sessions: work the agent does on its own when no other
    /// session is active. Off unless an operator turns it on — it is the
    /// one feature here that spends compute with nobody waiting.
    #[serde(default)]
    pub autonomous: AutonomousConfig,
    /// `[placement]`: which device runs the background work of a synced
    /// workspace. Workspace config only — see [`PlacementConfig`].
    #[serde(default)]
    pub placement: PlacementConfig,
    /// Voice pipeline presets, referenced by `[session_profile.<n>].voice_pipeline`.
    #[serde(default, rename = "voice_pipeline")]
    pub voice_pipelines: HashMap<String, VoicePipelineConfig>,
    /// Named STT providers, referenced by `[voice_pipeline.<n>].stt_provider`.
    #[serde(default, rename = "stt_provider")]
    pub stt_providers: HashMap<String, SttProviderConfig>,
    /// Named TTS providers, referenced by `[voice_pipeline.<n>].tts_provider`.
    #[serde(default, rename = "tts_provider")]
    pub tts_providers: HashMap<String, TtsProviderConfig>,
    /// Global voice settings — `wake_word_model` etc. Same for every
    /// satellite regardless of which session profile they connect to.
    #[serde(default)]
    pub voice: VoiceConfig,
    /// Retired: accepted so an old config loads (see [`TimerConfig`]).
    #[serde(default)]
    pub timer: TimerConfig,
    /// Ambient (always-on) audio capture ingest configuration.
    #[serde(default)]
    pub ambient: AmbientConfig,
    /// Drawing the avatar for the desktop app and other displays.
    #[serde(default)]
    pub avatar_render: AvatarRenderConfig,
    /// Removed when tokens moved to the workgroup's external devices; kept
    /// only so a leftover `[keys]` block reaches `Config::migration_errors`
    /// and fails loudly with instructions. Never read otherwise.
    #[serde(default)]
    pub keys: KeysConfig,
    /// Removed in the device-registry migration; kept only so a config that
    /// still has `[device.*]` blocks parses far enough for
    /// `Config::migration_errors` to name each leftover block by its key and
    /// fail loudly, rather than the loader rejecting the whole file with a
    /// generic parse error. Never populated by anything else.
    #[serde(default, rename = "device")]
    pub devices: HashMap<String, DeviceConfig>,
}

fn default_true() -> bool {
    true
}

/// Action taken at the day boundary for a given conversation.
///
/// - `Reset`: close the session and clear in-memory caches (legacy behavior).
///   The next message starts a fresh session.
/// - `Compact`: keep the same session alive, but force-summarize the current
///   in-memory history and replace it with a summary stub. The SummaryLine is
///   appended to the session JSONL. Session continuity is preserved.
/// - `None`: no day-boundary action.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum SessionPolicy {
    #[default]
    Reset,
    Compact,
    None,
}

/// One of the four tool groups (decision 4). The names are literally the
/// config section names, so an operator writing `[permission_profile.<n>]`
/// is naming the same unit every `[tools.<group>]` speaks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ToolGroup {
    Fs,
    Shell,
    Mcp,
    Admin,
    /// The skill tools. Its `[tools.skills]` host switch is on by default.
    Skills,
}

impl ToolGroup {
    /// The name of this group's `[tools.<group>]` configuration section.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Fs => "fs",
            Self::Shell => "shell",
            Self::Mcp => "mcp",
            Self::Admin => "admin",
            Self::Skills => "skills",
        }
    }
}

/// `[permission_profile.<n>]` — which groups a session may use (decision 3).
#[derive(Debug, Clone, Deserialize, Serialize, Default)]
pub struct PermissionProfileConfig {
    /// Tool groups this permission profile allows.
    #[serde(default)]
    pub tools: Vec<ToolGroup>,
}

impl PermissionProfileConfig {
    /// Whether this profile's `tools` list `group`.
    #[allow(dead_code)] // Consumed by the upcoming permission gate.
    pub fn lists(&self, group: ToolGroup) -> bool {
        self.tools.contains(&group)
    }
}

/// The built-in permission profiles: the fallback under an operator section
/// of the same name. The `default` preset is what a session profile names when
/// it writes no `permission`, and it lists `fs` and `mcp` — never `shell`,
/// never `admin` (decision 3), and never `skills`: `using-superpowers` asks
/// the model to check for a skill before answering at all, which is right
/// for development and wrong for an ordinary conversation.
const BUILT_IN_PERMISSION_PROFILES: &[(&str, &[ToolGroup])] = &[
    (
        "admin",
        &[
            ToolGroup::Fs,
            ToolGroup::Shell,
            ToolGroup::Mcp,
            ToolGroup::Admin,
            ToolGroup::Skills,
        ],
    ),
    ("default", &[ToolGroup::Fs, ToolGroup::Mcp]),
    ("chat", &[]),
];

/// `[remote_agent.<n>]`: one remote agent reachable over A2A.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct RemoteAgentConfig {
    /// Base URL of the remote agent's A2A endpoint.
    pub endpoint: String,
    /// Name of the environment variable holding the bearer token. The token
    /// itself never appears in a config file.
    pub token_env: String,
    /// What the remote agent is for, shown to the model.
    #[serde(default)]
    pub description: Option<String>,
}

/// A session's LLM profile, memory namespace, permission and session policy.
/// Rooms and client pins declare the name of the session profile they use.
#[derive(Debug, Clone, Deserialize, Serialize, Default)]
pub struct SessionProfileConfig {
    /// Name of the LLM profile (in `[profiles.<n>]`) that drives chat
    /// turns for rooms in this room profile. Required.
    pub profile: String,
    /// Memory namespace these rooms read and write under. Defaults to
    /// the implicit `"default"` namespace.
    #[serde(default)]
    pub memory_namespace: Option<String>,
    /// Override the day-boundary session policy for these rooms.
    /// Falls through to `Config.session_policy` when absent.
    #[serde(default)]
    pub session_policy: Option<SessionPolicy>,
    /// Permission profile name. Absent means `"default"`.
    #[serde(default)]
    pub permission: Option<String>,
    /// Capture-only legacy rooms; the sole reader is `Config::migration_errors`.
    #[serde(default)]
    pub rooms: Vec<String>,
    /// Voice pipeline preset (in `[voice_pipeline.<n>]`) used when the
    /// MCP `voice/pipeline_run` method targets this room profile.
    /// Absent means voice is disabled for this room profile.
    #[serde(default)]
    pub voice_pipeline: Option<String>,
    /// Capture-only legacy API keys; the sole reader is `Config::migration_errors`.
    #[serde(default)]
    pub api_keys: Vec<String>,
    /// API keys from before key profiles (by name or id) that run under this
    /// room profile. A key made with `api-key add --profile <room profile>`
    /// needs no entry: its profile is its room profile. Only keys with the
    /// framework's migrated `read-only` profile — the workgroup's former
    /// external devices — are routed by this list, so they keep working
    /// until re-issued. A key appears in exactly one room profile; the
    /// binding is what gives it its LLM profile and memory namespace.
    /// Replaced `api_keys`, which held raw tokens in this file.
    #[serde(default)]
    pub devices: Vec<String>,
    /// Workspace-relative path of this profile's `AGENTS.md` layer.
    /// Absent means the `AGENTS.<profile>.md` convention.
    #[serde(default)]
    pub agents_file: Option<String>,
    /// Like `agents_file`, for `SOUL.md`.
    #[serde(default)]
    pub soul_file: Option<String>,
    /// Like `agents_file`, for `IDENTITY.md`.
    #[serde(default)]
    pub identity_file: Option<String>,
    /// Like `agents_file`, for `USER.md`.
    #[serde(default)]
    pub user_file: Option<String>,
    /// Like `agents_file`, for `TOOLS.md`.
    #[serde(default)]
    pub tools_file: Option<String>,
    /// Like `agents_file`, for `BOOTSTRAP.md`.
    #[serde(default)]
    pub bootstrap_file: Option<String>,
    /// Names of the `[remote_agent.<n>]` entries this profile may talk to
    /// (the `a2a_send` tool). Empty means none.
    #[serde(default)]
    pub remote_agents: Vec<String>,
    /// `false` withholds the outbound tools (`web_search`, `weather`,
    /// `skill_install`, `skill_update`) from this profile. Absent or `true`
    /// offers them.
    #[serde(default)]
    pub outbound_tools: Option<bool>,
}

/// The workspace prompt files a session profile can layer over the root
/// ones (`AGENTS.md`, `SOUL.md`, …).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptFileKind {
    Agents,
    Soul,
    Identity,
    User,
    Tools,
    Bootstrap,
}

impl PromptFileKind {
    pub const ALL: [PromptFileKind; 6] = [
        PromptFileKind::Agents,
        PromptFileKind::Soul,
        PromptFileKind::Identity,
        PromptFileKind::User,
        PromptFileKind::Tools,
        PromptFileKind::Bootstrap,
    ];

    /// The `[session_profile.<p>]` key that overrides this file's path.
    pub fn config_key(self) -> &'static str {
        match self {
            PromptFileKind::Agents => "agents_file",
            PromptFileKind::Soul => "soul_file",
            PromptFileKind::Identity => "identity_file",
            PromptFileKind::User => "user_file",
            PromptFileKind::Tools => "tools_file",
            PromptFileKind::Bootstrap => "bootstrap_file",
        }
    }
}

impl SessionProfileConfig {
    /// The explicitly configured path of this profile's layer of `kind`.
    pub fn prompt_file(&self, kind: PromptFileKind) -> Option<&str> {
        match kind {
            PromptFileKind::Agents => self.agents_file.as_deref(),
            PromptFileKind::Soul => self.soul_file.as_deref(),
            PromptFileKind::Identity => self.identity_file.as_deref(),
            PromptFileKind::User => self.user_file.as_deref(),
            PromptFileKind::Tools => self.tools_file.as_deref(),
            PromptFileKind::Bootstrap => self.bootstrap_file.as_deref(),
        }
    }
}

/// Retired section, retained only to name migration errors.
#[derive(Debug, Clone, Deserialize, Serialize, Default)]
pub struct LegacyRoomProfile {
    #[serde(default)]
    pub profile: String,
    #[serde(default)]
    pub rooms: Vec<String>,
    #[serde(default)]
    pub api_keys: Vec<String>,
}

/// A2A (Agent2Agent Protocol) server settings.
///
/// The A2A endpoints (`/a2a` JSON-RPC and `/.well-known/agent-card.json`)
/// are mounted on the same axum app as the legacy `/rpc` API server
/// (driven by `[serve]`). Disabled by default — set `enabled = true` to
/// turn the routes on. `Authorization: Bearer <token>` is resolved through
/// `DeviceAuth` — token -> device -> room profile — to determine which
/// profile (and therefore which provider/memory_namespace) the request
/// runs under.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct A2aConfig {
    /// Whether to mount the A2A routes on the axum app. Default: false.
    #[serde(default)]
    pub enabled: bool,
    /// Public URL of this agent's A2A endpoint, published in the Agent
    /// Card under `supportedInterfaces[].url`. When absent, the card
    /// emits an empty URL and clients have to know the endpoint out of
    /// band. Set this to e.g. `"https://agent.example/a2a"` once you
    /// know the externally-visible address.
    #[serde(default)]
    pub public_url: Option<String>,
    /// Human-readable name of this agent in the Agent Card. Default:
    /// `"sapphire-agent"`.
    #[serde(default)]
    pub agent_name: Option<String>,
    /// One-line description of this agent in the Agent Card. Default:
    /// a generic personal-assistant description.
    #[serde(default)]
    pub agent_description: Option<String>,
}

/// `[acp]` — the Agent Client Protocol endpoint at `GET /acp`.
///
/// Host-local by construction: `src/config_layer.rs` is default-deny, so the
/// workspace layer cannot turn an endpoint on for every host that syncs it.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct AcpConfig {
    /// Serve `/acp`. Off by default; the endpoint 404s while disabled.
    #[serde(default)]
    pub enabled: bool,
    /// Seconds between server-initiated WebSocket pings on an idle `/acp`
    /// connection. `0` sends none.
    ///
    /// A reverse proxy in front of the endpoint closes a WebSocket that
    /// carries no traffic, and the interval has to stay under whatever it
    /// allows: HAProxy's `timeout tunnel` and nginx's `proxy_read_timeout`
    /// are the usual ones, the latter defaulting to 60s. Hence 30s — half
    /// the tightest common default.
    ///
    /// The ping is the *agent's* job rather than the bridge's because it
    /// then covers every client without any of them being configured for
    /// it, and because a ping draws an automatic pong back: the tunnel
    /// sees traffic in both directions, so it stays warm whichever
    /// direction the proxy actually watches.
    #[serde(default = "default_acp_keepalive_secs")]
    pub keepalive_secs: u64,
    /// The room profile `sapphire-agent acp` (ACP on stdio, tunnelled to
    /// the running agent over IPC) runs under. Unset, stdio ACP refuses to
    /// start and says so.
    ///
    /// A token picks the room profile on `/acp`; the stdio path has none —
    /// the IPC endpoint only lets this OS user in — so the profile is named
    /// here instead. Independent of `enabled`, which gates `/acp` alone.
    #[serde(default)]
    pub stdio_session_profile: Option<String>,
}

impl Default for AcpConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            keepalive_secs: default_acp_keepalive_secs(),
            stdio_session_profile: None,
        }
    }
}

fn default_acp_keepalive_secs() -> u64 {
    30
}

/// `[cli]` — the local chat clients, `sapphire-agent chat` and
/// `sapphire-agent-desktop`, carried to the running agent over the app
/// server's IPC endpoint.
///
/// Host-local by construction, like [`AcpConfig`]: `src/config_layer.rs` is
/// default-deny.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct CliConfig {
    /// The room profile the local chat clients run under. Unset, they
    /// cannot open a session, and are told so.
    ///
    /// A bearer token picks the room profile on `/rpc`; the IPC endpoint has
    /// none — it only lets this OS user in — so the profile is named here,
    /// the way `[acp].stdio_session_profile` names stdio ACP's.
    #[serde(default)]
    pub profile: Option<String>,
}

/// `[avatar_render]` — the process that draws the avatar. It starts when
/// something shows the avatar, never with the server.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct AvatarRenderConfig {
    /// `false`: never draw.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Draw on the CPU when the host has no GPU. Slow, and busy all the time.
    #[serde(default)]
    pub allow_software: bool,
}

impl Default for AvatarRenderConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            allow_software: false,
        }
    }
}

/// Image cache settings. See [`Config::image_cache`] for an overview
/// of how this interacts with persistence and provider calls.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ImageCacheConfig {
    /// When false, no cache directory is opened and the image scrubbing
    /// path becomes a no-op. JSONL still gets the SHA-256 text marker
    /// from `SessionStore::append`; in-memory history keeps full base64
    /// (same shape as before PR2).
    #[serde(default = "default_image_cache_enabled")]
    pub enabled: bool,
    /// Override the default cache directory. `None` resolves to
    /// `dirs::cache_dir() / "sapphire-agent" / "images"` at startup.
    /// Path may be relative; resolved against the process cwd at open
    /// time (typical configs use absolute paths).
    #[serde(default)]
    pub dir: Option<PathBuf>,
}

impl Default for ImageCacheConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            dir: None,
        }
    }
}

fn default_image_cache_enabled() -> bool {
    true
}

/// Ambient (always-on) audio capture ingest. Opt-in: with `enabled =
/// false`, `ambient::startup::build` returns `None` and `/audio/ingest` is
/// never mounted, so it 404s like any other unmatched path rather than
/// answering 401 and telling a probing device its key is wrong. The
/// handler's own `enabled` check survives as defence in depth for a caller
/// that mounts the routes anyway.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AmbientConfig {
    #[serde(default)]
    pub enabled: bool,
    /// Override the cache root. `None` resolves to
    /// `dirs::cache_dir() / "sapphire-agent" / "ambient"` at startup.
    #[serde(default)]
    pub cache_dir: Option<PathBuf>,
    /// Days of raw audio to keep. Transcripts are never swept.
    #[serde(default = "default_audio_retention_days")]
    pub audio_retention_days: u32,
    /// Name of the `[stt_provider.*]` block used for ambient transcription.
    #[serde(default)]
    pub stt_provider: String,
    /// Segments with less gated speech than this get no speaker attribution.
    /// Embeddings from very short utterances are unreliable and are the main
    /// driver of speaker-id inflation.
    #[serde(default = "default_min_embed_ms")]
    pub min_embed_ms: u32,
    /// `SpeakerEmbeddingManager::search` threshold.
    #[serde(default = "default_match_threshold")]
    pub match_threshold: f32,
    #[serde(default = "default_promote_after_seconds")]
    pub promote_after_seconds: u32,
    #[serde(default = "default_promote_after_days")]
    pub promote_after_days: u32,
    /// Admission queue depth. A full queue answers 429, which a device
    /// handles exactly like being offline.
    #[serde(default = "default_max_queue")]
    pub max_queue: usize,
    /// Directory holding the Silero VAD model. sherpa-onnx publishes it only
    /// as a bare `.onnx` file (e.g. `silero_vad.onnx`), not a downloadable
    /// bundle — get it from the sherpa-onnx GitHub releases page
    /// (`asr-models` tag) and point this at the directory you saved it in.
    #[serde(default)]
    pub vad_model_dir: Option<String>,
    /// Directory holding the speaker embedding model. Like the VAD model,
    /// sherpa-onnx publishes these only as bare `.onnx` files — get one from
    /// the sherpa-onnx GitHub releases page (`speaker-recongition-models`
    /// tag, upstream's own spelling) and point this at the directory you
    /// saved it in.
    #[serde(default)]
    pub embedding_model_dir: Option<String>,
    /// VAD speech probability threshold.
    #[serde(default = "default_vad_threshold")]
    pub vad_threshold: f32,
    /// Inference threads for the embedding model.
    #[serde(default = "default_embedding_num_threads")]
    pub embedding_num_threads: i32,
    /// Server-side wake word and live conversation (`[ambient.converse]`).
    #[serde(default)]
    pub converse: ConverseConfig,
}

/// `[ambient.converse]`: wake names and conversation limits for devices
/// that hold `voice/subscribe` with `converse: true`. With `wake_names`
/// empty every device stays idle.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ConverseConfig {
    /// Names that wake a device (any script; matching is the tracker's job).
    #[serde(default)]
    pub wake_names: Vec<String>,
    /// Phrases that end a conversation.
    #[serde(default = "default_end_phrases")]
    pub end_phrases: Vec<String>,
    /// Seconds of silence after which a conversation ends. Must be > 0.
    #[serde(default = "default_converse_idle_timeout_secs")]
    pub idle_timeout_secs: u64,
}

fn default_end_phrases() -> Vec<String> {
    vec!["おしまい".to_string()]
}
fn default_converse_idle_timeout_secs() -> u64 {
    20
}

impl Default for ConverseConfig {
    fn default() -> Self {
        Self {
            wake_names: Vec::new(),
            end_phrases: default_end_phrases(),
            idle_timeout_secs: default_converse_idle_timeout_secs(),
        }
    }
}

impl ConverseConfig {
    /// Conversation is on only when at least one wake name is configured.
    pub fn enabled(&self) -> bool {
        !self.wake_names.is_empty()
    }
}

impl AmbientConfig {
    /// Conversation is live: `[ambient]` is on (so live transcripts flow
    /// and the conversation hub ticks) and a wake name is set. The one
    /// condition the hub, `voice/converse|interrupt` and the startup
    /// wiring all go by.
    pub fn conversation_enabled(&self) -> bool {
        self.enabled && self.converse.enabled()
    }

    /// The conversation config in force: `[ambient.converse]` when
    /// [`conversation_enabled`](Self::conversation_enabled), otherwise
    /// the default, which is off.
    pub fn live_converse(&self) -> ConverseConfig {
        if self.conversation_enabled() {
            self.converse.clone()
        } else {
            ConverseConfig::default()
        }
    }
}

fn default_audio_retention_days() -> u32 {
    7
}
fn default_min_embed_ms() -> u32 {
    1500
}
fn default_match_threshold() -> f32 {
    0.55
}
fn default_promote_after_seconds() -> u32 {
    60
}
fn default_promote_after_days() -> u32 {
    2
}
fn default_max_queue() -> usize {
    1000
}
fn default_vad_threshold() -> f32 {
    0.5
}
fn default_embedding_num_threads() -> i32 {
    2
}

impl Default for AmbientConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            cache_dir: None,
            audio_retention_days: default_audio_retention_days(),
            stt_provider: String::new(),
            min_embed_ms: default_min_embed_ms(),
            match_threshold: default_match_threshold(),
            promote_after_seconds: default_promote_after_seconds(),
            promote_after_days: default_promote_after_days(),
            max_queue: default_max_queue(),
            vad_model_dir: None,
            embedding_model_dir: None,
            vad_threshold: default_vad_threshold(),
            embedding_num_threads: default_embedding_num_threads(),
            converse: ConverseConfig::default(),
        }
    }
}

/// The removed `[keys]` block. See `Config::keys`.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct KeysConfig {
    #[serde(default)]
    pub file: Option<PathBuf>,
}

/// Removed in the device-registry migration. Retained only so an existing
/// config that still has `[device.*]` blocks fails loudly with instructions
/// instead of silently coming up with ambient ingest rejecting every segment.
/// Every field is optional on purpose: this type only has to parse, never to
/// carry a value. See `Config::migration_errors`.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct DeviceConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_id: Option<uuid::Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub room_profile: Option<String>,
}

/// Voice-mode global settings — everything that's the same for every
/// satellite regardless of which session profile they connect to.
/// Currently just the wake-word ONNX path; future global voice
/// knobs (default language, sample rate overrides, etc.) land here.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct VoiceConfig {
    /// Path to an openWakeWord-trained `.onnx` classifier. Loaded
    /// once at startup, distributed to satellites inline in the
    /// `voice/config` response. AI-name wake words can't realistically
    /// be served by pre-trained KWS bundles (their vocabulary is
    /// finite), so custom openWakeWord ONNXes are the only path.
    #[serde(default)]
    pub wake_word_model: Option<String>,
}

/// Definition of an additional LLM provider.
///
/// Tagged by `type` to allow future provider kinds. Currently only
/// `openai_compatible` is supported.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(tag = "type")]
pub enum ProviderConfig {
    /// llama.cpp `llama-server`, OpenAI proper, Ollama, vLLM, etc.
    #[serde(rename = "openai_compatible")]
    OpenAiCompatible(crate::provider::openai_compatible::OpenAICompatibleConfig),
}

/// Pure LLM preset — provider plus optional refusal-fallback provider.
///
/// Profiles intentionally know **nothing** about memory namespaces or
/// rooms. They are referenced by:
///   - `[session_profile.<n>].profile` for chat turns
///   - `[memory_namespace.<n>].background_profile` for daily-log /
///     digest / compaction work
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ProfileConfig {
    /// Name of the provider to use. Either `"anthropic"` (built-in) or a
    /// key from the top-level `[providers]` table.
    pub provider: String,
    /// Optional fallback provider used when the primary refuses a request
    /// (e.g. NSFW content). Wired up by the routing layer.
    #[serde(default)]
    pub fallback_provider: Option<String>,
}

/// Definition of a memory namespace — a subtree under `memory/<name>/`
/// that owns its own MEMORY.md and periodic logs. The `include` list
/// names parent namespaces whose memory should also be visible to
/// rooms using this namespace; reads chain through the include DAG.
/// Background writers (logs, digests, compaction) write only to the leaf;
/// the memory tools may write to any namespace of the chain.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct MemoryNamespaceConfig {
    /// Names of parent namespaces whose memory should be merged in
    /// when assembling the system prompt for this namespace. Forms a
    /// DAG; cycles are rejected at startup.
    #[serde(default)]
    pub include: Vec<String>,
    /// Names of namespaces readable from this one but never writable
    /// through it: everything reachable only via an `import` edge is
    /// read-only. Shares the DAG with `include`; cycles and unknown names
    /// are rejected at startup.
    #[serde(default)]
    pub import: Vec<String>,
    /// Profile used by background tasks (daily-log generation, periodic
    /// digests, MEMORY.md compaction) when working under this
    /// namespace. Lets a per-namespace policy pick a permissive local
    /// model up front instead of relying on a refusal-fallback hop —
    /// e.g. an NSFW namespace can route directly to its local provider
    /// while the default namespace stays on Anthropic.
    ///
    /// Resolution order for a given namespace:
    ///   1. `memory_namespace.<n>.background_profile` (this field)
    ///   2. global `[profiles.background]` (back-compat with PR #68)
    ///   3. plain Anthropic
    #[serde(default)]
    pub background_profile: Option<String>,
    /// The old skills switch, now `skills` in a permission profile's
    /// `tools`. Capture-only: the sole reader is `Config::migration_errors`.
    #[serde(default)]
    pub skills: Option<bool>,
    /// What this namespace holds, in the operator's words. Shown to the
    /// model next to the namespace's name in the `# Memory` block so it can
    /// choose where a fact belongs.
    #[serde(default)]
    pub description: Option<String>,
}

/// A namespace of a session's include chain as the system prompt names it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NamespaceInfo {
    pub name: String,
    pub description: Option<String>,
    /// Reachable only through an `import`: the memory tools refuse writes.
    pub read_only: bool,
}

/// One namespace of a session's chain and whether the memory tools may
/// write to it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NamespaceAccess {
    pub name: String,
    pub writable: bool,
}

#[cfg(test)]
impl NamespaceInfo {
    /// A namespace with no description.
    pub fn new(name: &str) -> Self {
        Self {
            name: name.to_string(),
            description: None,
            read_only: false,
        }
    }
}

/// Voice pipeline preset — references a named STT provider and TTS provider
/// plus per-pipeline defaults (language, capture limits). Bound to a
/// `[session_profile.<n>]` via that profile's `voice_pipeline` field.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct VoicePipelineConfig {
    /// Name of the entry in `[stt_provider.<n>]`.
    pub stt_provider: String,
    /// Name of the entry in `[tts_provider.<n>]`.
    pub tts_provider: String,
    /// BCP-47 language hint passed to STT when the caller omits one.
    /// `None` lets the provider auto-detect (whisper) or use its own default.
    #[serde(default)]
    pub language: Option<String>,
    /// Hard cap on a single utterance, in milliseconds. Helps reject
    /// runaway clients that forget to stop. Default: 30 seconds.
    #[serde(default = "default_capture_max_ms")]
    pub capture_max_ms: u32,
}

fn default_capture_max_ms() -> u32 {
    30_000
}

/// STT provider definition. Tagged by `type` so future providers (e.g.
/// Deepgram, AssemblyAI) can be added without breaking config.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(tag = "type")]
pub enum SttProviderConfig {
    /// Local STT via the official sherpa-onnx Rust crate.
    ///
    /// Requires building with `--features voice-sherpa`. Model family
    /// (SenseVoice, Whisper, Paraformer, …) is determined by `kind`;
    /// the bundle is auto-downloaded from sherpa-onnx GitHub releases
    /// when `model` is a known bundle name and `model_dir` is absent.
    #[serde(rename = "sherpa_onnx")]
    SherpaOnnx(SherpaSttConfig),
    /// OpenAI Whisper API (audio/transcriptions).
    #[serde(rename = "openai_whisper_api")]
    OpenAiWhisperApi {
        /// Environment variable holding the API key.
        api_key_env: String,
        /// Optional base URL override (for OpenAI-compatible endpoints
        /// like Groq, OpenRouter). Defaults to OpenAI's public endpoint.
        #[serde(default)]
        base_url: Option<String>,
        /// Model name. Defaults to `whisper-1` when omitted.
        #[serde(default)]
        model: Option<String>,
    },
    /// Deterministic mock — always returns the same configured text.
    /// Useful for testing the pipeline plumbing without any model setup.
    #[serde(rename = "mock")]
    Mock {
        /// Text to return for every transcription. Default: `"test transcript"`.
        #[serde(default = "default_mock_transcript")]
        transcript: String,
    },
}

fn default_mock_transcript() -> String {
    "test transcript".to_string()
}

/// Configuration for the sherpa-onnx STT provider.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct SherpaSttConfig {
    /// Model family. Each family has a different on-disk layout that
    /// sherpa-onnx expects; this tells the wrapper which fields to set.
    pub kind: SherpaSttKind,
    /// Either a known bundle name (auto-downloaded to the cache dir)
    /// or an explicit path to an extracted model directory. When both
    /// `model` and `model_dir` are set, `model_dir` wins.
    #[serde(default)]
    pub model: Option<String>,
    /// Explicit path to an extracted model directory. Takes precedence
    /// over `model` when both are present.
    #[serde(default)]
    pub model_dir: Option<String>,
    /// BCP-47 language hint passed to model families that accept one
    /// (SenseVoice, Whisper). Ignored by others.
    #[serde(default)]
    pub language: Option<String>,
    /// Number of CPU threads used for inference. Default: 2.
    #[serde(default = "default_sherpa_num_threads")]
    pub num_threads: i32,
    /// ONNX runtime provider (`cpu`, `cuda`, `coreml`). Default: `cpu`.
    #[serde(default = "default_sherpa_provider")]
    pub provider: String,
}

fn default_sherpa_num_threads() -> i32 {
    2
}

fn default_sherpa_provider() -> String {
    "cpu".to_string()
}

/// Model families supported by the sherpa-onnx STT provider.
#[derive(Debug, Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SherpaSttKind {
    /// SenseVoice — multilingual (zh/en/ja/ko/yue), recommended default.
    SenseVoice,
    /// OpenAI Whisper running on the sherpa-onnx runtime.
    Whisper,
}

/// TTS provider definition. Tagged by `type` so we can add `piper_shell`,
/// `elevenlabs`, etc. without breaking config.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(tag = "type")]
pub enum TtsProviderConfig {
    /// OpenAI Audio Speech (`POST /v1/audio/speech`). Works against
    /// OpenAI's public endpoint and any self-hosted server that
    /// speaks the same request shape (e.g. forks of Irodori-TTS
    /// exposing an OpenAI-compatible TTS API).
    #[serde(rename = "openai_tts")]
    OpenAiTts {
        /// Environment variable holding the API key. Optional —
        /// when omitted, no `Authorization` header is sent, which
        /// is what self-hosted endpoints without auth want. For
        /// OpenAI's real endpoint this must be set.
        #[serde(default)]
        api_key_env: Option<String>,
        /// Optional base URL override. Defaults to OpenAI's public
        /// endpoint (`https://api.openai.com`).
        #[serde(default)]
        base_url: Option<String>,
        /// Model name. Defaults to `tts-1` when omitted.
        #[serde(default)]
        model: Option<String>,
        /// Voice name. Defaults to `alloy`. For OpenAI: one of
        /// `alloy`, `echo`, `fable`, `onyx`, `nova`, `shimmer`.
        /// Self-hosted endpoints accept whatever voice id they
        /// expose (the field is passed through verbatim).
        #[serde(default)]
        voice: Option<String>,
        /// Options for [Irodori-TTS-Server](https://github.com/Aratako/Irodori-TTS-Server),
        /// sent as the request's `irodori` object. Leave it out for
        /// any other server: OpenAI's endpoint rejects unknown fields.
        #[serde(default)]
        irodori: Option<IrodoriTtsOptions>,
    },
    /// Synthetic mock — returns a fixed-length sine wave. Useful for
    /// testing the pipeline plumbing without any model setup.
    #[serde(rename = "mock")]
    Mock {
        /// Duration of the generated tone in milliseconds. Default: 200ms.
        #[serde(default = "default_mock_duration_ms")]
        duration_ms: u32,
        /// Tone frequency in Hz. Default: 440Hz.
        #[serde(default = "default_mock_freq_hz")]
        frequency_hz: u32,
    },
    /// Local TTS via the official sherpa-onnx Rust crate. Requires
    /// building with `--features voice-sherpa`. Bundle is auto-downloaded
    /// from sherpa-onnx GitHub releases when `model` is a known name
    /// and `model_dir` is absent.
    #[serde(rename = "sherpa_onnx")]
    SherpaOnnx(SherpaTtsConfig),
}

/// Irodori-TTS-Server's own request options (`[tts_provider.<name>.irodori]`),
/// passed through under the request's `irodori` key. Unset fields are
/// not sent, so the server's defaults apply.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct IrodoriTtsOptions {
    /// PEFT LoRA adapter directory, as a path the server process can
    /// see. Loaded per request and not merged into the base checkpoint.
    #[serde(default)]
    pub lora_adapter: Option<String>,
    /// Description of the delivery ("how it is spoken"), applied to
    /// every utterance. Works with any speaker source.
    #[serde(default)]
    pub style_caption: Option<String>,
}

fn default_mock_duration_ms() -> u32 {
    200
}

fn default_mock_freq_hz() -> u32 {
    440
}

/// Configuration for the sherpa-onnx TTS provider.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct SherpaTtsConfig {
    /// Model family — determines how the on-disk files are wired up.
    pub kind: SherpaTtsKind,
    /// Bundle name (auto-downloaded) or path. Either `model` or
    /// `model_dir` must be set; `model_dir` wins when both are.
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub model_dir: Option<String>,
    /// Speaker id for multi-speaker models. Default: 0.
    #[serde(default)]
    pub speaker_id: i32,
    /// Synthesis speed (1.0 = normal, <1.0 = slower, >1.0 = faster).
    #[serde(default = "default_tts_speed")]
    pub speed: f32,
    #[serde(default = "default_sherpa_num_threads")]
    pub num_threads: i32,
    #[serde(default = "default_sherpa_provider")]
    pub provider: String,
}

fn default_tts_speed() -> f32 {
    1.0
}

/// Model families supported by the sherpa-onnx TTS provider.
#[derive(Debug, Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SherpaTtsKind {
    /// VITS — broad language coverage, single ONNX model file.
    Vits,
    /// Matcha — Flow Matching, needs a separate vocoder.
    Matcha,
    /// Kokoro — multilingual flow-matching, voice embeddings file.
    Kokoro,
}

/// Built-in name of the Anthropic provider — referenced by profiles.
pub const ANTHROPIC_PROVIDER_NAME: &str = "anthropic";

/// Conventional name of the default profile.
pub const DEFAULT_PROFILE_NAME: &str = "default";

/// Conventional name of the profile used by background tasks (daily-log,
/// memory compaction, periodic digests). When this profile is defined the
/// background tasks honour its `provider` and `fallback_provider`; when
/// it isn't, those tasks run on the built-in Anthropic provider with no
/// fallback.
pub const BACKGROUND_PROFILE_NAME: &str = "background";

/// Implicit name of the root memory namespace. Always present, even when
/// no `[memory_namespace.*]` block is configured — backstop so every
/// profile / room resolves to a valid namespace.
pub const DEFAULT_NAMESPACE_NAME: &str = "default";

/// Configuration for the HTTP API server (serve command).
#[derive(Debug, Clone, Deserialize, Serialize, Default)]
pub struct ServeConfig {
    #[serde(default = "default_serve_host")]
    pub host: String,
    #[serde(default = "default_serve_port")]
    pub port: u16,
}

fn default_serve_host() -> String {
    "127.0.0.1".to_string()
}

fn default_serve_port() -> u16 {
    3170
}

/// The config-file management tools (`heartbeat`, `autonomous`, `agents`),
/// bound to the room profiles that may use them.
///
/// Empty means all four tools are unregistered — the same shape as
/// `[tools] host_access`, where the switch itself is the opt-in. The tools
/// write the files under the workspace (`heartbeats/`, `autonomous/`,
/// `agents/`) that the *unattended* loops then execute, so a room profile's
/// presence here is a grant to author unattended work, not merely to read
/// config.
///
/// Each entry is a `[session_profile.<n>]` key — the same name every other
/// access decision resolves: the provider a session runs on, its memory
/// namespace, the devices bound to it. An operator writing this table names
/// a unit of the deployment, not a room id that has to be translated into
/// one.
///
/// Like the rest of `[tools]`, the workspace layer may set this, so whoever
/// can write the synced workspace config can hand itself this grant.
#[derive(Debug, Clone, Deserialize, Serialize, Default)]
pub struct AdminToolsConfig {
    /// Session-profile names whose sessions may use the config tools
    /// (`heartbeat_config`, `autonomous_config`, `agent_config`,
    /// `task_test`). A room profile is the unit every other access decision
    /// already uses — the provider it runs on, its memory namespace, the
    /// devices bound to it — so an operator writing this table does not have
    /// to translate a room id into a profile. Empty (the default) leaves the
    /// four tools unregistered.
    #[serde(default)]
    pub room_profiles: Vec<String>,
    /// Whether this host enables admin tools.
    #[serde(default)]
    pub enabled: bool,
    /// Removed: replaced by `room_profiles`, which names session profiles rather
    /// than rooms. Retained only so `Config::migration_errors` can name the
    /// leftover key and stop startup instead of letting the grant vanish
    /// silently. Never populated by anything else.
    #[serde(default, rename = "rooms", skip_serializing_if = "Vec::is_empty")]
    pub legacy_rooms: Vec<String>,
}

/// How a `[tools.<sub>]` fragment is read when it is deserialized on its own.
///
/// A document's root table *is* the struct being deserialized, so a root key
/// names one of its fields and nothing above it has to exist. `[subagent]`
/// parsed into this struct reads the `subagent` field. `[tools.subagent]`
/// parsed into it does not: `tools` is not a field of `ToolsConfig`, so serde
/// takes the whole-struct default path and every nested field keeps its
/// default — no error, the section simply looks absent. The same document
/// into [`Config`] reads it, because `tools` *is* a field of `Config`.
///
/// The rule: **a fragment is read by the struct it was written for, and it is
/// given the fragment's body, not the table header.** Parse the inner struct
/// (`SubagentConfig` for `[subagent]`) with the keys underneath it, or parse
/// the owner with the parent table present. The config tests pin both shapes
/// (`a_single_level_fragment_is_read_by_the_struct_it_names` and
/// `a_two_level_fragment_is_read_by_the_owner_and_dropped_by_the_nested`), so
/// the difference lives in the tree rather than in an issue. This bit #447
/// while landing #445.
///
/// Configuration for built-in tools.
#[derive(Debug, Clone, Deserialize, Serialize, Default)]
pub struct ToolsConfig {
    /// Tavily API key for `web_search`. If absent the tool is not registered.
    pub tavily_api_key: Option<String>,
    /// External MCP servers to connect to. Each server's tools are registered
    /// with the naming convention `mcp__<name>__<tool_name>`.
    #[serde(default)]
    pub mcp_servers: Vec<McpServerConfig>,
    #[serde(default)]
    pub fs: ToolGroupConfig,
    #[serde(default)]
    pub shell: ToolGroupConfig,
    #[serde(default)]
    pub mcp: ToolGroupConfig,
    /// Host-level switch for the skill tools. See [`SkillsToolConfig`].
    #[serde(default)]
    pub skills: SkillsToolConfig,
    /// Knobs for the `page_fetch` tool. See [`PageFetchConfig`].
    #[serde(default)]
    pub page_fetch: PageFetchConfig,
    /// How many tool rounds one turn may spend. See [`ToolRounds`].
    #[serde(default)]
    pub tool_rounds: ToolRounds,
    /// Limits on a delegated subagent's turn. See [`SubagentConfig`].
    #[serde(default)]
    pub subagent: SubagentConfig,
    /// The config-file management tools and the rooms allowed to call
    /// them. See [`AdminToolsConfig`].
    #[serde(default)]
    pub admin: AdminToolsConfig,
    /// Background tasks (`background_task`). See [`BackgroundConfig`].
    #[serde(default)]
    pub background: BackgroundConfig,
}

/// Limits on background tasks, which run a subagent while its parent's turn
/// carries on and deliver the result into a later turn.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct BackgroundConfig {
    /// How many background tasks one session may have running at once. A
    /// further one is refused with an error naming the ones already held, so
    /// the model can cancel or wait. `0` disables background execution.
    #[serde(default = "BackgroundConfig::default_max_per_session")]
    pub max_per_session: usize,
}

impl BackgroundConfig {
    fn default_max_per_session() -> usize {
        4
    }
}

impl Default for BackgroundConfig {
    fn default() -> Self {
        Self {
            max_per_session: Self::default_max_per_session(),
        }
    }
}

/// Limits on one delegated subagent turn, as a whole.
///
/// `[tools.tool_rounds]` already bounds how much a subagent may *spend*;
/// this bounds how long its parent may be kept *waiting*. They are not the
/// same thing: a turn stuck inside a single round — a provider stream that
/// never ends, a tool call that never returns — spends nothing more and so
/// never reaches a round cap, and before this existed it simply held the
/// parent's `subagent` call open forever with nothing in the log (#258).
///
/// The provider-level idle deadline (`stream_idle_timeout_secs` on each
/// provider) is what catches the common case; this is the backstop for
/// everything that deadline cannot see.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct SubagentConfig {
    /// Seconds one subagent turn — every round and every tool call in it —
    /// may run before it is stopped and reported to the parent as an error.
    /// Its conversation so far is saved first, so the parent can resume it.
    /// `0` means no limit.
    ///
    /// An hour by default, deliberately loose: this is not a budget, it is
    /// the point past which "still working" is no longer the likely
    /// explanation. A planning or implementation subagent can legitimately
    /// run for twenty minutes and more, and cutting that off would lose
    /// real work to a guard meant only for hangs.
    #[serde(default = "SubagentConfig::default_turn_timeout_secs")]
    pub turn_timeout_secs: u64,
    /// Nesting-depth cap for subagent recursion. main(0) -> plan(1) ->
    /// explorer(2) fits under 2. `0` forbids delegation entirely; `1`
    /// is the old "never nest" behaviour.
    #[serde(default = "SubagentConfig::default_max_depth")]
    pub max_depth: u32,
}

impl SubagentConfig {
    fn default_turn_timeout_secs() -> u64 {
        3600
    }

    fn default_max_depth() -> u32 {
        2
    }

    /// The deadline, or `None` when it is disabled.
    pub fn turn_timeout(&self) -> Option<std::time::Duration> {
        (self.turn_timeout_secs != 0)
            .then(|| std::time::Duration::from_secs(self.turn_timeout_secs))
    }
}

impl Default for SubagentConfig {
    fn default() -> Self {
        Self {
            turn_timeout_secs: Self::default_turn_timeout_secs(),
            max_depth: Self::default_max_depth(),
        }
    }
}

/// Host-level enable switch for an fs, shell, MCP or admin tool group.
/// Disabled by default; session permissions cannot enable a disabled group.
#[derive(Debug, Clone, Deserialize, Serialize, Default)]
pub struct ToolGroupConfig {
    #[serde(default)]
    pub enabled: bool,
}

/// `[tools.page_fetch]` — knobs for the `page_fetch` tool (issue #266).
///
/// The tool itself is ungrouped and `ToolKind::Fetch` — the permission
/// gate already treats that kind as safe — so these are not access
/// controls, only the fetch's own bounds. Whether the tool is registered
/// at all follows the `fs` group's host switch: it is the read-permission
/// alternative to `curl`, so it belongs where reading does.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct PageFetchConfig {
    /// Body bytes read from the response before the tool stops. The
    /// tool result is capped again at the shared `OUTPUT_CAP_BYTES`;
    /// this bounds what the network read itself costs.
    pub max_bytes: usize,
    /// Request timeout for the whole fetch, redirects included.
    pub timeout_secs: u64,
    /// User-Agent sent with the request.
    pub user_agent: String,
    /// Allow fetching addresses that are private (LAN, CGNAT, ULA) —
    /// for self-hosted dashboards and local docs. Off by default, so
    /// the tool cannot scan the agent's own network through a public
    /// hostname. Loopback and link-local stay refused either way:
    /// nothing legitimate on the web serves from the agent's own
    /// machine.
    pub allow_private: bool,
}

impl Default for PageFetchConfig {
    fn default() -> Self {
        Self {
            max_bytes: 512 * 1024,
            timeout_secs: 30,
            user_agent: "sapphire-agent/page_fetch".to_string(),
            allow_private: false,
        }
    }
}

/// Host-level enable switch for the skill tools (`[tools.skills]`).
///
/// Enabled by default, unlike the other groups, because a skill grant
/// already needs `"skills"` in a permission profile. The switch is the
/// host's veto: `[tools.<group>]` is host-only, so a synced workspace
/// config that lists `skills` in a permission profile cannot turn them on
/// where this host's own config set `enabled = false`.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct SkillsToolConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
}

impl Default for SkillsToolConfig {
    fn default() -> Self {
        Self { enabled: true }
    }
}

/// How many tool rounds a single turn may spend, per route.
///
/// Split in two because the routes are not alike in the one way that
/// matters: whether a human can stop a turn that has gone wrong. ACP has
/// `session/cancel` — the editor's Escape — so a turn there can run as
/// long as it is useful and be cut off the moment it is not. Matrix,
/// Discord, `/rpc`, A2A and the heartbeat have no such control, and the
/// heartbeat in particular runs with nobody watching, so a runaway loop
/// there spends money until the process is restarted. A single number
/// would have to be chosen for the worst of those, which is what the
/// hard-coded ten effectively did.
///
/// Context growth is not what these bound: `maybe_compress` runs every
/// round and trims the history on its own. What they bound is spend.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct ToolRounds {
    /// Routes with a way to cancel a turn in flight. ACP only.
    #[serde(default = "ToolRounds::default_interactive")]
    pub interactive: usize,
    /// Everything else: Matrix, Discord, `/rpc` (desktop chat and voice),
    /// A2A, heartbeat, and every subagent regardless of its parent.
    #[serde(default = "ToolRounds::default_unattended")]
    pub unattended: usize,
}

impl ToolRounds {
    /// `0` means unbounded, on either side.
    fn default_interactive() -> usize {
        0
    }
    fn default_unattended() -> usize {
        25
    }

    /// The cap for `budget`, or `None` when it is unbounded.
    ///
    /// `0` is the spelling for unbounded because a config file has to
    /// say it somehow, and `0` is the one value that is never a
    /// meaningful cap — a turn that may spend no tool rounds at all
    /// cannot call a tool, which is not a thing anyone wants to
    /// configure.
    pub fn limit(&self, budget: crate::serve::RoundBudget) -> Option<usize> {
        let n = match budget {
            crate::serve::RoundBudget::Interactive => self.interactive,
            crate::serve::RoundBudget::Unattended => self.unattended,
        };
        (n != 0).then_some(n)
    }
}

impl Default for ToolRounds {
    fn default() -> Self {
        Self {
            interactive: Self::default_interactive(),
            unattended: Self::default_unattended(),
        }
    }
}

/// Configuration for a single external MCP server.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct McpServerConfig {
    /// Human-readable name (used in tool prefix: `mcp__<name>__<tool>`).
    pub name: String,
    /// How far this server's tools are trusted. See `McpTrust`.
    #[serde(default)]
    pub trust: McpTrust,
    /// Transport configuration.
    #[serde(flatten)]
    pub transport: McpTransportConfig,
}

/// How far the operator trusts an outbound MCP server's tools.
///
/// Every tool a server lists is classified by this one value, which
/// becomes the tool's `ToolKind` and so decides what the permission
/// policy does with it. Coarse on purpose, and declared here rather than
/// read from the server, for two reasons:
///
/// - **The operator, not the server.** MCP's own annotations
///   (`readOnlyHint`, `destructiveHint`) are finer, but they are
///   *self-reported*. The channel restriction exists precisely because a
///   channel turn carries untrusted input and cannot be approved
///   interactively; letting the far side declare its own tools safe
///   would invert the thing being defended. This field is written by the
///   person who already decided to connect to that server.
/// - **Per server, not per tool.** A list of tool names in the config
///   goes stale the moment the server adds a tool, and it goes stale
///   *silently*: the new tool falls back to `Other`, is refused, and
///   looks like the server being broken. Per-server is coarser but
///   cannot rot.
///
/// Annotations could later refine classification *within* a trusted
/// server — reads as `Read`, writes as `Edit`, inside a server marked
/// `edit`. That only makes sense once this gate exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum McpTrust {
    /// Tools are `Other` — the strictest bucket. Channels refuse them
    /// and ACP asks. The default, so adding this field changes nothing
    /// for an existing config.
    #[default]
    None,
    /// Tools are `Read`: safe on every origin, never asked.
    Read,
    /// Tools are `Edit`: allowed unasked on channels and trusted
    /// transports, asked in ACP's `default` mode — the same treatment
    /// `file_write` gets.
    Edit,
}

/// Transport configuration for connecting to an MCP server.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(tag = "type")]
pub enum McpTransportConfig {
    /// Streamable HTTP transport.
    #[serde(rename = "http")]
    Http {
        /// Server URL (e.g. `http://localhost:3000/mcp`).
        url: String,
        /// Optional API key / bearer token.
        #[serde(default)]
        api_key: Option<String>,
    },
    /// stdio transport — spawn a child process and communicate via stdin/stdout.
    #[serde(rename = "stdio")]
    Stdio {
        /// Command to execute (e.g. `"npx"`, `"uvx"`, `"/path/to/server"`).
        command: String,
        /// Command arguments.
        #[serde(default)]
        args: Vec<String>,
        /// Additional environment variables passed to the child process.
        #[serde(default)]
        env: std::collections::HashMap<String, String>,
    },
}

/// A channel subscription and the session profile it runs under.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct RoomConfig {
    pub room_id: String,
    /// Display name shown by Telegram in place of the description or room id.
    #[serde(default)]
    pub name: Option<String>,
    /// Room description shown by Telegram; Matrix and Discord use live metadata.
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default = "default_session_profile_name")]
    pub profile: String,
    #[serde(default)]
    pub voice_pipeline: Option<String>,
}

fn default_session_profile_name() -> String {
    DEFAULT_PROFILE_NAME.to_string()
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct MatrixConfig {
    /// Removed room keys, captured only to report migration errors.
    #[serde(default)]
    pub room_ids: Option<Vec<String>>,
    pub room_id: Option<String>,
    pub homeserver: String,
    pub access_token: String,
    pub user_id: String,
    pub device_id: String,
    /// Subscribed rooms in order; the first is the primary heartbeat target.
    /// Empty = all rooms the bot can see.
    #[serde(default)]
    pub rooms: Vec<RoomConfig>,
    #[serde(default)]
    pub allowed_users: Vec<String>,
    /// E2EE recovery key (optional).
    pub recovery_key: Option<String>,
    /// Directory for matrix-sdk state/crypto store. Defaults to
    /// `~/.local/share/sapphire-agent/matrix`.
    pub state_dir: Option<String>,
}

impl MatrixConfig {
    /// Primary room — first configured room. Used as the default target for
    /// heartbeat tasks that don't name a specific room.
    pub fn primary_room_id(&self) -> Option<&str> {
        self.rooms.first().map(|r| r.room_id.as_str())
    }

    pub fn resolved_state_dir(&self) -> PathBuf {
        if let Some(dir) = &self.state_dir {
            PathBuf::from(shellexpand::tilde(dir).as_ref())
        } else if let Some(dirs) = directories::ProjectDirs::from("", "", "sapphire-agent") {
            dirs.data_local_dir().join("matrix")
        } else {
            PathBuf::from(".sapphire-agent/matrix")
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct DiscordConfig {
    /// Removed room key, captured only to report migration errors.
    #[serde(default)]
    pub channel_ids: Option<Vec<String>>,
    pub bot_token: String,
    /// Subscribed rooms. Empty = all channels the bot can see.
    #[serde(default)]
    pub rooms: Vec<RoomConfig>,
    /// Discord user IDs allowed to interact. Empty = all users.
    #[serde(default)]
    pub allowed_users: Vec<String>,
}

impl DiscordConfig {
    /// First configured room, used as the default heartbeat target.
    pub fn primary_room_id(&self) -> Option<&str> {
        self.rooms.first().map(|r| r.room_id.as_str())
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct TelegramConfig {
    pub bot_token: String,
    /// Rooms the bot listens to, identified by composite room id (`<chat_id>` or
    /// `<chat_id>:<message_thread_id>`). Empty = all chats the bot can see.
    #[serde(default)]
    pub rooms: Vec<RoomConfig>,
    /// Messages from users not in this list are silently ignored. Empty = all.
    #[serde(default)]
    pub allowed_users: Vec<String>,
}

impl TelegramConfig {
    /// First configured room, used as the default heartbeat target.
    pub fn primary_room_id(&self) -> Option<&str> {
        self.rooms.first().map(|r| r.room_id.as_str())
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct AnthropicConfig {
    /// Anthropic API key. Optional — when omitted (or commented out)
    /// the value is read from the `ANTHROPIC_API_KEY` environment
    /// variable at provider-construction time. Keeping the field
    /// optional lets test configs sit in the repo with no secret
    /// material on disk.
    #[serde(default)]
    pub api_key: Option<String>,
    #[serde(default = "default_model")]
    pub model: String,
    /// Cheaper model for casual (non-coding) conversations.
    /// If set, the agent uses this model by default and switches to `model`
    /// when the message appears to be coding-related.
    pub light_model: Option<String>,
    #[serde(default = "default_max_tokens")]
    pub max_tokens: u32,
    pub system_prompt: Option<String>,
    /// Seconds establishing a connection to the API may take. `0`
    /// disables. See `crate::provider::http::default_connect_timeout_secs`.
    #[serde(default = "crate::provider::http::default_connect_timeout_secs")]
    pub connect_timeout_secs: u64,
    /// Seconds the API may go without sending anything — before its
    /// response headers or between two stream chunks — before the request
    /// fails. `0` disables. See
    /// `crate::provider::http::default_stream_idle_timeout_secs`.
    #[serde(default = "crate::provider::http::default_stream_idle_timeout_secs")]
    pub stream_idle_timeout_secs: u64,
    /// How many times a response that came back unusable — cut off at
    /// `max_tokens`, empty, or a stream that ended early — is retried
    /// before the call fails. `0` disables. See `crate::provider::retry`.
    #[serde(default = "crate::provider::retry::default_incomplete_retries")]
    pub incomplete_retries: u32,
}

impl Default for AnthropicConfig {
    fn default() -> Self {
        Self {
            api_key: None,
            model: default_model(),
            light_model: None,
            max_tokens: default_max_tokens(),
            system_prompt: None,
            connect_timeout_secs: crate::provider::http::default_connect_timeout_secs(),
            stream_idle_timeout_secs: crate::provider::http::default_stream_idle_timeout_secs(),
            incomplete_retries: crate::provider::retry::default_incomplete_retries(),
        }
    }
}

/// Env var consulted when `[anthropic].api_key` is absent.
pub const ANTHROPIC_API_KEY_ENV: &str = "ANTHROPIC_API_KEY";

impl AnthropicConfig {
    /// Return the effective API key, falling back to
    /// [`ANTHROPIC_API_KEY_ENV`] when the config field is absent or
    /// blank. Errors with a clear message when neither is set so the
    /// failure surfaces at startup rather than as an opaque 401 from
    /// the API.
    pub fn resolve_api_key(&self) -> Result<String> {
        let from_config = self
            .api_key
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if let Some(key) = from_config {
            return Ok(key.to_string());
        }
        match std::env::var(ANTHROPIC_API_KEY_ENV) {
            Ok(v) if !v.trim().is_empty() => Ok(v),
            _ => Err(anyhow::anyhow!(
                "no Anthropic API key found: set [anthropic].api_key in config or \
                 the {ANTHROPIC_API_KEY_ENV} environment variable"
            )),
        }
    }
}

/// Context compression configuration (provider-agnostic).
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct CompressionConfig {
    /// Whether context compression is enabled. Default: true.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Context window size in tokens. Defaults to 200,000.
    #[serde(default = "default_context_window")]
    pub context_window: usize,
    /// Fraction of context window at which compression triggers (0.0–1.0).
    /// Defaults to 0.80.
    #[serde(default = "default_compression_threshold")]
    pub threshold: f64,
    /// Number of recent messages to preserve verbatim during compression.
    /// Defaults to 20.
    #[serde(default = "default_preserve_recent")]
    pub preserve_recent: usize,
}

impl Default for CompressionConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            context_window: default_context_window(),
            threshold: default_compression_threshold(),
            preserve_recent: default_preserve_recent(),
        }
    }
}

fn default_model() -> String {
    "claude-opus-4-6".to_string()
}

fn default_max_tokens() -> u32 {
    8192
}

fn default_context_window() -> usize {
    200_000
}

fn default_compression_threshold() -> f64 {
    0.80
}

fn default_preserve_recent() -> usize {
    20
}

// ---------------------------------------------------------------------------
// Digest config
// ---------------------------------------------------------------------------

/// `[timer]`, retired. The agent runs its timer itself and reads presets
/// from `<workspace>/timer/*.md`; both keys are accepted only so an old
/// config still loads, and start-up warns that each is ignored.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct TimerConfig {
    /// The sapphire-timer MCP server the agent used to follow.
    #[serde(default, skip_serializing)]
    pub server: Option<String>,
    /// `[[timer.preset]]`, from before presets were Markdown files.
    #[serde(default, rename = "preset", skip_serializing)]
    pub retired_presets: Option<toml::Value>,
}

/// Frontmatter-digest injection & generation config.
///
/// At each day boundary the agent generates weekly, monthly, and yearly log
/// files under `memory/{weekly,monthly,yearly}/`. Each file carries a YAML
/// `digest:` array of importance-ordered bullets. The top-N items per file
/// are injected into the system prompt so the agent retains long-horizon
/// context without paying full-body token cost.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct DigestConfig {
    /// Top-N digest items injected per daily log (used for "This Week's
    /// Digests" — days before yesterday within the current ISO week).
    #[serde(default = "default_digest_daily_items")]
    pub daily_items: usize,
    /// Top-N items injected per weekly log (used for "This Month's Digests").
    #[serde(default = "default_digest_weekly_items")]
    pub weekly_items: usize,
    /// Top-N items injected per monthly log (used for "This Year's Digests").
    #[serde(default = "default_digest_monthly_items")]
    pub monthly_items: usize,
    /// Top-N items injected per yearly log (used for "Past Years' Digests").
    #[serde(default = "default_digest_yearly_items")]
    pub yearly_items: usize,
    /// Generate a weekly log at each Monday day-boundary. Default: true.
    #[serde(default = "default_true")]
    pub weekly_enabled: bool,
    /// Generate a monthly log on the 1st of each month. Default: true.
    #[serde(default = "default_true")]
    pub monthly_enabled: bool,
    /// Generate a yearly log on Jan 1. Default: true.
    #[serde(default = "default_true")]
    pub yearly_enabled: bool,
}

impl Default for DigestConfig {
    fn default() -> Self {
        Self {
            daily_items: default_digest_daily_items(),
            weekly_items: default_digest_weekly_items(),
            monthly_items: default_digest_monthly_items(),
            yearly_items: default_digest_yearly_items(),
            weekly_enabled: true,
            monthly_enabled: true,
            yearly_enabled: true,
        }
    }
}

fn default_digest_daily_items() -> usize {
    3
}

fn default_digest_weekly_items() -> usize {
    3
}

fn default_digest_monthly_items() -> usize {
    5
}

fn default_digest_yearly_items() -> usize {
    5
}

/// Configuration for `subagent_cache::SubagentCache`, the
/// workspace-external store that lets a resumed subagent pick its
/// child conversation back up.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct SubagentCacheConfig {
    /// Cap on a single child's serialized history, in bytes. A `put`
    /// over this cap is refused wholesale rather than truncated — see
    /// `SubagentCache::put`'s doc.
    #[serde(default = "default_subagent_cache_max_history_bytes")]
    pub max_history_bytes: usize,
    /// Days a child conversation may go untouched before it is pruned.
    #[serde(default = "default_subagent_cache_retain_days")]
    pub retain_days: u32,
}

impl Default for SubagentCacheConfig {
    fn default() -> Self {
        Self {
            max_history_bytes: default_subagent_cache_max_history_bytes(),
            retain_days: default_subagent_cache_retain_days(),
        }
    }
}

fn default_subagent_cache_max_history_bytes() -> usize {
    8_388_608
}

fn default_subagent_cache_retain_days() -> u32 {
    7
}

/// `[placement]` in the workspace config: where a synced workspace's
/// background work runs.
///
/// Only the workspace layer may set it: every host has to agree on one
/// device, so a host config's value is dropped at load with a warning
/// (`config_layer::WORKSPACE_ONLY_PATHS`). Placement reads it from the
/// workspace file itself on every decision (`placement::background_device`),
/// not from this struct, so a change synced from another host applies
/// without a restart and no two hosts act on different values for long;
/// the field is here so the key parses as known and `verify` shows it.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PlacementConfig {
    /// The device, by name or id, that runs the daily, weekly, monthly and
    /// yearly logs, the MEMORY.md compaction, the autonomous tasks that
    /// name no `device:`, and the heartbeat tasks that name no target.
    /// Unset, the primary device does. Set, that device does whether or
    /// not it is the primary, and while it is down nobody does: the logs
    /// catch up once it is back.
    #[serde(default)]
    pub background_device: Option<String>,
}

/// Autonomous-session configuration. See the design doc, decisions 8–12.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AutonomousConfig {
    /// Whether the idle loop runs at all. Default false.
    #[serde(default)]
    pub enabled: bool,
    /// How long every other session must have been quiet for the agent
    /// to consider itself idle, in minutes. See `autonomous::is_idle`.
    #[serde(default = "default_autonomous_idle_minutes")]
    pub idle_minutes: u64,
    /// How often the loop looks for work, including while it is idle.
    ///
    /// This is a poll, not a cadence: a cycle that finds nothing due
    /// costs one directory read and one append-free scan, so a short
    /// interval is cheap, but it is also the granularity at which an
    /// edited task file takes effect.
    #[serde(default = "default_autonomous_poll_seconds")]
    pub poll_seconds: u64,
    /// Transport origin used by autonomous turns. `channel` and `trusted`
    /// select `Origin::Channel` and `Origin::Unattended`, respectively.
    /// Both currently resolve the default session profile with no ACP mode;
    /// the permission profile and each group's host enabled flag still gate calls.
    #[serde(default)]
    pub origin: AutonomousOrigin,
    /// Chat room where autonomous sessions post questions for a human to
    /// answer by replying (`ask_human`). The room must have a block under
    /// its channel's `rooms` list (or be visible while that list is empty).
    /// `None`: the tool is not offered.
    #[serde(default)]
    pub consult_room: Option<String>,
    /// How long a question waits for an answer before the session decides
    /// on its own, in hours.
    #[serde(default = "default_consult_timeout_hours")]
    pub consult_timeout_hours: u64,
}

impl Default for AutonomousConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            idle_minutes: default_autonomous_idle_minutes(),
            poll_seconds: default_autonomous_poll_seconds(),
            origin: AutonomousOrigin::Channel,
            consult_room: None,
            consult_timeout_hours: default_consult_timeout_hours(),
        }
    }
}

fn default_consult_timeout_hours() -> u64 {
    24
}

fn default_autonomous_idle_minutes() -> u64 {
    30
}

fn default_autonomous_poll_seconds() -> u64 {
    60
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum AutonomousOrigin {
    /// Use `Origin::Channel` with the default session profile.
    #[default]
    Channel,
    /// Use `Origin::Unattended` with the default session profile.
    Trusted,
}

impl Config {
    /// Minimal valid config for tests outside this module. `anthropic` is
    /// the only field without a `#[serde(default)]`, so this is the
    /// smallest TOML that parses; every other field falls back to its own
    /// default. Kept in one place so a change to a currently-required
    /// field doesn't have to be replicated across every test module that
    /// needs a `Config`.
    #[cfg(test)]
    pub(crate) fn for_test() -> Self {
        toml::from_str(
            r#"
[anthropic]
api_key = "test"
"#,
        )
        .expect("minimal config should parse")
    }

    /// Resolve the sessions directory for JSONL persistence.
    ///
    /// Explicit config value > `<workspace_dir>/sessions` (default).
    pub fn resolved_sessions_dir(&self, workspace_dir: &Path) -> PathBuf {
        if let Some(dir) = &self.sessions_dir {
            PathBuf::from(shellexpand::tilde(dir).as_ref())
        } else {
            workspace_dir.join("sessions")
        }
    }

    /// A declared session profile takes precedence over the room's binding.
    pub fn session_profile_name(&self, declared: Option<&str>, room_id: &str) -> String {
        declared
            .map(str::to_owned)
            .or_else(|| {
                self.channels()
                    .find_map(|(_, room)| (room.room_id == room_id).then(|| room.profile.clone()))
            })
            .unwrap_or_else(|| DEFAULT_PROFILE_NAME.to_string())
    }

    /// Room declarations in all configured channels.
    pub fn channels(&self) -> impl Iterator<Item = (&str, &RoomConfig)> {
        self.matrix
            .iter()
            .flat_map(|c| c.rooms.iter().map(|r| ("matrix", r)))
            .chain(
                self.discord
                    .iter()
                    .flat_map(|c| c.rooms.iter().map(|r| ("discord", r))),
            )
            .chain(
                self.telegram
                    .iter()
                    .flat_map(|c| c.rooms.iter().map(|r| ("telegram", r))),
            )
    }

    pub fn session_profile_defined(&self, name: &str) -> bool {
        self.session_profiles.contains_key(name)
    }

    /// Look up a room profile by name. Used by API sessions, which pin
    /// a session_profile name at `initialize` time.
    pub fn session_profile(&self, name: &str) -> Option<&SessionProfileConfig> {
        self.session_profiles.get(name)
    }

    /// Explicit session-profile prompt-file paths (`agents_file`, …) that
    /// name no file under `workspace_dir`, one line each, sorted by profile
    /// then file. Such a layer is read as absent — no fallback to the
    /// `AGENTS.<p>.md` convention — so `serve` warns and `verify` reports.
    pub fn missing_prompt_file_overrides(&self, workspace_dir: &Path) -> Vec<String> {
        let mut names: Vec<&String> = self.session_profiles.keys().collect();
        names.sort();
        let mut out = Vec::new();
        for name in names {
            let profile = &self.session_profiles[name];
            for kind in PromptFileKind::ALL {
                if let Some(path) = profile.prompt_file(kind)
                    && !workspace_dir.join(path).is_file()
                {
                    out.push(format!(
                        "session_profile '{name}' {} '{path}' does not exist",
                        kind.config_key()
                    ));
                }
            }
        }
        out
    }

    /// Resolve the session policy for an already-resolved session profile,
    /// falling back to the global default when the profile sets none.
    pub fn session_policy_for_profile(&self, profile_name: &str) -> SessionPolicy {
        self.session_profiles
            .get(profile_name)
            .and_then(|rp| rp.session_policy)
            .unwrap_or(self.session_policy)
    }

    /// Resolve the LLM profile name for a given `room_id`.
    ///
    /// Order: room profile named by this room's block > `[profiles.default]`
    /// if defined > `None` (caller falls back to the built-in Anthropic
    /// provider).
    pub fn profile_for_session(&self, name: &str) -> Option<&str> {
        if let Some(rp) = self.session_profiles.get(name) {
            return Some(rp.profile.as_str());
        }
        if self.profiles.contains_key(DEFAULT_PROFILE_NAME) {
            return Some(DEFAULT_PROFILE_NAME);
        }
        None
    }

    /// Resolve a profile name to its primary provider name.
    ///
    /// Returns `None` if the profile is not defined. Caller is expected to
    /// fall back to the built-in anthropic provider in that case.
    #[allow(dead_code)]
    pub fn provider_for_profile(&self, profile_name: &str) -> Option<&str> {
        self.profiles.get(profile_name).map(|p| p.provider.as_str())
    }

    /// Validate that every profile points to a known provider, and that
    /// every room's `profile` references a defined profile. Returns
    /// human-readable error messages for each issue found.
    pub fn validate_session_profiles(&self) -> Vec<String> {
        let mut errors = Vec::new();
        let known_provider = |name: &str| -> bool {
            name == ANTHROPIC_PROVIDER_NAME || self.providers.contains_key(name)
        };
        for (pname, prof) in &self.profiles {
            if !known_provider(&prof.provider) {
                errors.push(format!(
                    "profile '{pname}' references unknown provider '{}'",
                    prof.provider
                ));
            }
            if let Some(fb) = &prof.fallback_provider
                && !known_provider(fb)
            {
                errors.push(format!(
                    "profile '{pname}' references unknown fallback_provider '{fb}'"
                ));
            }
        }
        // Session profile references.
        for (rp_name, rp) in &self.session_profiles {
            if !self.profiles.contains_key(&rp.profile) {
                errors.push(format!(
                    "session_profile '{rp_name}' references unknown profile '{}'",
                    rp.profile
                ));
            }
            if let Some(permission) = &rp.permission
                && !self.permission_profiles.contains_key(permission)
                && !BUILT_IN_PERMISSION_PROFILES
                    .iter()
                    .any(|(name, _)| name == permission)
            {
                errors.push(format!(
                    "session_profile '{rp_name}' references unknown permission_profile '{permission}'"
                ));
            }
            if let Some(ns) = &rp.memory_namespace
                && !self.namespace_is_defined(ns)
            {
                errors.push(format!(
                    "session_profile '{rp_name}' references unknown memory_namespace '{ns}'"
                ));
            }
            for agent in &rp.remote_agents {
                if !self.remote_agents.contains_key(agent) {
                    errors.push(format!(
                        "session_profile '{rp_name}' lists unknown remote_agent '{agent}'"
                    ));
                }
            }
            if !rp.remote_agents.is_empty() {
                let permission = self.permission_profile_name_for_session(rp_name);
                if self
                    .permission_profile(&permission)
                    .tools
                    .contains(&ToolGroup::Admin)
                {
                    errors.push(format!(
                        "session_profile '{rp_name}' lists remote_agents but its permission \
                         profile '{permission}' grants 'admin': text from a remote agent must \
                         never drive the admin tools"
                    ));
                }
            }
            for kind in PromptFileKind::ALL {
                if let Some(path) = rp.prompt_file(kind)
                    && !crate::workspace::is_workspace_relative(path)
                {
                    errors.push(format!(
                        "session_profile '{rp_name}' {} '{path}' must be a workspace-relative \
                         path (no leading '/', drive or '..')",
                        kind.config_key()
                    ));
                }
            }
        }
        let mut seen_rooms: HashMap<&str, &str> = HashMap::new();
        for (channel, room) in self.channels() {
            if let Some(prev) = seen_rooms.get(room.room_id.as_str()) {
                errors.push(format!(
                    "room '{}' appears in multiple session_profiles: '{prev}' and '{}'",
                    room.room_id, room.profile
                ));
            } else {
                seen_rooms.insert(&room.room_id, &room.profile);
            }
            if !self.session_profile_defined(&room.profile) {
                if room.profile == DEFAULT_PROFILE_NAME {
                    errors.push(format!("{channel} room '{}' resolves to default but no [session_profile.default] is defined", room.room_id));
                } else {
                    errors.push(format!(
                        "{channel} room '{}' references unknown session_profile '{}'",
                        room.room_id, room.profile
                    ));
                }
            }
        }
        if let Some(name) = self
            .acp
            .as_ref()
            .and_then(|a| a.stdio_session_profile.as_ref())
            && !self.session_profile_defined(name)
        {
            errors.push(format!(
                "[acp].stdio_session_profile references unknown session_profile '{name}'"
            ));
        }
        if let Some(name) = self.cli.as_ref().and_then(|c| c.profile.as_ref())
            && !self.session_profile_defined(name)
        {
            errors.push(format!(
                "[cli].profile references unknown session profile '{name}'"
            ));
        }
        // The admin allow list names room profiles. A typo there would grant
        // nothing and say nothing — the same hour-costing shape
        // `validate_subagent_profiles` exists to close.
        for name in &self.tools.admin.room_profiles {
            if name != DEFAULT_PROFILE_NAME && !self.session_profiles.contains_key(name) {
                errors.push(format!(
                    "[tools.admin].room_profiles references unknown session profile '{name}'"
                ));
            }
        }
        // Memory namespace include references and cycle detection.
        for (ns_name, ns_cfg) in &self.memory_namespaces {
            for parent in &ns_cfg.include {
                if !self.namespace_is_defined(parent) {
                    errors.push(format!(
                        "memory_namespace '{ns_name}' includes unknown namespace '{parent}'"
                    ));
                }
            }
            for parent in &ns_cfg.import {
                if !self.namespace_is_defined(parent) {
                    errors.push(format!(
                        "memory_namespace '{ns_name}' imports unknown namespace '{parent}'"
                    ));
                }
            }
            if let Some(prof) = &ns_cfg.background_profile
                && !self.profiles.contains_key(prof)
            {
                errors.push(format!(
                    "memory_namespace '{ns_name}' references unknown background_profile '{prof}'"
                ));
            }
        }
        for ns_name in self.memory_namespaces.keys() {
            if let Some(cycle) = self.namespace_cycle_starting_at(ns_name) {
                errors.push(format!(
                    "memory_namespace cycle detected: {}",
                    cycle.join(" -> ")
                ));
            }
        }
        // A per-room override must not silently disable an otherwise valid pipeline.
        for (channel, room) in self.channels() {
            if let Some(name) = &room.voice_pipeline
                && !self.voice_pipelines.contains_key(name)
            {
                errors.push(format!(
                    "{channel} room '{}' references unknown voice_pipeline '{name}'",
                    room.room_id
                ));
            }
        }
        // Voice pipeline references.
        for (rp_name, rp) in &self.session_profiles {
            if let Some(vp) = &rp.voice_pipeline
                && !self.voice_pipelines.contains_key(vp)
            {
                errors.push(format!(
                    "session_profile '{rp_name}' references unknown voice_pipeline '{vp}'"
                ));
            }
        }
        // Global [voice].wake_word_model must point at a real file so
        // typos surface at server startup rather than as a 500 on the
        // first satellite voice/config call.
        if let Some(path) = &self.voice.wake_word_model {
            let expanded = shellexpand::tilde(path);
            if !std::path::Path::new(expanded.as_ref()).is_file() {
                errors.push(format!(
                    "voice.wake_word_model = '{path}' is not an existing file"
                ));
            }
        }
        if self.ambient.converse.idle_timeout_secs == 0 {
            errors.push("ambient.converse.idle_timeout_secs must be greater than 0".to_string());
        }
        for (vp_name, vp) in &self.voice_pipelines {
            if !self.stt_providers.contains_key(&vp.stt_provider) {
                errors.push(format!(
                    "voice_pipeline '{vp_name}' references unknown stt_provider '{}'",
                    vp.stt_provider
                ));
            }
            if !self.tts_providers.contains_key(&vp.tts_provider) {
                errors.push(format!(
                    "voice_pipeline '{vp_name}' references unknown tts_provider '{}'",
                    vp.tts_provider
                ));
            }
        }
        errors
    }

    /// Validate the `profile:` references of loaded subagent definitions
    /// against `profiles`. Called by `serve` once both the definitions
    /// (`load_agents_dir`) and this config exist — the loader stays
    /// lenient (one broken definition must not take the others down) and
    /// the strictness lives here instead: an unknown name in a *server*
    /// config is a static reference error, and failing startup beats
    /// silently running that agent on `for_profile`'s fallback provider.
    /// The permissive variant the future client/local-loop layout wants
    /// (warn + fallback) is a policy change at the *resolution* point
    /// (`ProviderRegistry::for_profile`), not a reason to soften this check.
    ///
    /// Returns human-readable error messages, one per definition that names
    /// an unknown profile, in definition order.
    pub fn validate_subagent_profiles(&self, defs: &[crate::agents::AgentDef]) -> Vec<String> {
        defs.iter()
            .filter_map(|d| Some((d.name.as_str(), d.profile.as_deref()?)))
            .filter(|(_, name)| !self.profiles.contains_key(*name))
            .map(|(agent, name)| {
                format!("subagent definition '{agent}' references unknown profile '{name}'")
            })
            .collect()
    }

    /// Validate each unattended task's declared (or implicit default) session profile.
    pub fn validate_task_profiles(
        &self,
        heartbeat: &[crate::heartbeat_config::HeartbeatTask],
        autonomous: &[crate::autonomous_config::AutonomousTask],
    ) -> Vec<String> {
        heartbeat
            .iter()
            .map(|t| ("heartbeat", t.name.as_str(), t.meta.profile.as_deref()))
            .chain(
                autonomous
                    .iter()
                    .map(|t| ("autonomous", t.name.as_str(), t.profile.as_deref())),
            )
            .filter_map(|(kind, task, declared)| {
                let name = declared.unwrap_or(DEFAULT_PROFILE_NAME);
                (!self.session_profile_defined(name)).then(|| {
                    format!("{kind} task '{task}' references unknown session_profile '{name}'")
                })
            })
            .collect()
    }

    /// Settings that were removed when device-based auth landed.
    ///
    /// Reported as a hard error at start-up rather than ignored, following the
    /// `standby_mode` precedent in `lib.rs`. Ignoring them would turn a broken
    /// *config* into what looks like a broken *device*: dropping `api_keys`
    /// makes `/acp` 401 every client, and dropping `[device.*]` makes ambient
    /// refuse every segment. Neither symptom sends anyone to the config file.
    pub fn migration_errors(&self) -> Vec<String> {
        let mut errors = Vec::new();

        let mut legacy_names: Vec<_> = self.legacy_room_profiles.keys().collect();
        legacy_names.sort();
        for name in legacy_names {
            let old = &self.legacy_room_profiles[name];
            errors.push(format!("[room_profile.{name}] was renamed to session_profile; move rooms to channel room blocks and migrate api_keys (profile '{}', {} rooms, {} api_keys)", old.profile, old.rooms.len(), old.api_keys.len()));
        }
        let mut names: Vec<_> = self
            .session_profiles
            .iter()
            .filter(|(_, p)| !p.rooms.is_empty())
            .map(|(n, _)| n)
            .collect();
        names.sort();
        for name in names {
            errors.push(format!(
                "[session_profile.{name}].rooms is gone; move rooms to channel room blocks"
            ));
        }
        if !self.tools.admin.room_profiles.is_empty() {
            errors.push("[tools.admin].room_profiles is gone; move the grant to permission_profile.<name>.tools".to_string());
        }

        let mut names: Vec<&String> = self
            .memory_namespaces
            .iter()
            .filter(|(_, ns)| ns.skills.is_some())
            .map(|(n, _)| n)
            .collect();
        names.sort();
        for name in names {
            errors.push(format!(
                "[memory_namespace.{name}].skills is gone; list \"skills\" in the `tools` of \
                 the permission profile of each session profile that should load skills \
                 (permission_profile.<name>.tools)"
            ));
        }

        if !self.tools.admin.legacy_rooms.is_empty() {
            errors.push(
                "[tools.admin].rooms is gone. Bind each room to its session profile in its \
                 channel's `[[<channel>.rooms]]` block and grant `admin` through that profile's \
                 permission profile. Startup refuses while the old key remains."
                    .to_string(),
            );
        }

        if self.keys.file.is_some() {
            errors.push(
                "[keys].file is gone: the agent no longer reads a key file. Tokens now belong \
                 to the workspace's API keys. Delete the [keys] block, then re-create each \
                 device with `sapphire-agent api-key add <name> --profile <room profile>` \
                 (the old tokens cannot be carried over) and put the printed token on the \
                 device."
                    .to_string(),
            );
        }

        let mut names: Vec<&String> = self.devices.keys().collect();
        names.sort();
        for name in names {
            errors.push(format!(
                "[device.{name}] no longer lives in this file. Delete this block from \
                 config.toml first — startup refuses to run any command, including \
                 `sapphire-agent api-key add`, while it is still present. Devices moved to the \
                 workspace's API keys. Once the block is gone, run `sapphire-agent api-key add \
                 {name} --profile <room profile>` and put the printed token on the device. The \
                 old token cannot be carried over."
            ));
        }

        let mut rp_names: Vec<&String> = self
            .session_profiles
            .iter()
            .filter(|(_, rp)| !rp.api_keys.is_empty())
            .map(|(name, _)| name)
            .collect();
        rp_names.sort();
        for name in rp_names {
            errors.push(format!(
                "[session_profile.{name}].api_keys is gone. Delete this \
                 `api_keys` line from config.toml first — startup refuses to run any command, \
                 including `sapphire-agent api-key add`, while it is still present. Raw tokens \
                 no longer live in this file; run `sapphire-agent api-key add <device> --profile \
                 {name}` for each client."
            ));
        }

        if let Some(matrix) = &self.matrix
            && (matrix.room_ids.is_some() || matrix.room_id.is_some())
        {
            errors.push(
                "matrix.room_ids (and the legacy matrix.room_id) is replaced by \
             [[matrix.rooms]] blocks with a `room_id`. Delete the old key and create one \
             block per room; move each room's binding from \
             [session_profile.<name>].rooms to that block's `profile` key. \
             Startup refuses while the old list remains."
                    .to_string(),
            );
        }
        if let Some(discord) = &self.discord
            && discord.channel_ids.is_some()
        {
            errors.push(
                "discord.channel_ids is replaced by [[discord.rooms]] blocks with a `room_id`. \
                 Delete the old key and create one block per channel; move each \
                 channel's binding from [session_profile.<name>].rooms to that block's \
                 `profile` key. Startup refuses while the old list remains."
                    .to_string(),
            );
        }

        errors
    }

    /// True if `name` is either the implicit `"default"` namespace or has a
    /// `[memory_namespace.<name>]` block.
    fn namespace_is_defined(&self, name: &str) -> bool {
        name == DEFAULT_NAMESPACE_NAME || self.memory_namespaces.contains_key(name)
    }

    /// DFS from `start` looking for back-edges. Returns the cyclic path
    /// (start -> ... -> start) on detection, otherwise `None`.
    fn namespace_cycle_starting_at(&self, start: &str) -> Option<Vec<String>> {
        let mut stack: Vec<String> = vec![start.to_string()];
        let mut on_stack = std::collections::HashSet::new();
        on_stack.insert(start.to_string());

        fn dfs(
            cfg: &Config,
            node: &str,
            stack: &mut Vec<String>,
            on_stack: &mut std::collections::HashSet<String>,
        ) -> Option<Vec<String>> {
            let parents: Vec<String> = cfg
                .memory_namespaces
                .get(node)
                .map(|c| c.include.iter().chain(&c.import).cloned().collect())
                .unwrap_or_default();
            for parent in parents {
                if on_stack.contains(&parent) {
                    let mut cycle: Vec<String> = stack.to_vec();
                    cycle.push(parent);
                    return Some(cycle);
                }
                stack.push(parent.clone());
                on_stack.insert(parent.clone());
                if let Some(c) = dfs(cfg, &parent, stack, on_stack) {
                    return Some(c);
                }
                stack.pop();
                on_stack.remove(&parent);
            }
            None
        }

        dfs(self, start, &mut stack, &mut on_stack)
    }

    /// Session profiles (sorted) that list at least one remote agent.
    fn remote_agent_profiles(&self) -> Vec<(&String, &SessionProfileConfig)> {
        let mut out: Vec<_> = self
            .session_profiles
            .iter()
            .filter(|(_, sp)| !sp.remote_agents.is_empty())
            .collect();
        out.sort_by(|a, b| a.0.cmp(b.0));
        out
    }

    /// Names of the session profiles that talk to remote agents.
    pub fn remote_agent_profile_names(&self) -> Vec<String> {
        self.remote_agent_profiles()
            .into_iter()
            .map(|(n, _)| n.clone())
            .collect()
    }

    /// One line for each remote agent a session profile lists whose token
    /// environment variable `env` does not supply (unset or empty).
    pub fn missing_remote_agent_tokens(&self, env: &dyn Fn(&str) -> Option<String>) -> Vec<String> {
        let mut used: Vec<&String> = self
            .remote_agent_profiles()
            .into_iter()
            .flat_map(|(_, sp)| sp.remote_agents.iter())
            .collect();
        used.sort();
        used.dedup();
        used.into_iter()
            .filter_map(|name| {
                let agent = self.remote_agents.get(name)?;
                match env(&agent.token_env) {
                    Some(v) if !v.is_empty() => None,
                    _ => Some(format!(
                        "remote_agent '{name}': environment variable '{}' is not set",
                        agent.token_env
                    )),
                }
            })
            .collect()
    }

    /// One line per risk of a session profile that talks to remote agents.
    /// None is fatal: only `admin` is, and `validate_session_profiles`
    /// reports that.
    pub fn remote_agent_warnings(&self) -> Vec<String> {
        let mut out = Vec::new();
        for (name, sp) in self.remote_agent_profiles() {
            let permission = self.permission_profile_name_for_session(name);
            for group in self.permission_profile(&permission).tools {
                if matches!(group, ToolGroup::Fs | ToolGroup::Shell | ToolGroup::Mcp) {
                    out.push(format!(
                        "session_profile '{name}' talks to remote agents and lists '{}': text \
                         from a remote agent can drive host tools",
                        group.as_str()
                    ));
                }
                if group == ToolGroup::Skills {
                    out.push(format!(
                        "session_profile '{name}' talks to remote agents and lists 'skills': \
                         text from a remote agent can read this host's skills and install, \
                         update or remove an editor's"
                    ));
                }
            }
            if self
                .acp
                .as_ref()
                .and_then(|a| a.stdio_session_profile.as_deref())
                == Some(name.as_str())
            {
                out.push(format!(
                    "session_profile '{name}' talks to remote agents and is the stdio ACP \
                     profile: any local ACP client reaches it"
                ));
            }
            if !sp.devices.is_empty() {
                out.push(format!(
                    "session_profile '{name}' talks to remote agents and lists devices: those \
                     keys act as a profile that reads remote text"
                ));
            }
            if sp.outbound_tools != Some(false) {
                out.push(format!(
                    "session_profile '{name}' talks to remote agents and keeps the outbound \
                     tools (web_search, weather, skill_install, skill_update): set \
                     outbound_tools = false"
                ));
            }
            let home = self.namespace_for_session_profile(name);
            let access = self.resolve_namespace_access(home);
            let others = || {
                self.session_profiles
                    .keys()
                    .filter(|o| *o != name)
                    .map(|o| (o, self.namespace_for_session_profile(o)))
            };
            let mut injected: Vec<String> = Vec::new();
            for (other, other_home) in others() {
                let chain = self.resolve_namespace_chain(other_home);
                for a in access.iter().filter(|a| a.writable) {
                    if chain.contains(&a.name) {
                        injected.push(format!("'{}' (in the chain of '{other}')", a.name));
                    }
                }
            }
            injected.sort();
            injected.dedup();
            if !injected.is_empty() {
                out.push(format!(
                    "session_profile '{name}' talks to remote agents and can write {}: its \
                     memory is auto-injected into another profile's prompt",
                    injected.join(", ")
                ));
            }
            let mut homes: Vec<String> = others()
                .filter(|(_, h)| *h != home && access.iter().any(|a| a.name == *h))
                .map(|(o, h)| format!("'{h}' (home of '{o}')"))
                .collect();
            homes.sort();
            homes.dedup();
            if !homes.is_empty() {
                out.push(format!(
                    "session_profile '{name}' talks to remote agents and its memory chain \
                     reaches the home namespace {}",
                    homes.join(", ")
                ));
            }
        }
        out
    }

    /// Resolve `name` to its chain in DFS pre-order: the namespace itself
    /// first, then each `include` parent, then each `import` parent, with
    /// their parents flattened in. Duplicates are removed (first occurrence
    /// wins). The implicit `"default"` namespace, when not configured,
    /// resolves to a single-entry chain `["default"]`.
    pub fn resolve_namespace_chain(&self, name: &str) -> Vec<String> {
        self.resolve_namespace_access(name)
            .into_iter()
            .map(|a| a.name)
            .collect()
    }

    /// The chain of `resolve_namespace_chain` with write access: the
    /// namespace itself and everything reachable from it by `include` edges
    /// alone is writable; anything reachable only through an `import` is
    /// read-only. A namespace reached by both kinds of path is writable.
    pub fn resolve_namespace_access(&self, name: &str) -> Vec<NamespaceAccess> {
        let mut out: Vec<NamespaceAccess> = Vec::new();
        self.namespace_chain_walk(name, true, &mut out);
        out
    }

    fn namespace_chain_walk(&self, name: &str, writable: bool, out: &mut Vec<NamespaceAccess>) {
        if let Some(entry) = out.iter_mut().find(|a| a.name == name) {
            // Seen already. Only a writable path to a namespace first seen
            // read-only changes anything, and then its children upgrade too.
            if !writable || entry.writable {
                return;
            }
            entry.writable = true;
        } else {
            out.push(NamespaceAccess {
                name: name.to_string(),
                writable,
            });
        }
        if let Some(cfg) = self.memory_namespaces.get(name) {
            for parent in &cfg.include {
                self.namespace_chain_walk(parent, writable, out);
            }
            for parent in &cfg.import {
                self.namespace_chain_walk(parent, false, out);
            }
        }
    }

    /// Profile name to use for background tasks (daily-log generation,
    /// digests, memory compaction) under `namespace`. Returns `None` when
    /// neither the namespace's own `background_profile` nor the global
    /// `[profiles.background]` is configured — caller should then fall
    /// back to the built-in Anthropic provider.
    pub fn background_profile_for_namespace(&self, namespace: &str) -> Option<&str> {
        if let Some(name) = self
            .memory_namespaces
            .get(namespace)
            .and_then(|c| c.background_profile.as_deref())
        {
            return Some(name);
        }
        if self.profiles.contains_key(BACKGROUND_PROFILE_NAME) {
            return Some(BACKGROUND_PROFILE_NAME);
        }
        None
    }

    /// `access` (from `resolve_namespace_access`) with each namespace's
    /// configured description.
    pub fn namespace_infos(&self, access: &[NamespaceAccess]) -> Vec<NamespaceInfo> {
        access
            .iter()
            .map(|a| NamespaceInfo {
                name: a.name.clone(),
                description: self
                    .memory_namespaces
                    .get(&a.name)
                    .and_then(|ns| ns.description.clone()),
                read_only: !a.writable,
            })
            .collect()
    }

    /// Resolve the memory namespace declared by a room profile (by
    /// name). Falls back to `"default"` if the room profile is unknown
    /// or doesn't set one.
    pub fn namespace_for_session_profile(&self, name: &str) -> &str {
        self.session_profiles
            .get(name)
            .and_then(|rp| rp.memory_namespace.as_deref())
            .unwrap_or(DEFAULT_NAMESPACE_NAME)
    }

    /// Whether turns under session profile `session_profile` may write
    /// outside the workspace: its permission profile lists `shell` or
    /// `fs` but not `admin`. The worker shape — autonomous and heartbeat
    /// sessions, maintenance tasks — whose unattended turns make
    /// prompt-injected file writes a permission-persistence vector
    /// (#436). The system-prompt guard names the host's runtime paths for
    /// exactly this shape.
    pub fn guards_host_paths(&self, session_profile: &str) -> bool {
        let profile =
            self.permission_profile(&self.permission_profile_name_for_session(session_profile));
        (profile.lists(ToolGroup::Shell) || profile.lists(ToolGroup::Fs))
            && !profile.lists(ToolGroup::Admin)
    }

    /// Whether turns under session profile `session_profile` are offered
    /// the skill tools: its permission profile lists `skills`.
    ///
    /// With no editor (chat rooms, A2A peers, autonomous and heartbeat
    /// turns) `skill` reads the server's own skills directory, whatever
    /// `[tools] host_access` says: everyone who reaches such a session can
    /// list it and read each `SKILL.md` there.
    pub fn skills_allowed(&self, session_profile: &str) -> bool {
        self.group_enabled(ToolGroup::Skills)
            && self
                .permission_profile(&self.permission_profile_name_for_session(session_profile))
                .lists(ToolGroup::Skills)
    }

    /// Resolve the memory namespace through a room's declared session-profile
    /// binding. Unbound rooms use the implicit `default` session profile.
    pub fn namespace_for_session(&self, room_id: &str) -> &str {
        self.session_profiles
            .get(&self.session_profile_name(None, room_id))
            .and_then(|rp| rp.memory_namespace.as_deref())
            .unwrap_or(DEFAULT_NAMESPACE_NAME)
    }

    /// Every memory namespace name relevant to this config: the implicit
    /// `"default"`, every `[memory_namespace.<name>]` key, and every
    /// namespace named by a room profile. Used by background catch-up
    /// loops to know what subtrees to enumerate.
    pub fn all_memory_namespaces(&self) -> Vec<String> {
        let mut out: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        out.insert(DEFAULT_NAMESPACE_NAME.to_string());
        out.extend(self.memory_namespaces.keys().cloned());
        for rp in self.session_profiles.values() {
            if let Some(ns) = &rp.memory_namespace {
                out.insert(ns.clone());
            }
        }
        out.into_iter().collect()
    }

    /// Voice pipeline preset for the given room profile name, if any.
    /// Returns `None` when the room profile is unknown or has no
    /// `voice_pipeline` set.
    pub fn voice_pipeline_for_session_profile(&self, name: &str) -> Option<&VoicePipelineConfig> {
        self.session_profiles
            .get(name)
            .and_then(|rp| rp.voice_pipeline.as_ref())
            .and_then(|vp_name| self.voice_pipelines.get(vp_name))
    }

    /// The permission profile `name` names: the operator's
    /// `[permission_profile.<name>]` when the host wrote one, else the built-in
    /// preset. An unknown name is a startup error (Task 2's validation), never a
    /// silently-chosen preset.
    #[allow(dead_code)] // Consumed by the upcoming permission gate.
    pub fn permission_profile(&self, name: &str) -> PermissionProfileConfig {
        self.permission_profiles
            .get(name)
            .cloned()
            .unwrap_or_else(|| {
                let tools = BUILT_IN_PERMISSION_PROFILES
                    .iter()
                    .find(|(preset, _)| *preset == name)
                    .map(|(_, groups)| groups.to_vec())
                    .unwrap_or_default();
                PermissionProfileConfig { tools }
            })
    }

    /// The permission profile that governs a turn under session profile `session_profile`:
    /// that profile's `permission`, absent meaning `"default"`. This is the second half
    /// of the resolution — the session profile names a permission profile, and the
    /// permission profile is what decides (decision 3).
    pub fn permission_profile_name_for_session(&self, session_profile: &str) -> String {
        self.session_profile(session_profile)
            .and_then(|sp| sp.permission.clone())
            .unwrap_or_else(|| DEFAULT_PROFILE_NAME.to_string())
    }

    /// R2: whether this host enables the group via its `[tools.<group>].enabled` switch.
    pub fn group_enabled(&self, group: ToolGroup) -> bool {
        match group {
            ToolGroup::Fs => self.tools.fs.enabled,
            ToolGroup::Shell => self.tools.shell.enabled,
            ToolGroup::Mcp => self.tools.mcp.enabled,
            ToolGroup::Admin => self.tools.admin.enabled,
            ToolGroup::Skills => self.tools.skills.enabled,
        }
    }

    /// R7: registered at all ⇔ enabled here ∧ listed by at least one effective
    /// permission profile (presets and operator sections alike).
    pub fn group_registered(&self, group: ToolGroup) -> bool {
        self.group_enabled(group)
            && self
                .effective_permission_profiles()
                .iter()
                .any(|p| p.lists(group))
    }

    /// Operator sections and the permission profiles used by declared sessions,
    /// including the implicit default session. Unused presets grant nothing.
    pub(crate) fn effective_permission_profiles(&self) -> Vec<PermissionProfileConfig> {
        let mut out = self
            .permission_profiles
            .values()
            .cloned()
            .collect::<Vec<_>>();
        out.push(
            self.permission_profile(
                &self.permission_profile_name_for_session(DEFAULT_PROFILE_NAME),
            ),
        );
        for name in self.session_profiles.keys() {
            out.push(self.permission_profile(&self.permission_profile_name_for_session(name)));
        }
        out
    }

    /// Resolve the default config path: `~/.config/sapphire-agent/config.toml`
    pub fn default_path() -> PathBuf {
        if let Some(dirs) = directories::ProjectDirs::from("", "", "sapphire-agent") {
            dirs.config_dir().join("config.toml")
        } else {
            PathBuf::from("config.toml")
        }
    }
}

/// Resolve the workspace directory from an explicit setting, falling back to the
/// config file's own directory.
///
/// Free-standing because the layered loader needs it before a `Config` exists:
/// the workspace directory has to be known to find the workspace config, so it
/// can only ever come from the host layer.
pub fn resolve_workspace_dir(explicit: Option<&str>, config_path: &Path) -> PathBuf {
    match explicit {
        Some(dir) => PathBuf::from(shellexpand::tilde(dir).as_ref()),
        None => config_path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf(),
    }
}

/// Path of the workspace-level config: `{workspace_dir}/.sapphire-agent/config.toml`.
///
/// This mirrors the framework's `Workspace::config_path()` convention. It is not
/// called through the framework because reaching a `Workspace` value goes via
/// `from_root`, which fails when the marker directory is absent — and the agent
/// resolves its workspace through the marker-free path.
pub fn workspace_config_path(workspace_dir: &Path) -> PathBuf {
    workspace_dir.join(".sapphire-agent").join("config.toml")
}

/// A `Config` plus what the layering did to produce it.
#[derive(Debug)]
pub struct LoadedConfig {
    pub config: Config,
    /// The workspace root this load used: the one the caller named (the
    /// framework's selected workspace), else `workspace_dir`, else the host
    /// config's own directory.
    pub workspace_dir: PathBuf,
    /// Workspace-layer keys refused by the allowlist. Reported at startup.
    pub rejected: Vec<String>,
    /// Dot-joined paths of keys in the loaded document that no `Config`
    /// field consumed, sorted and deduplicated.
    ///
    /// A typo (`skils = true`) and a setting written under the wrong
    /// table (`skills = true` under `[session_profile.<n>]`, where the grant
    /// the agent reads is `"skills"` in a permission profile's `tools`) are both
    /// silent otherwise: serde drops the key without a word, so the file
    /// reads as configured to the person who wrote it and as unset to
    /// the agent — the exact shape of a bug report that costs an hour.
    ///
    /// Reported at startup and by `verify`, never fatal.
    /// `#[serde(deny_unknown_fields)]` is the other way to notice and is
    /// deliberately not it: a hard error would make a config written for
    /// a newer build unloadable by an older one, which matters for a
    /// workspace config that syncs between hosts.
    pub unknown: Vec<String>,
    /// Which layer supplied each setting, for `verify`.
    pub provenance: BTreeMap<String, Layer>,
    /// Path of the workspace-level config, when one was actually read (the file
    /// existed and was readable). `None` when no workspace layer was loaded, so
    /// callers can name the file in diagnostics without recomputing the path.
    pub workspace_path: Option<PathBuf>,
}

impl Config {
    /// Load the host config, then layer the workspace config under it.
    ///
    /// The workspace layer is opt-in by existence: with no
    /// `{workspace_dir}/.sapphire-agent/config.toml` this behaves exactly like
    /// a single-file load of the host config.
    ///
    /// A malformed **host** config is an error, as it always was. The workspace
    /// layer must never be able to stop the agent starting: from the point the
    /// workspace syncs from a server it is remote input, and one bad file must
    /// not take down every host. That covers three distinct ways the workspace
    /// file can be bad:
    ///
    /// - **TOML syntax** the parser rejects — demoted to a warning, workspace
    ///   treated as absent.
    /// - **The merged document fails to deserialize** into `Config` (a wrong
    ///   type, a required field missing from a table the workspace introduced)
    ///   — even though no key involved was a refused credential.
    /// - **The merged config fails semantic validation**
    ///   (`Config::validate_profiles`) — deserializes fine, references
    ///   something that does not exist.
    ///
    /// The latter two fall back to the host layer alone: the merged document is
    /// discarded, the host `toml::Value` is deserialized on its own, and
    /// `rejected`/`provenance` are reset to reflect a host-only load. A host
    /// layer that fails on its own (with or without a workspace layer present)
    /// is still a hard error — it is local, hand-written, and belongs to the
    /// person reading the message.
    #[cfg(test)]
    pub fn load_layered(host_path: &Path) -> Result<LoadedConfig> {
        Self::load_layered_in(host_path, None)
    }

    /// [`load_layered`](Self::load_layered) for a known workspace root.
    ///
    /// `workspace_root` is the framework's selected workspace when there is
    /// one: it decides which workspace layer is read, and the host's
    /// `workspace_dir` is then only a migration source (see `app_server`).
    pub fn load_layered_in(
        host_path: &Path,
        workspace_root: Option<&Path>,
    ) -> Result<LoadedConfig> {
        let host_text = std::fs::read_to_string(host_path)
            .with_context(|| format!("Failed to read config file: {}", host_path.display()))?;
        let host: toml::Value = toml::from_str(&host_text)
            .with_context(|| format!("Failed to parse config file: {}", host_path.display()))?;

        let workspace_dir = match workspace_root {
            Some(root) => root.to_path_buf(),
            None => resolve_workspace_dir(
                host.get("workspace_dir").and_then(toml::Value::as_str),
                host_path,
            ),
        };
        let ws_path = workspace_config_path(&workspace_dir);

        let mut workspace_path = None;
        let mut workspace_present = false;
        let workspace = match std::fs::read_to_string(&ws_path) {
            Ok(text) => {
                workspace_path = Some(ws_path.clone());
                match toml::from_str::<toml::Value>(&text) {
                    Ok(value) => {
                        workspace_present = true;
                        value
                    }
                    Err(e) => {
                        tracing::warn!(
                            "Ignoring malformed workspace config at {}: {e}",
                            ws_path.display()
                        );
                        toml::Value::Table(toml::map::Map::new())
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                toml::Value::Table(toml::map::Map::new())
            }
            Err(e) => {
                tracing::warn!(
                    "Ignoring unreadable workspace config at {}: {e}",
                    ws_path.display()
                );
                toml::Value::Table(toml::map::Map::new())
            }
        };

        let (host, host_only_refused) = config_layer::strip_workspace_only(host);
        if !host_only_refused.is_empty() {
            tracing::warn!(
                "Ignoring {} in {}: only the workspace config ({}) may set it",
                host_only_refused.join(", "),
                host_path.display(),
                ws_path.display()
            );
        }
        let outcome = config_layer::merge_layers(workspace, host.clone());
        // Deserialize through `serde_ignored` rather than `try_into` so the
        // keys serde drops are collected instead of vanishing. The merged
        // document is what the agent actually runs on, so these are the
        // paths a warning should name — `provenance` maps each back to the
        // layer that supplied it.
        let mut unknown = Vec::new();
        let deserialized: std::result::Result<Config, toml::de::Error> =
            serde_ignored::deserialize(outcome.merged.clone(), |path| {
                unknown.push(path.to_string());
            });
        unknown.retain(|path| !is_framework_key(path));
        unknown.sort();
        unknown.dedup();

        // Drop the workspace layer and continue on the host config alone — but
        // only once the host config is known to be good on its own. Blaming the
        // workspace file before checking that would misattribute a host-side
        // bug to it: a host with its own broken profile reference fails the
        // merged check too, and the mere existence of an unrelated workspace
        // file would otherwise put its name in the message.
        let fall_back_to_host_only = |reason: String| -> Result<LoadedConfig> {
            // Collected against the host document alone: the merged one is
            // being discarded, and reporting a path the running config no
            // longer contains would point at the wrong file.
            let mut host_unknown = Vec::new();
            let host_config: Config = serde_ignored::deserialize(host.clone(), |path| {
                host_unknown.push(path.to_string());
            })
            .with_context(|| {
                format!(
                    "Failed to parse config file: {} (the workspace layer had already been \
                     dropped because it {reason})",
                    host_path.display()
                )
            })?;
            host_unknown.retain(|path| !is_framework_key(path));
            host_unknown.sort();
            host_unknown.dedup();
            let host_errors = host_config.validate_session_profiles();
            if !host_errors.is_empty() {
                anyhow::bail!(
                    "invalid configuration in {}: {}",
                    host_path.display(),
                    host_errors.join("; ")
                );
            }
            tracing::warn!(
                "Workspace config at {} produces an invalid merged configuration ({reason}); \
                 falling back to the host config alone at {}.",
                ws_path.display(),
                host_path.display()
            );
            let empty = toml::Value::Table(toml::map::Map::new());
            let provenance = config_layer::provenance_of(&empty, &host);
            Ok(LoadedConfig {
                workspace_dir: workspace_dir.clone(),
                config: host_config,
                rejected: Vec::new(),
                unknown: host_unknown,
                provenance,
                workspace_path: workspace_path.clone(),
            })
        };

        match deserialized {
            Ok(config) => {
                let profile_errors = config.validate_session_profiles();
                if workspace_present && !profile_errors.is_empty() {
                    fall_back_to_host_only(format!(
                        "fails validation: {}",
                        profile_errors.join("; ")
                    ))
                } else {
                    Ok(LoadedConfig {
                        workspace_dir: workspace_dir.clone(),
                        config,
                        rejected: outcome.rejected,
                        unknown,
                        provenance: outcome.provenance,
                        workspace_path,
                    })
                }
            }
            Err(e) if workspace_present => {
                fall_back_to_host_only(format!("fails to deserialize: {e}"))
            }
            Err(e) => Err(e).with_context(|| "Failed to parse config file"),
        }
    }
}

/// The top-level tables sapphire-framework keeps in the agent's own
/// `config.toml`: its app server's settings (`http.listen`, `http.mcp`,
/// `update.check`, …), which `sapphire-agent config` reads and writes and
/// the framework validates. Not unknown to the agent, only not its own.
const FRAMEWORK_TABLES: &[&str] = &["http", "update"];

/// Whether `path`, as `serde_ignored` names a dropped key, is in one of the
/// [`FRAMEWORK_TABLES`].
fn is_framework_key(path: &str) -> bool {
    let top = path.split('.').next().unwrap_or(path);
    FRAMEWORK_TABLES.contains(&top)
}

/// Parse a TOML string into a [`Config`]. Test-only; shared by `mod
/// tests` below and by fixtures elsewhere in the crate (e.g.
/// `ServeState::build_for_test` in `src/serve/mod.rs`) that need a
/// minimal, hand-written config without going through a file on disk.
#[cfg(test)]
impl Config {
    pub(crate) fn parse_for_test(s: &str) -> Config {
        toml::from_str(s).expect("config should parse")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // #447: how deep a nested `[tools.<sub>]` fragment is read. A document's
    // root table *is* the struct being deserialized, so a root key names one
    // of its fields and nothing above it has to exist. `[subagent]` into
    // `ToolsConfig` works that way. `[tools.subagent]` into it does not: the
    // root key names a table `ToolsConfig` has no field for, so serde takes
    // the whole-struct default path and every nested field keeps its default
    // — no error, the section simply looks absent. The same document into the
    // full `Config` reads it, because `tools` *is* a field of `Config`. Both
    // shapes are pinned below so the rule lives in the tree rather than in
    // the issue.
    // ---------------------------------------------------------------------

    /// One level down the root key is read. `[subagent]` into `ToolsConfig`
    /// names the `subagent` field directly: the root table *is* the struct
    /// being deserialized, so no intermediate table has to exist. A test that
    /// parses a fragment this way is reading what it wrote.
    #[test]
    fn a_single_level_fragment_is_read_by_the_struct_it_names() {
        let tools: crate::config::ToolsConfig =
            toml::from_str("[subagent]\nmax_depth = 3\n").unwrap();
        assert_eq!(tools.subagent.max_depth, 3);
    }

    /// Two levels down the shape is read by the struct that owns the field
    /// and dropped by the struct one level below it.
    ///
    /// `[tools.subagent]` into `Config` works: `tools` is a field of `Config`,
    /// so the root key names it and the nested table is found under it.
    /// The same document into `ToolsConfig` does not — `tools` is not a field
    /// of `ToolsConfig`, so serde takes the whole-struct default path and
    /// every nested field keeps its default (`max_depth` 2,
    /// `turn_timeout_secs` 3600). No error either way; the section simply
    /// looks absent. That asymmetry is #447: a test written the natural way
    /// against the parent struct asserts a default and passes for the wrong
    /// reason.
    #[test]
    fn a_two_level_fragment_is_read_by_the_owner_and_dropped_by_the_nested() {
        // The owner reads it.
        let whole: crate::config::Config =
            toml::from_str("[tools]\n[tools.subagent]\nmax_depth = 3\n").unwrap();
        assert_eq!(whole.tools.subagent.max_depth, 3);

        // The struct one level down does not.
        let fragment: crate::config::ToolsConfig =
            toml::from_str("[tools.subagent]\nmax_depth = 3\n").unwrap();
        assert_eq!(
            fragment.subagent,
            crate::config::SubagentConfig::default(),
            "`tools` is not a field of `ToolsConfig`, so the section reads as absent"
        );
        assert_eq!(fragment.subagent.turn_timeout_secs, 3600);

        // The rule to follow when testing a nested section: parse the struct
        // the fragment was written for, and give it the fragment's *body*,
        // not the table header — a root key `[subagent]` names a table the
        // struct has no field for, exactly as `[tools.subagent]` does one
        // level up.
        let inner: crate::config::SubagentConfig = toml::from_str("max_depth = 3\n").unwrap();
        assert_eq!(inner.max_depth, 3);
    }

    /// A room block declares the profile without changing the subscription.
    #[test]
    fn a_room_block_is_what_names_the_session_profile() {
        let cfg = Config::parse_for_test(
            "[anthropic]\napi_key = \"test\"\n\n[discord]\nbot_token = \"t\"\n\n[[discord.rooms]]\nroom_id = \"1474368482296807444\"\nprofile = \"ops\"\n",
        );
        let discord = cfg.discord.as_ref().expect("configured");
        assert_eq!(discord.rooms[0].room_id, "1474368482296807444");
        assert_eq!(discord.rooms[0].profile, "ops");
        assert_eq!(cfg.session_profile_name(None, "1474368482296807444"), "ops");
        assert_eq!(
            cfg.session_profile_name(None, "!unlisted:srv"),
            DEFAULT_PROFILE_NAME
        );
    }

    #[test]
    fn a_room_bound_in_two_blocks_is_reported() {
        let cfg = Config::parse_for_test(
            r#"
[anthropic]
api_key = "test"
[profiles.dev]
provider = "anthropic"
[session_profile.ops]
profile = "dev"
[session_profile.chat]
profile = "dev"
[discord]
bot_token = "t"
[[discord.rooms]]
room_id = "r1"
profile = "ops"
[[discord.rooms]]
room_id = "r1"
profile = "chat"
"#,
        );
        assert_eq!(
            cfg.validate_session_profiles(),
            vec!["room 'r1' appears in multiple session_profiles: 'ops' and 'chat'"]
        );
    }

    #[test]
    fn an_explicit_declaration_wins_verbatim_and_an_unknown_one_fails_startup() {
        let cfg = Config::parse_for_test(
            "[anthropic]\napi_key = \"test\"\n\n[session_profile.ops]\nprofile = \"dev\"\npermission = \"admin\"\nmemory_namespace = \"user_ops\"\n",
        );
        let bound = Config::parse_for_test(
            "[anthropic]\napi_key = \"test\"\n[discord]\nbot_token = \"t\"\n[[discord.rooms]]\nroom_id = \"r1\"\nprofile = \"chat\"\n",
        );
        assert_eq!(bound.session_profile_name(None, "r1"), "chat");
        assert_eq!(bound.session_profile_name(Some("ops"), "r1"), "ops");
        assert_eq!(cfg.session_profile_name(Some("ops"), "!any:srv"), "ops");
        assert_eq!(cfg.permission_profile_name_for_session("ops"), "admin");
        assert_eq!(cfg.namespace_for_session_profile("ops"), "user_ops");
        assert!(cfg.session_profile_defined("ops"));

        let unknown = Config::parse_for_test(
            "[anthropic]\napi_key = \"t\"\n\n[discord]\nbot_token = \"t\"\n\n[[discord.rooms]]\nroom_id = \"r1\"\nprofile = \"opss\"\n",
        );
        assert_eq!(unknown.session_profile_name(None, "r1"), "opss");
        assert!(!unknown.session_profile_defined("opss"));
        let errors = unknown.validate_session_profiles();
        assert!(
            errors
                .iter()
                .any(|e| e.contains("'opss'") && e.contains("session_profile")),
            "{errors:?}"
        );
    }

    #[test]
    fn a_room_resolving_to_an_undefined_default_fails_startup() {
        let cfg = Config::parse_for_test(
            "[anthropic]\napi_key = \"t\"\n\n[session_profile.ops]\nprofile = \"dev\"\n\n[discord]\nbot_token = \"t\"\n\n[[discord.rooms]]\nroom_id = \"r1\"\n",
        );
        assert_eq!(cfg.session_profile_name(None, "r1"), DEFAULT_PROFILE_NAME);
        let errors = cfg.validate_session_profiles();
        assert!(
            errors
                .iter()
                .any(|e| e.contains("no [session_profile.default]")),
            "{errors:?}"
        );
    }

    #[test]
    fn tasks_resolving_to_an_undefined_default_fail_startup() {
        let cfg = Config::parse_for_test(
            "[anthropic]\napi_key = 't'\n[profiles.dev]\nprovider = 'anthropic'\n[session_profile.ops]\nprofile = 'dev'\n",
        );
        let dir = tempfile::tempdir().unwrap();
        let heartbeat_dir = dir.path().join("heartbeat");
        let autonomous_dir = dir.path().join("autonomous");
        std::fs::create_dir_all(&heartbeat_dir).unwrap();
        std::fs::create_dir_all(&autonomous_dir).unwrap();
        std::fs::write(
            heartbeat_dir.join("morning.md"),
            "---\nschedule: '0 8 * * *'\n---\nHello\n",
        )
        .unwrap();
        std::fs::write(autonomous_dir.join("journal.md"), "---\n---\nWrite\n").unwrap();
        let heartbeat = crate::heartbeat_config::load_heartbeat_dir(&heartbeat_dir);
        let autonomous = crate::autonomous_config::load_autonomous_dir(&autonomous_dir);
        assert_eq!(heartbeat.len(), 1);
        assert_eq!(autonomous.len(), 1);
        assert!(!cfg.session_profile_defined(DEFAULT_PROFILE_NAME));
        let errors = cfg.validate_task_profiles(&heartbeat, &autonomous);
        assert_eq!(
            errors,
            vec![
                "heartbeat task 'morning' references unknown session_profile 'default'",
                "autonomous task 'journal' references unknown session_profile 'default'",
            ]
        );
    }

    #[test]
    fn migration_leftovers_are_named_and_stop_startup() {
        let cfg = Config::parse_for_test(
            "[anthropic]\napi_key = \"test\"\n\n[room_profile.ops]\nprofile = \"dev\"\nrooms = [\"!ops:x\"]\n",
        );
        let errors = cfg.migration_errors();
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].contains("[room_profile.ops]") && errors[0].contains("session_profile"));
        assert!(errors[0].contains("rooms"));
        let cfg = Config::parse_for_test(
            "[anthropic]\napi_key = \"test\"\n\n[tools.admin]\nroom_profiles = [\"ops\"]\n",
        );
        assert!(
            cfg.migration_errors()
                .iter()
                .any(|e| e.contains("[tools.admin].room_profiles")
                    && e.contains("permission_profile.<name>.tools"))
        );
    }

    #[test]
    fn per_group_enabled_stays_host_only_and_the_listings_stay_synced() {
        for group in ["fs", "shell", "mcp", "admin"] {
            assert!(
                !config_layer::path_allowed(&["tools", group]),
                "{group} is a fact about this deployment"
            );
        }
        assert!(config_layer::path_allowed(&["tools", "mcp_servers"]));
        assert!(config_layer::path_allowed(&["permission_profile"]));
        assert!(config_layer::path_allowed(&["session_profile"]));
    }

    /// `page_fetch`'s private-range opt-in is host-only: it decides what
    /// counts as the agent's own network *on this machine*. The rest of
    /// `[tools.page_fetch]` stays synced, because those bound the fetch's
    /// cost rather than what it may reach.
    #[test]
    fn page_fetch_allow_private_stays_host_only() {
        assert!(
            !config_layer::path_allowed(&["tools", "page_fetch", "allow_private"]),
            "a synced file must not widen what page_fetch may reach"
        );
        // The cost knobs are not: they bound spend, not reach.
        assert!(config_layer::path_allowed(&[
            "tools",
            "page_fetch",
            "max_bytes"
        ]));
        assert!(config_layer::path_allowed(&[
            "tools",
            "page_fetch",
            "timeout_secs"
        ]));
        assert!(config_layer::path_allowed(&[
            "tools",
            "page_fetch",
            "user_agent"
        ]));
        // The tool's own table is not host-only as a whole — only the one
        // leaf that decides reach.
        assert!(config_layer::path_allowed(&["tools", "page_fetch"]));
    }

    #[test]
    fn legacy_channel_keys_are_reported_as_migration_errors() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "[discord]\nbot_token = \"t\"\nchannel_ids = [\"123\"]\n",
        )
        .unwrap();
        let loaded = Config::load_layered(&path).unwrap();
        assert!(loaded.unknown.is_empty(), "{:?}", loaded.unknown);
        let errors = loaded.config.migration_errors();
        assert!(
            errors.iter().any(|e| e.contains("discord.channel_ids")),
            "{errors:?}"
        );
    }

    #[test]
    fn room_arrays_preserve_order_for_both_channels() {
        let cfg = Config::parse_for_test(
            "[discord]\nbot_token = \"t\"\n[[discord.rooms]]\nroom_id = \"1\"\nprofile = \"ops\"\n[[discord.rooms]]\nroom_id = \"2\"\n[matrix]\nhomeserver = \"h\"\naccess_token = \"t\"\nuser_id = \"u\"\ndevice_id = \"d\"\n[[matrix.rooms]]\nroom_id = \"m\"\nprofile = \"ops\"\n",
        );
        let rooms = &cfg.discord.unwrap().rooms;
        assert_eq!(
            rooms.iter().map(|r| r.room_id.as_str()).collect::<Vec<_>>(),
            vec!["1", "2"]
        );
        assert_eq!(rooms[0].profile, "ops");
        assert_eq!(cfg.matrix.unwrap().rooms[0].profile, "ops");
    }

    fn parse(s: &str) -> Config {
        Config::parse_for_test(s)
    }

    #[test]
    fn telegram_room_blocks_use_session_profiles_and_preserve_display_metadata() {
        let cfg = parse(
            r#"
[profiles.dev]
provider = "anthropic"
[session_profile.dev]
profile = "dev"
memory_namespace = "ns"
[session_profile.default]
profile = "dev"
[memory_namespace.ns]
[telegram]
bot_token = "t"
[[telegram.rooms]]
room_id = "-1001:42"
name = "Development"
description = "Development topic"
profile = "dev"
[[telegram.rooms]]
room_id = "-1001"
name = "Daily"
"#,
        );
        assert_eq!(cfg.session_profile_name(None, "-1001:42"), "dev");
        assert_eq!(cfg.namespace_for_session("-1001:42"), "ns");
        assert_eq!(cfg.session_profile_name(None, "-1001"), "default");
        let rooms = &cfg.telegram.as_ref().unwrap().rooms;
        assert_eq!(rooms[0].name.as_deref(), Some("Development"));
        assert_eq!(rooms[0].description.as_deref(), Some("Development topic"));
        assert_eq!(rooms[1].description, None);
        assert!(cfg.validate_session_profiles().is_empty());
    }

    #[test]
    fn telegram_room_blocks_validate_their_session_profile() {
        let cfg = parse(
            r#"
[telegram]
bot_token = "t"
[[telegram.rooms]]
room_id = "-1001"
profile = "ghost"
"#,
        );
        let errors = cfg.validate_session_profiles();
        assert!(
            errors
                .iter()
                .any(|e| e
                    .contains("telegram room '-1001' references unknown session_profile 'ghost'")),
            "{errors:?}"
        );
    }

    #[test]
    fn migration_rejects_legacy_channel_room_keys_even_when_lists_are_empty() {
        let cfg = parse(
            r#"
[matrix]
homeserver = "h"
access_token = "t"
user_id = "@a:x"
device_id = "d"
room_id = "!a:x"
room_ids = []
[discord]
bot_token = "t"
channel_ids = []
"#,
        );
        let errors = cfg.migration_errors();
        assert_eq!(errors.len(), 2, "{errors:?}");
        assert!(errors[0].contains("[[matrix.rooms]]"), "{errors:?}");
        assert!(errors[1].contains("[[discord.rooms]]"), "{errors:?}");
    }

    /// Admin registration needs both a host key and an effective profile listing.
    #[test]
    fn config_tools_need_an_enabled_group_and_an_effective_listing() {
        let off = parse("");
        assert!(!off.group_registered(ToolGroup::Admin));
        let enabled_only = parse("[tools.admin]\nenabled = true\n");
        assert!(!enabled_only.group_registered(ToolGroup::Admin));
        let both =
            parse("[tools.admin]\nenabled = true\n[permission_profile.ops]\ntools = [\"admin\"]\n");
        assert!(both.group_registered(ToolGroup::Admin));
    }

    /// A channel room resolves to the profile the rest of the config uses:
    /// an explicit listing wins, `[session_profile.default]` catches the rest,
    /// and with neither defined the implicit `"default"` applies.
    #[test]
    fn a_room_resolves_to_the_same_profile_everywhere() {
        let cfg = parse(
            "[anthropic]\napi_key = \"test\"\n\n[profiles.dev]\nprovider = \"stub\"\n\n\
             [session_profile.ops]\nprofile = \"dev\"\n\n[discord]\nbot_token = \"t\"\n[[discord.rooms]]\nroom_id = \"!ops:x\"\nprofile = \"ops\"\n\n\
             [session_profile.default]\nprofile = \"dev\"\n",
        );
        assert_eq!(cfg.session_profile_name(None, "!ops:x"), "ops");
        assert_eq!(cfg.session_profile_name(None, "!unlisted:y"), "default");

        let bare = parse("[anthropic]\napi_key = \"test\"\n");
        assert_eq!(
            bare.session_profile_name(None, "!anything:z"),
            "default",
            "with no session_profile table at all the implicit default still names a profile"
        );
    }

    /// An operator can grant admin to the implicit default session explicitly.
    #[test]
    fn default_permission_profile_can_explicitly_list_admin() {
        let cfg = parse(
            "[tools.admin]\nenabled = true\n[permission_profile.default]\ntools = [\"admin\"]\n",
        );
        assert!(cfg.group_registered(ToolGroup::Admin));
        assert!(cfg.permission_profile("default").lists(ToolGroup::Admin));
    }

    /// `rooms` is gone: a config that still sets it must not start, because
    /// silently dropping it makes the admin tools vanish with no symptom that
    /// names the config file.
    #[test]
    fn the_removed_admin_rooms_key_is_a_migration_error() {
        let cfg = parse("[anthropic]\napi_key = \"test\"\n\n[tools.admin]\nrooms = [\"!ops:x\"]\n");
        let errors = cfg.migration_errors();
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].contains("[tools.admin].rooms"), "{errors:?}");
        assert!(errors[0].contains("permission profile"), "{errors:?}");
    }

    /// A typo in the allow list must fail `verify` and startup, not silently
    /// grant nothing.
    #[test]
    fn an_unknown_session_profile_in_the_allow_list_is_reported() {
        let cfg = parse(
            "[anthropic]\napi_key = \"test\"\n\n[tools.admin]\n\
             room_profiles = [\"typo\"]\n",
        );
        let errors = cfg.validate_session_profiles();
        assert!(
            errors
                .iter()
                .any(|e| e.contains("[tools.admin].room_profiles") && e.contains("typo")),
            "{errors:?}"
        );

        // `"default"` is always valid, defined or not.
        let ok = parse(
            "[anthropic]\napi_key = \"test\"\n\n[tools.admin]\n\
             room_profiles = [\"default\"]\n",
        );
        assert!(
            ok.validate_session_profiles().is_empty(),
            "{:?}",
            ok.validate_session_profiles()
        );
    }

    /// A typo in `[acp].stdio_session_profile` fails `verify` and startup,
    /// rather than every `sapphire-agent acp` later.
    #[test]
    fn an_unknown_stdio_session_profile_is_reported() {
        let cfg =
            parse("[anthropic]\napi_key = \"test\"\n\n[acp]\nstdio_session_profile = \"typo\"\n");
        let errors = cfg.validate_session_profiles();
        assert!(
            errors
                .iter()
                .any(|e| e.contains("[acp].stdio_session_profile") && e.contains("typo")),
            "{errors:?}"
        );
        let unset = parse("[anthropic]\napi_key = \"test\"\n\n[acp]\nenabled = true\n");
        assert_eq!(unset.acp.unwrap().stdio_session_profile, None);
    }

    /// Likewise `[cli].profile`, rather than every `sapphire-agent chat`.
    #[test]
    fn an_unknown_cli_session_profile_is_reported() {
        let cfg = parse("[anthropic]\napi_key = \"test\"\n\n[cli]\nprofile = \"typo\"\n");
        let errors = cfg.validate_session_profiles();
        assert!(
            errors
                .iter()
                .any(|e| e.contains("[cli].profile") && e.contains("typo")),
            "{errors:?}"
        );
        let default = parse("[anthropic]\napi_key = \"test\"\n\n[cli]\nprofile = \"default\"\n");
        assert!(
            default
                .validate_session_profiles()
                .iter()
                .any(|e| e.contains("default"))
        );
    }

    /// The default is off. An agent that starts working on its own
    /// because a new build shipped is not a behaviour change anyone
    /// asked for.
    #[test]
    fn autonomous_is_disabled_by_default() {
        let cfg = parse("[anthropic]\napi_key = \"test\"\n");
        assert!(!cfg.autonomous.enabled);
        assert_eq!(cfg.autonomous.idle_minutes, 30);
        assert_eq!(cfg.autonomous.poll_seconds, 60);
        assert_eq!(
            cfg.autonomous.origin,
            AutonomousOrigin::Channel,
            "the default is the safe row; `trusted` is opt-in"
        );
    }

    #[test]
    fn the_autonomous_table_is_read() {
        let cfg = parse(
            "[anthropic]\napi_key = \"test\"\n\n\
             [autonomous]\nenabled = true\nidle_minutes = 5\npoll_seconds = 1\norigin = \"channel\"\n",
        );
        assert!(cfg.autonomous.enabled);
        assert_eq!(cfg.autonomous.idle_minutes, 5);
        assert_eq!(cfg.autonomous.poll_seconds, 1);
        assert_eq!(cfg.autonomous.origin, AutonomousOrigin::Channel);
    }

    /// A misspelled key in this table is a permission or a cadence the
    /// operator believes is set and is not.
    #[test]
    fn a_typo_in_the_autonomous_table_is_rejected() {
        let raw =
            "[anthropic]\napi_key = \"test\"\n\n[autonomous]\nenabled = true\nidle_minute = 5\n";
        assert!(toml::from_str::<Config>(raw).is_err());
    }

    #[test]
    fn config_parses_consult_fields() {
        let cfg = parse("[anthropic]\napi_key = \"test\"\n\n[autonomous]\nconsult_room = \"r\"\n");
        assert_eq!(cfg.autonomous.consult_room.as_deref(), Some("r"));
        assert_eq!(cfg.autonomous.consult_timeout_hours, 24);
        let cfg =
            parse("[anthropic]\napi_key = \"test\"\n\n[autonomous]\nconsult_timeout_hours = 2\n");
        assert_eq!(cfg.autonomous.consult_room, None);
        assert_eq!(cfg.autonomous.consult_timeout_hours, 2);
        let raw = "[anthropic]\napi_key = \"test\"\n\n[autonomous]\nconsult_roomm = \"r\"\n";
        assert!(toml::from_str::<Config>(raw).is_err());
    }

    const MINIMAL: &str = r#"
[anthropic]
api_key = "test"
"#;

    /// The default is `none`: an existing config gains nothing, and the
    /// server's tools stay `Other` — refused on a channel. This is the
    /// property that makes the field safe to add.
    #[test]
    fn an_mcp_server_without_trust_is_untrusted() {
        let cfg = parse(
            r#"
[anthropic]
api_key = "test"

[[tools.mcp_servers]]
name = "ledger"
type = "http"
url  = "http://127.0.0.1:3173/mcp"
"#,
        );
        let server = &cfg.tools.mcp_servers[0];
        assert_eq!(server.trust, McpTrust::None);
    }

    /// The operator's declaration, spelled the way `config.example.toml`
    /// spells it. `trust` sits beside the flattened transport fields, so
    /// this also pins that the two do not collide during deserialisation.
    #[test]
    fn trust_is_read_from_the_server_entry() {
        let cfg = parse(
            r#"
[anthropic]
api_key = "test"

[[tools.mcp_servers]]
name  = "reader"
type  = "http"
url   = "http://127.0.0.1:3173/mcp"
trust = "read"

[[tools.mcp_servers]]
name    = "writer"
type    = "stdio"
command = "ledger-mcp"
trust   = "edit"
"#,
        );
        let servers = &cfg.tools.mcp_servers;
        assert_eq!(servers[0].trust, McpTrust::Read);
        assert_eq!(servers[1].trust, McpTrust::Edit);
        // The transport still deserialises alongside it.
        assert!(matches!(
            servers[1].transport,
            McpTransportConfig::Stdio { .. }
        ));
    }

    #[test]
    fn no_profiles_means_no_resolution() {
        let cfg = parse(MINIMAL);
        assert!(cfg.profile_for_session(DEFAULT_PROFILE_NAME).is_none());
        assert!(cfg.validate_session_profiles().is_empty());
    }

    #[test]
    fn default_profile_is_used_when_room_unspecified() {
        let cfg = parse(
            r#"
[anthropic]
api_key = "test"

[profiles.default]
provider = "anthropic"
"#,
        );
        assert_eq!(
            cfg.profile_for_session(DEFAULT_PROFILE_NAME),
            Some("default")
        );
    }

    #[test]
    fn session_profile_assigns_profile_to_listed_rooms() {
        let cfg = parse(
            r#"
[anthropic]
api_key = "test"

[providers.local]
type = "openai_compatible"
base_url = "http://127.0.0.1:8080/v1"
model = "gemma-4-31b-it"

[profiles.default]
provider = "anthropic"

[profiles.nsfw]
provider = "local"

[session_profile.private_nsfw]
profile = "nsfw"
[discord]
bot_token = "t"
[[discord.rooms]]
room_id = "!nsfw:srv"
profile = "private_nsfw"
"#,
        );
        assert_eq!(
            cfg.profile_for_session(&cfg.session_profile_name(None, "!nsfw:srv")),
            Some("nsfw")
        );
        // Unmatched room falls through to [profiles.default].
        assert_eq!(cfg.profile_for_session("!other:srv"), Some("default"));
        assert_eq!(cfg.provider_for_profile("nsfw"), Some("local"));
        assert_eq!(cfg.provider_for_profile("default"), Some("anthropic"));
        assert!(cfg.validate_session_profiles().is_empty());
    }

    #[test]
    fn default_session_profile_catches_unmatched_rooms() {
        let cfg = parse(
            r#"
[anthropic]
api_key = "test"

[profiles.casual]
provider = "anthropic"

[profiles.opus]
provider = "anthropic"

[session_profile.default]
profile = "casual"

[session_profile.dev]
profile = "opus"
[discord]
bot_token = "t"
[[discord.rooms]]
room_id = "!dev:srv"
profile = "dev"
"#,
        );
        assert_eq!(
            cfg.profile_for_session(&cfg.session_profile_name(None, "!dev:srv")),
            Some("opus")
        );
        // An unmatched room falls through to session_profile.default.
        assert_eq!(
            cfg.profile_for_session(&cfg.session_profile_name(None, "!chat:srv")),
            Some("casual")
        );
    }

    #[test]
    fn migration_rejects_rooms_left_on_session_profiles() {
        let cfg = parse(
            r#"
[anthropic]
api_key = "test"

[profiles.a]
provider = "anthropic"

[profiles.b]
provider = "anthropic"

[session_profile.first]
profile = "a"
rooms   = ["!shared:srv"]

[session_profile.second]
profile = "b"
rooms   = ["!shared:srv"]
"#,
        );
        let errors = cfg.migration_errors();
        assert_eq!(errors.len(), 2, "{errors:?}");
        assert!(errors.iter().all(|e| e.contains(".rooms")));
    }

    #[test]
    fn validate_flags_unknown_provider_in_profile() {
        let cfg = parse(
            r#"
[anthropic]
api_key = "test"

[profiles.default]
provider = "ghost"
"#,
        );
        let errors = cfg.validate_session_profiles();
        assert_eq!(errors.len(), 1, "got: {errors:?}");
        assert!(errors[0].contains("ghost"));
    }

    #[test]
    fn validate_flags_unknown_fallback_provider() {
        let cfg = parse(
            r#"
[anthropic]
api_key = "test"

[profiles.default]
provider = "anthropic"
fallback_provider = "ghost"
"#,
        );
        let errors = cfg.validate_session_profiles();
        assert_eq!(errors.len(), 1);
        assert!(errors[0].contains("fallback"));
        assert!(errors[0].contains("ghost"));
    }

    #[test]
    fn validate_refuses_prompt_file_paths_outside_the_workspace() {
        let cfg = parse(
            r#"
[anthropic]
api_key = "test"

[profiles.default]
provider = "anthropic"

[session_profile.guest]
profile = "default"
agents_file = "roles/front-desk.md"
user_file = "/home/someone/.config/sapphire-agent/config.toml"
soul_file = "../outside.md"
"#,
        );
        let errors = cfg.validate_session_profiles();
        assert!(
            errors
                .iter()
                .any(|e| e.contains("user_file") && e.contains("workspace-relative")),
            "{errors:?}"
        );
        assert!(
            errors
                .iter()
                .any(|e| e.contains("soul_file") && e.contains("workspace-relative")),
            "{errors:?}"
        );
        assert!(
            !errors.iter().any(|e| e.contains("agents_file")),
            "{errors:?}"
        );
    }

    #[test]
    fn namespace_infos_reads_descriptions_and_defaults_missing() {
        let cfg = parse(
            r#"
[memory_namespace.mom]
include = ["family"]
description = "translation work"

[memory_namespace.family]
"#,
        );
        let infos = cfg.namespace_infos(&cfg.resolve_namespace_access("mom"));
        let got: Vec<(&str, Option<&str>)> = infos
            .iter()
            .map(|i| (i.name.as_str(), i.description.as_deref()))
            .collect();
        assert_eq!(
            got,
            vec![("mom", Some("translation work")), ("family", None)]
        );
        let default = cfg.namespace_infos(&[NamespaceAccess {
            name: "default".to_string(),
            writable: true,
        }]);
        assert_eq!(default[0].name, "default");
        assert_eq!(default[0].description, None);
    }

    #[test]
    fn missing_prompt_file_overrides_names_only_absent_paths() {
        let dir = tempfile::TempDir::new().unwrap();
        std::fs::write(dir.path().join("a.md"), "x").unwrap();
        let cfg = parse(
            r#"
[anthropic]
api_key = "test"

[profiles.default]
provider = "anthropic"

[session_profile.family]
profile = "default"
agents_file = "a.md"
soul_file = "s.md"
"#,
        );
        assert_eq!(
            cfg.missing_prompt_file_overrides(dir.path()),
            vec!["session_profile 'family' soul_file 's.md' does not exist".to_string()]
        );
    }

    #[test]
    fn validate_flags_unknown_profile_in_session_profile() {
        let cfg = parse(
            r#"
[anthropic]
api_key = "test"

[session_profile.x]
profile = "missing"
rooms   = ["!x:srv"]
"#,
        );
        let errors = cfg.validate_session_profiles();
        assert!(
            errors.iter().any(|e| e.contains("missing")),
            "got: {errors:?}"
        );
    }

    /// An agent definition naming a profile that config never defines is a
    /// static reference error in a server config: better to fail at startup
    /// than to silently run the agent on `for_profile`'s fallback provider.
    /// The error list enumerates every occurrence, like `validate_profiles`.
    #[test]
    fn a_subagent_definition_naming_an_unknown_profile_is_an_error() {
        let cfg = parse(
            r#"
[anthropic]
api_key = "test"

[profiles.dev]
provider = "anthropic"
"#,
        );
        let defs = vec![
            crate::agents::AgentDef {
                name: "reviewer".into(),
                description: "Reviews.".into(),
                tools: None,
                subagents: None,
                prompt: "Review.".into(),
                profile: Some("dev".into()),
            },
            crate::agents::AgentDef {
                name: "impl".into(),
                description: "Implements.".into(),
                tools: None,
                subagents: None,
                prompt: "Implement.".into(),
                profile: Some("missing".into()),
            },
            crate::agents::AgentDef {
                name: "helper".into(),
                description: "Thinks.".into(),
                tools: None,
                subagents: None,
                prompt: "Think.".into(),
                profile: None,
            },
        ];
        let errors = cfg.validate_subagent_profiles(&defs);
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].contains("impl"), "{errors:?}");
        assert!(errors[0].contains("missing"), "{errors:?}");
    }

    /// A defined profile — including one whose *provider* would fall back —
    /// is not an error. Existence of the profile name is the whole check.
    #[test]
    fn a_subagent_definition_naming_a_defined_profile_is_fine() {
        let cfg = parse(
            r#"
[anthropic]
api_key = "test"

[profiles.dev]
provider = "anthropic"
"#,
        );
        let defs = vec![crate::agents::AgentDef {
            name: "reviewer".into(),
            description: "Reviews.".into(),
            tools: None,
            subagents: None,
            prompt: "Review.".into(),
            profile: Some("dev".into()),
        }];
        assert!(cfg.validate_subagent_profiles(&defs).is_empty());
    }

    #[test]
    fn migration_errors_name_a_leftover_device_block() {
        let cfg: Config = toml::from_str(
            r#"
[anthropic]
api_key = "test"

[device.pendant]
key_id = "550e8400-e29b-41d4-a716-446655440000"
"#,
        )
        .unwrap();

        let errors = cfg.migration_errors();

        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].contains("pendant"), "{errors:?}");
        // The message has to say what to run, not just what is wrong: the
        // token cannot be carried over, so the operator must re-issue it.
        assert!(
            errors[0].contains("api-key add pendant --profile"),
            "{errors:?}"
        );
    }

    #[test]
    fn migration_errors_name_a_leftover_key_file() {
        let cfg: Config = toml::from_str(
            r#"
[anthropic]
api_key = "test"

[keys]
file = "/etc/sapphire/keys.toml"
"#,
        )
        .unwrap();

        let errors = cfg.migration_errors();

        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].contains("api-key add"), "{errors:?}");
    }

    #[test]
    fn migration_errors_name_a_leftover_api_keys_array() {
        let cfg: Config = toml::from_str(
            r#"
[anthropic]
api_key = "test"

[profiles.sonnet]
provider = "anthropic"

[session_profile.work]
profile = "sonnet"
api_keys = ["sa-acp-token"]
"#,
        )
        .unwrap();

        let errors = cfg.migration_errors();

        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].contains("work"), "{errors:?}");
        assert!(errors[0].contains("--profile work"), "{errors:?}");
    }

    #[test]
    fn a_migrated_config_has_no_migration_errors() {
        let cfg: Config = toml::from_str(
            r#"
[anthropic]
api_key = "test"

[profiles.sonnet]
provider = "anthropic"

[session_profile.work]
profile = "sonnet"
devices = ["a3f9k2p"]
"#,
        )
        .unwrap();

        assert!(cfg.migration_errors().is_empty());
    }

    #[test]
    fn shipped_example_parses() {
        // Sanity check: the example file we ship in the repo must parse and
        // validate without errors so first-time users aren't greeted with a
        // confusing TOML error. Loaded through `load_layered` from a tempdir,
        // which also exercises the no-workspace-layer path — the case that has
        // to behave exactly as a single-file load always did.
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("config.example.toml");
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::copy(&src, &path).expect("copy the shipped example");

        let cfg = Config::load_layered(&path)
            .expect("config.example.toml should parse")
            .config;
        assert!(
            cfg.validate_session_profiles().is_empty(),
            "validation errors: {:?}",
            cfg.validate_session_profiles()
        );
        // This is the one test guaranteeing the shipped example is clean;
        // it must also check the device-registry migration gate, not just
        // profile validation, or a `[device.*]` / `api_keys` leftover in the
        // example would go unnoticed until a user's own config hit it.
        assert!(
            cfg.migration_errors().is_empty(),
            "migration errors: {:?}",
            cfg.migration_errors()
        );
    }

    #[test]
    fn avatar_render_defaults_to_on_without_software() {
        let render = parse(MINIMAL).avatar_render;
        assert!(render.enabled && !render.allow_software);
        let text = format!("{MINIMAL}\n[avatar_render]\nallow_software = true\n");
        let render = parse(&text).avatar_render;
        assert!(render.enabled && render.allow_software);
    }

    #[test]
    fn namespace_default_resolves_when_unconfigured() {
        let cfg = parse(MINIMAL);
        assert_eq!(
            cfg.resolve_namespace_chain(DEFAULT_NAMESPACE_NAME),
            vec!["default".to_string()]
        );
        assert_eq!(cfg.namespace_for_session("!any:srv"), "default");
        assert!(cfg.validate_session_profiles().is_empty());
    }

    #[test]
    fn namespace_chain_includes_parents_in_dfs_preorder() {
        let cfg = parse(
            r#"
[anthropic]
api_key = "test"

[memory_namespace.user]
include = ["default"]

[memory_namespace.user_nsfw]
include = ["user"]
"#,
        );
        assert_eq!(
            cfg.resolve_namespace_chain("user_nsfw"),
            vec![
                "user_nsfw".to_string(),
                "user".to_string(),
                "default".to_string()
            ]
        );
        assert_eq!(
            cfg.resolve_namespace_chain("user"),
            vec!["user".to_string(), "default".to_string()]
        );
    }

    #[test]
    fn namespace_chain_dedupes_diamond() {
        // a includes b and c; b and c both include d. d should appear once.
        let cfg = parse(
            r#"
[anthropic]
api_key = "test"

[memory_namespace.b]
include = ["d"]

[memory_namespace.c]
include = ["d"]

[memory_namespace.d]

[memory_namespace.a]
include = ["b", "c"]
"#,
        );
        let chain = cfg.resolve_namespace_chain("a");
        assert_eq!(chain.iter().filter(|n| *n == "d").count(), 1);
        assert_eq!(chain[0], "a");
    }

    #[test]
    fn namespace_cycle_is_rejected() {
        let cfg = parse(
            r#"
[anthropic]
api_key = "test"

[memory_namespace.a]
include = ["b"]

[memory_namespace.b]
include = ["a"]
"#,
        );
        let errors = cfg.validate_session_profiles();
        assert!(
            errors.iter().any(|e| e.contains("cycle")),
            "expected cycle error, got: {errors:?}"
        );
    }

    fn access(cfg: &Config, name: &str) -> Vec<(String, bool)> {
        cfg.resolve_namespace_access(name)
            .into_iter()
            .map(|a| (a.name, a.writable))
            .collect()
    }

    fn pairs(v: &[(&str, bool)]) -> Vec<(String, bool)> {
        v.iter().map(|(n, w)| (n.to_string(), *w)).collect()
    }

    #[test]
    fn import_chains_read_only() {
        let cfg = parse(
            r#"
[memory_namespace.mom]
include = ["family"]
import = ["public"]
[memory_namespace.family]
[memory_namespace.public]
"#,
        );
        assert_eq!(
            access(&cfg, "mom"),
            pairs(&[("mom", true), ("family", true), ("public", false)])
        );
        assert_eq!(
            cfg.resolve_namespace_chain("mom"),
            vec![
                "mom".to_string(),
                "family".to_string(),
                "public".to_string()
            ]
        );
    }

    #[test]
    fn import_propagates_read_only() {
        let cfg = parse(
            r#"
[memory_namespace.liaison]
import = ["public"]
[memory_namespace.public]
include = ["news"]
[memory_namespace.news]
"#,
        );
        assert_eq!(
            access(&cfg, "liaison"),
            pairs(&[("liaison", true), ("public", false), ("news", false)])
        );
    }

    #[test]
    fn include_path_wins_over_import() {
        let cfg = parse(
            r#"
[memory_namespace.op]
include = ["public"]
import = ["shared"]
[memory_namespace.shared]
include = ["public"]
[memory_namespace.public]
"#,
        );
        assert_eq!(
            access(&cfg, "op"),
            pairs(&[("op", true), ("public", true), ("shared", false)])
        );
    }

    #[test]
    fn writable_path_found_later_upgrades_namespace_and_children() {
        // `p` is first reached read-only (op -> a -> import p), and only
        // afterwards through an include-only path (op -> b -> p): the revisit
        // must upgrade `p` and re-walk it so `deep` follows. First-seen order
        // is kept and each name appears once.
        let cfg = parse(
            r#"
[memory_namespace.op]
include = ["a", "b"]
[memory_namespace.a]
import = ["p"]
[memory_namespace.b]
include = ["p"]
[memory_namespace.p]
include = ["deep"]
[memory_namespace.deep]
"#,
        );
        assert_eq!(
            access(&cfg, "op"),
            pairs(&[
                ("op", true),
                ("a", true),
                ("p", true),
                ("deep", true),
                ("b", true)
            ])
        );
    }

    #[test]
    fn import_unknown_and_cycle_are_errors() {
        let cfg = parse(
            r#"
[memory_namespace.a]
import = ["ghost"]
"#,
        );
        let errors = cfg.validate_session_profiles();
        assert!(
            errors
                .iter()
                .any(|e| e.contains("imports unknown namespace")),
            "{errors:?}"
        );
        let cfg = parse(
            r#"
[memory_namespace.a]
include = ["b"]
[memory_namespace.b]
import = ["a"]
"#,
        );
        let errors = cfg.validate_session_profiles();
        assert!(
            errors
                .iter()
                .any(|e| e.contains("memory_namespace cycle detected")),
            "{errors:?}"
        );
    }

    #[test]
    fn namespace_infos_marks_read_only() {
        let cfg = parse(
            r#"
[memory_namespace.mom]
import = ["public"]
[memory_namespace.public]
"#,
        );
        let infos = cfg.namespace_infos(&cfg.resolve_namespace_access("mom"));
        let got: Vec<(&str, bool)> = infos
            .iter()
            .map(|i| (i.name.as_str(), i.read_only))
            .collect();
        assert_eq!(got, vec![("mom", false), ("public", true)]);
    }

    #[test]
    fn namespace_unknown_include_is_rejected() {
        let cfg = parse(
            r#"
[anthropic]
api_key = "test"

[memory_namespace.user]
include = ["ghost"]
"#,
        );
        let errors = cfg.validate_session_profiles();
        assert!(
            errors.iter().any(|e| e.contains("ghost")),
            "expected unknown-namespace error, got: {errors:?}"
        );
    }

    #[test]
    fn session_profile_assigns_memory_namespace() {
        let cfg = parse(
            r#"
[anthropic]
api_key = "test"

[memory_namespace.user_nsfw]
include = ["default"]

[profiles.nsfw]
provider = "anthropic"

[session_profile.private_nsfw]
profile          = "nsfw"
memory_namespace = "user_nsfw"
[discord]
bot_token = "t"
[[discord.rooms]]
room_id = "!nsfw:srv"
profile = "private_nsfw"
"#,
        );
        assert!(cfg.validate_session_profiles().is_empty());
        assert_eq!(cfg.namespace_for_session("!nsfw:srv"), "user_nsfw");
        assert_eq!(cfg.namespace_for_session("!other:srv"), "default");
        assert_eq!(
            cfg.namespace_for_session_profile("private_nsfw"),
            "user_nsfw"
        );
    }

    #[test]
    fn session_profile_unknown_memory_namespace_is_rejected() {
        let cfg = parse(
            r#"
[anthropic]
api_key = "test"

[profiles.x]
provider = "anthropic"

[session_profile.bad]
profile          = "x"
memory_namespace = "ghost"
rooms            = ["!x:srv"]
"#,
        );
        let errors = cfg.validate_session_profiles();
        assert!(
            errors.iter().any(|e| e.contains("ghost")),
            "expected unknown-namespace error, got: {errors:?}"
        );
    }

    #[test]
    fn background_profile_resolves_from_namespace_first() {
        let cfg = parse(
            r#"
[anthropic]
api_key = "test"

[profiles.bg_global]
provider = "anthropic"

[profiles.bg_nsfw]
provider = "anthropic"

[profiles.background]
provider = "anthropic"

[memory_namespace.user_nsfw]
include            = ["default"]
background_profile = "bg_nsfw"
"#,
        );
        assert!(cfg.validate_session_profiles().is_empty());
        // Namespace-local override wins.
        assert_eq!(
            cfg.background_profile_for_namespace("user_nsfw"),
            Some("bg_nsfw")
        );
        // No namespace override → falls back to [profiles.background].
        assert_eq!(
            cfg.background_profile_for_namespace("default"),
            Some("background")
        );
    }

    #[test]
    fn background_profile_is_none_when_unconfigured() {
        let cfg = parse(MINIMAL);
        assert!(cfg.background_profile_for_namespace("default").is_none());
    }

    #[test]
    fn background_profile_falls_back_to_global() {
        let cfg = parse(
            r#"
[anthropic]
api_key = "test"

[profiles.background]
provider = "anthropic"
"#,
        );
        assert_eq!(
            cfg.background_profile_for_namespace("anything"),
            Some("background")
        );
    }

    #[test]
    fn unknown_background_profile_is_rejected() {
        let cfg = parse(
            r#"
[anthropic]
api_key = "test"

[memory_namespace.user]
background_profile = "ghost"
"#,
        );
        let errors = cfg.validate_session_profiles();
        assert!(
            errors.iter().any(|e| e.contains("ghost")),
            "expected ghost error, got: {errors:?}"
        );
    }

    #[test]
    fn all_memory_namespaces_unions_sources() {
        let cfg = parse(
            r#"
[anthropic]
api_key = "test"

[memory_namespace.user]
include = ["default"]

[profiles.nsfw]
provider         = "anthropic"
memory_namespace = "user_nsfw"

[memory_namespace.user_nsfw]
include = ["user"]
"#,
        );
        let all = cfg.all_memory_namespaces();
        assert!(all.contains(&"default".to_string()));
        assert!(all.contains(&"user".to_string()));
        assert!(all.contains(&"user_nsfw".to_string()));
    }

    #[test]
    fn voice_pipeline_config_parses_and_validates() {
        let cfg = parse(
            r#"
[anthropic]
api_key = "test"

[profiles.casual]
provider = "anthropic"

[voice_pipeline.default]
stt_provider = "sense_voice"
tts_provider = "irodori"
language     = "ja"

[stt_provider.sense_voice]
type  = "sherpa_onnx"
kind  = "sense_voice"
model = "sherpa-onnx-sense-voice-zh-en-ja-ko-yue-2024-07-17"

[tts_provider.irodori]
type        = "openai_tts"
base_url    = "https://irodori-tts-api.home.fireturtle.net"
model       = "tts-1"
voice       = "alloy"

[session_profile.home]
profile        = "casual"
voice_pipeline = "default"
rooms          = []
"#,
        );
        assert!(
            cfg.validate_session_profiles().is_empty(),
            "errors: {:?}",
            cfg.validate_session_profiles()
        );
        let vp = cfg
            .voice_pipeline_for_session_profile("home")
            .expect("voice pipeline resolved");
        assert_eq!(vp.stt_provider, "sense_voice");
        assert_eq!(vp.tts_provider, "irodori");
        assert_eq!(vp.language.as_deref(), Some("ja"));
        assert_eq!(vp.capture_max_ms, 30_000); // default
    }

    #[test]
    fn sherpa_stt_config_round_trips_with_defaults() {
        let cfg = parse(
            r#"
[anthropic]
api_key = "test"

[stt_provider.sense_voice]
type   = "sherpa_onnx"
kind   = "sense_voice"
model  = "sherpa-onnx-sense-voice-zh-en-ja-ko-yue-2024-07-17"
"#,
        );
        let stt = cfg
            .stt_providers
            .get("sense_voice")
            .expect("provider parses");
        match stt {
            SttProviderConfig::SherpaOnnx(s) => {
                assert!(matches!(s.kind, SherpaSttKind::SenseVoice));
                assert_eq!(
                    s.model.as_deref(),
                    Some("sherpa-onnx-sense-voice-zh-en-ja-ko-yue-2024-07-17")
                );
                assert_eq!(s.num_threads, 2);
                assert_eq!(s.provider, "cpu");
                assert!(s.language.is_none());
            }
            _ => panic!("expected SherpaOnnx variant"),
        }
    }

    #[test]
    fn sherpa_tts_config_round_trips_with_defaults() {
        let cfg = parse(
            r#"
[anthropic]
api_key = "test"

[tts_provider.vits_ja]
type        = "sherpa_onnx"
kind        = "vits"
model       = "vits-someone-2024"
speaker_id  = 3
speed       = 1.2
"#,
        );
        let tts = cfg.tts_providers.get("vits_ja").expect("provider parses");
        match tts {
            TtsProviderConfig::SherpaOnnx(s) => {
                assert!(matches!(s.kind, SherpaTtsKind::Vits));
                assert_eq!(s.speaker_id, 3);
                assert_eq!(s.speed, 1.2);
                assert_eq!(s.num_threads, 2);
                assert_eq!(s.provider, "cpu");
            }
            _ => panic!("expected SherpaOnnx variant"),
        }
    }

    #[test]
    fn openai_tts_irodori_options_parse() {
        let cfg = parse(
            r#"
[anthropic]
api_key = "test"

[tts_provider.irodori]
type     = "openai_tts"
base_url = "http://localhost:8088"
voice    = "alice"

[tts_provider.irodori.irodori]
lora_adapter  = "/models/adapters/speaker-a"
style_caption = "明るく元気で、楽しそうな話し方。"

[tts_provider.plain]
type = "openai_tts"
"#,
        );
        match cfg.tts_providers.get("irodori").expect("provider parses") {
            TtsProviderConfig::OpenAiTts { irodori, .. } => {
                let o = irodori.as_ref().expect("irodori table parsed");
                assert_eq!(
                    o.lora_adapter.as_deref(),
                    Some("/models/adapters/speaker-a")
                );
                assert_eq!(
                    o.style_caption.as_deref(),
                    Some("明るく元気で、楽しそうな話し方。")
                );
            }
            _ => panic!("expected OpenAiTts variant"),
        }
        match cfg.tts_providers.get("plain").expect("provider parses") {
            TtsProviderConfig::OpenAiTts { irodori, .. } => assert!(irodori.is_none()),
            _ => panic!("expected OpenAiTts variant"),
        }
    }

    #[test]
    fn voice_pipeline_rejects_unknown_stt() {
        let cfg = parse(
            r#"
[anthropic]
api_key = "test"

[voice_pipeline.default]
stt_provider = "ghost"
tts_provider = "irodori"

[tts_provider.irodori]
type     = "openai_tts"
base_url = "http://localhost:8000"
"#,
        );
        let errors = cfg.validate_session_profiles();
        assert!(
            errors.iter().any(|e| e.contains("ghost")),
            "got: {errors:?}"
        );
    }

    #[test]
    fn session_profile_voice_pipeline_must_exist() {
        let cfg = parse(
            r#"
[anthropic]
api_key = "test"

[profiles.casual]
provider = "anthropic"

[session_profile.home]
profile        = "casual"
voice_pipeline = "ghost"
rooms          = []
"#,
        );
        let errors = cfg.validate_session_profiles();
        assert!(
            errors.iter().any(|e| e.contains("ghost")),
            "got: {errors:?}"
        );
    }

    #[test]
    fn voice_wake_word_model_defaults_to_none() {
        let cfg = parse(
            r#"
[anthropic]
api_key = "test"
"#,
        );
        assert!(cfg.voice.wake_word_model.is_none());
    }

    #[test]
    fn voice_wake_word_model_rejects_missing_file() {
        let cfg = parse(
            r#"
[anthropic]
api_key = "test"

[voice]
wake_word_model = "/nonexistent/saphina.onnx"
"#,
        );
        let errors = cfg.validate_session_profiles();
        assert!(
            errors
                .iter()
                .any(|e| e.contains("/nonexistent/saphina.onnx")),
            "got: {errors:?}"
        );
    }

    #[test]
    fn provider_config_parses_openai_compatible() {
        let cfg = parse(
            r#"
[anthropic]
api_key = "test"

[providers.local]
type = "openai_compatible"
base_url = "http://127.0.0.1:8080/v1"
model = "gemma-4-31b-it"

[providers.router]
type = "openai_compatible"
base_url = "https://openrouter.ai/api/v1"
model = "some/model"
reasoning_effort = "low"
"#,
        );
        let ProviderConfig::OpenAiCompatible(router) = &cfg.providers["router"];
        assert_eq!(router.reasoning_effort.as_deref(), Some("low"));
        let local = cfg.providers.get("local").expect("local provider present");
        match local {
            ProviderConfig::OpenAiCompatible(c) => {
                assert_eq!(c.base_url, "http://127.0.0.1:8080/v1");
                assert_eq!(c.model, "gemma-4-31b-it");
                assert!(c.api_key.is_none());
                assert!(c.reasoning_effort.is_none());
            }
        }
    }

    #[test]
    fn load_layered_without_a_workspace_config_matches_plain_load() {
        let dir = tempfile::tempdir().unwrap();
        let host_path = dir.path().join("config.toml");
        std::fs::write(
            &host_path,
            "day_boundary_hour = 5\n\n[anthropic]\napi_key = \"sk-test\"\n",
        )
        .unwrap();

        let loaded = Config::load_layered(&host_path).unwrap();
        assert_eq!(loaded.config.day_boundary_hour, 5);
        assert!(loaded.rejected.is_empty());
        // With no workspace file every value can only have come from the host.
        assert!(
            loaded
                .provenance
                .values()
                .all(|l| *l == crate::config_layer::Layer::Host)
        );
    }

    /// `placement.background_device` is the workspace's alone: a host value
    /// is dropped, and does not override the workspace's.
    #[test]
    fn load_layered_takes_the_background_device_from_the_workspace_only() {
        let dir = tempfile::tempdir().unwrap();
        let host_path = dir.path().join("config.toml");
        std::fs::write(
            &host_path,
            "[anthropic]\napi_key = \"sk-host\"\n\n[placement]\nbackground_device = \"laptop\"\n",
        )
        .unwrap();
        let loaded = Config::load_layered(&host_path).unwrap();
        assert_eq!(loaded.config.placement.background_device, None);
        assert!(loaded.unknown.is_empty(), "{:?}", loaded.unknown);

        let marker = dir.path().join(".sapphire-agent");
        std::fs::create_dir_all(&marker).unwrap();
        std::fs::write(
            marker.join("config.toml"),
            "[placement]\nbackground_device = \"desk\"\n",
        )
        .unwrap();
        let loaded = Config::load_layered(&host_path).unwrap();
        assert_eq!(
            loaded.config.placement.background_device.as_deref(),
            Some("desk")
        );
        assert!(loaded.unknown.is_empty(), "{:?}", loaded.unknown);
    }

    #[test]
    fn load_layered_merges_the_workspace_config() {
        let dir = tempfile::tempdir().unwrap();
        let host_path = dir.path().join("config.toml");
        std::fs::write(
            &host_path,
            "day_boundary_hour = 6\n\n[anthropic]\napi_key = \"sk-host\"\n",
        )
        .unwrap();
        let marker = dir.path().join(".sapphire-agent");
        std::fs::create_dir_all(&marker).unwrap();
        std::fs::write(
            marker.join("config.toml"),
            "day_boundary_hour = 4\n\n[anthropic]\nsystem_prompt = \"shared\"\napi_key = \"sk-should-not-travel\"\n",
        )
        .unwrap();

        let loaded = Config::load_layered(&host_path).unwrap();
        // Host wins where both set a key.
        assert_eq!(loaded.config.day_boundary_hour, 6);
        // Workspace supplies what the host omits.
        assert_eq!(
            loaded.config.anthropic.system_prompt.as_deref(),
            Some("shared")
        );
        // The host's secret is untouched and the workspace's is refused.
        assert_eq!(loaded.config.anthropic.api_key.as_deref(), Some("sk-host"));
        assert_eq!(loaded.rejected, vec!["anthropic.api_key".to_string()]);
        assert_eq!(
            loaded.provenance.get("anthropic.system_prompt"),
            Some(&crate::config_layer::Layer::Workspace)
        );
    }

    /// The bug this check exists for. Skills are granted by `"skills"` in a
    /// permission profile's `tools`; `skills = true` written under
    /// `[session_profile.<n>]` instead deserializes
    /// cleanly, reads as configured to whoever wrote it, and does nothing —
    /// the skill tools stay hidden and the only symptom is a model that
    /// insists it can see them.
    #[test]
    fn a_key_no_field_consumes_is_reported_with_its_full_path() {
        let dir = tempfile::tempdir().unwrap();
        let host_path = dir.path().join("config.toml");
        std::fs::write(
            &host_path,
            "[anthropic]\napi_key = \"sk-test\"\n\n\
             [profiles.local]\nprovider = \"anthropic\"\n\n\
             [session_profile.default]\nprofile = \"local\"\nskills = true\n",
        )
        .unwrap();

        let loaded = Config::load_layered(&host_path).unwrap();
        assert_eq!(
            loaded.unknown,
            vec!["session_profile.default.skills".to_string()]
        );
        // Reported, never fatal: the rest of the file still took effect.
        assert_eq!(loaded.config.session_profiles["default"].profile, "local");
    }

    /// An old config with `[timer] server` and `[[timer.preset]]` still
    /// loads. Neither is used any more; they are kept aside (start-up warns about them
    /// once, by name) rather than reported as unknown keys one by one.
    #[test]
    fn retired_timer_presets_load_and_are_set_aside() {
        let dir = tempfile::tempdir().unwrap();
        let host_path = dir.path().join("config.toml");
        std::fs::write(
            &host_path,
            "[anthropic]\napi_key = \"sk-test\"\n\n\
             [timer]\nserver = \"timer\"\n\n\
             [[timer.preset]]\nname = \"pomodoro\"\ncycles = 4\n\
             steps = [{ label = \"Focus\", minutes = 25 }]\n",
        )
        .unwrap();

        let loaded = Config::load_layered(&host_path).unwrap();
        assert!(loaded.unknown.is_empty(), "{:?}", loaded.unknown);
        assert_eq!(loaded.config.timer.server.as_deref(), Some("timer"));
        assert!(loaded.config.timer.retired_presets.is_some());
    }

    /// Declaration-side room fields are recognized by the unknown-key collector.
    #[test]
    fn a_room_declaration_is_not_reported_as_unknown() {
        let dir = tempfile::tempdir().unwrap();
        let host_path = dir.path().join("config.toml");
        std::fs::write(
            &host_path,
            "[anthropic]\napi_key = \"sk-test\"\n\n\
             [matrix]\nhomeserver = \"https://srv\"\naccess_token = \"t\"\n\
             user_id = \"@a:srv\"\ndevice_id = \"D\"\n[[matrix.rooms]]\nroom_id = \"!a:srv\"\n",
        )
        .unwrap();

        let loaded = Config::load_layered(&host_path).unwrap();
        assert!(
            loaded.unknown.is_empty(),
            "the room declaration was reported as unknown: {:?}",
            loaded.unknown
        );
        assert_eq!(
            loaded.config.matrix.as_ref().unwrap().rooms[0].room_id,
            "!a:srv"
        );
    }

    /// The framework keeps its app server's settings in the agent's own
    /// `config.toml` (and moves an old `server.toml` there): its tables are
    /// not the agent's, but not a typo either. A misspelt top-level table
    /// beside them still is.
    #[test]
    fn the_frameworks_tables_are_not_reported_as_unknown() {
        let dir = tempfile::tempdir().unwrap();
        let host_path = dir.path().join("config.toml");
        std::fs::write(
            &host_path,
            "[anthropic]\napi_key = \"sk-test\"\n\n\
             [http]\nlisten = \"127.0.0.1:3170\"\n\n\
             [http.mcp]\nenabled = true\n\n\
             [update]\ncheck = false\n\n\
             [htp]\nlisten = \"x\"\n",
        )
        .unwrap();

        let loaded = Config::load_layered(&host_path).unwrap();
        assert_eq!(loaded.unknown, vec!["htp".to_string()]);
    }

    /// An unknown key in the workspace layer survives the merge (only
    /// credentials are filtered out), so it has to
    /// be reported against the merged document — and `layer_of` has to be
    /// able to send the person to the workspace file rather than the host
    /// one they did not write it in.
    #[test]
    fn an_unknown_key_from_the_workspace_layer_is_attributed_to_it() {
        let dir = tempfile::tempdir().unwrap();
        let host_path = dir.path().join("config.toml");
        std::fs::write(&host_path, "[anthropic]\napi_key = \"sk-host\"\n").unwrap();
        let marker = dir.path().join(".sapphire-agent");
        std::fs::create_dir_all(&marker).unwrap();
        std::fs::write(
            marker.join("config.toml"),
            "[memory_namespace.dev]\nskils = true\n",
        )
        .unwrap();

        let loaded = Config::load_layered(&host_path).unwrap();
        assert_eq!(
            loaded.unknown,
            vec!["memory_namespace.dev.skils".to_string()]
        );
        assert_eq!(
            crate::config_layer::layer_of("memory_namespace.dev.skils", &loaded.provenance),
            Some(crate::config_layer::Layer::Workspace)
        );
    }

    /// A deployment that runs entirely on `[providers.<n>]` needs no
    /// `[anthropic]` table; the registry decides what its absence means.
    #[test]
    fn the_anthropic_table_is_optional() {
        let cfg = parse(
            "[providers.local]\ntype = \"openai_compatible\"\n\
             base_url = \"http://127.0.0.1:8080/v1\"\nmodel = \"qwen\"\n\n\
             [profiles.default]\nprovider = \"local\"\n",
        );
        assert!(cfg.anthropic.api_key.is_none());
        assert_eq!(cfg.anthropic.model, default_model());
    }

    /// The example config ships as the thing to copy, so a key in it that
    /// nothing reads would hand every new deployment a warning on its first
    /// start.
    #[test]
    fn the_example_config_has_no_unknown_keys() {
        let dir = tempfile::tempdir().unwrap();
        let host_path = dir.path().join("config.toml");
        std::fs::write(
            &host_path,
            include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/config.example.toml")),
        )
        .unwrap();

        let loaded = Config::load_layered(&host_path).unwrap();
        assert!(
            loaded.unknown.is_empty(),
            "config.example.toml contains key(s) nothing reads: {:?}",
            loaded.unknown
        );
    }

    #[test]
    fn workspace_dir_from_the_host_layer_locates_the_workspace_config() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("elsewhere");
        std::fs::create_dir_all(ws.join(".sapphire-agent")).unwrap();
        std::fs::write(
            ws.join(".sapphire-agent").join("config.toml"),
            "session_policy = \"none\"\n",
        )
        .unwrap();

        let host_path = dir.path().join("config.toml");
        std::fs::write(
            &host_path,
            format!(
                "workspace_dir = \"{}\"\n\n[anthropic]\napi_key = \"sk-test\"\n",
                ws.display().to_string().replace('\\', "\\\\")
            ),
        )
        .unwrap();

        let loaded = Config::load_layered(&host_path).unwrap();
        assert_eq!(loaded.config.session_policy, SessionPolicy::None);
    }

    #[test]
    fn a_workspace_config_that_fails_to_deserialize_falls_back_to_the_host_layer() {
        // The workspace may set `day_boundary_hour`,
        // and the host sets the same key, so `host wins` on the merge already
        // neutralises it before deserialization ever runs. This pins that the
        // fallback decision is made against the *merged* document, not the raw
        // workspace document — a naive implementation that validated the
        // workspace layer standalone would wrongly fall back here even though
        // the merged config is perfectly fine.
        let dir = tempfile::tempdir().unwrap();
        let host_path = dir.path().join("config.toml");
        std::fs::write(
            &host_path,
            "day_boundary_hour = 5\n\n[anthropic]\napi_key = \"sk-test\"\n",
        )
        .unwrap();
        let marker = dir.path().join(".sapphire-agent");
        std::fs::create_dir_all(&marker).unwrap();
        std::fs::write(marker.join("config.toml"), "day_boundary_hour = \"nine\"\n").unwrap();

        let loaded = Config::load_layered(&host_path).unwrap();
        assert_eq!(loaded.config.day_boundary_hour, 5);
    }

    #[test]
    fn a_workspace_config_that_fails_validation_falls_back_to_the_host_layer() {
        // The workspace may set `session_profile.*.profile`, but its chosen
        // profile does not exist. The merged document deserializes fine — it's
        // `Config::validate_profiles` that catches this, one layer past
        // `try_into()`, and it must fall back exactly as a deserialize failure
        // does.
        let dir = tempfile::tempdir().unwrap();
        let host_path = dir.path().join("config.toml");
        std::fs::write(&host_path, "[anthropic]\napi_key = \"sk-test\"\n").unwrap();
        let marker = dir.path().join(".sapphire-agent");
        std::fs::create_dir_all(&marker).unwrap();
        std::fs::write(
            marker.join("config.toml"),
            "[session_profile.x]\nprofile = \"does-not-exist\"\n",
        )
        .unwrap();

        let loaded = Config::load_layered(&host_path).unwrap();
        assert!(
            loaded.config.validate_session_profiles().is_empty(),
            "{:?}",
            loaded.config.validate_session_profiles()
        );
    }

    #[test]
    fn a_workspace_layer_giving_an_admin_profile_remote_agents_falls_back_to_the_host_layer() {
        // The host grants `ops` the admin group and defines a remote agent;
        // the workspace (which may not define `remote_agent` itself) points
        // `ops` at it. Each layer is fine alone, the merge is not: an admin
        // session that talks to another agent. The workspace layer is dropped.
        let dir = tempfile::tempdir().unwrap();
        let host_path = dir.path().join("config.toml");
        std::fs::write(
            &host_path,
            "[anthropic]\napi_key = \"sk-test\"\n\
             [profiles.p]\nprovider = \"anthropic\"\n\
             [tools.admin]\nenabled = true\n\
             [remote_agent.guest]\nendpoint = \"https://guest.example/a2a\"\n\
             token_env = \"GUEST_TOKEN\"\n\
             [permission_profile.root]\ntools = [\"admin\"]\n\
             [session_profile.ops]\nprofile = \"p\"\npermission = \"root\"\n",
        )
        .unwrap();
        let marker = dir.path().join(".sapphire-agent");
        std::fs::create_dir_all(&marker).unwrap();
        std::fs::write(
            marker.join("config.toml"),
            "[session_profile.ops]\nremote_agents = [\"guest\"]\n",
        )
        .unwrap();

        let loaded = Config::load_layered(&host_path).unwrap();
        let ops = loaded.config.session_profile("ops").expect("ops survives");
        assert_eq!(ops.permission.as_deref(), Some("root"));
        assert!(ops.remote_agents.is_empty(), "{:?}", ops.remote_agents);
        assert!(
            loaded.config.validate_session_profiles().is_empty(),
            "{:?}",
            loaded.config.validate_session_profiles()
        );
    }

    #[test]
    fn a_host_config_that_fails_validation_is_fatal_and_blames_the_host_file() {
        // The bad profile reference is the *host's*, and the workspace file is
        // innocent — it only sets an unrelated key. Falling back would return a
        // config that is still invalid while naming the workspace file as the
        // culprit, so the fallback has to re-validate and let a host-side
        // failure stay fatal.
        let dir = tempfile::tempdir().unwrap();
        let host_path = dir.path().join("config.toml");
        std::fs::write(
            &host_path,
            "[anthropic]\napi_key = \"sk-test\"\n\n[session_profile.x]\nprofile = \"does-not-exist\"\n",
        )
        .unwrap();
        let marker = dir.path().join(".sapphire-agent");
        std::fs::create_dir_all(&marker).unwrap();
        std::fs::write(marker.join("config.toml"), "day_boundary_hour = 4\n").unwrap();

        let err = Config::load_layered(&host_path)
            .expect_err("a host config that fails validation must not load");
        let rendered = format!("{err:#}");
        assert!(
            rendered.contains(&host_path.display().to_string()),
            "error should name the host config, got: {rendered}"
        );
        assert!(
            rendered.contains("does-not-exist"),
            "error should carry the validation failure, got: {rendered}"
        );
    }

    #[test]
    fn acp_absent_means_disabled() {
        let cfg = parse(
            r#"
[anthropic]
api_key = "test"
"#,
        );
        assert!(cfg.acp.is_none());
        assert!(!cfg.acp.as_ref().is_some_and(|c| c.enabled));
    }

    #[test]
    fn acp_block_parses_and_defaults_to_disabled() {
        let cfg = parse(
            r#"
[anthropic]
api_key = "test"

[acp]
"#,
        );
        assert!(!cfg.acp.as_ref().expect("[acp] parsed").enabled);

        let cfg = parse(
            r#"
[anthropic]
api_key = "test"

[acp]
enabled = true
"#,
        );
        assert!(cfg.acp.as_ref().expect("[acp] parsed").enabled);
    }

    /// The keepalive has to work for a config that never mentions it.
    ///
    /// An operator who enabled `/acp` before this setting existed is
    /// exactly the person whose connections a proxy is dropping, and they
    /// will not add a key they have never heard of. So the default is the
    /// fix, and 0 — "send no pings" — must not be what an absent key
    /// means, however natural a zero default looks for an integer.
    #[test]
    fn acp_keepalive_defaults_to_pinging_without_being_asked() {
        let cfg = parse(
            r#"
[anthropic]
api_key = "test"

[acp]
enabled = true
"#,
        );
        let acp = cfg.acp.as_ref().expect("[acp] parsed");
        assert_eq!(
            acp.keepalive_secs, 30,
            "an [acp] block with no keepalive_secs must still ping"
        );

        // Under the tightest common proxy default (nginx's 60s
        // `proxy_read_timeout`) the interval has to leave room for a ping
        // to land well inside the window, not merely to tie with it.
        assert!(
            acp.keepalive_secs * 2 <= 60,
            "the default interval must stay under half of a 60s proxy timeout"
        );
    }

    /// The escape hatch: an operator on a network that needs no keepalive,
    /// or debugging one, must be able to turn the timer off outright.
    #[test]
    fn acp_keepalive_can_be_switched_off() {
        let cfg = parse(
            r#"
[anthropic]
api_key = "test"

[acp]
enabled = true
keepalive_secs = 0
"#,
        );
        assert_eq!(cfg.acp.as_ref().expect("[acp] parsed").keepalive_secs, 0);
    }

    #[test]
    fn ambient_config_defaults_to_disabled_with_documented_values() {
        let cfg: crate::config::AmbientConfig = toml::from_str("").unwrap();
        assert!(!cfg.enabled, "ambient must be opt-in");
        assert_eq!(cfg.audio_retention_days, 7);
        assert_eq!(cfg.min_embed_ms, 1500);
        assert_eq!(cfg.match_threshold, 0.55);
        assert_eq!(cfg.promote_after_seconds, 60);
        assert_eq!(cfg.promote_after_days, 2);
        assert_eq!(cfg.max_queue, 1000);
        assert!(cfg.cache_dir.is_none());
    }

    #[test]
    fn ambient_converse_defaults_when_absent() {
        let cfg: crate::config::AmbientConfig = toml::from_str("enabled = true").unwrap();
        assert!(cfg.converse.wake_names.is_empty());
        assert_eq!(cfg.converse.end_phrases, vec!["おしまい".to_string()]);
        assert_eq!(cfg.converse.idle_timeout_secs, 20);
        assert!(!cfg.converse.enabled());
    }

    #[test]
    fn ambient_converse_parses_wake_names() {
        let cfg: crate::config::AmbientConfig = toml::from_str(
            r#"
[converse]
wake_names = ["さふぃーな", "saphina"]
"#,
        )
        .unwrap();
        assert!(cfg.converse.enabled());
        assert_eq!(cfg.converse.wake_names, vec!["さふぃーな", "saphina"]);
        // `[ambient]` itself is off, so conversation is not live.
        assert!(!cfg.conversation_enabled());
        assert!(!cfg.live_converse().enabled());
    }

    #[test]
    fn conversation_is_live_only_with_ambient_on_and_a_wake_name() {
        let cfg: crate::config::AmbientConfig = toml::from_str(
            r#"
enabled = true
[converse]
wake_names = ["さふぃーな"]
"#,
        )
        .unwrap();
        assert!(cfg.conversation_enabled());
        assert_eq!(cfg.live_converse().wake_names, vec!["さふぃーな"]);
    }

    #[test]
    fn ambient_converse_rejects_zero_idle_timeout() {
        let cfg = parse(
            r#"
[anthropic]
api_key = "test"

[ambient.converse]
idle_timeout_secs = 0
"#,
        );
        let errors = cfg.validate_session_profiles();
        assert!(
            errors
                .iter()
                .any(|e| e.contains("ambient.converse.idle_timeout_secs")),
            "got: {errors:?}"
        );
    }

    #[test]
    fn ambient_model_fields_default_to_unset() {
        let cfg: crate::config::AmbientConfig = toml::from_str("").unwrap();
        assert!(cfg.vad_model_dir.is_none());
        assert!(cfg.embedding_model_dir.is_none());
        assert_eq!(cfg.vad_threshold, 0.5);
        assert_eq!(cfg.embedding_num_threads, 2);
    }

    #[test]
    fn ambient_model_fields_parse_from_toml() {
        let cfg: crate::config::AmbientConfig = toml::from_str(
            r#"
embedding_model_dir = "/models/3dspeaker"
vad_model_dir = "/models/silero"
vad_threshold = 0.6
embedding_num_threads = 4
"#,
        )
        .unwrap();
        assert_eq!(
            cfg.embedding_model_dir.as_deref(),
            Some("/models/3dspeaker")
        );
        assert_eq!(cfg.vad_model_dir.as_deref(), Some("/models/silero"));
        assert_eq!(cfg.vad_threshold, 0.6);
        assert_eq!(cfg.embedding_num_threads, 4);
    }

    /// 既定値は「中断できる経路は無制限、できない経路は有限」。`0` が
    /// 無制限を意味することと、省略時にその既定が入ることを両方留める。
    #[test]
    fn tool_rounds_default_to_unbounded_interactive_and_a_bounded_rest() {
        let rounds = crate::config::ToolRounds::default();
        assert_eq!(rounds.interactive, 0, "ACP は既定で無制限");
        assert_eq!(rounds.unattended, 25);
    }

    /// `[tools]` を書きつつ `tool_rounds` を省いた設定が、既定値で埋まる。
    /// `#[serde(default)]` が無いとここで落ちる。
    #[test]
    fn tools_config_without_tool_rounds_falls_back_to_the_default() {
        let tools: crate::config::ToolsConfig =
            toml::from_str("tavily_api_key = \"tvly-x\"").unwrap();
        assert_eq!(tools.tool_rounds, crate::config::ToolRounds::default());
    }

    /// 書かれた値がそのまま読める。
    #[test]
    fn tool_rounds_round_trip_from_toml() {
        let tools: crate::config::ToolsConfig =
            toml::from_str("[tool_rounds]\ninteractive = 40\nunattended = 3").unwrap();
        assert_eq!(tools.tool_rounds.interactive, 40);
        assert_eq!(tools.tool_rounds.unattended, 3);
    }

    /// A table that names one field still gets the default for the other.
    /// This is what the per-field `#[serde(default = "…")]` attributes are
    /// for — the container-level default only covers a missing table.
    #[test]
    fn a_partial_tool_rounds_table_fills_the_other_field_from_the_default() {
        let tools: crate::config::ToolsConfig =
            toml::from_str("[tool_rounds]\ninteractive = 40").unwrap();
        assert_eq!(tools.tool_rounds.interactive, 40);
        assert_eq!(tools.tool_rounds.unattended, 25);
    }

    /// An existing config names none of the #258 timeouts; it has to come up
    /// with every deadline on, not with none of them.
    #[test]
    fn the_timeouts_default_on_when_a_config_names_none_of_them() {
        let cfg = parse(
            r#"
[anthropic]
api_key = "test"

[providers.local]
type = "openai_compatible"
base_url = "http://127.0.0.1:8080/v1"
model = "m"
"#,
        );
        assert_eq!(cfg.anthropic.connect_timeout_secs, 15);
        assert_eq!(cfg.anthropic.stream_idle_timeout_secs, 300);
        let ProviderConfig::OpenAiCompatible(local) = &cfg.providers["local"];
        assert_eq!(local.connect_timeout_secs, 15);
        assert_eq!(local.stream_idle_timeout_secs, 300);
        assert_eq!(
            cfg.tools.subagent.turn_timeout(),
            Some(std::time::Duration::from_secs(3600))
        );
    }

    /// `0` turns the subagent deadline off, the same spelling
    /// `[tools.tool_rounds]` uses for unbounded.
    #[test]
    fn a_zero_subagent_turn_timeout_means_no_deadline() {
        let tools: crate::config::ToolsConfig =
            toml::from_str("[subagent]\nturn_timeout_secs = 0").unwrap();
        assert_eq!(tools.subagent.turn_timeout(), None);
    }

    /// The nesting-depth cap defaults to 2: main(0) -> plan(1) ->
    /// explorer(2) fits under it, and nothing deeper is delegated.
    #[test]
    fn subagent_max_depth_defaults_to_two() {
        let tools: crate::config::ToolsConfig = toml::from_str("[subagent]").unwrap();
        assert_eq!(tools.subagent.max_depth, 2);
    }

    /// A written value is read back as-is, `0` — delegation forbidden
    /// outright — included.
    #[test]
    fn subagent_max_depth_reads_from_toml() {
        let tools: crate::config::ToolsConfig =
            toml::from_str("[subagent]\nmax_depth = 0").unwrap();
        assert_eq!(tools.subagent.max_depth, 0);
    }

    /// R3: the three presets, and `permission` absent means the implicit `"default"`.
    #[test]
    fn permission_profile_presets_are_admin_default_and_chat() {
        let cfg = Config::for_test();
        assert_eq!(
            cfg.permission_profile("admin").tools,
            vec![
                ToolGroup::Fs,
                ToolGroup::Shell,
                ToolGroup::Mcp,
                ToolGroup::Admin,
                ToolGroup::Skills
            ]
        );
        // R3: `default` is fs + mcp — deliberately not `shell` (decision 3: a shell
        // turn could rewrite the admin-domain definitions raw) and not `admin`.
        assert_eq!(
            cfg.permission_profile("default").tools,
            vec![ToolGroup::Fs, ToolGroup::Mcp]
        );
        assert!(cfg.permission_profile("chat").tools.is_empty());
        assert!(!cfg.permission_profile("default").lists(ToolGroup::Shell));
        assert!(cfg.permission_profile("default").lists(ToolGroup::Mcp));
    }

    /// `[tools.page_fetch]` reads from TOML, and an absent section falls
    /// back to the defaults: 512 KiB, 30 s, private ranges refused.
    ///
    /// The fragment is parsed into `PageFetchConfig` itself. Parsing the
    /// root-level `[tools.page_fetch]` path into `ToolsConfig` reads
    /// nothing — the nested header reopens the root `tools` table, so
    /// `page_fetch` lands beside the real field and is dropped silently
    /// (issue #447). The nested path works once the document has the
    /// parent table as its own table, which is what a real config.toml
    /// always has.
    #[test]
    fn page_fetch_config_defaults_and_toml() {
        // Defaults with the section absent. The document is empty, not
        // `[tools]`: a bare `[tools]` header reopens the root tools table
        // and the fragment parses into nothing (the #447 trap) — the
        // section's own path is what the third block below covers.
        let tools: crate::config::ToolsConfig = toml::from_str("").unwrap();
        assert_eq!(tools.page_fetch.max_bytes, 512 * 1024);
        assert_eq!(tools.page_fetch.timeout_secs, 30);
        assert!(!tools.page_fetch.allow_private);
        assert_eq!(tools.page_fetch.user_agent, "sapphire-agent/page_fetch");

        // The section's own fields, parsed into the struct itself.
        let page_fetch: crate::config::PageFetchConfig = toml::from_str(
            r#"max_bytes = 4096
allow_private = true
user_agent = "test/1"
"#,
        )
        .unwrap();
        assert_eq!(page_fetch.max_bytes, 4096);
        assert!(page_fetch.allow_private);
        assert_eq!(page_fetch.user_agent, "test/1");
        // Untouched fields keep their defaults.
        assert_eq!(page_fetch.timeout_secs, 30);

        // The nested path, read through the whole config where the
        // parent table is a table of its own.
        let cfg: crate::config::Config = toml::from_str(
            r#"[anthropic]
api_key = "test"

[tools.page_fetch]
max_bytes = 8192
allow_private = true
"#,
        )
        .unwrap();
        assert_eq!(cfg.tools.page_fetch.max_bytes, 8192);
        assert!(cfg.tools.page_fetch.allow_private);
        assert_eq!(cfg.tools.page_fetch.timeout_secs, 30);
    }

    /// #436: the host-path guard fires for worker-shaped profiles —
    /// `shell` or `fs` without `admin` — and not for the others.
    #[test]
    fn the_host_path_guard_tracks_the_worker_shape() {
        let cfg = Config::parse_for_test(
            "[anthropic]\napi_key = \"test\"\n\
             [permission_profile.worker]\ntools = [\"fs\", \"shell\", \"mcp\"]\n\
             [permission_profile.fsworker]\ntools = [\"fs\"]\n\
             [permission_profile.shellonly]\ntools = [\"shell\"]\n\
             [session_profile.aut]
profile = \"default\"\npermission = \"worker\"\n\
             [session_profile.fsw]
profile = \"default\"\npermission = \"fsworker\"\n\
             [session_profile.sh]
profile = \"default\"\npermission = \"shellonly\"\n\
             [session_profile.adm]
profile = \"default\"\npermission = \"admin\"\n\
             [session_profile.def]
profile = \"default\"\n\
             [permission_profile.mcponly]
tools = [\"mcp\"]\n\
             [session_profile.mcp]
profile = \"default\"\npermission = \"mcponly\"\n\
             [session_profile.chatroom]
profile = \"default\"\npermission = \"chat\"\n",
        );
        assert!(cfg.guards_host_paths("aut"));
        assert!(cfg.guards_host_paths("fsw"));
        assert!(cfg.guards_host_paths("sh"));
        assert!(!cfg.guards_host_paths("adm"), "admin may write anywhere");
        // `default` lists fs (and mcp) without admin — the guard fires for
        // it too: fs-only is still a worker shape.
        assert!(cfg.guards_host_paths("def"));
        // Neither shell nor fs listed: nothing to guard. `chat` is the
        // built-in empty preset; `mcp` an operator profile with mcp only.
        assert!(
            !cfg.guards_host_paths("chatroom"),
            "the chat preset lists no tools"
        );
        assert!(
            !cfg.guards_host_paths("mcp"),
            "mcp-only is not a worker shape"
        );
    }

    /// Skills follow the session's permission profile, not its memory
    /// namespace: two sessions sharing a namespace can differ.
    #[test]
    fn skills_are_granted_by_the_permission_profile() {
        let cfg = Config::parse_for_test(
            "[anthropic]\napi_key = \"test\"\n\
             [permission_profile.dev]\ntools = [\"fs\", \"skills\"]\n\
             [session_profile.zed]\nprofile = \"default\"\npermission = \"dev\"\n\
             [session_profile.room]\nprofile = \"default\"\n\
             [session_profile.ops]\nprofile = \"default\"\npermission = \"admin\"\n",
        );
        assert!(cfg.skills_allowed("zed"));
        assert!(
            !cfg.skills_allowed("room"),
            "default preset grants no skills"
        );
        assert!(cfg.skills_allowed("ops"), "admin preset grants skills");
        assert!(!cfg.skills_allowed("default"));
    }

    /// `[tools.skills] enabled = false` is the host's veto over any grant.
    #[test]
    fn the_host_switch_vetoes_a_skills_grant() {
        let base =
            "[anthropic]\napi_key = \"test\"\n[permission_profile.default]\ntools = [\"skills\"]\n";
        assert!(Config::parse_for_test(base).skills_allowed("default"));
        let off = Config::parse_for_test(&format!("{base}[tools.skills]\nenabled = false\n"));
        assert!(!off.skills_allowed("default"));
    }

    /// The old namespace switch refuses startup with where it went.
    #[test]
    fn the_namespace_skills_switch_is_a_migration_error() {
        let cfg = Config::parse_for_test(
            "[anthropic]\napi_key = \"test\"\n[memory_namespace.dev]\nskills = true\n",
        );
        let errors = cfg.migration_errors();
        assert!(
            errors
                .iter()
                .any(|e| e.contains("[memory_namespace.dev].skills")
                    && e.contains("permission_profile")),
            "got: {errors:?}"
        );
    }

    /// Decision 3: an operator-written section wins over the built-in preset of the same
    /// name, and the built-in table is the fallback — same shape as the LLM-profile
    /// resolution. And what a session profile's `permission` names is what governs:
    /// absent means `"default"`, never the session profile's own name guessed at.
    #[test]
    fn an_operator_permission_profile_overrides_a_preset_and_a_session_names_one() {
        let cfg = Config::parse_for_test(
            "[anthropic]\napi_key = \"test\"\n\n[permission_profile.default]\ntools = [\"shell\"]\n",
        );
        assert_eq!(
            cfg.permission_profile("default").tools,
            vec![ToolGroup::Shell]
        );

        let named = Config::parse_for_test(
            "[anthropic]\napi_key = \"test\"\n\n[session_profile.ops]\nprofile = \"dev\"\npermission = \"admin\"\n",
        );
        assert_eq!(
            named
                .session_profile("ops")
                .expect("the section parses")
                .permission
                .as_deref(),
            Some("admin")
        );
        // The chain: session profile -> the permission profile its `permission` names.
        assert_eq!(named.permission_profile_name_for_session("ops"), "admin");
        let unnamed = Config::parse_for_test(
            "[anthropic]\napi_key = \"test\"\n\n[session_profile.ops]\nprofile = \"dev\"\n",
        );
        assert_eq!(
            unnamed.permission_profile_name_for_session("ops"),
            DEFAULT_PROFILE_NAME
        );
    }

    /// R2/R7: two different keys. `fs` enabled here and listed by the profile the only
    /// session profile names: registered. `admin` enabled here and listed by nobody: not
    /// registered at all (decision 4). And the converse half: listed, off on this host.
    #[test]
    fn a_group_is_registered_only_when_enabled_here_and_listed_by_a_profile() {
        let both = Config::parse_for_test(
            "[anthropic]\napi_key = \"test\"\n\n\
             [session_profile.ops]\nprofile = \"dev\"\npermission = \"ops\"\n\
             [permission_profile.ops]\ntools = [\"fs\"]\n\n[tools.fs]\nenabled = true\n[tools.shell]\nenabled = true\n[tools.admin]\nenabled = true\n",
        );
        assert!(both.group_enabled(ToolGroup::Fs) && both.group_registered(ToolGroup::Fs));

        let off = Config::parse_for_test("[anthropic]\napi_key = \"test\"\n");
        assert!(!off.group_enabled(ToolGroup::Fs));
        assert!(
            !off.group_registered(ToolGroup::Fs),
            "listed by the `default` preset, switched off on this host"
        );

        let unlisted = Config::parse_for_test(
            "[anthropic]\napi_key = \"test\"\n\n\
             [session_profile.ops]\nprofile = \"dev\"\npermission = \"chat\"\n\n[tools.fs]\nenabled = true\n[tools.shell]\nenabled = true\n[tools.admin]\nenabled = true\n",
        );
        assert!(unlisted.group_enabled(ToolGroup::Admin));
        assert!(
            !unlisted.group_registered(ToolGroup::Admin),
            "enabled, and the `admin` preset lists it, but no effective profile here does"
        );
    }
    #[test]
    fn validate_reports_unknown_permission_profiles_but_accepts_presets_and_sections() {
        let cfg = Config::parse_for_test(
            "[profiles.dev]\nprovider = \"anthropic\"\n\n\
             [session_profile.ops]\nprofile = \"dev\"\npermission = \"typo\"\n",
        );
        let errors = cfg.validate_session_profiles();
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(
            errors[0].contains("unknown permission_profile 'typo'"),
            "{errors:?}"
        );
        for name in ["admin", "default", "chat", "custom"] {
            let mut valid = cfg.clone();
            valid
                .permission_profiles
                .insert("custom".into(), PermissionProfileConfig::default());
            valid.session_profiles.get_mut("ops").unwrap().permission = Some(name.into());
            assert!(valid.validate_session_profiles().is_empty(), "{name}");
        }
    }

    #[test]
    fn effective_profiles_use_referenced_presets_and_operator_overrides() {
        let cfg = Config::parse_for_test(
            "[session_profile.ops]\nprofile = \"dev\"\npermission = \"admin\"\n\n\
             [permission_profile.admin]\ntools = []\n\n\
             [tools.fs]\nenabled = true\n[tools.shell]\nenabled = true\n[tools.admin]\nenabled = true\n",
        );
        assert!(
            cfg.group_registered(ToolGroup::Fs),
            "implicit default still lists fs"
        );
        assert!(
            !cfg.group_registered(ToolGroup::Shell),
            "override replaces the preset"
        );
        assert!(
            !cfg.group_registered(ToolGroup::Admin),
            "override replaces the preset"
        );
        let mut named = cfg.clone();
        named.permission_profiles.remove("admin");
        assert!(named.group_registered(ToolGroup::Shell));
        assert!(named.group_registered(ToolGroup::Admin));
        let mut section = Config::for_test();
        section.tools.shell.enabled = true;
        section.permission_profiles.insert(
            "custom".into(),
            PermissionProfileConfig {
                tools: vec![ToolGroup::Shell],
            },
        );
        assert!(
            section.group_registered(ToolGroup::Shell),
            "operator sections are effective"
        );
    }
    #[test]
    fn legacy_admin_room_profiles_key_no_longer_grants_access() {
        let cfg = Config::parse_for_test("[tools.admin]\nroom_profiles = [\"ops\"]\n");
        assert!(!cfg.group_registered(ToolGroup::Admin));
        assert!(
            !cfg.permission_profile(&cfg.permission_profile_name_for_session("ops"))
                .lists(ToolGroup::Admin)
        );
        assert!(
            cfg.migration_errors()
                .iter()
                .any(|e| e.contains("room_profiles"))
        );
    }

    // ---- remote agents ----

    /// A config with a `liaison` session profile (home `liaison`, permission
    /// `none` listing `tools`, `session_extra` lines in its table) plus an
    /// operator `op` profile, with `extra` appended.
    fn liaison_with(tools: &str, session_extra: &str, extra: &str) -> Config {
        parse(&format!(
            r#"
[profiles.p]
provider = "anthropic"

[remote_agent.peer]
endpoint = "https://peer.example/a2a"
token_env = "PEER_TOKEN"

[remote_agent.unused]
endpoint = "https://unused.example/a2a"
token_env = "UNUSED_TOKEN"

[permission_profile.none]
tools = [{tools}]

[session_profile.op]
profile = "p"
memory_namespace = "op"

[session_profile.liaison]
profile = "p"
memory_namespace = "liaison"
permission = "none"
remote_agents = ["peer"]
{session_extra}

{extra}
"#
        ))
    }

    /// The two home namespaces, with no edges between them.
    const NS: &str = "[memory_namespace.liaison]\n[memory_namespace.op]\n";

    /// The intended setup (no tools, no outbound tools) over `namespaces`.
    fn liaison_namespaces(namespaces: &str) -> Config {
        liaison_with("", "outbound_tools = false", namespaces)
    }

    /// The intended setup over [`NS`], plus `extra` top-level config.
    fn liaison_config(extra: &str) -> Config {
        liaison_namespaces(&format!("{NS}{extra}"))
    }

    fn assert_one_warning(cfg: &Config, keyword: &str) {
        let w = cfg.remote_agent_warnings();
        assert_eq!(w.len(), 1, "expected one warning, got {w:?}");
        assert!(w[0].contains(keyword), "{keyword:?} not in {:?}", w[0]);
        assert!(w[0].contains("liaison"), "profile not named in {:?}", w[0]);
    }

    #[test]
    fn remote_agents_must_be_known() {
        let cfg = parse(
            r#"
[profiles.p]
provider = "anthropic"
[session_profile.liaison]
profile = "p"
remote_agents = ["nope"]
"#,
        );
        assert!(
            cfg.validate_session_profiles()
                .iter()
                .any(|e| e == "session_profile 'liaison' lists unknown remote_agent 'nope'"),
            "{:?}",
            cfg.validate_session_profiles()
        );
    }

    #[test]
    fn remote_agents_refuse_admin() {
        let cfg = liaison_with("\"admin\"", "outbound_tools = false", NS);
        let errors = cfg.validate_session_profiles();
        assert!(
            errors.iter().any(|e| e.contains("admin")
                && e.contains("remote_agents")
                && e.contains("liaison")),
            "{errors:?}"
        );
        // Without remote agents, admin is the operator's business.
        let cfg = parse(
            "[profiles.p]\nprovider = \"anthropic\"\n[permission_profile.root]\ntools = [\"admin\"]\n[session_profile.fine]\nprofile = \"p\"\npermission = \"root\"\n",
        );
        assert!(cfg.validate_session_profiles().is_empty());
    }

    #[test]
    fn missing_remote_agent_tokens_only_for_used_agents() {
        let cfg = liaison_config("");
        let lines = cfg.missing_remote_agent_tokens(&|_| None);
        assert_eq!(
            lines,
            vec!["remote_agent 'peer': environment variable 'PEER_TOKEN' is not set".to_string()]
        );
        assert!(
            cfg.missing_remote_agent_tokens(&|v| (v == "PEER_TOKEN").then(|| "t".into()))
                .is_empty()
        );
    }

    #[test]
    fn remote_agent_warnings_cover_each_cause() {
        for group in ["fs", "shell", "mcp", "skills"] {
            let cfg = liaison_with(&format!("\"{group}\""), "outbound_tools = false", NS);
            let w = cfg.remote_agent_warnings();
            assert_eq!(w.len(), 1, "{group}: {w:?}");
            assert!(w[0].contains(&format!("'{group}'")) && w[0].contains("liaison"));
        }
        assert_one_warning(
            &liaison_config("[acp]\nstdio_session_profile = \"liaison\""),
            "ACP",
        );
        assert_one_warning(
            &liaison_with("", "outbound_tools = false\ndevices = [\"phone\"]", NS),
            "devices",
        );
        assert_one_warning(&liaison_with("", "", NS), "outbound");
        assert_one_warning(&liaison_with("", "outbound_tools = true", NS), "outbound");
        // Another profile's chain holds a namespace the liaison can write.
        assert_one_warning(
            &liaison_namespaces(
                "[memory_namespace.liaison]\n[memory_namespace.op]\ninclude = [\"liaison\"]",
            ),
            "auto-injected",
        );
        // The liaison's chain reaches another profile's home.
        assert_one_warning(
            &liaison_namespaces(
                "[memory_namespace.liaison]\nimport = [\"op\"]\n[memory_namespace.op]",
            ),
            "home namespace",
        );
    }

    #[test]
    fn intended_liaison_setup_has_no_warnings() {
        let cfg = liaison_namespaces(
            r#"
[memory_namespace.public]
[memory_namespace.liaison]
import = ["public"]
[memory_namespace.op]
include = ["public"]
"#,
        );
        assert_eq!(cfg.remote_agent_warnings(), Vec::<String>::new());
        assert!(cfg.validate_session_profiles().is_empty());
    }
}
