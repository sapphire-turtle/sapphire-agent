//! Chat over IPC: `sapphire-agent chat` and `sapphire-agent-desktop`,
//! carried to the running agent over the app server's IPC endpoint.
//!
//! The local clients reach the agent already running on this host, the way
//! `sapphire-agent acp` does — and the way every sapphire-framework app's
//! clients reach their own server — rather than over HTTP `/rpc`:
//!
//! ```text
//! sapphire-agent chat / sapphire-agent-desktop ──IPC──▶ sapphire-agent serve
//! ```
//!
//! The method names and the client live in `sapphire-agent-core`, which
//! documents the protocol. They mirror `/rpc`'s client surface, and this
//! side shares its handlers' bodies (see [`open_session`]).
//!
//! There is no token on this path. The IPC endpoint admits only the OS user
//! that runs the server, and the room profile a token would have picked is
//! named by `[cli].profile` instead.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

use base64::Engine as _;
use sapphire_agent_core::render::ToWorker;
use sapphire_agent_core::{
    Attachment, ClientCaps, HISTORY, KIND_TOOL_END, KIND_TOOL_START, OPEN, PROGRESS, SEND, SESSIONS,
};
use sapphire_framework::ipc::{PeerHandle, RequestCtx, Router, RpcError, codes};
use serde::Deserialize;
use serde_json::{Value, json};
use tracing::{info, warn};

use super::{
    ServeState, TurnHost, open_session, run_llm_turn, session_history, session_list,
    spawn_session_title,
};
use crate::avatar_hub::{AvatarHub, ViewHandle};
use crate::avatar_store::AvatarStore;
use crate::default_avatar::DefaultInstaller;
use crate::provider::ChatMessage;
use crate::tools::avatar_tools::{AvatarSink, AvatarTurn};

/// The server's side: the methods above, registered on the app server's
/// router.
///
/// Built before the agent, like [`super::acp_tunnel::AcpTunnel`], so the
/// [`ServeState`] arrives later through [`attach`](Self::attach); until then
/// every method says the agent is still starting.
#[derive(Clone, Default)]
pub struct ChatTunnel {
    state: Arc<OnceLock<Arc<ServeState>>>,
    /// The avatar's files, opened with the agent in [`attach`](Self::attach).
    avatar: Arc<OnceLock<Arc<AvatarStore>>>,
    /// Draws it; filled in [`attach`](Self::attach) too.
    hub: Arc<OnceLock<Arc<AvatarHub>>>,
    /// Installs the default avatar; filled once the agent is built.
    default_avatar: Arc<OnceLock<Arc<DefaultInstaller>>>,
    /// Why there is no agent, on a server that came up without one.
    agentless: crate::serve::agentless::Agentless,
}

#[derive(Deserialize)]
struct OpenParams {
    #[serde(default)]
    session: Option<String>,
}

#[derive(Deserialize)]
struct SendParams {
    session_id: String,
    /// May be empty when images are attached.
    #[serde(default)]
    content: String,
    #[serde(default)]
    attachments: Vec<Attachment>,
    /// What this client can do. Fields this server does not know are
    /// ignored, so a newer client can declare more than an older server
    /// understands.
    #[serde(default)]
    client: ClientCaps,
}

/// At most this many attachments on one turn.
const MAX_ATTACHMENTS: usize = 8;
/// The largest one attachment may be once decoded, which is what a provider
/// bills and limits by — not the base64 length on the wire.
const MAX_ATTACHMENT_BYTES: usize = 20 * 1024 * 1024;
/// The image types every provider takes.
const ATTACHMENT_MIMES: &[&str] = &["image/png", "image/jpeg", "image/webp"];

/// The user message for a turn: `content` plus any images, after checking
/// the attachments. A violation is the text of the `invalid params` error.
fn user_message(content: &str, attachments: Vec<Attachment>) -> Result<ChatMessage, String> {
    let content = content.trim();
    if attachments.is_empty() {
        if content.is_empty() {
            return Err("nothing to send".to_owned());
        }
        return Ok(ChatMessage::user(content));
    }
    if attachments.len() > MAX_ATTACHMENTS {
        return Err(format!(
            "too many attachments: {} (at most {MAX_ATTACHMENTS})",
            attachments.len()
        ));
    }
    for a in &attachments {
        if !ATTACHMENT_MIMES.contains(&a.mime.as_str()) {
            return Err(format!(
                "unsupported attachment type {} (expected one of {})",
                a.mime,
                ATTACHMENT_MIMES.join(", ")
            ));
        }
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(&a.data)
            .map_err(|e| format!("attachment is not valid base64: {e}"))?;
        if bytes.len() > MAX_ATTACHMENT_BYTES {
            return Err(format!(
                "attachment is too large: {} bytes (at most {MAX_ATTACHMENT_BYTES})",
                bytes.len()
            ));
        }
    }
    Ok(ChatMessage::user_with_images(
        content,
        attachments.into_iter().map(|a| (a.mime, a.data)),
    ))
}

