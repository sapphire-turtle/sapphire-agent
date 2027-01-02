pub(crate) mod a2a_tools;
pub mod acp_client;
pub mod ambient_tools;
pub mod ask_human;
pub mod attachment_tools;
pub mod avatar_tools;
pub(crate) mod background_shell;
pub mod background_tools;
pub mod builtin_tools;
pub mod client_exec;
pub mod client_tools;
pub mod config_tools;
pub mod page_tools;
pub mod policy;
pub mod random_tools;
pub mod session_tools;
pub mod skill_tools;
pub mod subagent;
pub mod timer_tools;
pub mod workspace_tools;

use crate::config::{Config, McpServerConfig, ToolGroup};
use crate::mcp_client::{self, McpClient, build_tools_for_client};
use crate::provider::{ToolCall, ToolSpec};
pub use agent_client_protocol::v1::schema::ToolKind;
use anyhow::Result;
use async_trait::async_trait;
use policy::ToolEntry;
use std::sync::Arc;
use tokio::sync::RwLock;
use tracing::{info, warn};

/// Output of a tool execution.
///
/// Most tools return only text — for those, construct via `String` (impl
/// `From<String>` below). Tools that also need to deliver image bytes to
/// a multimodal model (e.g. `recall_image`, fetching a past image from
/// the cache) populate `images` so the agent runtime can attach them to
/// the user message carrying the tool_result block.
#[derive(Debug, Clone, Default)]
pub struct ToolOutput {
    /// Text content of the tool result.
    pub text: String,
    /// Optional inline image attachments — `(media_type, data_base64)`.
    /// Attached as `ContentPart::Image` parts on the tool_result user
    /// message; only providers that understand image input use them.
    pub images: Vec<(String, String)>,
}

impl From<String> for ToolOutput {
    fn from(text: String) -> Self {
        Self {
            text,
            images: Vec::new(),
        }
    }
}

impl From<&str> for ToolOutput {
    fn from(text: &str) -> Self {
        Self::from(text.to_string())
    }
}

/// A tool the agent can invoke.
#[async_trait]
pub trait Tool: Send + Sync {
    /// The spec advertised to the LLM.
    fn spec(&self) -> &ToolSpec;

    /// Execute the tool with the given JSON input. Used by all tools
    /// that return only text — which is most of them.
    async fn execute(&self, input: &serde_json::Value) -> Result<String>;

    /// Execute the tool and return a `ToolOutput` carrying both text
    /// and any image attachments. The default impl wraps `execute`;
    /// override when the tool needs to return image bytes (e.g.
    /// `recall_image`).
    async fn execute_full(&self, input: &serde_json::Value) -> Result<ToolOutput> {
        Ok(ToolOutput::from(self.execute(input).await?))
    }
}

/// A collection of tools with their specs.
///
/// Tools and specs are behind a `RwLock` so that MCP server tool lists can be
/// refreshed at runtime when a `notifications/tools/list_changed` is received.
pub struct ToolSet {
    inner: RwLock<ToolSetInner>,
    /// MCP clients whose `tools_changed` flag is checked before each turn.
    mcp_clients: Vec<Arc<McpClient>>,
    #[allow(dead_code)] // Read by entries; turn-loop adoption follows in Task 6.
    config: Config,
}

struct ToolSetInner {
    tools: Vec<Arc<dyn Tool>>,
    specs: Vec<ToolSpec>,
}

impl ToolSet {
    pub fn new(
        tools: Vec<Box<dyn Tool>>,
        mcp_clients: Vec<Arc<McpClient>>,
        config: &Config,
    ) -> Self {
        let specs = tools.iter().map(|t| t.spec().clone()).collect();
        // `Box` at the public API (every call site already builds one),
        // `Arc` in storage — see `execute` below for why: a tool's
        // execution must be clonable out from under the read guard
        // rather than run while the guard is held.
        let tools: Vec<Arc<dyn Tool>> = tools.into_iter().map(Arc::from).collect();
        Self {
            inner: RwLock::new(ToolSetInner { tools, specs }),
            mcp_clients,
            config: config.clone(),
        }
    }

    /// The specs a particular turn should see.
    ///
    /// A tool the caller cannot use is worse than absent: the model
    /// spends a round trip discovering the refusal, and on an ACP
    /// session it may pick the host's `file_read` when it meant the
    /// editor's.
    pub async fn specs_filtered(&self, keep: impl Fn(&str) -> bool) -> Vec<ToolSpec> {
        self.inner
            .read()
            .await
            .specs
            .iter()
            .filter(|s| keep(&s.name))
            .cloned()
            .collect()
    }

    /// Registration metadata, read from the same live specs discovery advertises.
    #[allow(dead_code)] // Turn-loop adoption follows in Task 6.
    pub async fn entries(&self) -> Vec<(String, ToolEntry)> {
        self.inner
            .read()
            .await
            .specs
            .iter()
            .map(|spec| {
                (
                    spec.name.to_string(),
                    ToolEntry::from_spec(spec, &self.config),
                )
            })
            .collect()
    }

    /// Execute a tool call. The returned `ToolOutput` carries the
    /// text result plus any image attachments the tool produced; the
    /// caller is responsible for assembling them into a tool_result
    /// user message.
    ///
    /// The text is capped here — see `truncate_output`. Note this is
    /// not *quite* every tool_result the model sees: a call refused by
    /// the permission gate never reaches this function, and its
    /// `ToolOutput` is built directly by the caller
    /// (`src/serve/mod.rs`, `src/agent.rs`). Those strings come from
    /// `policy::refusal_message` and are short by construction, but
    /// anything added on that path is NOT capped by this.
    ///
    /// The read guard is held only long enough to find and clone the
    /// matching `Arc<dyn Tool>` — never across `execute_full` itself.
    /// That matters beyond ordinary lock hygiene: `subagent`
    /// (`crate::tools::subagent::SubagentTool`) runs *inside* this
    /// function and drives a whole nested `TurnLoop`, whose own tool
    /// calls come back through this very function on the same task.
    /// `tokio::sync::RwLock` is task-fair — a reader blocks as soon as a
    /// writer is queued — so holding the guard here across execution
    /// would let a concurrent writer (an MCP `tools/list_changed`
    /// refresh via `refresh_if_needed`, or `mcp_reconnect`) queue behind
    /// this call and then block the nested re-entrant read behind
    /// *that* writer, with nothing left to release either side: the
    /// whole `ToolSet`, on every transport, stops answering until
    /// restart. Cloning the `Arc` and dropping the guard before
    /// `execute_full` removes the possibility outright, for `subagent`
    /// and for every other tool alike — including `mcp_reconnect`
    /// itself, which no longer deadlocks on its own write lock while
    /// its own call's read guard is still held (#201).
    pub async fn execute(&self, call: &ToolCall) -> ToolOutput {
        let tool = {
            let inner = self.inner.read().await;
            inner
                .tools
                .iter()
                .find(|t| t.spec().name == call.name)
                .cloned()
        };
        let Some(tool) = tool else {
            return ToolOutput::from(format!("Unknown tool: {}", call.name));
        };
        let mut output = match tool.execute_full(&call.input).await {
            Ok(output) => output,
            Err(e) => ToolOutput::from(format!("Error: {e:#}")),
        };
        output.text = truncate_output(&output.text);
        output
    }