#[derive(Deserialize)]
struct HistoryParams {
    session_id: String,
}

fn invalid(message: impl Into<String>) -> RpcError {
    RpcError {
        code: codes::INVALID_PARAMS,
        message: message.into(),
        data: None,
    }
}

fn failed(message: impl Into<String>) -> RpcError {
    RpcError {
        code: codes::INTERNAL_ERROR,
        message: message.into(),
        data: None,
    }
}

/// Where uploads wait until they are verified: outside the workspace, so a
/// half-written file never syncs.
pub(in crate::serve) fn avatar_staging_dir() -> PathBuf {
    dirs::cache_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("sapphire-agent")
        .join("avatar-uploads")
}

impl ChatTunnel {
    /// A tunnel for a server that came up without an agent, and why.
    pub fn agentless(agentless: crate::serve::agentless::Agentless) -> Self {
        Self {
            agentless,
            ..Self::default()
        }
    }

    /// Start answering, with the agent now built.
    pub fn attach(&self, state: Arc<ServeState>) {
        let store = AvatarStore::new(state.workspace.dir().join("avatar"), avatar_staging_dir());
        let _ = self.hub.set(Arc::clone(&state.avatar_hub));
        if self.state.set(state).is_err() {
            warn!("chat tunnel: attached twice; keeping the first agent");
        }
        let _ = self.avatar.set(Arc::new(store));
    }

    /// Start answering `avatar.install_default` with `installer`.
    pub fn attach_default_avatar(&self, installer: DefaultInstaller) {
        if self.default_avatar.set(Arc::new(installer)).is_err() {
            warn!("chat tunnel: default avatar attached twice; keeping the first");
        }
    }

    /// Serve the avatar from `store` instead of the workspace's folder.
    #[cfg(test)]
    pub(super) fn attach_avatar_for_test(&self, store: AvatarStore) {
        let _ = self.avatar.set(Arc::new(store));
    }

    /// Register the methods on `router`.
    pub fn router(&self, router: Router) -> Router {
        let open = self.clone();
        let send = self.clone();
        let history = self.clone();
        let sessions = self.clone();
        let router =
            super::avatar_view::register(router, Arc::clone(&self.hub), self.agentless.clone());
        let router = super::avatar_ipc::register(
            router,
            Arc::clone(&self.avatar),
            Arc::clone(&self.default_avatar),
            self.agentless.clone(),
        );
        router
            .method(OPEN, move |ctx| {
                let tunnel = open.clone();
                async move { tunnel.open(ctx).await }
            })
            .method(SEND, move |ctx| {
                let tunnel = send.clone();
                async move { tunnel.send(ctx).await }
            })
            .method(HISTORY, move |ctx| {
                let tunnel = history.clone();
                async move { tunnel.history(ctx).await }
            })
            .method(SESSIONS, move |_ctx| {
                let tunnel = sessions.clone();
                async move { tunnel.sessions().await }
            })
    }

    /// The application's rows for `status`: the agent's absence, when there
    /// is one to record.
    pub fn status_rows(&self) -> Vec<sapphire_framework_server_api::StatusRow> {
        self.agentless.status_rows()
    }

    fn agent(&self) -> std::result::Result<Arc<ServeState>, RpcError> {
        self.state
            .get()
            .cloned()
            .ok_or_else(|| self.agentless.unavailable())
    }

    async fn open(&self, ctx: RequestCtx) -> std::result::Result<Value, RpcError> {
        let state = self.agent()?;
        let params: OpenParams = serde_json::from_value(ctx.params)
            .map_err(|e| invalid(format!("bad {OPEN} parameters: {e}")))?;
        let Some(profile) = state.config.cli.as_ref().and_then(|c| c.profile.clone()) else {
            return Err(failed(
                "local chat clients (`sapphire-agent chat`, sapphire-agent-desktop) need a room \
                 profile: set [cli].profile in this host's config.toml",
            ));
        };
        let opened = open_session(&state, None, params.session.as_deref(), profile, None)
            .await
            .map_err(|(code, message)| RpcError {
                code,
                message: message.to_owned(),
                data: None,
            })?;
        info!(
            "chat: session {} opened for room profile '{}' (pid {})",
            opened.public_id.as_deref().unwrap_or(&opened.session_id),
            opened.session_profile,
            ctx.peer.client().pid
        );
        Ok(opened.to_json())
    }

    async fn send(&self, ctx: RequestCtx) -> std::result::Result<Value, RpcError> {
        let state = self.agent()?;
        let params: SendParams = serde_json::from_value(ctx.params)
            .map_err(|e| invalid(format!("bad {SEND} parameters: {e}")))?;
        let content = params.content.trim().to_owned();
        let message = user_message(&content, params.attachments).map_err(invalid)?;
        // Only a session `open` pinned to a room profile: a stale id (from
        // before a restart, say) would otherwise run under no profile.
        if !state
            .session_profiles
            .lock()
            .await
            .contains_key(&params.session_id)
        {
            return Err(invalid(format!(
                "no open session {}; open it first",
                params.session_id
            )));
        }

        let view = params
            .client
            .avatar
            .and_then(|avatar| state.avatar_hub.view(&avatar.view_id));
        let avatar = view.as_ref().and_then(|view| {
            let caps = view.caps()?;
            Some(AvatarTurn::new(caps, Arc::new(view.clone())))
        });
        let _turn = view.map(TurnOnView::start);
        let host = Arc::new(IpcProgress {
            peer: ctx.peer,
            session_id: params.session_id.clone(),
            avatar,
            error: Mutex::new(None),
        });
        let outcome = run_llm_turn(
            Arc::clone(&state),
            params.session_id.clone(),
            message,
            Arc::clone(&host) as Arc<dyn TurnHost>,
            None,
        )
        .await;

        let Some(text) = outcome.text else {
            let message = host
                .error
                .lock()
                .unwrap()
                .take()
                .unwrap_or_else(|| "No response generated".to_owned());
            return Err(failed(message));
        };
        if outcome.was_first_turn {
            spawn_session_title(state, params.session_id, content, text.clone());
        }
        Ok(json!({ "content": text }))
    }

    async fn history(&self, ctx: RequestCtx) -> std::result::Result<Value, RpcError> {
        let state = self.agent()?;
        let params: HistoryParams = serde_json::from_value(ctx.params)
            .map_err(|e| invalid(format!("bad {HISTORY} parameters: {e}")))?;
        Ok(json!({ "messages": session_history(&state, &params.session_id) }))
    }

    async fn sessions(&self) -> std::result::Result<Value, RpcError> {
        let state = self.agent()?;
        Ok(json!({ "sessions": session_list(&state) }))
    }
}

/// A [`SEND`] turn's progress, as [`PROGRESS`] notifications to the client
/// that sent it.
struct IpcProgress {
    peer: PeerHandle,
    session_id: String,
    /// The turn's avatar: what the client's view had loaded when it began.
    /// Held rather than rebuilt per ask: the `AvatarTurn` carries the turn's
    /// one gesture, and an `IpcProgress` lives exactly one [`SEND`].
    avatar: Option<Arc<AvatarTurn>>,
    /// What [`TurnHost::turn_error`] reported, for the answer to carry.
    error: Mutex<Option<String>>,
}

/// Cues move the character on the server; the client sees it in the picture.
#[async_trait::async_trait]
impl AvatarSink for ViewHandle {
    async fn expression(&self, name: &str, intensity: f32) {
        let name = name.to_owned();
        self.cue(|view| ToWorker::Expression {
            view,
            name,
            intensity,
        });
    }

    async fn action(&self, name: &str) {
        let name = name.to_owned();
        self.cue(|view| ToWorker::Action { view, name });
    }

    async fn pose(&self, name: &str) {
        let name = name.to_owned();
        self.cue(|view| ToWorker::Pose { view, name });
    }
}

/// Tells a view that a turn runs, and when it is over, however it ends.
struct TurnOnView(ViewHandle);