    /// Install `client`'s listed tools, replacing any it already has
    /// here (everything under its `tool_prefix`). The one way a client's
    /// tools get in: a refresh and a listing that race — an ACP session's
    /// initial listing (`serve::acp_mcp::ClientMcp`) and a turn's
    /// `refresh_if_needed` — must leave one copy, not two, or the provider
    /// is sent duplicate tool names.
    pub async fn install_client_tools(
        &self,
        client: &Arc<McpClient>,
        remote_tools: Vec<mcp_client::RemoteToolSpec>,
    ) -> usize {
        let new_tools = build_tools_for_client(client, remote_tools);
        let prefix = client.tool_prefix();
        let mut inner = self.inner.write().await;
        inner.tools.retain(|t| !t.spec().name.starts_with(&prefix));
        inner.specs.retain(|s| !s.name.starts_with(&prefix));
        for tool in new_tools {
            inner.specs.push(tool.spec().clone());
            inner.tools.push(Arc::from(tool));
        }
        inner.tools.len()
    }

    /// Check all MCP clients for `tools_changed` flags and refresh their
    /// tools if needed.  Should be called before each LLM turn.
    pub async fn refresh_if_needed(&self) {
        for client in &self.mcp_clients {
            if !client.take_tools_changed() {
                continue;
            }
            if let Err(e) = self.refresh_client_tools(client).await {
                warn!("MCP '{}': failed to refresh tools: {e:#}", client.name());
            }
        }
    }

    /// Re-list a client's tools and swap them into the ToolSet.
    async fn refresh_client_tools(&self, client: &Arc<McpClient>) -> Result<()> {
        info!("MCP '{}': refreshing tool list", client.name());
        let remote_tools = client.list_tools().await?;
        let total = self.install_client_tools(client, remote_tools).await;
        info!(
            "MCP '{}': tool list refreshed ({total} total tools)",
            client.name(),
        );
        Ok(())
    }

    /// The connected client for the MCP server called `name`, if it connected.
    #[allow(dead_code)] // No caller since the timer moved back into the agent.
    pub fn mcp_client(&self, name: &str) -> Option<Arc<McpClient>> {
        self.mcp_clients.iter().find(|c| c.name() == name).cloned()
    }

    /// Names of configured MCP servers (for tool discovery / error messages).
    pub fn mcp_server_names(&self) -> Vec<String> {
        self.mcp_clients
            .iter()
            .map(|c| c.name().to_string())
            .collect()
    }

    /// Reconnect one MCP server by name and refresh its tool list.
    /// Returns a human-readable status summary.
    pub async fn reconnect_mcp_server(&self, name: &str) -> Result<String> {
        let client = self
            .mcp_clients
            .iter()
            .find(|c| c.name() == name)
            .ok_or_else(|| anyhow::anyhow!("unknown MCP server: {name}"))?;

        client.reconnect().await?;
        self.refresh_client_tools(client).await?;
        Ok(format!(
            "Reconnected MCP server '{name}' and refreshed its tools."
        ))
    }

    /// Register an additional tool after construction.
    pub async fn register_tool(&self, tool: Box<dyn Tool>) {
        let mut inner = self.inner.write().await;
        inner.specs.push(tool.spec().clone());
        inner.tools.push(Arc::from(tool));
    }

    /// Swap, in place, the spec discovery hands the model for a tool
    /// that is already registered.
    ///
    /// This exists because `Tool::spec` returns a borrow: a tool whose
    /// description depends on state it can change has no way to publish
    /// that state through its own `spec()` — there is nowhere for the
    /// borrow to come from that outlives the lock guarding the state.
    /// So the spec the model is offered is kept here instead, as the
    /// authoritative copy, and whatever changes the state updates this
    /// copy too: `subagent`'s definition list is the first such state
    /// (#265), swapped with `SubagentTool::set_agents` and rendered by
    /// `SubagentTool::live_spec`.
    ///
    /// Replace only. An unregistered `name` is a `warn!` and nothing
    /// else, on purpose: pushing the spec anyway would leave the set
    /// offering a name `execute` cannot dispatch, which is worse than
    /// not offering it at all — the model would call it, spend a round
    /// trip, and get `Unknown tool` back for something it was just told
    /// exists. Adding a tool is `register_tool`, which carries the tool
    /// itself.
    ///
    /// Callable from inside `Tool::execute`, which is how the config
    /// tools will reach it: `execute` clones the `Arc<dyn Tool>` it
    /// matched and drops its read guard before calling into that tool,
    /// so this write does not queue behind a guard the caller itself
    /// still holds.
    pub async fn replace_spec(&self, name: &str, spec: ToolSpec) {
        let mut inner = self.inner.write().await;
        match inner.specs.iter_mut().find(|s| s.name == name) {
            Some(existing) => *existing = spec,
            None => warn!("replace_spec: no registered tool named '{name}'"),
        }
    }
}