impl TurnOnView {
    fn start(view: ViewHandle) -> Self {
        view.cue(|view| ToWorker::TurnStarted { view });
        Self(view)
    }
}

impl Drop for TurnOnView {
    fn drop(&mut self) {
        self.0.cue(|view| ToWorker::TurnFinished { view });
    }
}

impl IpcProgress {
    async fn tool(&self, kind: &str, id: &str, name: &str) {
        // Best effort: a client that has gone needs no word.
        let _ = self
            .peer
            .notify(
                PROGRESS,
                json!({ "session_id": self.session_id, "kind": kind, "id": id, "name": name }),
            )
            .await;
    }
}

#[async_trait::async_trait]
impl TurnHost for IpcProgress {
    async fn tool_start(&self, id: &str, name: &str, _input: &Value) {
        self.tool(KIND_TOOL_START, id, name).await;
    }

    async fn tool_end(&self, id: &str, name: &str) {
        self.tool(KIND_TOOL_END, id, name).await;
    }

    async fn turn_error(&self, message: &str) {
        *self.error.lock().unwrap() = Some(message.to_owned());
    }

    fn avatar(&self) -> Option<Arc<AvatarTurn>> {
        self.avatar.clone()
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::avatar_hub::fake::{FakeWorker, Stage, spec};
    use crate::avatar_hub::{Status, View};
    use crate::provider::ContentPart;
    use crate::provider::{ChatResponse, ToolCall};
    use sapphire_agent_core::render::{FromWorker, Renderer, ToWorker};
    use sapphire_agent_core::{APP_API, AvatarView, ChatClient, ChatEvent, Turn};
    use sapphire_framework::ipc::{Client, ClientInfo, Connection, ManagedBy, ServerInfo, serve};

    const APP: &str = "sapphire-agent";

    /// A tunnel served on one end of an in-process IPC connection, and a
    /// chat client handshaken on the other.
    pub(in crate::serve) async fn connected(tunnel: &ChatTunnel) -> ChatClient {
        ChatClient::from_client(connected_raw(tunnel).await)
    }

    /// The same, as the bare IPC client, for calls the typed client cannot
    /// make (a field it has no type for).
    async fn connected_raw(tunnel: &ChatTunnel) -> Client {
        connected_to(tunnel.router(Router::new())).await
    }

    /// A client of these methods, in process.
    pub(in crate::serve) async fn connected_to(router: Router) -> Client {
        let (server_end, client_end) = Connection::pair();
        let router = Arc::new(router);
        let server_info = ServerInfo {
            version: "test".into(),
            api: 1,
            app_api: Some(APP_API),
            pid: std::process::id(),
            managed_by: ManagedBy::Service,
        };
        tokio::spawn(async move { serve(server_end, router, APP, server_info).await });
        let client_info = ClientInfo {
            kind: "chat".into(),
            version: "test".into(),
            api: 1,
            app_api: Some(APP_API),
            pid: std::process::id(),
        };
        let (client, _) = Client::handshake(client_end, APP, client_info)
            .await
            .unwrap();
        client
    }

    fn reply_text(text: &str) -> ChatResponse {
        ChatResponse {
            prompt_usage: None,
            text: Some(text.to_string()),
            tool_calls: Vec::new(),
            stop_reason: None,
        }
    }

    /// open → send → history → sessions, over IPC, under `[cli].profile`.
    #[tokio::test]
    async fn a_turn_round_trips_over_ipc() {
        let tunnel = ChatTunnel::default();
        let state = ServeState::for_test_scripted(false, vec![reply_text("hello back")]);
        tunnel.attach(Arc::clone(&state));
        let chat = connected(&tunnel).await;

        let opened = chat.open(None).await.unwrap();
        assert!(opened.is_new);
        assert_eq!(
            opened.display_id.len(),
            7,
            "a grain-id is reserved up front"
        );
        assert_eq!(
            state
                .session_profiles
                .lock()
                .await
                .get(&opened.session_id)
                .map(String::as_str),
            Some("developer"),
            "the session runs under [cli].profile"
        );

        let reply = chat
            .send(&opened.session_id, Turn::text("hello"), |_| {})
            .await
            .unwrap();
        assert_eq!(reply, "hello back");

        let history = chat.history(&opened.session_id).await.unwrap();
        let texts: Vec<_> = history
            .iter()
            .flat_map(|m| m["parts"].as_array().cloned().unwrap_or_default())
            .filter_map(|p| p["text"].as_str().map(str::to_owned))
            .collect();
        assert_eq!(texts, ["hello", "hello back"]);

        let sessions = chat.sessions().await.unwrap();
        assert!(
            sessions
                .iter()
                .any(|s| s["public_id"].as_str() == Some(opened.display_id.as_str())),
            "{sessions:?}"
        );

        // Resuming by the public id finds the same session.
        let resumed = chat.open(Some(&opened.display_id)).await.unwrap();
        assert_eq!(resumed.session_id, opened.session_id);
        assert!(!resumed.is_new);
    }

    /// Each tool call in the turn reaches the client as it starts and ends.
    #[tokio::test]
    async fn tool_calls_are_reported_while_the_turn_runs() {
        let state = ServeState::for_test_scripted(
            false,
            vec![
                ChatResponse {
                    prompt_usage: None,
                    text: None,
                    tool_calls: vec![ToolCall {
                        id: "call-1".to_string(),
                        name: "risky".to_string(),
                        input: json!({}),
                    }],
                    stop_reason: None,
                },
                reply_text("done"),
            ],
        );
        state
            .tools
            .register_tool(Box::new(crate::serve::RiskyTool::new()))
            .await;
        let tunnel = ChatTunnel::default();
        tunnel.attach(state);
        let chat = connected(&tunnel).await;

        let opened = chat.open(None).await.unwrap();
        let mut events = Vec::new();
        let reply = chat
            .send(&opened.session_id, Turn::text("go"), |e| {
                if let ChatEvent::Tool(e) = e {
                    events.push((e.started, e.id, e.name))
                }
            })
            .await
            .unwrap();
        assert_eq!(reply, "done");
        assert_eq!(
            events,
            [
                (true, "call-1".to_owned(), "risky".to_owned()),
                (false, "call-1".to_owned(), "risky".to_owned()),
            ]
        );
    }

    fn call_tool(name: &str, input: Value) -> ChatResponse {
        ChatResponse {
            prompt_usage: None,
            text: None,
            tool_calls: vec![ToolCall {
                id: "call-1".to_string(),
                name: name.to_string(),
                input,
            }],
            stop_reason: None,
        }
    }

    /// The avatar tools the first provider call offered.
    fn avatar_tools_offered(log: &crate::serve::ChatLog) -> Vec<String> {
        log.calls()[0]
            .1
            .iter()
            .filter(|n| crate::tools::avatar_tools::is_avatar_tool(n))
            .cloned()
            .collect()
    }

    /// A tunnel whose agent has the avatar tools and answers `responses`,
    /// a client of it, and the hub whose worker the test plays.
    async fn with_avatar(
        responses: Vec<ChatResponse>,
    ) -> (ChatClient, Stage, crate::serve::ChatLog) {
        let (mut state, log) = ServeState::for_test_scripted_with_log(false, responses);
        let stage = Stage::new();
        Arc::get_mut(&mut state).unwrap().avatar_hub = stage.hub.clone();
        use crate::tools::avatar_tools::*;
        state.tools.register_tool(Box::new(SetExpressionTool)).await;
        state.tools.register_tool(Box::new(PlayActionTool)).await;
        state.tools.register_tool(Box::new(SetPoseTool)).await;
        let tunnel = ChatTunnel::default();
        tunnel.attach(state);
        (connected(&tunnel).await, stage, log)
    }

    /// Run a turn of a client that shows this view.
    async fn turn_with(chat: &ChatClient, view_id: &str) -> anyhow::Result<String> {
        let opened = chat.open(None).await.unwrap();
        let client = ClientCaps {
            avatar: Some(AvatarView {
                view_id: view_id.to_owned(),
            }),
        };
        let turn = Turn {
            content: "hi",
            attachments: &[],
            client: &client,
        };
        chat.send(&opened.session_id, turn, |_| {}).await
    }

    /// A view with everything loaded, and its worker.
    async fn loaded_view(stage: &mut Stage) -> (View, FakeWorker, u32) {
        let view = stage.hub.open(spec(200));
        let mut worker = stage.ready_worker().await;
        let (id, _) = worker.opened().await;
        worker.loaded(id).await;
        let mut status = view.status();
        let loaded = |s: &Status| matches!(s, Status::Loaded { .. });
        status.wait_for(loaded).await.unwrap();
        (view, worker, id)
    }

    /// The model's `set_expression` moves the character in the client's view.
    #[tokio::test]
    async fn an_expression_tool_call_reaches_the_view() {
        let (chat, mut stage, _) = with_avatar(vec![
            call_tool("set_expression", json!({"expression": "happy"})),
            reply_text("done"),
        ])
        .await;
        let (view, mut worker, id) = loaded_view(&mut stage).await;
        assert_eq!(turn_with(&chat, &view.id).await.unwrap(), "done");
        assert_eq!(worker.next().await, ToWorker::TurnStarted { view: id });
        let happy = ToWorker::Expression {
            view: id,
            name: "happy".into(),
            intensity: 1.0,
        };
        assert_eq!(worker.next().await, happy);
        assert_eq!(worker.next().await, ToWorker::TurnFinished { view: id });
    }

    /// What can be asked of the character is what the worker loaded.
    #[tokio::test]
    async fn tools_offered_are_those_of_the_loaded_avatar() {
        let (chat, mut stage, log) = with_avatar(vec![reply_text("x")]).await;
        let view = stage.hub.open(spec(200));
        let mut worker = stage.ready_worker().await;
        let (id, _) = worker.opened().await;
        worker
            .say(FromWorker::Loaded {
                view: id,
                renderer: Renderer::Vrm,
                caps: sapphire_agent_core::AvatarCaps {
                    expressions: vec!["neutral".into()],
                    actions: vec![],
                    poses: vec!["normal".into()],
                },
            })
            .await;
        let loaded = |s: &Status| matches!(s, Status::Loaded { .. });
        view.status().wait_for(loaded).await.unwrap();
        turn_with(&chat, &view.id).await.unwrap();
        assert_eq!(avatar_tools_offered(&log), ["set_expression", "set_pose"]);
    }

    #[tokio::test]
    async fn an_unavailable_view_offers_no_avatar_tools() {
        let (chat, mut stage, log) = with_avatar(vec![reply_text("x")]).await;
        let view = stage.hub.open(spec(200));
        let mut worker = stage.ready_worker().await;
        let (id, _) = worker.opened().await;
        let reason = "no avatar is set up".into();
        worker.say(FromWorker::ViewError { view: id, reason }).await;
        let failed = |s: &Status| matches!(s, Status::Unavailable(_));
        view.status().wait_for(failed).await.unwrap();
        turn_with(&chat, &view.id).await.unwrap();
        assert!(avatar_tools_offered(&log).is_empty());
    }

    #[tokio::test]
    async fn an_unknown_view_id_is_a_turn_without_an_avatar() {
        let (chat, _stage, log) = with_avatar(vec![reply_text("x")]).await;
        assert_eq!(turn_with(&chat, "gone").await.unwrap(), "x");
        assert!(avatar_tools_offered(&log).is_empty());
    }

    /// The window was closed, or the worker crashed, while the model thought.
    #[tokio::test]
    async fn a_view_closed_during_the_turn_does_not_fail_it() {
        let (chat, mut stage, _) = with_avatar(vec![
            call_tool("set_expression", json!({"expression": "happy"})),
            reply_text("done"),
        ])
        .await;
        let (view, mut worker, id) = loaded_view(&mut stage).await;
        let view_id = view.id.clone();
        let close = async {
            assert_eq!(worker.next().await, ToWorker::TurnStarted { view: id });
            drop(view);
        };
        let (reply, ()) = tokio::join!(turn_with(&chat, &view_id), close);
        assert_eq!(reply.unwrap(), "done");
    }

    #[tokio::test]
    async fn a_failed_turn_still_finishes_on_the_view() {
        // A provider out of answers fails.
        let (chat, mut stage, _) = with_avatar(Vec::new()).await;
        let (view, mut worker, id) = loaded_view(&mut stage).await;
        assert!(turn_with(&chat, &view.id).await.is_err());
        assert_eq!(worker.next().await, ToWorker::TurnStarted { view: id });
        assert_eq!(worker.next().await, ToWorker::TurnFinished { view: id });
    }

    /// A client that declared nothing is offered neither avatar tool.
    #[tokio::test]
    async fn a_turn_without_a_declaration_offers_no_avatar_tools() {
        let (state, log) =
            ServeState::for_test_scripted_with_log(false, vec![reply_text("hello back")]);
        state
            .tools
            .register_tool(Box::new(crate::tools::avatar_tools::SetExpressionTool))
            .await;
        state
            .tools
            .register_tool(Box::new(crate::tools::avatar_tools::PlayActionTool))
            .await;
        let tunnel = ChatTunnel::default();
        tunnel.attach(state);
        let chat = connected(&tunnel).await;

        let opened = chat.open(None).await.unwrap();
        chat.send(&opened.session_id, Turn::text("hi"), |_| {})
            .await
            .unwrap();
        assert!(avatar_tools_offered(&log).is_empty());
    }

    /// A session no `open` pinned is refused, not run under no profile.
    #[tokio::test]
    async fn sending_to_an_unopened_session_is_refused() {
        let tunnel = ChatTunnel::default();
        tunnel.attach(ServeState::for_test_scripted(false, vec![reply_text("x")]));
        let chat = connected(&tunnel).await;

        let err = chat
            .send("not-a-session", Turn::text("hi"), |_| {})
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("no open session"), "{err:#}");
    }

    #[test]
    fn attachments_become_image_parts() {
        let png = Attachment::from_bytes("image/png", b"\x89PNG....");
        let msg = user_message("look", vec![png.clone()]).unwrap();
        assert!(msg.parts.iter().any(
            |p| matches!(p, ContentPart::Image { media_type, data_base64 }
            if media_type == "image/png" && *data_base64 == png.data)
        ));
        assert!(
            msg.parts
                .iter()
                .any(|p| matches!(p, ContentPart::Text(t) if t == "look"))
        );
    }

    #[test]
    fn attachments_over_the_limits_are_refused() {
        let one = Attachment::from_bytes("image/png", b"x");
        assert!(
            user_message("", vec![one.clone(); 9])
                .unwrap_err()
                .contains('8')
        );
        let big = Attachment::from_bytes("image/png", &vec![0u8; 20 * 1024 * 1024 + 1]);
        assert!(user_message("", vec![big]).is_err());
        let gif = Attachment::from_bytes("image/gif", b"GIF89a");
        assert!(
            user_message("", vec![gif])
                .unwrap_err()
                .contains("image/gif")
        );
        let bad = Attachment {
            mime: "image/png".into(),
            data: "not base64!".into(),
        };
        assert!(user_message("", vec![bad]).is_err());
    }