/// Build the default tool set backed by a sapphire-framework WorkspaceState.
///
/// `tavily_api_key`: if provided, the `web_search` tool is included.
/// `mcp_servers`: external MCP servers whose tools are registered with the
/// naming convention `mcp__<name>__<tool_name>`.
/// `day_boundary_hour`: what `current_time` reports as the agent's
/// logical day.
/// `config`: only enabled groups listed by an effective profile are registered.
pub async fn default_tool_set(
    state: Arc<sapphire_framework::workspace::WorkspaceState>,
    tavily_api_key: Option<String>,
    mcp_servers: &[McpServerConfig],
    day_boundary_hour: u8,
    config: &Config,
) -> Arc<ToolSet> {
    use attachment_tools::ImageReadTool;
    use builtin_tools::*;
    use client_tools::*;
    use session_tools::{CurrentTimeTool, SessionResetTool};
    use workspace_tools::*;

    let workspace_root = state.workspace.root.clone();

    let mut tools: Vec<Box<dyn Tool>> = vec![
        Box::new(CurrentTimeTool::new(day_boundary_hour)),
        Box::new(SessionResetTool::new()),
        Box::new(MemoryAddTool::new(Arc::clone(&state))),
        Box::new(MemoryReadTool::new(Arc::clone(&state))),
        Box::new(MemoryAppendTool::new(Arc::clone(&state))),
        Box::new(MemoryUpdateTool::new(Arc::clone(&state))),
        Box::new(MemoryRemoveTool::new(Arc::clone(&state))),
        Box::new(ClientShellStart::new()),
        Box::new(ClientShellOutput::new()),
        Box::new(ClientShellKill::new()),
        Box::new(WeatherTool::new()),
    ];

    if config.group_registered(ToolGroup::Fs) {
        tools.extend(vec![
            Box::new(FileReadTool::new(Arc::clone(&state))) as Box<dyn Tool>,
            Box::new(ImageReadTool::new(Arc::clone(&state))),
            Box::new(FileWriteTool::new(Arc::clone(&state))),
            Box::new(FileAppendTool::new(Arc::clone(&state))),
            Box::new(FileDeleteTool::new(Arc::clone(&state))),
            Box::new(DirListTool::new(Arc::clone(&state))),
            Box::new(DirWalkTool::new(Arc::clone(&state))),
            // Search reaches every file's path, so it needs the same
            // permission that reads them.
            Box::new(WorkspaceSearchTool::new(
                Arc::clone(&state),
                config.resolved_sessions_dir(&workspace_root),
            )),
            Box::new(WorkspaceSyncTool::new(Arc::clone(&state))),
        ]);
    }
    if config.group_registered(ToolGroup::Shell) {
        tools.push(Box::new(ShellTool::new(workspace_root.clone())));
    }

    // `page_fetch` (#266): ungrouped like `web_search`, `ToolKind::Fetch`
    // — the permission gate already treats it as safe. Registered where
    // the `fs` group is, because it is the read-permission alternative to
    // `curl`. Its SSRF guards (scheme allowlist, address pinning, private
    // ranges) live in `page_tools`.
    if config.group_enabled(ToolGroup::Fs) {
        tools.push(Box::new(page_tools::PageFetchTool::new(
            config.tools.page_fetch.clone(),
        )));
    }

    if let Some(key) = tavily_api_key {
        tools.push(Box::new(WebSearchTool::new(key)));
    }

    // Ungrouped: who may use it is the session profile's `remote_agents`
    // (`profile_offers`), checked again by the tool at execute time.
    if !config.remote_agents.is_empty() {
        tools.push(Box::new(a2a_tools::A2aSendTool::new(config, &|k| {
            std::env::var(k).ok()
        })));
    }

    // External MCP server tools
    let mut mcp_clients = Vec::new();
    if config.group_registered(ToolGroup::Mcp) && !mcp_servers.is_empty() {
        let workspace_root_str = workspace_root.to_string_lossy();
        let (mcp_tools, clients) =
            mcp_client::create_mcp_tools(mcp_servers, &workspace_root_str).await;
        tools.extend(mcp_tools);
        mcp_clients = clients;
    }

    let tool_set = Arc::new(ToolSet::new(tools, mcp_clients, config));

    // Register the reconnect tool only if at least one MCP server is configured.
    if config.group_registered(ToolGroup::Mcp) && !mcp_servers.is_empty() {
        let reconnect = Box::new(builtin_tools::McpReconnectTool::new(Arc::downgrade(
            &tool_set,
        )));
        tool_set.register_tool(reconnect).await;
    }

    tool_set
}

/// Tools that reach out to the internet. Offered unless the session
/// profile sets `outbound_tools = false`.
pub(crate) const OUTBOUND_TOOLS: &[&str] = &[
    "web_search",
    "weather",
    "page_fetch",
    "skill_install",
    "skill_update",
];

/// The tool that talks to a configured remote agent.
pub(crate) const A2A_SEND_TOOL: &str = "a2a_send";

/// Ungrouped tools that read private household data (the ambient
/// microphone's transcripts and speakers). Never offered to a session
/// profile that talks to a remote agent, whatever its `outbound_tools`:
/// whatever such a session reads can be sent on over `a2a_send`.
pub(crate) const PRIVATE_READ_TOOLS: &[&str] =
    &["transcript_read", "speaker_candidates", "speaker_promote"];

/// Whether `session_profile` is offered `tool`, beyond the permission gate.
pub(crate) fn profile_offers(config: &Config, session_profile: &str, tool: &str) -> bool {
    let profile = config.session_profile(session_profile);
    if tool == A2A_SEND_TOOL {
        return profile.is_some_and(|p| !p.remote_agents.is_empty());
    }
    if PRIVATE_READ_TOOLS.contains(&tool) {
        return profile.is_none_or(|p| p.remote_agents.is_empty());
    }
    if OUTBOUND_TOOLS.contains(&tool) {
        return profile.is_none_or(|p| p.outbound_tools != Some(false));
    }
    true
}

/// Whether a turn offers `tool`: it is registered (`entry`), the permission
/// profile does not deny it, and the session profile offers it
/// ([`profile_offers`]). Both turn paths — channel turns in `agent.rs` and
/// the serve loop — filter their specs through this one check.
pub(crate) fn turn_offers(
    config: &Config,
    permission: &policy::ResolvedPermission,
    session_profile: &str,
    entry: Option<&ToolEntry>,
    tool: &str,
) -> bool {
    entry.is_some_and(|e| policy::allow(permission, e) != policy::Allow::Deny)
        && profile_offers(config, session_profile, tool)
}

/// The cap shared by `truncate_output` (tool *results*) and
/// `AcpSessionStore::store_part` (tool *inputs* — see Fix 4/#194): both
/// bound what a single tool call can put into memory, the model's
/// input, and an indexed on-disk file. Kept as one constant so the two
/// call sites cannot drift apart.
pub(crate) const OUTPUT_CAP_BYTES: usize = 50_000;

/// Cap a tool result at 50 000 bytes, keeping head + tail.
///
/// Applied at `ToolSet::execute` rather than inside each tool, because
/// that is the one place every builtin and every MCP tool's output
/// passes through — per-tool truncation would be forgotten by the next
/// tool someone adds.
///
/// The cap is what bounds a tool result's cost in all three places it
/// lands: the in-memory history, the model's input, and (for ACP
/// sessions) the tool-result cache on disk.
///
/// Head and tail both survive because they carry different things: a
/// file's shape is at the top, and a failing command's error is at the
/// bottom.
///
/// The head, tail and marker budgets add up to `MAX` rather than
/// overshooting it, so truncating an already-truncated result is a
/// no-op. The previous constants (20 000 + 30 000, plus the marker on
/// top) exceeded the cap, which meant a second pass cut again and
/// nested the markers — harmless only for as long as truncation
/// happened in exactly one place, which is what this change ends.
///
/// The cap and the marker are both byte counts, not character counts —
/// the mechanism has to be byte-based to actually bound memory and disk
/// usage. For CJK text, where a character is 3 bytes, the effective
/// cap is roughly a third of the number that appears here.
pub(crate) fn truncate_output(s: &str) -> String {
    const MAX: usize = OUTPUT_CAP_BYTES;
    // Room for `\n\n[... 1234567 bytes truncated ...]\n\n`, generously.
    const MARKER_BUDGET: usize = 200;
    const HEAD: usize = 19_920;
    const TAIL: usize = MAX - MARKER_BUDGET - HEAD;

    if s.len() <= MAX {
        return s.to_string();
    }
    let head_end = s.floor_char_boundary(HEAD);
    let tail_start = s.floor_char_boundary(s.len() - TAIL);
    format!(
        "{}\n\n[... {} bytes truncated ...]\n\n{}",
        &s[..head_end],
        tail_start - head_end,
        &s[tail_start..]
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::test_cache_dir;
    use sapphire_framework::workspace::{AppContext, Workspace, WorkspaceState};

    static TEST_CTX: AppContext = AppContext::new("sapphire-agent").allow_external_paths();

    fn test_workspace() -> Arc<WorkspaceState> {
        // AppContext panics on any cache_dir() access until set_cache_dir has
        // been called once; Workspace::from_root reads it to compute the
        // workspace's cache path. set_cache_dir is "first writer wins" and
        // silently ignores later calls, so it is safe to call on every
        // invocation of this helper (matches sapphire-framework's own
        // workspace_state.rs test pattern).
        TEST_CTX.set_cache_dir(test_cache_dir("sapphire-agent-tools-test-cache"));
        // Leaked on purpose: this is a test binary and the OS reclaims
        // the directory when it exits.
        let dir = Box::leak(Box::new(tempfile::tempdir().unwrap()));
        std::fs::create_dir_all(dir.path().join(".sapphire-agent")).unwrap();
        let ws = Workspace::from_root(&TEST_CTX, dir.path()).unwrap();
        Arc::new(WorkspaceState::open(ws).unwrap())
    }

    /// A timer dispatcher that throws its messages away: these tests are
    /// about registration, not about what a fired timer says.
    struct NullDispatch;

    impl crate::timer::TimerDispatch for NullDispatch {
        fn dispatch(&self, _: &str, _: &str, _: &crate::timer::TimerOrigin) {}
    }

    /// Every ungrouped tool that is neither outbound nor a private read,
    /// among those the default set and `lib.rs` register.
    const LOCAL_UNGROUPED_TOOLS: &[&str] = &[
        "current_time",
        "session_reset",
        "memory_add",
        "memory_read",
        "memory_append",
        "memory_update",
        "memory_remove",
        "shell_start",
        "shell_output",
        "shell_kill",
        "skill",
        "skill_uninstall",
        "subagent",
        "timer_set",
        "timer_preset",
        "timer_cancel",
        "timer_status",
        "timer_config",
        "random_pick",
        "random_config",
    ];

    #[test]
    fn profile_offers_hides_a2a_send_without_remote_agents() {
        let cfg = Config::parse_for_test(
            "[remote_agent.peer]\nendpoint = \"https://peer.example/a2a\"\ntoken_env = \"PEER_TOKEN\"\n\
             [session_profile.liaison]\nprofile = \"default\"\nremote_agents = [\"peer\"]\n\
             [session_profile.plain]\nprofile = \"default\"\n",
        );
        assert!(profile_offers(&cfg, "liaison", A2A_SEND_TOOL));
        assert!(!profile_offers(&cfg, "plain", A2A_SEND_TOOL));
        assert!(!profile_offers(&cfg, "missing", A2A_SEND_TOOL));
        assert!(profile_offers(&cfg, "plain", "current_time"));
    }

    #[test]
    fn profile_offers_hides_outbound_when_disabled() {
        let cfg = Config::parse_for_test(
            "[session_profile.off]\nprofile = \"default\"\noutbound_tools = false\n\
             [session_profile.on]\nprofile = \"default\"\noutbound_tools = true\n\
             [session_profile.unset]\nprofile = \"default\"\n",
        );
        for t in OUTBOUND_TOOLS {
            assert!(!profile_offers(&cfg, "off", t), "{t}");
            assert!(profile_offers(&cfg, "on", t), "{t}");
            assert!(profile_offers(&cfg, "unset", t), "{t}");
        }
        assert!(profile_offers(&cfg, "off", "memory_add"));
    }

    #[test]
    fn profile_offers_hides_private_reads_from_remote_agent_profiles() {
        let cfg = Config::parse_for_test(
            "[remote_agent.peer]\nendpoint = \"https://peer.example/a2a\"\ntoken_env = \"PEER_TOKEN\"\n\
             [session_profile.liaison]\nprofile = \"default\"\nremote_agents = [\"peer\"]\n\
             [session_profile.liaison_out]\nprofile = \"default\"\nremote_agents = [\"peer\"]\n\
             outbound_tools = true\n\
             [session_profile.plain]\nprofile = \"default\"\n",
        );
        for t in PRIVATE_READ_TOOLS {
            assert!(!profile_offers(&cfg, "liaison", t), "{t}");
            assert!(!profile_offers(&cfg, "liaison_out", t), "{t}");
            assert!(profile_offers(&cfg, "plain", t), "{t}");
            assert!(profile_offers(&cfg, "missing", t), "{t}");
        }
        assert!(profile_offers(&cfg, "liaison", "memory_read"));
    }

    /// `session_reset` is how a room gets out of a loop its own history
    /// keeps feeding, so every chat room has it, however its profiles are
    /// set: an empty permission profile, outbound tools off, remote agents,
    /// or no profile at all. It stays ungrouped and is not an outbound or
    /// private-read tool, which is what keeps it there. A stopgap until a
    /// reset command that skips the model.
    #[test]
    fn session_reset_is_offered_in_every_chat_room() {
        let cfg = Config::parse_for_test(
            "[remote_agent.peer]\nendpoint = \"https://peer.example/a2a\"\ntoken_env = \"PEER_TOKEN\"\n\
             [permission_profile.nothing]\ntools = []\n\
             [session_profile.locked]\nprofile = \"default\"\npermission = \"nothing\"\n\
             outbound_tools = false\n\
             [session_profile.liaison]\nprofile = \"default\"\nremote_agents = [\"peer\"]\n",
        );
        let reset = session_tools::SessionResetTool::new();
        let entry = policy::ToolEntry::from_spec(reset.spec(), &cfg);
        for profile in ["default", "locked", "liaison", "missing"] {
            let permission = policy::ResolvedPermission::resolve(
                &cfg,
                policy::Origin::Channel {
                    session_profile: profile.to_string(),
                },
            );
            assert!(
                turn_offers(&cfg, &permission, profile, Some(&entry), "session_reset"),
                "session_reset is offered to `{profile}`"
            );
        }
    }

    #[tokio::test]
    async fn every_ungrouped_tool_is_classified() {
        let cfg = Config::parse_for_test(
            "[tools.fs]\nenabled = true\n[tools.shell]\nenabled = true\n\
             [tools.mcp]\nenabled = true\n[tools.admin]\nenabled = true\n\
             [permission_profile.ops]\ntools = [\"fs\", \"shell\", \"mcp\", \"admin\"]\n\
             [remote_agent.peer]\nendpoint = \"https://peer.example/a2a\"\ntoken_env = \"PEER_TOKEN\"\n",
        );
        let ws = test_workspace();
        let tools = default_tool_set(Arc::clone(&ws), Some("k".to_string()), &[], 4, &cfg).await;
        // The tools `lib.rs` registers outside `default_tool_set`, by hand.
        let skill = Arc::new(skill_tools::SkillTool::new());
        tools.register_tool(Box::new(Arc::clone(&skill))).await;
        tools
            .register_tool(Box::new(skill_tools::SkillInstallTool::new(Arc::clone(
                &skill,
            ))))
            .await;
        tools
            .register_tool(Box::new(skill_tools::SkillUpdateTool::new(Arc::clone(
                &skill,
            ))))
            .await;
        tools
            .register_tool(Box::new(skill_tools::SkillUninstallTool::new(skill)))
            .await;
        tools
            .register_tool(Box::new(subagent::SubagentTool::new(vec![], false)))
            .await;
        let tmp = tempfile::tempdir().unwrap();
        let ambient = Arc::new(std::sync::Mutex::new(ambient_tools::AmbientToolState {
            transcripts: crate::ambient::transcript::TranscriptStore::open(tmp.path().join("t"), 4)
                .unwrap(),
            candidates: Arc::new(std::sync::Mutex::new(
                crate::ambient::speaker::candidates::CandidateStore::open(
                    tmp.path().join("c"),
                    "test-model".into(),
                )
                .unwrap(),
            )),
            voices_dir: tmp.path().join("voices"),
        }));
        tools
            .register_tool(Box::new(ambient_tools::TranscriptReadTool::new(
                Arc::clone(&ambient),
            )))
            .await;
        tools
            .register_tool(Box::new(ambient_tools::SpeakerCandidatesTool::new(
                Arc::clone(&ambient),
            )))
            .await;
        tools
            .register_tool(Box::new(ambient_tools::SpeakerPromoteTool::new(ambient)))
            .await;
        // The timer tools, registered by `lib.rs` beside the default set.
        let timer_manager = crate::timer::TimerManager::new(Arc::new(NullDispatch));
        timer_tools::register_timer_tools(&tools, timer_manager, &ws.workspace.root).await;
        config_tools::register_timer_config(
            &tools,
            &ws.workspace.root,
            cfg.clone(),
            Arc::clone(&ws),
        )
        .await;
        random_tools::register_random_tools(&tools, &ws.workspace.root, cfg, Arc::clone(&ws)).await;
        let names: Vec<String> = tools.entries().await.into_iter().map(|(n, _)| n).collect();
        for expected in PRIVATE_READ_TOOLS.iter().chain(["skill_uninstall"].iter()) {
            assert!(
                names.iter().any(|n| n == expected),
                "{expected} not registered"
            );
        }
        for (name, entry) in tools.entries().await {
            if entry.group.is_some() {
                continue;
            }
            assert!(
                OUTBOUND_TOOLS.contains(&name.as_str())
                    || PRIVATE_READ_TOOLS.contains(&name.as_str())
                    || LOCAL_UNGROUPED_TOOLS.contains(&name.as_str())
                    || name == A2A_SEND_TOOL,
                "ungrouped tool `{name}` is neither outbound, private-read nor listed local; \
                 classify it"
            );
        }
    }

    #[tokio::test]
    async fn a2a_send_is_registered_only_with_remote_agents() {
        let names = |cfg: Config| async move {
            default_tool_set(test_workspace(), None, &[], 4, &cfg)
                .await
                .entries()
                .await
                .into_iter()
                .map(|(n, e)| (n, e.group))
                .collect::<Vec<_>>()
        };
        let without = names(Config::parse_for_test("")).await;
        assert!(without.iter().all(|(n, _)| n != A2A_SEND_TOOL));
        let with = names(Config::parse_for_test(
            "[remote_agent.peer]\nendpoint = \"https://peer.example/a2a\"\ntoken_env = \"PEER_TOKEN\"\n",
        ))
        .await;
        assert!(with.contains(&(A2A_SEND_TOOL.to_string(), None)));
    }

    fn all_groups_config() -> Config {
        Config::parse_for_test(
            "[tools.fs]\nenabled = true\n[tools.shell]\nenabled = true\n\
             [tools.mcp]\nenabled = true\n[tools.admin]\nenabled = true\n\
             [permission_profile.ops]\ntools = [\"fs\", \"shell\", \"mcp\", \"admin\"]\n",
        )
    }

    /// Decision 4/7: every tool is registered with the group that decides whether it is
    /// offered at all, and the kind that drives the mode's asking. A tool added without a
    /// `group` lands outside the table — so does one added without a `kind`, in `Other`,
    /// the strictest bucket.
    #[tokio::test]
    async fn every_tool_declares_its_group_and_kind() {
        let cfg = all_groups_config();
        let ws = test_workspace();
        let tools = default_tool_set(
            Arc::clone(&ws),
            Some("test-tavily-key".to_string()),
            &[],
            4,
            &cfg,
        )
        .await;
        // These tools are registered later at startup, not by the default set.
        tools
            .register_tool(Box::new(builtin_tools::McpReconnectTool::new(
                Arc::downgrade(&tools),
            )))
            .await;
        let state = crate::serve::ServeState::for_test_scripted(false, vec![]);
        config_tools::register_admin_tools(
            &tools,
            &ws.workspace.root,
            cfg.clone(),
            Arc::clone(&ws),
            None,
            state,
        )
        .await;
        tools
            .register_tool(Box::new(skill_tools::SkillTool::new()))
            .await;
        tools
            .register_tool(Box::new(subagent::SubagentTool::new(vec![], false)))
            .await;
        let timer_manager = crate::timer::TimerManager::new(Arc::new(NullDispatch));
        timer_tools::register_timer_tools(&tools, Arc::clone(&timer_manager), &ws.workspace.root)
            .await;
        config_tools::register_timer_config(
            &tools,
            &ws.workspace.root,
            cfg.clone(),
            Arc::clone(&ws),
        )
        .await;
        random_tools::register_random_tools(&tools, &ws.workspace.root, cfg, Arc::clone(&ws)).await;
        let entries = tools.entries().await;
        let want: Vec<(&str, ToolKind, Option<ToolGroup>)> = vec![
            ("file_append", ToolKind::Edit, Some(ToolGroup::Fs)),
            ("file_delete", ToolKind::Delete, Some(ToolGroup::Fs)),
            ("file_read", ToolKind::Read, Some(ToolGroup::Fs)),
            ("file_write", ToolKind::Edit, Some(ToolGroup::Fs)),
            ("dir_list", ToolKind::Search, Some(ToolGroup::Fs)),
            ("dir_walk", ToolKind::Search, Some(ToolGroup::Fs)),
            ("image_read", ToolKind::Read, Some(ToolGroup::Fs)),
            ("shell", ToolKind::Execute, Some(ToolGroup::Shell)),
            ("mcp_reconnect", ToolKind::Other, Some(ToolGroup::Mcp)),
            ("task_test", ToolKind::Edit, Some(ToolGroup::Admin)),
            ("current_time", ToolKind::Read, None),
            ("memory_add", ToolKind::Edit, None),
            ("workspace_search", ToolKind::Search, Some(ToolGroup::Fs)),
            ("workspace_sync", ToolKind::Other, Some(ToolGroup::Fs)),
            ("skill", ToolKind::Read, None),
            ("subagent", ToolKind::Other, None),
            ("timer_set", ToolKind::Edit, None),
            ("timer_preset", ToolKind::Edit, None),
            ("timer_cancel", ToolKind::Delete, None),
            ("timer_status", ToolKind::Search, None),
            ("timer_config", ToolKind::Edit, None),
            ("random_pick", ToolKind::Read, None),
            ("random_config", ToolKind::Edit, None),
        ];
        for (name, kind, group) in want {
            let (_, entry) = entries.iter().find(|(n, _)| n == name).expect(name);
            assert_eq!(entry.kind, kind, "{name}");
            assert_eq!(entry.group, group, "{name}");
        }
    }

    /// Registration is workspace-wide; neither an unused preset nor an enabled
    /// switch alone may expose tools. Ungrouped tools keep their own registration.
    #[tokio::test]
    async fn default_registration_requires_both_group_keys() {
        for (toml, fs, shell) in [
            ("", false, false),
            ("[tools.fs]\nenabled = true\n", true, false),
            (
                "[tools.fs]\nenabled = true\n[permission_profile.default]\ntools = []\n",
                false,
                false,
            ),
            ("[tools.shell]\nenabled = true\n", false, false),
            (
                "[permission_profile.ops]\ntools = [\"shell\"]\n",
                false,
                false,
            ),
            (
                "[tools.shell]\nenabled = true\n[permission_profile.ops]\ntools = [\"shell\"]\n",
                false,
                true,
            ),
        ] {
            let cfg = Config::parse_for_test(toml);
            let tools = default_tool_set(test_workspace(), None, &[], 4, &cfg).await;
            let entries = tools.entries().await;
            assert_eq!(
                entries
                    .iter()
                    .filter(|(_, e)| e.group == Some(ToolGroup::Fs))
                    .count(),
                if fs { 9 } else { 0 },
                "{toml}"
            );
            assert_eq!(
                entries.iter().any(|(name, _)| name == "shell"),
                shell,
                "{toml}"
            );
            assert!(
                entries
                    .iter()
                    .all(|(_, entry)| entry.group.is_none() || entry.enabled)
            );
            assert!(entries.iter().any(|(name, _)| name == "memory_add"));
            assert!(
                entries.iter().any(|(name, _)| name == "shell_start"),
                "ACP-only capabilities are orthogonal: {toml}"
            );
            assert!(
                !entries.iter().any(|(name, _)| name == "mcp_reconnect"),
                "no server configured"
            );
        }
    }

    /// Registration follows the fs-group switch: with `[tools.fs]
    /// enabled` the set carries `page_fetch`; without it, the gate
    /// declines and the tool is absent.
    #[tokio::test]
    async fn registration_follows_the_fs_group_switch() {
        let ctx = test_workspace();

        let cfg = Config::parse_for_test("[tools.fs]\nenabled = true\n");
        let tools = default_tool_set(ctx.clone(), None, &[], 4, &cfg).await;
        let entries = tools.entries().await;
        assert!(
            entries.iter().any(|(name, _)| name == "page_fetch"),
            "page_fetch should be registered with the fs group on: {entries:?}"
        );

        let cfg = Config::parse_for_test("");
        let tools = default_tool_set(ctx, None, &[], 4, &cfg).await;
        let entries = tools.entries().await;
        assert!(
            !entries.iter().any(|(name, _)| name == "page_fetch"),
            "page_fetch should be absent with the fs group off: {entries:?}"
        );
    }

    /// A disabled/unlisted MCP group must not even launch configured servers.
    #[cfg(unix)] // The sentinel command below uses Unix `touch`.
    #[tokio::test]
    async fn unregistered_mcp_does_not_launch_a_server_or_register_reconnect() {
        let cfg = all_groups_config();
        let dir = tempfile::tempdir().unwrap();
        let sentinel = dir.path().join("must-not-launch");
        let servers = vec![McpServerConfig {
            name: "never".into(),
            trust: Default::default(),
            transport: crate::config::McpTransportConfig::Stdio {
                command: "touch".into(),
                args: vec![sentinel.to_string_lossy().into_owned()],
                env: Default::default(),
            },
        }];
        for (enabled, listed) in [(false, false), (false, true), (true, false)] {
            let mut cfg = cfg.clone();
            cfg.tools.mcp.enabled = enabled;
            if !listed {
                cfg.permission_profiles
                    .get_mut("ops")
                    .unwrap()
                    .tools
                    .retain(|g| *g != ToolGroup::Mcp);
            }
            cfg.permission_profiles.insert(
                "default".into(),
                crate::config::PermissionProfileConfig { tools: vec![] },
            );
            let tools = default_tool_set(test_workspace(), None, &servers, 4, &cfg).await;
            assert!(!sentinel.exists());
            assert!(tools.mcp_server_names().is_empty());
            assert!(
                tools
                    .entries()
                    .await
                    .iter()
                    .all(|(_, e)| e.group != Some(ToolGroup::Mcp))
            );
        }
    }

    /// Every registered spec declares what the tool does. This table failing
    /// on a newly added tool is the intended prompt to classify it.
    #[tokio::test]
    async fn every_tool_declares_its_kind() {
        let tools = default_tool_set(
            test_workspace(),
            Some("test-tavily-key".to_string()),
            &[],
            4,
            &all_groups_config(),
        )
        .await;

        let mut got: Vec<_> = tools
            .specs_filtered(|_| true)
            .await
            .into_iter()
            .map(|s| (s.name.to_string(), s.kind))
            .collect();
        got.sort_by(|a, b| a.0.cmp(&b.0));
        let got_refs: Vec<(&str, ToolKind)> = got.iter().map(|(n, k)| (n.as_str(), *k)).collect();

        let want: Vec<(&str, ToolKind)> = vec![
            ("current_time", ToolKind::Read),
            ("dir_list", ToolKind::Search),
            ("dir_walk", ToolKind::Search),
            ("file_append", ToolKind::Edit),
            ("file_delete", ToolKind::Delete),
            ("file_read", ToolKind::Read),
            ("file_write", ToolKind::Edit),
            ("image_read", ToolKind::Read),
            ("memory_add", ToolKind::Edit),
            ("memory_append", ToolKind::Edit),
            ("memory_read", ToolKind::Read),
            ("memory_remove", ToolKind::Delete),
            ("memory_update", ToolKind::Edit),
            ("page_fetch", ToolKind::Fetch),
            ("session_reset", ToolKind::Edit),
            ("shell", ToolKind::Execute),
            ("shell_kill", ToolKind::Execute),
            ("shell_output", ToolKind::Read),
            ("shell_start", ToolKind::Execute),
            ("weather", ToolKind::Fetch),
            ("web_search", ToolKind::Fetch),
            ("workspace_search", ToolKind::Search),
            ("workspace_sync", ToolKind::Other),
        ];

        assert_eq!(got_refs, want);
    }

    // Production registers this only after successful store initialization
    // (Task 5); the shared registry must retain its edit classification.
    #[tokio::test]
    async fn attachment_save_can_be_registered_with_store() {
        let state = test_workspace();
        let tools = default_tool_set(Arc::clone(&state), None, &[], 4, &Config::for_test()).await;
        assert!(
            !tools
                .specs_filtered(|_| true)
                .await
                .iter()
                .any(|s| s.name == "attachment_save")
        );
        let dir = tempfile::tempdir().unwrap();
        let store =
            crate::attachment_store::AttachmentStore::open(dir.path().join("attachments")).unwrap();
        tools
            .register_tool(Box::new(attachment_tools::AttachmentSaveTool::new(
                store, state,
            )))
            .await;
        assert!(
            tools
                .specs_filtered(|_| true)
                .await
                .iter()
                .any(|s| s.name == "attachment_save" && s.kind == ToolKind::Edit)
        );
        assert!(
            !tools
                .specs_filtered(crate::serve::visible_tool_predicate(
                    true, true, false, false, false, false
                ))
                .await
                .iter()
                .any(|s| s.name == "attachment_save")
        );
    }

    /// `mcp_reconnect` is registered only when an MCP server is
    /// configured, so `every_tool_declares_its_kind` never sees it —
    /// and its explicitly declared `Other` must stay strict.
    #[test]
    fn mcp_reconnect_stays_in_the_strict_bucket() {
        let tool = builtin_tools::McpReconnectTool::new(std::sync::Weak::new());
        assert_eq!(tool.spec().name, "mcp_reconnect");
        assert_eq!(tool.spec().kind, ToolKind::Other);
    }

    /// A minimal named stub for tests that only care about a tool's
    /// name being present in a spec list, so `specs_filtered`'s
    /// predicate has something to match against.
    struct NamedStub(ToolSpec);

    impl NamedStub {
        fn new(name: &str) -> Self {
            Self(ToolSpec {
                kind: crate::tools::ToolKind::Other,
                group: None,
                name: name.to_string().into(),
                description: String::new().into(),
                input_schema: serde_json::json!({}),
            })
        }
    }

    #[async_trait]
    impl Tool for NamedStub {
        fn spec(&self) -> &ToolSpec {
            &self.0
        }
        async fn execute(&self, _input: &serde_json::Value) -> Result<String> {
            Ok(String::new())
        }
    }

    impl ToolSet {
        /// A `ToolSet` with nothing registered, for tests that only
        /// want to exercise `register_tool` / `specs_filtered` without
        /// building a real workspace.
        fn new_empty_for_test() -> Self {
            ToolSet::new(Vec::new(), Vec::new(), &crate::config::Config::for_test())
        }
    }

    #[tokio::test]
    async fn specs_filtered_keeps_only_what_the_predicate_allows() {
        let tools = ToolSet::new_empty_for_test();
        tools
            .register_tool(Box::new(NamedStub::new("keep_me")))
            .await;
        tools
            .register_tool(Box::new(NamedStub::new("drop_me")))
            .await;

        let names: Vec<String> = tools
            .specs_filtered(|n| n == "keep_me")
            .await
            .into_iter()
            .map(|s| s.name.to_string())
            .collect();
        assert_eq!(names, vec!["keep_me".to_string()]);
    }

    /// `replace_spec` swaps the spec the model is offered — same
    /// count, new description — rather than appending a second entry
    /// for a name that is already registered.
    #[tokio::test]
    async fn replace_spec_swaps_what_the_model_is_offered() {
        let set = ToolSet::new(
            vec![
                Box::new(crate::tools::subagent::SubagentTool::new(Vec::new(), false))
                    as Box<dyn Tool>,
            ],
            Vec::new(),
            &crate::config::Config::for_test(),
        );
        let mut swapped = set.specs_filtered(|_| true).await[0].clone();
        swapped.description = "swapped".into();
        set.replace_spec("subagent", swapped).await;
        let after = set.specs_filtered(|_| true).await;
        assert_eq!(after.len(), 1, "replace, not append");
        assert_eq!(after[0].description, "swapped");
    }

    /// Naming something unregistered must not *add* it: a spec without
    /// a tool behind it is a call the model can make and cannot
    /// complete.
    #[tokio::test]
    async fn replace_spec_does_not_add_an_unknown_name() {
        let set = ToolSet::new(Vec::new(), Vec::new(), &crate::config::Config::for_test());
        set.replace_spec(
            "nope",
            crate::provider::ToolSpec {
                kind: crate::tools::ToolKind::Other,
                group: None,
                name: "nope".into(),
                description: "x".into(),
                input_schema: serde_json::json!({}),
            },
        )
        .await;
        assert!(set.specs_filtered(|_| true).await.is_empty());
    }

    /// Regression test for the Critical deadlock fixed in `execute`'s doc
    /// above: a queued writer must never be blocked behind a tool that is
    /// still executing. Uses a tool that blocks inside `execute` until
    /// released, signalling once it has actually entered so the test
    /// never races the spawn against the tool starting to run — by the
    /// time that signal fires, the read guard that located the tool is
    /// guaranteed to have already been dropped.
    ///
    /// Sanity-checked by temporarily re-widening `execute`'s read guard to
    /// span `execute_full` again: with that regression reintroduced, this
    /// test times out and fails, as expected of a test with teeth.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_queued_writer_is_not_blocked_by_an_executing_tool() {
        use std::time::Duration;
        use tokio::sync::Notify;

        /// A tool whose `execute` blocks until `release` is notified.
        struct BlockingTool {
            spec: ToolSpec,
            entered: Arc<Notify>,
            release: Arc<Notify>,
        }

        #[async_trait]
        impl Tool for BlockingTool {
            fn spec(&self) -> &ToolSpec {
                &self.spec
            }
            async fn execute(&self, _input: &serde_json::Value) -> Result<String> {
                self.entered.notify_one();
                self.release.notified().await;
                Ok("blocking tool result".to_string())
            }
        }

        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());

        let tools = Arc::new(ToolSet::new_empty_for_test());
        tools
            .register_tool(Box::new(BlockingTool {
                spec: ToolSpec {
                    kind: crate::tools::ToolKind::Other,
                    group: None,
                    name: "blocking".to_string().into(),
                    description: String::new().into(),
                    input_schema: serde_json::json!({}),
                },
                entered: entered.clone(),
                release: release.clone(),
            }))
            .await;

        let call = ToolCall {
            id: "1".to_string(),
            name: "blocking".to_string(),
            input: serde_json::json!({}),
        };

        let exec_tools = tools.clone();
        let handle = tokio::spawn(async move { exec_tools.execute(&call).await });

        // Wait until the tool is actually inside `execute_full`, so the
        // read guard that located it is guaranteed to have been dropped.
        entered.notified().await;

        // A writer queued behind that dropped guard must not be blocked
        // by the tool's still-running execution.
        tokio::time::timeout(
            Duration::from_secs(2),
            tools.register_tool(Box::new(NamedStub::new("late"))),
        )
        .await
        .expect(
            "a queued writer must not block behind an executing tool — ToolSet::execute is holding its read guard across execution again",
        );

        release.notify_one();

        let output = handle.await.expect("execute task panicked");
        assert_eq!(output.text, "blocking tool result");
    }
}