    #[test]
    fn an_empty_turn_is_nothing_to_send_but_an_image_alone_is_not() {
        assert_eq!(user_message("  ", vec![]).unwrap_err(), "nothing to send");
        let png = Attachment::from_bytes("image/png", b"x");
        let msg = user_message("", vec![png]).unwrap();
        assert!(!msg.parts.iter().any(|p| matches!(p, ContentPart::Text(_))));
    }

    /// A capability this server has never heard of must not fail the turn:
    /// newer clients declare more than older servers know.
    #[tokio::test]
    async fn an_unknown_client_capability_is_ignored() {
        let tunnel = ChatTunnel::default();
        tunnel.attach(ServeState::for_test_scripted(
            false,
            vec![reply_text("hello back")],
        ));
        let raw = connected_raw(&tunnel).await;
        let opened: Value = raw.call(OPEN, json!({})).await.unwrap();
        let reply: Value = raw
            .call(
                SEND,
                json!({
                    "session_id": opened["session_id"],
                    "content": "hi",
                    "client": { "future": 1, "avatar": { "view_id": "v", "x": 2 } },
                }),
            )
            .await
            .unwrap();
        assert_eq!(reply["content"], "hello back");
    }

    /// Until the agent is attached, every method says it is still starting.
    #[tokio::test]
    async fn a_tunnel_without_an_agent_says_it_is_starting() {
        let chat = connected(&ChatTunnel::default()).await;
        let err = chat.open(None).await.unwrap_err();
        assert!(format!("{err:#}").contains("still starting"), "{err:#}");
    }

    /// The reason an agentless server recorded reaches the chat client.
    #[tokio::test]
    async fn an_agentless_server_names_the_config_that_failed() {
        let tunnel = ChatTunnel::agentless(crate::serve::agentless::Agentless::without_agent(
            "the server could not use its config (/nope/config.toml: No such file or directory)",
        ));
        let chat = connected(&tunnel).await;
        let err = chat.open(None).await.unwrap_err();
        let err = format!("{err:#}");
        assert!(err.contains("/nope/config.toml"), "got {err}");
        assert!(!err.contains("still starting"), "got {err}");
    }
}