#[cfg(test)]
mod truncation_tests {
    use super::*;

    #[test]
    fn short_output_is_returned_unchanged() {
        let s = "a short result";
        assert_eq!(truncate_output(s), s);
    }

    /// The cap exists so one `file_read` of a large file cannot put the
    /// whole file into the in-memory history, the model's input, and the
    /// cache all at once.
    #[test]
    fn long_output_is_cut_to_the_cap_with_a_marker() {
        let s = "x".repeat(120_000);
        let out = truncate_output(&s);
        assert!(
            out.len() < s.len(),
            "a 120k result must not come back whole"
        );
        assert!(out.contains("bytes truncated"), "got {}", &out[..80]);
    }

    /// Head and tail are both kept: the head is where a file's shape is,
    /// the tail is where a failing command's error is.
    #[test]
    fn both_ends_survive_truncation() {
        let s = format!(
            "{}{}{}",
            "H".repeat(30_000),
            "M".repeat(60_000),
            "T".repeat(30_000)
        );
        let out = truncate_output(&s);
        assert!(out.starts_with('H'), "the head is kept");
        assert!(out.ends_with('T'), "the tail is kept");
        assert!(
            !out.contains(&"M".repeat(1000)),
            "the middle is what gets dropped"
        );
    }

    /// Cutting at a byte index inside a multi-byte character would
    /// panic. `floor_char_boundary` is what prevents it, so a result
    /// that is entirely multi-byte is the case worth pinning.
    ///
    /// A leading ASCII byte is prepended so the fixed-width 3-byte `日`
    /// characters no longer line up with HEAD (19 920) and the tail
    /// start — both multiples of 3 for a bare repeated character, so
    /// naive byte indexing would land on a boundary anyway and the test
    /// would pass for the wrong reason.
    #[test]
    fn a_multibyte_result_is_cut_on_a_character_boundary() {
        let s = format!("x{}", "日".repeat(60_000)); // well past the cap
        let out = truncate_output(&s);
        assert!(out.contains("bytes truncated"));
        assert!(out.starts_with('x') && out.ends_with('日'));
    }

    /// The cap has to be a cap: a result that has already been cut must
    /// come back unchanged rather than picking up a second marker.
    ///
    /// The old constants did not satisfy this — head 20 000 + tail
    /// 30 000 + the marker itself exceeds 50 000, so a second pass cut
    /// again and nested the markers. That only stayed invisible because
    /// truncation happened in exactly one place.
    #[test]
    fn truncating_an_already_truncated_result_changes_nothing() {
        let once = truncate_output(&"x".repeat(200_000));
        assert!(
            once.len() <= 50_000,
            "the cap is a cap: {} bytes",
            once.len()
        );
        assert_eq!(truncate_output(&once), once);
        assert_eq!(once.matches("bytes truncated").count(), 1);
    }

    /// A stub tool that always returns a huge result, standing in for
    /// e.g. `file_read` on a large file. Modeled on `RiskyTool` in
    /// `src/serve/mod.rs`.
    struct HugeOutputTool {
        spec: ToolSpec,
    }

    impl HugeOutputTool {
        fn new() -> Self {
            Self {
                spec: ToolSpec {
                    kind: crate::tools::ToolKind::Other,
                    group: None,
                    name: "huge_output".into(),
                    description: "Always returns a huge result.".into(),
                    input_schema: serde_json::json!({ "type": "object", "properties": {} }),
                },
            }
        }
    }

    #[async_trait::async_trait]
    impl Tool for HugeOutputTool {
        fn spec(&self) -> &ToolSpec {
            &self.spec
        }

        async fn execute(&self, _input: &serde_json::Value) -> Result<String> {
            Ok("y".repeat(120_000))
        }
    }

    /// The regression this suite exists to catch: every test above calls
    /// `truncate_output` directly, so deleting the call site at
    /// `ToolSet::execute` (this function, not the helper) would leave
    /// the whole module green while silently reverting the cap on the
    /// one path every tool result actually travels through.
    #[tokio::test]
    async fn tool_set_execute_applies_the_cap() {
        let tool_set = ToolSet::new(
            vec![Box::new(HugeOutputTool::new())],
            Vec::new(),
            &crate::config::Config::for_test(),
        );
        let call = ToolCall {
            id: "call-1".to_string(),
            name: "huge_output".to_string(),
            input: serde_json::json!({}),
        };

        let output = tool_set.execute(&call).await;

        assert!(
            output.text.len() <= 50_000,
            "ToolSet::execute must cap the output itself, not rely on the \
             tool to do it: got {} bytes",
            output.text.len()
        );
        assert_eq!(
            output.text.matches("bytes truncated").count(),
            1,
            "exactly one truncation marker: {}",
            &output.text[..200.min(output.text.len())]
        );
    }
}
