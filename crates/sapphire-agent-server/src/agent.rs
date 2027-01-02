use crate::channel::{Attachment, Channels, OutgoingMessage};
use crate::config::{Config, SessionPolicy};
use crate::context_compression::{
    estimate_request_tokens, generate_summary, maybe_compress, record_prompt_usage,
};
use crate::image_cache::{ImageCache, hydrate_history, scrub_history_inplace};
use crate::provider::registry::ProviderRegistry;
use crate::provider::{ChatMessage, ContentPart, Provider, ToolCall};
use crate::session::{ConversationKey, SessionStore, local_date_for_timestamp};
use crate::tools::ToolSet;
use crate::workspace::Workspace;
use jiff::ZonedDateTime;
use jiff::civil::Date;
use jiff::tz::TimeZone;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::{Mutex, mpsc};
use tracing::{debug, error, info, warn};

impl Agent {
    /// Resolve the provider that should serve `room_id`, honouring the
    /// room → profile → provider mapping defined in `Config`. Falls back to
    /// the Anthropic provider when no profile applies.
    fn provider_for(&self, room_id: &str) -> Arc<dyn Provider> {
        self.providers.for_room(&self.config, room_id)
    }
}

// ---------------------------------------------------------------------------
// System prompt snapshot (frozen per ConversationKey, refreshed daily)
// ---------------------------------------------------------------------------

/// Re-sends a room's typing indicator every
/// [`Channel::typing_refresh`](crate::channel::Channel::typing_refresh)
/// while a turn runs, so it stays up until the agent hands the turn back
/// rather than lapsing a few seconds after the user's message.
///
/// `stop` waits for a renewal already in flight, so none can land after
/// the caller's own `stop_typing` or final send. Dropping it without
/// `stop` (an early return, a panic) still ends the loop, just without
/// that wait.
struct TypingKeepalive {
    cancel: tokio_util::sync::CancellationToken,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl TypingKeepalive {
    async fn start(channels: Arc<Channels>, room_id: &str) -> Self {
        let cancel = tokio_util::sync::CancellationToken::new();
        let task = channels.typing_refresh(room_id).await.map(|every| {
            let cancel = cancel.clone();
            let room_id = room_id.to_string();
            tokio::spawn(async move {
                loop {
                    tokio::select! {
                        _ = cancel.cancelled() => break,
                        _ = tokio::time::sleep(every) => {}
                    }
                    if let Err(e) = channels.start_typing(&room_id).await {
                        debug!("Typing keepalive failed: {e:#}");
                    }
                }
            })
        });
        Self { cancel, task }
    }

    async fn stop(&mut self) {
        self.cancel.cancel();
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
    }
}

impl Drop for TypingKeepalive {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

struct SystemSnapshot {
    system_prompt: String,
    date: Date,
}

// ---------------------------------------------------------------------------
// Agent
// ---------------------------------------------------------------------------

pub struct Agent {
    config: Config,
    channels: Arc<Channels>,
    providers: Arc<ProviderRegistry>,
    workspace: Arc<Workspace>,
    tools: Option<Arc<ToolSet>>,
    session_store: Arc<SessionStore>,
    /// Workspace-external image cache. `None` disables in-memory image
    /// scrubbing entirely (PR1 hash-marker on disk still applies).
    image_cache: Option<Arc<ImageCache>>,
    /// In-memory conversation history, keyed by (room_id, thread_id).
    /// Seeded at startup from the session log — including tool traffic,
    /// which is why there is no restart summary any more (#194).
    history: Mutex<HashMap<ConversationKey, Vec<ChatMessage>>>,
    /// Maps each ConversationKey to its current active session file (ULID string).
    active_sessions: Mutex<HashMap<ConversationKey, String>>,
    /// Per-ConversationKey system prompt snapshot, refreshed when the local date changes.
    snapshots: Mutex<HashMap<ConversationKey, SystemSnapshot>>,
    /// Background prefetch cache: workspace search results for the next turn.
    prefetch_cache: Mutex<HashMap<ConversationKey, String>>,
    /// Local date on which the last day-boundary action fired for each key.
    /// Prevents re-firing within the same day for policies that don't rotate
    /// the session file (Compact, None).
    boundary_handled: Mutex<HashMap<ConversationKey, Date>>,
    /// The turn running in each conversation, if any. At most one turn
    /// runs per conversation: a message that arrives mid-turn is queued in
    /// the record's inbox and read by that turn at its next round (see
    /// `steer`) instead of running beside it on the same history — on
    /// 2026-12-08 two turns did, interleaving their rounds and answering
    /// twice. What the turn did not read starts the next turn
    /// (`leave_and_redispatch`), in the order it arrived.
    active_turns: Mutex<HashMap<ConversationKey, ActiveTurn>>,
    /// The consult room, set once at startup when one is configured. A
    /// message in that room is an answer, never chat.
    consult: std::sync::OnceLock<Arc<crate::consult::Consult>>,
}

impl Agent {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        config: Config,
        channels: Arc<Channels>,
        providers: Arc<ProviderRegistry>,
        workspace: Arc<Workspace>,
        tools: Option<Arc<ToolSet>>,
        session_store: Arc<SessionStore>,
        image_cache: Option<Arc<ImageCache>>,
    ) -> Self {
        let (active_sessions, mut histories) = session_store.load_all();

        // Restrict *histories only* to rooms this instance is configured
        // to serve. `active_sessions` stays complete — it's cheap, and
        // `get_or_create_session` reads it regardless of room.
        //
        // This isn't a correctness guard: `ConversationKey` is
        // `(room_id, thread_id)`, so a foreign room's history could never
        // be served to a message this instance handles. It's here to cap
        // startup I/O and retained memory, which otherwise scale with an
        // unbounded and never-cleaned count of stale session files (e.g.
        // test rooms sharing the same sessions directory as production).
        // Don't "simplify" this away as pointless — it's a resource guard,
        // not a safety one.
        //
        // If any configured channel uses the "listen everywhere" wildcard
        // (an empty rooms list), the whole agent is unrestricted
        // — narrowing to only the other channel's explicit set would
        // silently drop everything the wildcard channel was supposed to
        // handle.
        if !crate::channel::has_room_wildcard(&config) {
            let allowed_rooms = crate::channel::seed_routing_from_config(&config);
            let before = histories.len();
            if !allowed_rooms.is_empty() {
                histories.retain(|key, _| allowed_rooms.contains_key(&key.0));
            }
            let skipped = before - histories.len();
            if skipped > 0 {
                info!(
                    "Startup: skipping {} restored session history entries in unconfigured room(s)",
                    skipped
                );
            }
        }

        info!(
            "Restored {} active session(s) from disk ({} with history)",
            active_sessions.len(),
            histories.len(),
        );
        Self {
            config,
            channels,
            providers,
            workspace,
            tools,
            session_store,
            image_cache,
            history: Mutex::new(histories),
            active_sessions: Mutex::new(active_sessions),
            snapshots: Mutex::new(HashMap::new()),
            prefetch_cache: Mutex::new(HashMap::new()),
            boundary_handled: Mutex::new(HashMap::new()),
            active_turns: Mutex::new(HashMap::new()),
            consult: std::sync::OnceLock::new(),
        }
    }

    /// Install the consult room. A second call is ignored.
    pub(crate) fn set_consult(&self, consult: Arc<crate::consult::Consult>) {
        let _ = self.consult.set(consult);
    }

    /// Hand one incoming message to its handler in a spawned task: the
    /// consult room's for messages there, the chat turn for the rest.
    fn dispatch(
        self: &Arc<Self>,
        incoming: crate::channel::IncomingMessage,
    ) -> tokio::task::JoinHandle<()> {
        let agent = Arc::clone(self);
        tokio::spawn(async move {
            if let Some(consult) = agent.consult.get()
                && consult.is_consult_room(&incoming.room_id)
            {
                consult.handle_incoming(&incoming).await;
                return;
            }
            if let Err(e) = agent.handle_message(incoming).await {
                error!("Error handling message: {e:#}");
            }
        })
    }

    /// Drop all cached system-prompt snapshots AND the workspace's pinned file
    /// cache, so the next build re-reads every file from disk. Called after a
    /// daily/weekly/monthly/yearly log is regenerated (so the fresh log shows
    /// up) and by the `refresh_system_prompt` tool. Pinned reads mean the
    /// prompt is otherwise byte-stable; this is one of the two moments it
    /// legitimately changes (the other being the day-boundary snapshot rebuild,
    /// which re-reads only after a clear).
    pub async fn invalidate_system_prompts(&self) {
        self.workspace.clear_pinned_cache().await;
        self.snapshots.lock().await.clear();
    }

    /// Heartbeat trigger: inject a system-style prompt as if it were an
    /// incoming message, so the agent runs through the normal handle_message
    /// pipeline (history, tool loop, channel send) without faking a user
    /// utterance. The content is wrapped with `[Heartbeat: <name>]` so the
    /// agent can recognise (via AGENTS.md / HEARTBEAT.md instructions) that
    /// this is a system trigger, not a real user message.
    pub async fn trigger(
        self: &Arc<Self>,
        task_name: &str,
        prompt: &str,
        room_id: &str,
        profile: Option<&str>,
    ) -> anyhow::Result<()> {
        let content = format!("[Heartbeat: {task_name}]\n\n{prompt}");
        let now_ms = jiff::Timestamp::now().as_millisecond().max(0) as u64;
        let incoming = crate::channel::IncomingMessage {
            id: format!("heartbeat-{task_name}-{now_ms}"),
            sender: "heartbeat".to_string(),
            content,
            room_id: room_id.to_string(),
            timestamp: now_ms,
            thread_id: None,
            attachments: Vec::new(),
            attachment_owner: None,
            reply_to: None,
        };
        let profile = profile.map(str::to_owned);
        Arc::clone(self)
            .handle_message_with_origin(incoming, profile)
            .await
    }

    /// Handle channel messages until `shutdown` is cancelled.
    pub async fn run(
        self: Arc<Self>,
        shutdown: tokio_util::sync::CancellationToken,
    ) -> anyhow::Result<()> {
        let (tx, mut rx) = mpsc::channel(64);

        let channels = Arc::clone(&self.channels);
        let listen_handle = tokio::spawn(async move {
            if let Err(e) = channels.listen_all(tx).await {
                error!("Channel listen error: {e:#}");
            }
        });

        info!("Agent is running. Press Ctrl-C to stop.");

        loop {
            tokio::select! {
                msg = rx.recv() => {
                    match msg {
                        Some(incoming) => {
                            self.dispatch(incoming);
                        }
                        None => {
                            warn!("Message channel closed");
                            break;
                        }
                    }
                }
                () = shutdown.cancelled() => {
                    info!("Shutting down...");
                    break;
                }
            }
        }

        listen_handle.abort();
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Session helpers
    // -----------------------------------------------------------------------

    /// Return the active session_id for `key`, creating a new session file if needed.
    async fn get_or_create_session(&self, key: &ConversationKey, profile_name: &str) -> String {
        let mut sessions = self.active_sessions.lock().await;
        if let Some(id) = sessions.get(key) {
            return id.clone();
        }
        let channel_name = self
            .channels
            .channel_name_for_room(&key.0)
            .await
            .unwrap_or_else(|| {
                self.channels
                    .names()
                    .first()
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| "unknown".to_string())
            });
        let namespace = self
            .config
            .namespace_for_session_profile(profile_name)
            .to_string();
        match self
            .session_store
            .create_session(key, &channel_name, &namespace)
        {
            Ok(id) => {
                sessions.insert(key.clone(), id.clone());
                id
            }
            Err(e) => {
                warn!("Failed to create session file: {e}");
                String::new()
            }
        }
    }

    /// Persist `msg` to the session store. Returns whether it landed, so
    /// a caller holding the other half of a `tool_use` / `tool_result`
    /// pair can decline to write it alone.
    ///
    /// Tool parts used to be stripped here — raw history was never
    /// reloaded, so persisting them would only have bloated the JSONL.
    /// It will be reloaded from these files (#194, Phase 4), and a
    /// history that remembers what was said but not what was done is
    /// the gap this exists to close.
    ///
    /// The storage shape is decided inside [`SessionStore::append`]:
    /// both halves of a tool call go to the workspace-external cache,
    /// images become hash markers. Every persist path (agent, `/rpc`,
    /// `/a2a`, MCP) inherits it.
    ///
    /// A no-op returns `true`: there is no pairing to break when nothing
    /// was ever a candidate for the store.
    fn persist(&self, session_id: &str, msg: &ChatMessage) -> bool {
        if session_id.is_empty() {
            return true;
        }
        let has_content = msg.parts.iter().any(|p| match p {
            ContentPart::Text(t) => !t.is_empty(),
            _ => true,
        });
        if !has_content {
            return true;
        }
        match self.session_store.append(session_id, msg) {
            Ok(()) => true,
            Err(e) => {
                warn!("Failed to persist message: {e}");
                false
            }
        }
    }

    /// Dispatch the configured day-boundary action for `key` when the local
    /// date on the active session file is older than today. Each policy is
    /// idempotent within a day via `boundary_handled`.
    async fn maybe_handle_day_boundary(&self, key: &ConversationKey, profile_name: &str) {
        let boundary = self.config.day_boundary_hour;
        let today = local_date_for_timestamp(ZonedDateTime::now(), boundary);
        let policy = self.config.session_policy_for_profile(profile_name);

        if policy == SessionPolicy::None {
            return;
        }

        let session_id = {
            let sessions = self.active_sessions.lock().await;
            match sessions.get(key) {
                Some(id) if !id.is_empty() => id.clone(),
                _ => return,
            }
        };

        let Some(created_at) = self.session_store.created_at(&session_id) else {
            return;
        };
        if local_date_for_timestamp(created_at.to_zoned_datetime(TimeZone::system()), boundary)
            >= today
        {
            return;
        }

        // Idempotence: don't re-fire within the same local day if we already
        // handled it (only relevant for policies that don't rotate the file).
        {
            let handled = self.boundary_handled.lock().await;
            if handled.get(key).copied() == Some(today) {
                return;
            }
        }

        match policy {
            SessionPolicy::Reset => {
                info!("Day boundary crossed for {key:?}; resetting session");
                self.reset_conversation(key, &session_id).await;
                // Reset rotates the session file, so no need to mark handled;
                // the new session will have today's created_at.
            }
            SessionPolicy::Compact => {
                self.compact_at_boundary(key, &session_id, profile_name)
                    .await;
                self.boundary_handled
                    .lock()
                    .await
                    .insert(key.clone(), today);
            }
            SessionPolicy::None => unreachable!(),
        }
    }

    /// Close `session_id` and forget everything held for `key`, so the
    /// conversation's next message opens a new session with no history.
    /// The day-boundary `Reset` policy and the `session_reset` tool both
    /// end up here.
    async fn reset_conversation(&self, key: &ConversationKey, session_id: &str) {
        if let Err(e) = self.session_store.close_session(session_id) {
            warn!("Failed to close session {session_id}: {e}");
        }

        self.history.lock().await.remove(key);
        self.active_sessions.lock().await.remove(key);
        self.snapshots.lock().await.remove(key);
        self.prefetch_cache.lock().await.remove(key);
    }

    /// Force-summarize the current in-memory history for `key` and replace
    /// it with a summary stub so the session can keep growing into the new
    /// day without re-sending stale context to the model.
    async fn compact_at_boundary(
        &self,
        key: &ConversationKey,
        session_id: &str,
        profile_name: &str,
    ) {
        let messages = {
            let history = self.history.lock().await;
            history.get(key).cloned().unwrap_or_default()
        };

        // Nothing to compact if history is empty or already just a stub.
        let has_real_content = messages.iter().any(|m| {
            m.parts
                .iter()
                .any(|p| matches!(p, ContentPart::Text(t) if !t.is_empty()))
        });
        if messages.len() < 2 || !has_real_content {
            return;
        }

        info!("Day boundary crossed for {key:?}; compacting session {session_id}");

        let provider = self
            .providers
            .for_session_profile(&self.config, profile_name);
        let summary = match generate_summary(&*provider, &messages).await {
            Ok(s) if !s.trim().is_empty() => s,
            Ok(_) => {
                warn!("Boundary summary for {session_id} was empty; skipping");
                return;
            }
            Err(e) => {
                warn!("Boundary summary generation failed for {session_id}: {e:#}");
                return;
            }
        };

        if let Err(e) = self.session_store.append_summary(session_id, &summary, 0) {
            warn!("Failed to persist boundary summary for {session_id}: {e}");
        }

        let stub = crate::context_compression::compaction_stub(&summary);

        self.history.lock().await.insert(key.clone(), stub);
        // Refresh the system prompt snapshot so it rebuilds with today's date.
        self.snapshots.lock().await.remove(key);
        self.prefetch_cache.lock().await.remove(key);
    }

    // -----------------------------------------------------------------------
    // System prompt snapshot
    // -----------------------------------------------------------------------

    /// Return the system prompt for `key`, rebuilding if the local date has changed.
    async fn get_system_prompt(&self, key: &ConversationKey, profile_name: &str) -> Option<String> {
        let boundary = self.config.day_boundary_hour;
        let today = local_date_for_timestamp(ZonedDateTime::now(), boundary);

        {
            let snapshots = self.snapshots.lock().await;
            if let Some(snap) = snapshots.get(key)
                && snap.date == today
            {
                return if snap.system_prompt.is_empty() {
                    None
                } else {
                    Some(snap.system_prompt.clone())
                };
            }
        }

        let namespace = self.config.namespace_for_session_profile(profile_name);
        let chain = self.config.resolve_namespace_access(namespace);
        // Best-effort: a missing or unreachable RoomInfo just leaves the
        // "# Current Room" block out — never blocks the turn.
        let room_info = self.channels.room_info(&key.0).await;
        let system_prompt = self
            .workspace
            .build_system_prompt(
                self.config.anthropic.system_prompt.as_deref(),
                self.config.day_boundary_hour,
                &self.config.namespace_infos(&chain),
                room_info.as_ref(),
                // Matrix/Discord rooms have no client working directory —
                // the block's absence there is the whole point of `None`.
                None,
                self.config.session_profile(profile_name).map(|config| {
                    crate::workspace::PromptProfile {
                        name: profile_name,
                        config,
                    }
                }),
                self.config.guards_host_paths(profile_name),
            )
            .await;

        info!(
            "Rebuilt system-prompt snapshot for {key:?} (date={today}, {} chars)",
            system_prompt.len()
        );
        debug!("System-prompt snapshot for {key:?}:\n{system_prompt}");

        self.snapshots.lock().await.insert(
            key.clone(),
            SystemSnapshot {
                system_prompt: system_prompt.clone(),
                date: today,
            },
        );

        if system_prompt.is_empty() {
            None
        } else {
            Some(system_prompt)
        }
    }

    // -----------------------------------------------------------------------
    // Message handling
    // -----------------------------------------------------------------------

    /// Send one piece of the turn's prose, as the round that produced it
    /// finishes.
    ///
    /// A failure is logged and swallowed rather than ending the turn. A
    /// turn can now send up to `[tools.tool_rounds] unattended` messages,
    /// which is enough to meet a channel's rate limit, and losing the
    /// whole turn's remaining work to one refused send would be a much
    /// worse outcome than a gap in the narration.
    ///
    /// Typing is restarted after a send only when `more_to_come` is
    /// true: the indicator stops on its own when a message lands, and a
    /// turn that goes quiet while it is still working is exactly what
    /// this change exists to prevent — but that only holds while more
    /// of the turn is still ahead. Callers pass `true` from the
    /// tool-call branch (another round is coming) and `false` from the
    /// tool-less branch that ends the turn. Restarting unconditionally,
    /// including on that last send, is harmless on Matrix but not on
    /// Discord: `stop_typing` there is a no-op (Discord's indicator
    /// expires on its own and cannot be cancelled — see the comment at
    /// `channel/discord.rs:217`), and `broadcast_typing` lasts about
    /// ten seconds, so a restart on the final send strands the bot
    /// looking like it's still typing for ten seconds after the turn is
    /// actually done.
    async fn send_turn_message(
        &self,
        incoming: &crate::channel::IncomingMessage,
        text: &str,
        more_to_come: bool,
    ) {
        let out = OutgoingMessage {
            content: text.to_string(),
            room_id: incoming.room_id.clone(),
            thread_id: incoming.thread_id.clone(),
            reply_to: None,
        };
        if let Err(e) = self.channels.send(&out).await {
            warn!("Failed to send a turn message: {e:#}");
        }
        if more_to_come {
            let _ = self.channels.start_typing(&incoming.room_id).await;
        }
    }

    async fn handle_message(
        self: Arc<Self>,
        incoming: crate::channel::IncomingMessage,
    ) -> anyhow::Result<()> {
        self.handle_message_with_origin(incoming, None).await
    }

    async fn handle_message_with_origin(
        self: Arc<Self>,
        incoming: crate::channel::IncomingMessage,
        unattended_profile: Option<String>,
    ) -> anyhow::Result<()> {
        let key: ConversationKey = (incoming.room_id.clone(), incoming.thread_id.clone());
        if is_stop_word(&incoming.content) {
            // The stopped turn says so itself, after it has stopped, so
            // only the case with nothing to stop is answered here.
            if !self.stop_turn(&key).await {
                let _ = self
                    .channels
                    .send(&OutgoingMessage {
                        content: NOTHING_RUNNING.to_string(),
                        room_id: incoming.room_id.clone(),
                        thread_id: incoming.thread_id.clone(),
                        reply_to: None,
                    })
                    .await;
            }
            return Ok(());
        }
        if is_reset_word(&incoming.content) {
            self.reset_by_room(&key).await;
            return Ok(());
        }
        let Some(cancel) = self
            .enter_turn(&key, incoming.clone(), unattended_profile.clone())
            .await
        else {
            info!(
                "Queued a message from {} for the turn running in {key:?}",
                incoming.sender
            );
            return Ok(());
        };
        let result = Arc::clone(&self)
            .run_turn_guarded(incoming, unattended_profile, cancel)
            .await;
        self.leave_and_redispatch(&key).await;
        result
    }

    /// `run_turn`, with a panic caught and logged so the caller still
    /// reaches `leave_and_redispatch`: a record left behind by an unwind
    /// would queue every later message in the room forever.
    ///
    /// The unwind handler marks the turn finished too (#486): its work is
    /// over, and a `!stop` landing before the record is redispatched must
    /// be told nothing is running, not that a turn which died in a panic
    /// stopped.
    async fn run_turn_guarded(
        self: Arc<Self>,
        incoming: crate::channel::IncomingMessage,
        unattended_profile: Option<String>,
        cancel: tokio_util::sync::CancellationToken,
    ) -> anyhow::Result<()> {
        use futures_util::FutureExt;
        let key: ConversationKey = (incoming.room_id.clone(), incoming.thread_id.clone());
        if std::panic::AssertUnwindSafe(self.clone().run_turn(incoming, unattended_profile, cancel))
            .catch_unwind()
            .await
            .is_err()
        {
            error!("A turn in {} panicked; the room is released", key.0);
            self.mark_turn_finished(&key).await;
        }
        Ok(())
    }

    /// Register a turn for `key`, or queue `incoming` in the one already
    /// running there. `Some` is the new turn's stop token; `None` means the
    /// message was queued and the caller has nothing more to do.
    async fn enter_turn(
        &self,
        key: &ConversationKey,
        incoming: crate::channel::IncomingMessage,
        profile: Option<String>,
    ) -> Option<tokio_util::sync::CancellationToken> {
        let resolved = profile
            .clone()
            .unwrap_or_else(|| self.config.session_profile_name(None, &incoming.room_id));
        let mut turns = self.active_turns.lock().await;
        if let Some(turn) = turns.get_mut(key) {
            turn.inbox.push(Queued {
                incoming,
                profile,
                resolved,
            });
            return None;
        }
        let turn = ActiveTurn::new(resolved, Vec::new());
        let cancel = turn.cancel.clone();
        turns.insert(key.clone(), turn);
        Some(cancel)
    }

    /// `!reset`: start the room's conversation over. A running turn is
    /// stopped first, and the reset happens as it leaves, so nothing it
    /// still writes lands in the new session; with none running, a record
    /// of its own is taken and left at once. Either way the reset runs in
    /// `leave_and_redispatch`, and messages queued meanwhile run in the
    /// new session.
    ///
    /// What the room sees, and when, differs by path. With a turn running
    /// and not yet finished, the room gets `RESET_ACK` at once — the turn
    /// may be blocked in a hung call and cannot answer for itself — and
    /// `RESET_REPLY` later, as the turn leaves; a second `!reset` while
    /// that reset is under way stays silent, having been acknowledged
    /// already. A turn that has already finished is not acknowledged: it
    /// is not wedged, and `RESET_REPLY` follows at once. With none
    /// running, `leave_and_redispatch` carries the record out immediately
    /// and the room gets only `RESET_REPLY`.
    async fn reset_by_room(self: &Arc<Self>, key: &ConversationKey) {
        let ack = {
            let mut turns = self.active_turns.lock().await;
            if let Some(turn) = turns.get_mut(key) {
                info!("Resetting {key:?} at the room's request; stopping its turn first");
                turn.reset_by_room = true;
                turn.cancel.cancel();
                // A turn that already finished is not wedged and says so
                // itself, so it is not acknowledged here: `RESET_REPLY`
                // follows at once and a second message would say the same
                // thing twice. As in `stop_turn`.
                let wedged = !turn.finished;
                let already_acked = std::mem::replace(&mut turn.acked_reset, true);
                wedged && !already_acked
            } else {
                let mut turn = ActiveTurn::new(String::new(), Vec::new());
                turn.reset_by_room = true;
                turns.insert(key.clone(), turn);
                false
            }
        };
        if ack {
            // The turn may be wedged in a hung call and cannot say so
            // itself, so the room is acknowledged here; `RESET_REPLY`
            // still follows when it unwinds.
            if let Err(e) = self
                .channels
                .send(&OutgoingMessage {
                    content: RESET_ACK.to_string(),
                    room_id: key.0.clone(),
                    thread_id: key.1.clone(),
                    reply_to: None,
                })
                .await
            {
                warn!("Could not acknowledge the reset in {key:?}: {e:#}");
            }
        }
        self.leave_and_redispatch(key).await;
    }

    /// Close the room's session and say so: the body of `!reset`.
    async fn reset_room(&self, key: &ConversationKey) {
        info!("Resetting {key:?} at the room's request");
        let session_id = self.active_sessions.lock().await.get(key).cloned();
        if let Some(session_id) = session_id {
            self.reset_conversation(key, &session_id).await;
        }
        let _ = self.channels.stop_typing(&key.0).await;
        let _ = self
            .channels
            .send(&OutgoingMessage {
                content: RESET_REPLY.to_string(),
                room_id: key.0.clone(),
                thread_id: key.1.clone(),
                reply_to: None,
            })
            .await;
    }

    /// Stop the turn running in `key`. `false` when none is running, or
    /// when the record is one whose turn already finished and is only
    /// waiting to be redispatched (#465): the room is told nothing is
    /// running, not that a finished turn stopped.
    async fn stop_turn(&self, key: &ConversationKey) -> bool {
        match self.active_turns.lock().await.get(key) {
            Some(turn) if turn.finished => {
                info!("A !stop arrived for {key:?} after its turn finished; nothing to stop");
                false
            }
            Some(turn) => {
                info!("Stopping the turn in {key:?} at the room's request");
                turn.cancel.cancel();
                true
            }
            None => false,
        }
    }

    /// Take the queued messages the running turn may read: those that
    /// resolve to the turn's own session profile. A heartbeat running under
    /// a task's declared profile other than the room's is not steered by
    /// the room's messages, which would otherwise be handled with that
    /// profile's permissions; they wait for a turn of their own.
    async fn drain_inbox(&self, key: &ConversationKey) -> Vec<crate::channel::IncomingMessage> {
        let mut turns = self.active_turns.lock().await;
        let Some(turn) = turns.get_mut(key) else {
            return Vec::new();
        };
        // A cancelled or reset-marked turn reads nothing more: what it
        // drains would land in a history that is about to be dropped (by
        // `!reset`) or left unanswered (by `!stop`). Left queued, the same
        // messages start the next turn instead — after `!reset`, in the
        // fresh session.
        if turn.cancel.is_cancelled() || turn.reset_by_room {
            return Vec::new();
        }
        let (mine, rest): (Vec<_>, Vec<_>) = std::mem::take(&mut turn.inbox)
            .into_iter()
            .partition(|q| q.resolved == turn.resolved);
        turn.inbox = rest;
        mine.into_iter().map(|q| q.incoming).collect()
    }

    /// Append the messages queued for this turn to its history. `true`
    /// when there were any, so the turn has something new to answer.
    async fn steer(&self, key: &ConversationKey, session_id: &str) -> bool {
        let queued = self.drain_inbox(key).await;
        for m in &queued {
            info!(
                "Steering the turn in {key:?} with a message from {}",
                m.sender
            );
            let msg = build_user_message(&m.content, &m.attachments);
            self.history
                .lock()
                .await
                .entry(key.clone())
                .or_default()
                .push(msg.clone());
            let _ = self.persist(session_id, &msg);
        }
        !queued.is_empty()
    }

    /// Mark the turn for `key` finished, so a `!stop` landing before
    /// `leave_and_redispatch` removes the record is told honestly that
    /// nothing is running (#465, #486).
    async fn mark_turn_finished(&self, key: &ConversationKey) {
        let mut turns = self.active_turns.lock().await;
        if let Some(turn) = turns.get_mut(key) {
            turn.finished = true;
        }
    }

    /// End the turn for `key`. Whatever it left unread starts the next
    /// turn: the first message runs it, the rest stay queued behind it in
    /// arrival order — registered under the same lock, so a message
    /// arriving meanwhile queues behind them rather than overtaking.
    fn leave_and_redispatch<'a>(
        self: &'a Arc<Self>,
        key: &'a ConversationKey,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>> {
        // Boxed: the next turn's future ends in this one, a cycle an
        // `async fn` cannot name.
        Box::pin(async move {
            let next = {
                let mut turns = self.active_turns.lock().await;
                let Some(turn) = turns.get_mut(key) else {
                    return;
                };
                // A `!reset` is carried out here, while the record still
                // holds the room, so no turn starts halfway through it —
                // and one that arrived as the turn was finishing is not
                // missed.
                if std::mem::take(&mut turn.reset_by_room) {
                    drop(turns);
                    self.reset_room(key).await;
                    turns = self.active_turns.lock().await;
                }
                let Some(turn) = turns.remove(key) else {
                    return;
                };
                let mut leftover = turn.inbox.into_iter();
                let Some(first) = leftover.next() else {
                    return;
                };
                let turn = ActiveTurn::new(first.resolved.clone(), leftover.collect());
                let cancel = turn.cancel.clone();
                turns.insert(key.clone(), turn);
                (first, cancel)
            };
            let (first, cancel) = next;
            let agent = Arc::clone(self);
            let key = key.clone();
            tokio::spawn(async move {
                if let Err(e) = Arc::clone(&agent)
                    .run_turn_guarded(first.incoming, first.profile, cancel)
                    .await
                {
                    error!("Error handling message: {e:#}");
                }
                agent.leave_and_redispatch(&key).await;
            });
        })
    }

    /// One turn, from its opening message to its answer. The caller holds
    /// the conversation's `ActiveTurn` for the whole of it.
    async fn run_turn(
        self: Arc<Self>,
        incoming: crate::channel::IncomingMessage,
        unattended_profile: Option<String>,
        cancel: tokio_util::sync::CancellationToken,
    ) -> anyhow::Result<()> {
        let profile_name = unattended_profile
            .clone()
            .unwrap_or_else(|| self.config.session_profile_name(None, &incoming.room_id));
        info!("Message from {}: {}", incoming.sender, incoming.content);

        let key: ConversationKey = (incoming.room_id.clone(), incoming.thread_id.clone());

        // Check for day boundary → dispatch configured session policy
        self.maybe_handle_day_boundary(&key, &profile_name).await;

        let session_id = self.get_or_create_session(&key, &profile_name).await;

        // Get system prompt (snapshot: rebuilt at most once per local day per key)
        let system = self.get_system_prompt(&key, &profile_name).await;

        // Inject prefetch context from previous turn (if any)
        let prefetch_result = self.prefetch_cache.lock().await.remove(&key);
        let system_with_context = match (system, prefetch_result) {
            (Some(sys), Some(ctx)) if !ctx.is_empty() && ctx != "No results found." => Some(
                format!("{sys}\n\n---\n\n<memory-context>\n{ctx}\n</memory-context>"),
            ),
            (sys, _) => sys,
        };

        // Append user message
        {
            let msg = build_user_message(&incoming.content, &incoming.attachments);
            self.history
                .lock()
                .await
                .entry(key.clone())
                .or_default()
                .push(msg.clone());
            let _ = self.persist(&session_id, &msg);
        }
        let _ = self.channels.start_typing(&incoming.room_id).await;
        // Keeps the indicator up for as long as the agent holds the
        // turn; stopped before the turn's last send (see
        // `send_turn_message` on why nothing may restart it after that).
        let mut typing_keepalive =
            TypingKeepalive::start(Arc::clone(&self.channels), &incoming.room_id).await;

        // Refresh MCP tools if any server signalled a change.
        if let Some(tools) = &self.tools {
            tools.refresh_if_needed().await;
        }
        // Filtered the same way `run_llm_turn` filters an ACP turn's
        // specs (see `visible_tool_predicate`'s doc): a Matrix/Discord
        // turn has no ACP client, so every client-capability flag is
        // forced `false` here. That hides the names with no agent-side
        // body — the lifecycle trio — while `host_access_enabled` remains
        // the sole gate on the eight host tools (`file_read`, `file_write`,
        // `file_append`, `file_delete`, `dir_list`, `dir_walk`, `shell`,
        // `image_read`), whose agent-side bodies are what this transport
        // runs. All four skill tools have an agent-side body here:
        // `skill` reads the server's own skills directory, and the three
        // that change it run git on this host against that same directory
        // (#263). Like on every other path they are offered only where the
        // room's permission profile lists `skills`.
        let fs_enabled = self.config.group_registered(crate::config::ToolGroup::Fs);
        let shell_enabled = self
            .config
            .group_registered(crate::config::ToolGroup::Shell);
        let can_save = fs_enabled && incoming.attachment_owner.is_some();
        let skills_enabled = self.config.skills_allowed(&profile_name);
        let base = crate::serve::visible_tool_predicate(
            fs_enabled,
            shell_enabled,
            false,
            false,
            false,
            false,
        );
        let permission = crate::tools::policy::ResolvedPermission::resolve(
            &self.config,
            crate::tools::policy::Origin::Channel {
                session_profile: profile_name.clone(),
            },
        );
        let entries = match &self.tools {
            Some(tools) => tools
                .entries()
                .await
                .into_iter()
                .map(|(_, entry)| entry)
                .collect(),
            None => Vec::new(),
        };
        let mut tool_specs = match &self.tools {
            Some(t) => Some(
                t.specs_filtered(|name| {
                    if name == "attachment_save" {
                        can_save
                    } else if crate::serve::is_skill_tool(name) {
                        skills_enabled && base(name)
                    } else {
                        base(name)
                    }
                })
                .await,
            ),
            None => None,
        };

        if let Some(specs) = &mut tool_specs {
            specs.retain(|spec| {
                crate::tools::turn_offers(
                    &self.config,
                    &permission,
                    &profile_name,
                    entries.iter().find(|e| e.name == spec.name),
                    &spec.name,
                )
            });
            // #414: same narrowing as the serve path, so both turn loops
            // offer `a2a_send` with only this profile's agents.
            crate::tools::a2a_tools::specialize_specs(specs, &self.config, &profile_name);
        }

        // Context compression config
        let compression_config = &self.config.compression;

        // Tool-calling loop
        // Rounds this turn, not tool calls in the history. History is
        // restored from disk now, so counting the whole thing would spend a
        // room's entire budget on what it did before the process started —
        // and the check runs before compaction, so nothing could ever trim
        // it back.
        let mut round = 0usize;
        // Raised by `session_reset`; acted on once the turn has answered.
        let reset_requested = Arc::new(std::sync::atomic::AtomicBool::new(false));
        // The text this turn last sent, trimmed. A model can copy its own
        // earlier reply into every later round — beside a new tool call
        // each time — and every copy would reach the room; a round whose
        // text matches the one just sent sends nothing instead.
        let mut last_sent: Option<String> = None;
        // Set when `!stop` cancelled the turn; the loop has already
        // closed every tool call it opened.
        let mut stopped = false;
        // A channel turn usually runs with nobody watching it, so it is
        // judged `unattended` even though the room can now `!stop` it.
        // See `[tools.tool_rounds]`.
        let round_limit = self
            .config
            .tools
            .tool_rounds
            .limit(crate::serve::RoundBudget::Unattended);
        loop {
            // A turn `!stop` cancelled ends here, before it steers or
            // compresses: what is queued starts the next turn, and a
            // cancelled turn spends no more provider calls.
            if cancel.is_cancelled() {
                stopped = true;
                break;
            }
            // Before the steer below: a message drained into a turn that
            // then stops for its budget would sit in history unanswered,
            // where left queued it starts the next turn.
            if round_limit.is_some_and(|max| round >= max) {
                warn!("Reached max tool rounds ({round}), stopping");
                break;
            }
            // Messages sent to the room since the last round go in ahead
            // of the next call, so the model reads them now rather than
            // after the turn.
            self.steer(&key, &session_id).await;
            let messages = {
                self.history
                    .lock()
                    .await
                    .get(&key)
                    .cloned()
                    .unwrap_or_default()
            };

            // Check if context compression is needed
            let provider = if unattended_profile.is_some() {
                self.providers
                    .for_session_profile(&self.config, &profile_name)
            } else {
                self.provider_for(&incoming.room_id)
            };
            // Compaction is a provider call of its own, so a `!stop`
            // during it ends the turn instead of waiting the summary out.
            let compressed = tokio::select! {
                r = maybe_compress(
                    &*provider,
                    system_with_context.as_deref(),
                    &messages,
                    tool_specs.as_deref(),
                    compression_config,
                ) => r,
                () = cancel.cancelled() => {
                    stopped = true;
                    break;
                }
            };
            let messages = match compressed {
                Ok(Some(result)) => {
                    // Replace in-memory history with compressed version
                    *self.history.lock().await.entry(key.clone()).or_default() =
                        result.compressed.clone();
                    // No summary means nothing was summarized — the pass
                    // only trimmed oversized parts down to the budget, and
                    // there is no checkpoint to move.
                    if let Some(summary) = &result.summary
                        && let Err(e) = self.session_store.append_summary(
                            &session_id,
                            summary,
                            result.keep_recent,
                        )
                    {
                        warn!("Failed to persist compaction summary: {e}");
                    }
                    result.compressed
                }
                Ok(None) => messages,
                Err(e) => {
                    warn!("Context compression failed, continuing with full history: {e}");
                    messages
                }
            };

            // Hydrate `ImageRef` parts back to `Image` so the provider
            // sees the actual bytes. Cache misses degrade to a text
            // marker that preserves the hash for context references.
            let messages_for_provider = hydrate_history(&messages);
            // Measured against exactly what goes on the wire, hydration
            // included — the response's own token count is what teaches the
            // estimate how wrong it is.
            let estimated = estimate_request_tokens(
                system_with_context.as_deref(),
                &messages_for_provider,
                tool_specs.as_deref(),
            );
            let response = tokio::select! {
                r = provider.chat(
                    system_with_context.as_deref(),
                    &messages_for_provider,
                    tool_specs.as_deref(),
                ) => r,
                () = cancel.cancelled() => {
                    stopped = true;
                    break;
                }
            };
            if let Ok(resp) = &response {
                record_prompt_usage(estimated, resp.prompt_usage.as_ref());
            }

            match response {
                Err(e) => {
                    error!("Provider error: {e:#}");
                    typing_keepalive.stop().await;
                    let _ = self.channels.stop_typing(&incoming.room_id).await;
                    let _ = self
                        .channels
                        .send(&OutgoingMessage::new(
                            format!("⚠️ Error: {e}"),
                            incoming.room_id.clone(),
                        ))
                        .await;
                    self.mark_turn_finished(&key).await;
                    return Ok(());
                }
                Ok(resp) if !resp.has_tool_calls() => {
                    let text = resp.text.unwrap_or_default();
                    let msg = ChatMessage::assistant(&text);
                    self.history
                        .lock()
                        .await
                        .entry(key.clone())
                        .or_default()
                        .push(msg.clone());
                    let _ = self.persist(&session_id, &msg);
                    typing_keepalive.stop().await;
                    if !text.is_empty() && !repeats_last_sent(&last_sent, &text) {
                        // Turn's last send: nothing follows, so don't
                        // restart typing.
                        self.send_turn_message(&incoming, &text, false).await;
                    }
                    // Something sent while the answer was being written is
                    // answered by this turn too, not left for the next.
                    if self.steer(&key, &session_id).await {
                        let _ = self.channels.start_typing(&incoming.room_id).await;
                        typing_keepalive =
                            TypingKeepalive::start(Arc::clone(&self.channels), &incoming.room_id)
                                .await;
                        continue;
                    }
                    break;
                }
                Ok(resp) => {
                    round += 1;
                    let tool_calls = resp.tool_calls.clone();
                    if let Some(t) = resp.text.as_ref().filter(|s| !s.is_empty())
                        && !repeats_last_sent(&last_sent, t)
                    {
                        // Another round is still ahead: restart typing
                        // so it doesn't lapse while that round runs.
                        self.send_turn_message(&incoming, t, true).await;
                        last_sent = Some(t.trim().to_string());
                    }
                    let msg =
                        ChatMessage::assistant_with_tools(resp.text.clone(), tool_calls.clone());
                    self.history
                        .lock()
                        .await
                        .entry(key.clone())
                        .or_default()
                        .push(msg.clone());
                    // Carried down to the tool_result append below. A
                    // half-persisted pair is worse than neither: the
                    // in-memory history is correct either way and gets
                    // rebuilt next turn, but a tool_result alone on disk
                    // chains onto the preceding user message with no
                    // tool_use before it. `repair_tool_pairing` keeps the
                    // session loadable by dropping that orphan on
                    // reload — not a brick, but the record of what the
                    // tool returned is gone either way, so there is
                    // nothing to gain by writing it in the first place.
                    let tool_use_persisted = self.persist(&session_id, &msg);

                    // Execute tools concurrently. Each task gets the
                    // room's memory namespace via task_local so the
                    // memory tool writes under `memory/<namespace>/...`.
                    // tokio::spawn does not propagate task_local, so we
                    // re-bind it inside each spawned future.
                    let tools = self.tools.clone();
                    let ns = self.config.resolve_namespace_access(
                        self.config.namespace_for_session_profile(&profile_name),
                    );
                    let room_id_for_timer = incoming.room_id.clone();
                    // Permission gate for the channel path.
                    //
                    // `Origin::Channel` never returns `Ask` — a channel
                    // turn is asynchronous, so there is nobody to hold
                    // it open for — which is why this needs no `approve`
                    // and no serialisation. Refused calls simply never
                    // reach `tokio::spawn`.
                    //
                    // Shadowing `tool_calls` is safe: the assistant
                    // message above was built from a clone, so the
                    // tool_use blocks in history keep every call, and
                    // the refusals below supply their tool_results.
                    // Check the exact list offered on this turn before policy:
                    // permission to run a kind does not make a hidden name available.
                    //
                    // The partition keeps each call's index in the original
                    // `tool_calls`, so a refused call's tool_result can be
                    // stored at that position below (#464) instead of
                    // trailing the resolved ones.
                    let mut refused: Vec<(usize, String, String)> = Vec::new();
                    // Every call's id in the original order — one slot
                    // per call in the stored results, so a refused
                    // call's result lands at its own position (#464).
                    let mut all_call_ids: Vec<String> = Vec::new();
                    let mut permitted: Vec<crate::provider::ToolCall> = Vec::new();
                    for (call_idx, call) in tool_calls.into_iter().enumerate() {
                        let is_offered = tool_specs
                            .as_ref()
                            .is_some_and(|specs| specs.iter().any(|spec| spec.name == call.name));
                        all_call_ids.push(call.id.clone());
                        if !is_offered {
                            let reason = entries
                                .iter()
                                .find(|e| e.name == call.name)
                                .filter(|entry| {
                                    crate::tools::policy::allow(&permission, entry)
                                        == crate::tools::policy::Allow::Deny
                                })
                                .map(|entry| {
                                    crate::tools::policy::unavailable_message(&permission, entry)
                                })
                                .unwrap_or_else(|| {
                                    crate::tools::policy::refusal_message(
                                        &call.name,
                                        crate::tools::policy::Refusal::NotOffered,
                                    )
                                });
                            refused.push((call_idx, call.id.clone(), reason));
                            continue;
                        }
                        match entries
                            .iter()
                            .find(|entry| entry.name == call.name)
                            .map(|entry| crate::tools::policy::allow(&permission, entry))
                        {
                            Some(crate::tools::policy::Allow::Allow) => {
                                permitted.push(call);
                            }
                            Some(crate::tools::policy::Allow::Deny) => {
                                let entry = entries
                                    .iter()
                                    .find(|entry| entry.name == call.name)
                                    .expect("the entry was just found");
                                refused.push((
                                    call_idx,
                                    call.id.clone(),
                                    crate::tools::policy::unavailable_message(&permission, entry),
                                ));
                            }
                            _ => refused.push((
                                call_idx,
                                call.id.clone(),
                                crate::tools::policy::refusal_message(
                                    &call.name,
                                    crate::tools::policy::Refusal::NeedsApproval,
                                ),
                            )),
                        }
                    }
                    let tool_calls = permitted;
                    for (call_idx, id, reason) in &refused {
                        info!(
                            "Refused tool call {id} (at {call_idx}) on the channel path: {reason}"
                        );
                    }

                    let mut handles = Vec::with_capacity(tool_calls.len());
                    // Each handle carries the call's index in the full
                    // ordered list, not its position among the permitted
                    // ones, so the results vector is indexed by call
                    // order throughout (#464).
                    let pending_calls: Vec<(usize, String)> = tool_calls
                        .iter()
                        .map(|c| {
                            let idx = all_call_ids
                                .iter()
                                .position(|id| id == &c.id)
                                .expect("every permitted call is in the ordered list");
                            (idx, c.id.clone())
                        })
                        .collect();
                    for call in tool_calls {
                        // An offered call implies a registered ToolSet.
                        let tools = Arc::clone(tools.as_ref().expect("offered tool set"));
                        let ns = ns.clone();
                        let owner = incoming.attachment_owner.clone();
                        let session_profile = Some(profile_name.clone());
                        let permission_profile = permission.permission.clone();
                        let origin = crate::timer::TimerOrigin::Chat {
                            room_id: room_id_for_timer.clone(),
                        };
                        let reset_requested = Arc::clone(&reset_requested);
                        handles.push(tokio::spawn(
                            crate::tools::session_tools::scope_reset_request(
                                reset_requested,
                            crate::tools::attachment_tools::scope_attachment_owner(
                                owner,
                                crate::tools::workspace_tools::scope_memory_namespace(
                                    ns,
                                    crate::tools::config_tools::scope_session_profile(
                                        session_profile,
                                        crate::tools::config_tools::scope_permission_profile(
                                            permission_profile,
                                            crate::timer::scope_timer_origin(origin, async move {
                                                info!(
                                                    "Executing tool: {} (id={})",
                                                    call.name, call.id
                                                );
                                                let output = tools.execute(&call).await;
                                                info!(
                                                    "Tool {} result ({} image(s) attached): {}",
                                                    call.name,
                                                    output.images.len(),
                                                    output.text
                                                );
                                                (call.id, output)
                                            }),
                                        ),
                                    ),
                                ),
                            ),
                            ),
                        ));
                    }

                    // Ordered by the original call index, not by the order
                    // the tools happen to resolve in: a consumer that pairs
                    // `results[i]` with `tool_calls[i]` (replay tooling,
                    // transcript diffing) would otherwise read a
                    // corrupted history. The Anthropic API does not require
                    // the order, so this is about the stored record, not
                    // the wire.
                    let mut results: Vec<Option<(String, crate::tools::ToolOutput)>> =
                        vec![None; all_call_ids.len()];
                    let mut pending = pending_calls.into_iter().zip(handles);
                    while let Some(((idx, id), mut handle)) = pending.next() {
                        tokio::select! {
                            r = &mut handle => match r {
                                Ok(r) => results[idx] = Some(r),
                                Err(e) => {
                                    // Every tool_use owes the model a
                                    // tool_result; a panic leaves the
                                    // call open otherwise, and the next
                                    // provider call in this session
                                    // rejects the unpaired id.
                                    warn!("Tool task panicked: {e}");
                                    results[idx] = Some((
                                        id,
                                        crate::tools::ToolOutput::from(format!(
                                            "The tool panicked: {e}"
                                        )),
                                    ));
                                }
                            },
                            () = cancel.cancelled() => {
                                // Aborting drops the tool's future; a
                                // local shell child dies with it
                                // (`kill_on_drop`).
                                stopped = true;
                                for ((idx, id), handle) in std::iter::once(((idx, id), handle)).chain(pending.by_ref()) {
                                    // One that already finished keeps its
                                    // real result: a write the model is
                                    // told never finished gets repeated.
                                    if handle.is_finished() {
                                        match handle.await {
                                            Ok(r) => results[idx] = Some(r),
                                            Err(e) => {
                                                warn!("Tool task panicked: {e}");
                                                results[idx] = Some((
                                                    id,
                                                    crate::tools::ToolOutput::from(format!(
                                                        "The tool panicked: {e}"
                                                    )),
                                                ));
                                            }
                                        }
                                        continue;
                                    }
                                    handle.abort();
                                    results[idx] = Some((id, crate::tools::ToolOutput::from(STOPPED_TOOL_RESULT.to_string())));
                                }
                            }
                        }
                    }

                    // Every tool_use owes the model a tool_result, and
                    // the reason is more useful than silence. The turn
                    // continues — the model may have another route.
                    // Refusals go into the same ordered vector at their
                    // own call position, so they interleave with the
                    // resolved results instead of trailing them (#464).
                    for (call_idx, id, reason) in refused {
                        results[call_idx] = Some((id, crate::tools::ToolOutput::from(reason)));
                    }

                    // Split each ToolOutput into the text body (becomes a
                    // tool_result block) and any images (sibling Image
                    // blocks on the same user message). Every slot is
                    // filled — permitted calls by their result, refused
                    // ones by their refusal — so `flatten` drops nothing;
                    // a `None` would mean a call was answered twice or
                    // never, which the partitions above rule out.
                    let mut text_results = Vec::with_capacity(results.len());
                    let mut images = Vec::new();
                    for (id, output) in results.into_iter().flatten() {
                        text_results.push((id, output.text));
                        images.extend(output.images);
                    }
                    let msg = ChatMessage::tool_results_with_images(text_results, images);
                    self.history
                        .lock()
                        .await
                        .entry(key.clone())
                        .or_default()
                        .push(msg.clone());
                    if tool_use_persisted {
                        let _ = self.persist(&session_id, &msg);
                    }
                    if stopped {
                        break;
                    }
                }
            }
        }

        // Scrub `Image` parts in the just-completed history into compact
        // `ImageRef` references backed by the workspace-external image
        // cache. Long-lived in-memory storage stays hash-only between
        // turns; subsequent turns re-hydrate from cache for provider
        // calls. No-op when the image cache is disabled (PR1 marker
        // still applies on the persistence side).
        {
            let mut hist = self.history.lock().await;
            if let Some(entry) = hist.get_mut(&key) {
                scrub_history_inplace(entry, self.image_cache.as_deref());
            }
        }

        typing_keepalive.stop().await;
        let _ = self.channels.stop_typing(&incoming.room_id).await;
        let room_reset = self
            .active_turns
            .lock()
            .await
            .get(&key)
            .is_some_and(|t| t.reset_by_room);
        if room_reset {
            // `leave_and_redispatch` resets the room and says so.
            self.mark_turn_finished(&key).await;
            return Ok(());
        }
        if stopped {
            info!("The turn in {key:?} stopped at the room's request");
            self.send_turn_message(&incoming, STOPPED_REPLY, false)
                .await;
        }

        // The turn has answered, so nothing more will be written to this
        // session: the reset `session_reset` asked for can happen now. The
        // prefetch below would only prime a cache the reset just cleared.
        if reset_requested.load(std::sync::atomic::Ordering::SeqCst) {
            info!("Resetting session {session_id} for {key:?} at the model's request");
            self.reset_conversation(&key, &session_id).await;
            self.mark_turn_finished(&key).await;
            return Ok(());
        }

        if stopped {
            self.mark_turn_finished(&key).await;
            return Ok(());
        }

        // Spawn background prefetch for next turn. This turn's prose was
        // already sent round by round via `send_turn_message` above, so
        // there is nothing left to send here — this is purely priming the
        // cache the *next* turn will read from.
        if let Some(tools) = &self.tools {
            let tools = Arc::clone(tools);
            let agent = Arc::clone(&self);
            let key_clone = key.clone();
            let query = incoming.content.clone();
            tokio::spawn(async move {
                let input = serde_json::json!({ "query": query, "limit": 5 });
                let result = tools
                    .execute(&ToolCall {
                        id: "prefetch".to_string(),
                        name: "workspace_search".to_string(),
                        input,
                    })
                    .await;
                agent
                    .prefetch_cache
                    .lock()
                    .await
                    .insert(key_clone, result.text);
            });
        }

        self.mark_turn_finished(&key).await;
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Sent to the room when `!stop` ended its turn.
const STOPPED_REPLY: &str = "⏹ Stopped.";
/// Sent when `!stop` found no turn to end.
const NOTHING_RUNNING: &str = "Nothing is running.";
/// The result a tool call gets when `!stop` cut it off: every `tool_use`
/// still owes the model a `tool_result`.
const STOPPED_TOOL_RESULT: &str = "The user stopped this turn before the tool finished.";

/// Sent to the room when `!reset` started its conversation over.
const RESET_REPLY: &str = "🔄 Session reset.";
/// Sent to the room when `!reset` found a turn running: the turn may be
/// wedged and cannot answer for itself, so the room is told at once that
/// the reset is under way. `RESET_REPLY` still follows when it unwinds.
const RESET_ACK: &str = "🔄 Resetting the session…";

/// Whether a room message is the reset word: `!reset` or `/reset`, alone,
/// in any case.
fn is_reset_word(content: &str) -> bool {
    let word = content.trim();
    word.eq_ignore_ascii_case("!reset") || word.eq_ignore_ascii_case("/reset")
}

/// Whether a room message is the stop word: `!stop` or `/stop`, alone,
/// in any case. Anything more is an ordinary message.
fn is_stop_word(content: &str) -> bool {
    let word = content.trim();
    word.eq_ignore_ascii_case("!stop") || word.eq_ignore_ascii_case("/stop")
}

/// A message waiting for the turn running in its conversation, with the
/// profile it arrived under (`None` for one from the room itself).
struct Queued {
    incoming: crate::channel::IncomingMessage,
    profile: Option<String>,
    /// The session profile `profile` resolves to in this room.
    resolved: String,
}

/// The turn running in one conversation: see `Agent::active_turns`.
struct ActiveTurn {
    /// The session profile the turn runs under.
    resolved: String,
    inbox: Vec<Queued>,
    /// Cancelled to stop the turn.
    cancel: tokio_util::sync::CancellationToken,
    /// Set by `!reset`: the turn starts the room over once it has stopped.
    reset_by_room: bool,
    /// Set by the first `!reset` that found this turn running: the room is
    /// already acknowledged (`RESET_ACK`), so a later `!reset` landing in
    /// the unwind window stays silent rather than saying "resetting" for
    /// a reset that is already under way.
    acked_reset: bool,
    /// Set once the turn's work is done — including when it ended in a
    /// panic — before `leave_and_redispatch` removes the record. A `!stop`
    /// landing in that window must not claim to stop a turn that already
    /// finished (#465, #486).
    finished: bool,
}

impl ActiveTurn {
    fn new(resolved: String, inbox: Vec<Queued>) -> Self {
        Self {
            resolved,
            inbox,
            cancel: tokio_util::sync::CancellationToken::new(),
            reset_by_room: false,
            acked_reset: false,
            finished: false,
        }
    }
}

/// Build a user `ChatMessage` from incoming text + binary attachments.
/// Attachments are base64-encoded and emitted as `ContentPart::Image` parts.
fn build_user_message(text: &str, attachments: &[Attachment]) -> ChatMessage {
    if attachments.is_empty() {
        return ChatMessage::user(text);
    }
    use base64::{Engine, engine::general_purpose::STANDARD};
    let images = attachments
        .iter()
        .map(|a| (a.media_type.clone(), STANDARD.encode(&a.data)));
    ChatMessage::user_with_images(text, images)
}

/// Whether `text` is, whitespace at either end aside, the text the turn
/// last sent — see `last_sent` in `handle_message_with_origin`.
fn repeats_last_sent(last_sent: &Option<String>, text: &str) -> bool {
    last_sent.as_deref() == Some(text.trim())
}

#[cfg(test)]
mod tests {
    use crate::provider::ToolCall;
    use crate::session::ConversationKey;
    use crate::test_support::test_cache_dir;
    use crate::tools::policy::{Origin, partition_without_asking};
    use sapphire_framework::workspace::{AppContext, Workspace, WorkspaceState};
    use std::sync::{Arc, Mutex};

    static TEST_CTX: AppContext = AppContext::new("sapphire-agent").allow_external_paths();

    fn test_workspace() -> Arc<WorkspaceState> {
        // `AppContext` panics on `cache_dir()` access until this is set,
        // and `Workspace::from_root` reads it. First writer wins, so
        // calling it on every invocation is safe.
        TEST_CTX.set_cache_dir(test_cache_dir("sapphire-agent-channel-gate-test-cache"));
        // Leaked on purpose: this is a test binary and the OS reclaims
        // the directory when it exits.
        let dir = Box::leak(Box::new(tempfile::tempdir().unwrap()));
        std::fs::create_dir_all(dir.path().join(".sapphire-agent")).unwrap();
        let ws = Workspace::from_root(&TEST_CTX, dir.path()).unwrap();
        Arc::new(WorkspaceState::open(ws).unwrap())
    }

    /// The actual tool specs are the single source of policy classification.
    async fn channel_gate_test_calls() -> (Vec<ToolCall>, Vec<crate::provider::ToolSpec>) {
        let tools = crate::tools::default_tool_set(
            test_workspace(),
            Some("test-tavily-key".to_string()),
            &[],
            4,
            &crate::config::Config::parse_for_test("[tools.fs]\nenabled = true\n[tools.shell]\nenabled = true\n[permission_profile.test]\ntools = [\"shell\"]\n"),
        )
        .await;
        let specs = tools.specs_filtered(|_| true).await;
        let calls = [
            "file_write",
            "shell",
            "web_search",
            "memory_add",
            "workspace_sync",
            "mcp__somewhere__do_thing",
        ]
        .iter()
        .enumerate()
        .map(|(i, name)| ToolCall {
            id: format!("c{i}"),
            name: (*name).to_string(),
            input: serde_json::json!({}),
        })
        .collect();
        (calls, specs)
    }

    #[tokio::test]
    async fn channel_default_allows_fs_but_not_shell() {
        use crate::tools::policy::{ResolvedPermission, ToolEntry};
        let (calls, specs) = channel_gate_test_calls().await;
        let cfg = crate::config::Config::parse_for_test(
            "[anthropic]\napi_key = \"test\"\n[tools.fs]\nenabled = true\n[tools.shell]\nenabled = true\n",
        );
        let profile = ResolvedPermission::resolve(
            &cfg,
            Origin::Channel {
                session_profile: "default".into(),
            },
        );
        let entries: Vec<_> = specs
            .iter()
            .map(|spec| ToolEntry::from_spec(spec, &cfg))
            .collect();
        let (permitted, refused) = partition_without_asking(&profile, &calls, &entries);
        assert_eq!(
            permitted
                .iter()
                .map(|c| c.name.as_str())
                .collect::<Vec<_>>(),
            ["file_write", "web_search", "memory_add", "workspace_sync"]
        );
        assert_eq!(
            refused
                .iter()
                .map(|(id, _)| id.as_str())
                .collect::<Vec<_>>(),
            ["c1", "c5"]
        );
        assert!(refused[0].1.contains("permission_profile.default.tools"));
        assert!(refused[0].1.contains("[tools.shell].enabled"));
        assert!(refused[1].1.contains("not available"));
        assert_eq!(permitted.len() + refused.len(), calls.len());
    }

    #[tokio::test]
    async fn outbound_tools_off_hides_web_search_and_weather() {
        let (_, specs) = channel_gate_test_calls().await;
        let cfg = crate::config::Config::parse_for_test(
            "[anthropic]\napi_key = \"test\"\n\
             [profiles.default]\nprovider = \"anthropic\"\n\
             [session_profile.sealed]\nprofile = \"default\"\noutbound_tools = false\n\
             [session_profile.open]\nprofile = \"default\"\n",
        );
        // Through `turn_offers`, the check both turn paths' spec filters call.
        let names = |profile: &str| -> Vec<String> {
            let permission = crate::tools::policy::ResolvedPermission::resolve(
                &cfg,
                Origin::Channel {
                    session_profile: profile.into(),
                },
            );
            specs
                .iter()
                .filter(|s| {
                    let entry = crate::tools::policy::ToolEntry::from_spec(s, &cfg);
                    crate::tools::turn_offers(&cfg, &permission, profile, Some(&entry), &s.name)
                })
                .map(|s| s.name.to_string())
                .collect()
        };
        let open = names("open");
        assert!(open.iter().any(|n| n == "web_search"));
        assert!(open.iter().any(|n| n == "weather"));
        let sealed = names("sealed");
        assert!(!sealed.iter().any(|n| n == "web_search" || n == "weather"));
        assert!(sealed.iter().any(|n| n == "memory_add"));
        // The permission gate still applies: shell is off in this config.
        assert!(!open.iter().any(|n| n == "shell"));
    }

    #[test]
    fn turn_offers_refuses_an_unregistered_tool() {
        let cfg = crate::config::Config::parse_for_test("[anthropic]\napi_key = \"test\"\n");
        let permission = crate::tools::policy::ResolvedPermission::resolve(
            &cfg,
            Origin::Channel {
                session_profile: "default".into(),
            },
        );
        assert!(!crate::tools::turn_offers(
            &cfg,
            &permission,
            "default",
            None,
            "memory_add"
        ));
    }

    #[tokio::test]
    async fn chat_permission_has_no_workspace_search() {
        use crate::tools::policy::{ResolvedPermission, ToolEntry};
        let (_, specs) = channel_gate_test_calls().await;
        let calls: Vec<ToolCall> = ["workspace_search", "workspace_sync", "memory_add"]
            .iter()
            .enumerate()
            .map(|(i, name)| ToolCall {
                id: format!("c{i}"),
                name: (*name).to_string(),
                input: serde_json::json!({}),
            })
            .collect();
        let cfg = crate::config::Config::parse_for_test(
            "[anthropic]\napi_key = \"test\"\n[tools.fs]\nenabled = true\n\
             [profiles.default]\nprovider = \"anthropic\"\n\
             [session_profile.guest]\nprofile = \"default\"\npermission = \"chat\"\n",
        );
        let profile = ResolvedPermission::resolve(
            &cfg,
            Origin::Channel {
                session_profile: "guest".into(),
            },
        );
        let entries: Vec<_> = specs
            .iter()
            .map(|spec| ToolEntry::from_spec(spec, &cfg))
            .collect();
        let (permitted, refused) = partition_without_asking(&profile, &calls, &entries);
        assert_eq!(
            permitted
                .iter()
                .map(|c| c.name.as_str())
                .collect::<Vec<_>>(),
            ["memory_add"]
        );
        assert_eq!(
            refused
                .iter()
                .map(|(id, _)| id.as_str())
                .collect::<Vec<_>>(),
            ["c0", "c1"]
        );
    }

    #[tokio::test]
    async fn channel_default_refuses_disabled_fs_even_when_listed() {
        use crate::tools::policy::{ResolvedPermission, ToolEntry};
        let (mut calls, specs) = channel_gate_test_calls().await;
        calls.push(ToolCall {
            id: "delete".into(),
            name: "file_delete".into(),
            input: serde_json::json!({}),
        });
        let cfg = crate::config::Config::parse_for_test("[anthropic]\napi_key = \"test\"\n");
        let profile = ResolvedPermission::resolve(
            &cfg,
            Origin::Channel {
                session_profile: "default".into(),
            },
        );
        let entries: Vec<_> = specs
            .iter()
            .map(|spec| ToolEntry::from_spec(spec, &cfg))
            .collect();
        let (permitted, refused) = partition_without_asking(&profile, &calls, &entries);
        assert_eq!(
            permitted
                .iter()
                .map(|c| c.name.as_str())
                .collect::<Vec<_>>(),
            ["web_search", "memory_add"]
        );
        assert!(
            refused
                .iter()
                .any(|(id, reason)| id == "c0" && reason.contains("[tools.fs].enabled"))
        );
        assert!(refused.iter().any(|(id, reason)| id == "delete"
            && reason.contains("file_delete")
            && reason.contains("[tools.fs].enabled")));
        assert_eq!(permitted.len() + refused.len(), calls.len());
    }

    // -------------------------------------------------------------------
    #[tokio::test]
    async fn restored_histories_follow_room_lists_and_keep_wildcard_rooms() {
        use super::*;
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(SessionStore::new(
            dir.path().join("sessions"),
            "channel",
            None,
        ));
        let listed = ("-1001:42".to_owned(), None);
        let unlisted = ("-1001:43".to_owned(), None);
        for key in [&listed, &unlisted] {
            let session = store.create_session(key, "telegram", "default").unwrap();
            store.append(&session, &ChatMessage::user("hello")).unwrap();
        }
        for (rooms, keep_unlisted) in [
            ("[[telegram.rooms]]\nroom_id = \"-1001:42\"\n", false),
            ("", true),
        ] {
            let config = Config::parse_for_test(&format!(
                "[discord]\nbot_token = \"t\"\n[[discord.rooms]]\nroom_id = \"7\"\n\
                 [telegram]\nbot_token = \"123456:test\"\n{rooms}"
            ));
            let agent = Agent::new(
                config,
                Arc::new(Channels::new(Vec::new(), HashMap::new())),
                Arc::new(ProviderRegistry::for_test(
                    &["anthropic"],
                    Arc::new(crate::serve::StubProvider::new(Vec::new())),
                )),
                Arc::new(Workspace::new(
                    dir.path().join("workspace"),
                    Default::default(),
                )),
                None,
                Arc::clone(&store),
                None,
            );
            let history = agent.history.lock().await;
            assert!(history.contains_key(&listed));
            assert_eq!(history.contains_key(&unlisted), keep_unlisted);
        }
    }

    // Turn-driving harness
    //
    // Everything below builds a real `Agent` — scripted provider, tool
    // set, session store — so a test can drive `handle_message` end to
    // end and observe what got sent, rather than only reaching the
    // tool-policy gate as the tests above do. Nothing here is production
    // code: it exists so Task 6b's delivery-shape tests have something
    // to run against.
    // -------------------------------------------------------------------

    /// Records what the agent sent, so a test can assert on the shape of a
    /// turn's delivery rather than only its final text.
    ///
    /// `fail_first` exists for one test: a send that the channel refuses
    /// must not take the rest of the turn down with it. Counting calls
    /// rather than holding a queue of outcomes keeps the stub to the one
    /// behaviour that is actually needed.
    ///
    /// `typing_started_after` exists for FIX 2's test: it records, for
    /// each `start_typing` call, how many messages `sent` already held
    /// at that moment. That ties a typing restart to its position in
    /// the turn rather than just counting restarts, so a test can
    /// assert the indicator is restarted after a mid-turn send but not
    /// after the turn's last one — the exact ordering `send_turn_message`
    /// is responsible for.
    struct RecordingChannel {
        sent: Arc<Mutex<Vec<crate::channel::OutgoingMessage>>>,
        fail_first: bool,
        calls: Mutex<usize>,
        typing_started_after: Arc<Mutex<Vec<usize>>>,
    }

    #[async_trait::async_trait]
    impl crate::channel::Channel for RecordingChannel {
        fn name(&self) -> &str {
            "test"
        }

        async fn send(
            &self,
            message: &crate::channel::OutgoingMessage,
        ) -> anyhow::Result<Vec<String>> {
            let mut calls = self.calls.lock().unwrap();
            *calls += 1;
            if self.fail_first && *calls == 1 {
                return Err(anyhow::anyhow!("simulated send failure"));
            }
            self.sent.lock().unwrap().push(message.clone());
            Ok(vec![])
        }

        async fn start_typing(&self, _room_id: &str) -> anyhow::Result<()> {
            let sent_so_far = self.sent.lock().unwrap().len();
            self.typing_started_after.lock().unwrap().push(sent_so_far);
            Ok(())
        }

        // `Channels::listen_all` is never driven in these tests —
        // `handle_message` is called directly — so this only needs to
        // satisfy the trait, not do anything.
        async fn listen(
            &self,
            _tx: tokio::sync::mpsc::Sender<crate::channel::IncomingMessage>,
        ) -> anyhow::Result<()> {
            Ok(())
        }
    }

    /// A channel whose `send` parks on a gate before recording the
    /// message, so a test can hold one send in flight — after it has
    /// begun, before it has returned — and drive something else on
    /// another task in that window. `entered` fires when `send` starts;
    /// `release` lets it finish.
    struct GateChannel {
        sent: Arc<Mutex<Vec<crate::channel::OutgoingMessage>>>,
        entered: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
        /// Set once the first (gated) send has recorded itself, so a
        /// later, ungated send on the same channel — the `RESET_REPLY` —
        /// does not also park on the gate.
        first_gated: std::sync::atomic::AtomicBool,
    }

    #[async_trait::async_trait]
    impl crate::channel::Channel for GateChannel {
        fn name(&self) -> &str {
            "test"
        }

        async fn send(
            &self,
            message: &crate::channel::OutgoingMessage,
        ) -> anyhow::Result<Vec<String>> {
            if !self
                .first_gated
                .swap(true, std::sync::atomic::Ordering::SeqCst)
            {
                self.entered.notify_one();
                self.release.notified().await;
            }
            self.sent.lock().unwrap().push(message.clone());
            Ok(vec![])
        }

        async fn start_typing(&self, _room_id: &str) -> anyhow::Result<()> {
            Ok(())
        }

        async fn listen(
            &self,
            _tx: tokio::sync::mpsc::Sender<crate::channel::IncomingMessage>,
        ) -> anyhow::Result<()> {
            Ok(())
        }
    }

    /// A channel whose indicator needs renewing every second, counting
    /// the renewals; for `typing_keepalive_renews_until_stopped`.
    struct RefreshingChannel {
        typing: Arc<Mutex<usize>>,
    }

    #[async_trait::async_trait]
    impl crate::channel::Channel for RefreshingChannel {
        fn name(&self) -> &str {
            "test"
        }

        async fn send(
            &self,
            _message: &crate::channel::OutgoingMessage,
        ) -> anyhow::Result<Vec<String>> {
            Ok(vec![])
        }

        async fn start_typing(&self, _room_id: &str) -> anyhow::Result<()> {
            *self.typing.lock().unwrap() += 1;
            Ok(())
        }

        fn typing_refresh(&self) -> Option<std::time::Duration> {
            Some(std::time::Duration::from_secs(1))
        }

        async fn listen(
            &self,
            _tx: tokio::sync::mpsc::Sender<crate::channel::IncomingMessage>,
        ) -> anyhow::Result<()> {
            Ok(())
        }
    }

    /// The indicator is renewed for as long as the turn runs, not only
    /// at its start, and not once after `stop`.
    #[tokio::test(start_paused = true)]
    async fn typing_keepalive_renews_until_stopped() {
        let typing = Arc::new(Mutex::new(0));
        let channel: Arc<dyn crate::channel::Channel> = Arc::new(RefreshingChannel {
            typing: Arc::clone(&typing),
        });
        let channels = Arc::new(crate::channel::Channels::new(
            vec![("test".to_string(), channel)],
            std::collections::HashMap::new(),
        ));
        let mut keepalive = super::TypingKeepalive::start(channels, "room").await;
        tokio::time::sleep(std::time::Duration::from_millis(3500)).await;
        keepalive.stop().await;
        assert_eq!(*typing.lock().unwrap(), 3);
        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
        assert_eq!(*typing.lock().unwrap(), 3);
    }

    /// What a test gets back from `build_test_agent` and its wrappers: the
    /// agent itself, what it sent, and — per FIX 2's
    /// `typing_started_after` — how many sends preceded each typing
    /// restart. Named so the three-`Arc` return type doesn't trip
    /// clippy's `type_complexity` lint at every one of these functions.
    type TestAgentHandles = (
        Arc<super::Agent>,
        Arc<Mutex<Vec<crate::channel::OutgoingMessage>>>,
        Arc<Mutex<Vec<usize>>>,
    );

    /// Build an `Agent` whose provider replays `responses` in order and
    /// whose only channel records what it is asked to send.
    ///
    /// Mirrors `ServeState::build_for_test` (src/serve/mod.rs): leak the
    /// `TempDir` on purpose — this is a test binary and the OS reclaims
    /// the directory when it exits.
    fn build_test_agent(
        responses: Vec<crate::provider::ChatResponse>,
        fail_first: bool,
    ) -> TestAgentHandles {
        build_test_agent_with_tools(responses, fail_first, None).0
    }

    fn build_test_agent_with_tools(
        responses: Vec<crate::provider::ChatResponse>,
        fail_first: bool,
        custom: Option<(crate::config::Config, Arc<crate::tools::ToolSet>)>,
    ) -> (TestAgentHandles, crate::serve::ChatLog) {
        let ((handles, log), _) =
            build_test_agent_with_options(responses, fail_first, custom, None);
        (handles, log)
    }

    fn build_test_agent_with_options(
        responses: Vec<crate::provider::ChatResponse>,
        fail_first: bool,
        custom: Option<(crate::config::Config, Arc<crate::tools::ToolSet>)>,
        image_cache: Option<Arc<crate::image_cache::ImageCache>>,
    ) -> (
        (TestAgentHandles, crate::serve::ChatLog),
        Arc<crate::session::SessionStore>,
    ) {
        let provider = crate::serve::StubProvider::new(responses);
        let log = provider.call_log();
        build_test_agent_on(Arc::new(provider), log, fail_first, custom, image_cache)
    }

    /// Like `build_test_agent_with_tools`, on a provider the test made —
    /// a hanging one, say.
    fn build_test_agent_with_provider(
        provider: crate::serve::StubProvider,
        custom: Option<(crate::config::Config, Arc<crate::tools::ToolSet>)>,
    ) -> (TestAgentHandles, crate::serve::ChatLog) {
        let log = provider.call_log();
        build_test_agent_on(Arc::new(provider), log, false, custom, None).0
    }

    fn build_test_agent_on(
        provider: Arc<dyn crate::provider::Provider>,
        log: crate::serve::ChatLog,
        fail_first: bool,
        custom: Option<(crate::config::Config, Arc<crate::tools::ToolSet>)>,
        image_cache: Option<Arc<crate::image_cache::ImageCache>>,
    ) -> (
        (TestAgentHandles, crate::serve::ChatLog),
        Arc<crate::session::SessionStore>,
    ) {
        let dir = Box::leak(Box::new(tempfile::tempdir().unwrap()));
        let base = dir.path().to_path_buf();

        // Minimal config: no session_profile mapping for the test room, so
        // `ProviderRegistry::for_room` falls through to the "anthropic"
        // key — which `for_test` below points at the same stub.
        let config = crate::config::Config::parse_for_test(
            r#"
[anthropic]
api_key = "test"
"#,
        );

        // Registered under both names, as `ServeState::build_for_test_with`
        // does: the fallback path (no session_profile match) resolves the
        // built-in "anthropic" key.
        let registry =
            crate::provider::registry::ProviderRegistry::for_test(&["anthropic", "stub"], provider);

        let sent = Arc::new(Mutex::new(Vec::new()));
        let typing_started_after = Arc::new(Mutex::new(Vec::new()));
        let channel = RecordingChannel {
            sent: Arc::clone(&sent),
            fail_first,
            calls: Mutex::new(0),
            typing_started_after: Arc::clone(&typing_started_after),
        };
        let channels = crate::channel::Channels::new(
            vec![(
                "test".to_string(),
                Arc::new(channel) as Arc<dyn crate::channel::Channel>,
            )],
            std::collections::HashMap::new(),
        );

        let workspace = Arc::new(crate::workspace::Workspace::new(
            base.join("workspace"),
            crate::config::DigestConfig::default(),
        ));

        // Registers the same `echo` tool `ServeState::build_for_test`
        // advertises, so Task 6b's scripted tool calls (which name
        // `echo`) resolve without needing the full
        // `crate::tools::default_tool_set` wiring.
        let tools = Arc::new(crate::tools::ToolSet::new(
            vec![Box::new(crate::serve::EchoTool::new())],
            Vec::new(),
            &crate::config::Config::for_test(),
        ));

        let (config, tools) = custom.unwrap_or((config, tools));
        let session_store = Arc::new(crate::session::SessionStore::new(
            base.join("sessions"),
            "test",
            None,
        ));

        let agent = super::Agent::new(
            config,
            Arc::new(channels),
            Arc::new(registry),
            workspace,
            Some(tools),
            Arc::clone(&session_store),
            image_cache,
        );

        (
            ((Arc::new(agent), sent, typing_started_after), log),
            session_store,
        )
    }

    /// Convenience wrapper over `build_test_agent` with a channel that
    /// accepts every send.
    fn agent_with_scripted_provider(
        responses: Vec<crate::provider::ChatResponse>,
    ) -> TestAgentHandles {
        build_test_agent(responses, false)
    }

    /// Same, but the channel refuses the first send.
    ///
    /// Exists for the delivery-shape tests that need to prove a refused
    /// send doesn't take the rest of a turn down with it — see
    /// `a_failed_send_does_not_end_the_turn`.
    fn agent_with_failing_first_send(
        responses: Vec<crate::provider::ChatResponse>,
    ) -> TestAgentHandles {
        build_test_agent(responses, true)
    }

    fn incoming(text: &str) -> crate::channel::IncomingMessage {
        crate::channel::IncomingMessage {
            id: "m1".to_string(),
            sender: "@tester:example.com".to_string(),
            content: text.to_string(),
            room_id: "test-room".to_string(),
            timestamp: 0,
            thread_id: None,
            attachments: Vec::new(),
            attachment_owner: None,
            reply_to: None,
        }
    }

    /// Observe both the raw scope and the config-tool lookup on the real
    /// channel tool execution path, including the spawned task boundary.
    struct ProfileScopeProbe {
        spec: crate::provider::ToolSpec,
        config: crate::config::Config,
    }

    #[async_trait::async_trait]
    impl crate::tools::Tool for ProfileScopeProbe {
        fn spec(&self) -> &crate::provider::ToolSpec {
            &self.spec
        }

        async fn execute(&self, _: &serde_json::Value) -> anyhow::Result<String> {
            Ok(format!(
                "scope={:?}; resolved={:?}",
                crate::tools::config_tools::current_session_profile(),
                crate::tools::config_tools::current_session_profile_for(&self.config)
            ))
        }
    }

    /// The channel path stores tool results in the order the model made
    /// the calls, with a refused call's result at its own position —
    /// not the resolved ones first and the refusals trailing (#464).
    #[tokio::test]
    async fn channel_tool_results_are_stored_in_call_order_with_refusals_interleaved() {
        use serde_json::json;
        let cfg = crate::config::Config::parse_for_test("[anthropic]\napi_key='test'\n");
        let tools = Arc::new(crate::tools::ToolSet::new(
            vec![Box::new(crate::serve::EchoTool::new())],
            vec![],
            &cfg,
        ));
        let ((agent, _, _), log) = build_test_agent_with_tools(
            vec![
                crate::provider::ChatResponse {
                    prompt_usage: None,
                    text: None,
                    tool_calls: vec![
                        ToolCall {
                            id: "a".into(),
                            name: "echo".into(),
                            input: json!({"text": "A"}),
                        },
                        ToolCall {
                            id: "b".into(),
                            name: "no_such_tool".into(),
                            input: json!({}),
                        },
                        ToolCall {
                            id: "c".into(),
                            name: "echo".into(),
                            input: json!({"text": "C"}),
                        },
                    ],
                    stop_reason: None,
                },
                crate::provider::ChatResponse {
                    text: Some("done".into()),
                    prompt_usage: None,
                    tool_calls: vec![],
                    stop_reason: None,
                },
            ],
            false,
            Some((cfg, tools)),
        );
        agent.handle_message(incoming("go")).await.unwrap();

        let calls = log.messages();
        let last = calls.last().expect("the turn ran");
        let result_ids: Vec<String> = last
            .iter()
            .flat_map(|m| &m.parts)
            .filter_map(|part| match part {
                crate::provider::ContentPart::ToolResult { tool_use_id, .. } => {
                    Some(tool_use_id.clone())
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            result_ids,
            vec!["a".to_string(), "b".to_string(), "c".to_string()],
            "tool results must pair with the calls in call order: {last:?}"
        );
        let refused = last
            .iter()
            .flat_map(|m| &m.parts)
            .find_map(|part| match part {
                crate::provider::ContentPart::ToolResult {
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
    async fn an_unattended_turn_carries_the_profile_its_task_declared() {
        let cfg = crate::config::Config::parse_for_test(
            "[anthropic]\napi_key='test'\n[profiles.default]\nprovider='stub'\n\
             [session_profile.default]\nprofile='default'\npermission='chat'\n\
             [session_profile.ops]\nprofile='default'\npermission='ops'\n\
             [permission_profile.chat]\ntools=[]\n[permission_profile.ops]\ntools=['fs']\n\
             [tools.fs]\nenabled=true\n[tools.shell]\nenabled=true\n[tools.mcp]\nenabled=true\n[tools.admin]\nenabled=true\n",
        );
        let ws = test_workspace();
        let root = ws.workspace.root.clone();
        std::fs::create_dir_all(root.join("heartbeat")).unwrap();
        std::fs::write(
            root.join("heartbeat/morning_call.md"),
            "---\nschedule: \"0 8 * * *\"\nroom_id: \"test-room\"\nprofile: \"ops\"\nenabled: true\n---\n\n# Morning Call\n",
        )
        .unwrap();
        let tasks = crate::heartbeat_config::load_heartbeat_dir(&root.join("heartbeat"));
        let task = tasks
            .iter()
            .find(|task| task.name == "morning_call")
            .unwrap();

        let tools = crate::tools::default_tool_set(Arc::clone(&ws), None, &[], 4, &cfg).await;
        let probe = crate::serve::GateProbe::new();
        tools.register_tool(Box::new(Arc::clone(&probe))).await;
        let ((agent, sent, _), log) = build_test_agent_with_tools(
            vec![
                crate::provider::ChatResponse {
                    prompt_usage: None,
                    text: None,
                    tool_calls: vec![ToolCall {
                        id: "probe".into(),
                        name: "gate_probe".into(),
                        input: serde_json::json!({}),
                    }],
                    stop_reason: None,
                },
                crate::provider::ChatResponse {
                    prompt_usage: None,
                    text: Some("done".into()),
                    tool_calls: vec![],
                    stop_reason: None,
                },
            ],
            false,
            Some((cfg, tools)),
        );
        agent
            .trigger(
                &task.name,
                &task.body,
                task.meta.room_id.as_deref().unwrap(),
                task.meta.profile.as_deref(),
            )
            .await
            .unwrap();

        assert_eq!(probe.seen(), Some(("ops".into(), "ops".into())));
        assert!(log.calls()[0].1.contains(&"gate_probe".into()));
        assert!(sent.lock().unwrap().iter().any(|m| m.content == "done"));
    }

    #[tokio::test]
    async fn task6_channel_group_execution_matrix() {
        use serde_json::json;
        for (permission, tool, runs) in [
            ("default", "file_write", true),
            ("chat", "file_write", false),
            ("default", "shell", false),
            ("admin", "shell", true),
            ("default", "heartbeat_config", false),
        ] {
            let cfg = crate::config::Config::parse_for_test(&format!(
                "[anthropic]\napi_key='test'\n[session_profile.default]\nprofile='default'\npermission='{permission}'\n[permission_profile.registration]\ntools=['fs','shell','mcp','admin']\n[tools.fs]\nenabled=true\n[tools.shell]\nenabled=true\n[tools.mcp]\nenabled=true\n[tools.admin]\nenabled=true\n"
            ));
            let ws = test_workspace();
            let root = ws.workspace.root.clone();
            let tools = crate::tools::default_tool_set(Arc::clone(&ws), None, &[], 4, &cfg).await;
            let probe = crate::serve::GateProbe::new();
            tools.register_tool(Box::new(Arc::clone(&probe))).await;
            let admin = crate::tools::config_tools::ConfigTool::new(
                crate::tools::config_tools::ConfigDir::Heartbeat,
                root.clone(),
                cfg.clone(),
                ws,
                None,
                std::sync::Weak::new(),
            );
            tools.register_tool(Box::new(admin)).await;
            let script = vec![
                crate::provider::ChatResponse {
                    text: None,
                    prompt_usage: None,
                    stop_reason: None,
                    tool_calls: vec![
                        ToolCall {
                            id: "call".into(),
                            name: tool.into(),
                            input: if tool == "shell" {
                                json!({"command":"printf ran > shell-ran"})
                            } else {
                                json!({"path":"notes/x.md","content":"written", "action":"list"})
                            },
                        },
                        ToolCall {
                            id: "probe".into(),
                            name: "gate_probe".into(),
                            input: json!({}),
                        },
                    ],
                },
                crate::provider::ChatResponse {
                    text: Some("done".into()),
                    prompt_usage: None,
                    stop_reason: None,
                    tool_calls: vec![],
                },
            ];
            let ((agent, sent, _), log) =
                build_test_agent_with_tools(script, false, Some((cfg, tools)));
            agent.handle_message(incoming("go")).await.unwrap();
            assert_eq!(probe.seen(), Some(("default".into(), permission.into())));
            assert_eq!(log.calls()[0].1.contains(&tool.to_string()), runs);
            if tool == "file_write" {
                assert_eq!(root.join("notes/x.md").exists(), runs);
            }
            if tool == "shell" {
                assert_eq!(root.join("shell-ran").exists(), runs);
            }
            if !runs {
                assert!(
                    result_for(&log, "call").contains("permission_profile"),
                    "{permission} {tool}: {}",
                    result_for(&log, "call")
                );
            }
            assert!(sent.lock().unwrap().iter().any(|m| m.content == "done"));
        }
    }

    #[tokio::test]
    async fn only_the_dedicated_tool_modifies_a_definition() {
        use crate::tools::Tool;
        use serde_json::json;

        let (dir, root, ws) = crate::tools::config_tools::test_workspace();
        std::fs::create_dir_all(root.join("heartbeat")).unwrap();
        let task_file = root.join("heartbeat/morning_call.md");
        let original = "---\nschedule: \"0 8 * * *\"\n---\n\nold\n";
        let replacement =
            "---\nschedule: \"0 9 * * *\"\nroom_id: \"test-room\"\nprofile: \"ops\"\n---\n\nnew\n";
        std::fs::write(&task_file, original).unwrap();

        let write = crate::tools::builtin_tools::FileWriteTool::new(Arc::clone(&ws));
        let err = write
            .execute(&json!({"path": "heartbeat/morning_call.md", "content": replacement}))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("heartbeat_config"), "{err}");
        assert_eq!(std::fs::read_to_string(&task_file).unwrap(), original);
        let read = crate::tools::builtin_tools::FileReadTool::new(Arc::clone(&ws));
        assert!(
            read.execute(&json!({"path": "heartbeat/morning_call.md"}))
                .await
                .unwrap()
                .contains("old")
        );

        let admin = crate::tools::config_tools::ConfigTool::new(
            crate::tools::config_tools::ConfigDir::Heartbeat,
            root.clone(),
            crate::config::Config::parse_for_test(
                "[tools.admin]\nenabled=true\n[session_profile.default]\nprofile='default'\npermission='admin'\n[permission_profile.admin]\ntools=['admin']\n",
            ),
            Arc::clone(&ws),
            None,
            std::sync::Weak::new(),
        );
        crate::tools::config_tools::scope_session_profile(
            Some("default".into()),
            crate::tools::config_tools::scope_permission_profile(
                "admin".into(),
                admin.execute(
                    &json!({"action": "write", "name": "morning_call", "content": replacement}),
                ),
            ),
        )
        .await
        .unwrap();
        assert_eq!(std::fs::read_to_string(&task_file).unwrap(), replacement);
        drop(dir);
    }

    #[tokio::test]
    async fn task6_channel_profile_scope_and_group_filter() {
        use crate::config::ToolGroup;
        use crate::tools::ToolSet;
        use serde_json::json;
        let config = crate::config::Config::parse_for_test(
            r#"
[anthropic]
api_key = "test"
[profiles.default]
provider = "stub"
[session_profile.chat]
profile = "default"
permission = "chat"
[permission_profile.chat]
tools = []
[tools.fs]
enabled = true
[discord]
bot_token = "t"
[[discord.rooms]]
room_id = "test-room"
profile = "chat"
"#,
        );
        let ws = test_workspace();
        let root = ws.workspace.root.clone();
        let tools = Arc::new(ToolSet::new(
            vec![
                Box::new(crate::tools::builtin_tools::FileWriteTool::new(ws)),
                Box::new(ProfileScopeProbe {
                    spec: crate::provider::ToolSpec {
                        kind: crate::tools::ToolKind::Read,
                        group: None,
                        name: "profile_scope_probe".into(),
                        description: "scope".into(),
                        input_schema: json!({}),
                    },
                    config: config.clone(),
                }),
            ],
            vec![],
            &config,
        ));
        assert_eq!(
            tools
                .entries()
                .await
                .iter()
                .find(|(n, _)| n == "file_write")
                .unwrap()
                .1
                .group,
            Some(ToolGroup::Fs)
        );
        let response = crate::provider::ChatResponse {
            text: None,
            prompt_usage: None,
            stop_reason: None,
            tool_calls: vec![
                ToolCall {
                    id: "write".into(),
                    name: "file_write".into(),
                    input: json!({"path":"notes/x.md","content":"no"}),
                },
                ToolCall {
                    id: "probe".into(),
                    name: "profile_scope_probe".into(),
                    input: json!({}),
                },
            ],
        };
        let ((agent, _, _), log) = build_test_agent_with_tools(
            vec![
                response,
                crate::provider::ChatResponse {
                    text: Some("done".into()),
                    prompt_usage: None,
                    stop_reason: None,
                    tool_calls: vec![],
                },
            ],
            false,
            Some((config, tools)),
        );
        agent.handle_message(incoming("go")).await.unwrap();
        assert!(!root.join("notes/x.md").exists());
        assert!(!log.calls()[0].1.contains(&"file_write".to_string()));
        assert!(result_for(&log, "write").contains("permission_profile"));
        assert_eq!(
            result_for(&log, "probe"),
            "scope=Some(\"chat\"); resolved=Some(\"chat\")"
        );
    }

    #[tokio::test]
    async fn channel_and_heartbeat_scope_their_resolved_profiles() {
        let config = crate::config::Config::parse_for_test(
            "[anthropic]\napi_key='test'\n[discord]\nbot_token='t'\n[[discord.rooms]]\nroom_id='test-room'\nprofile='room'\n",
        );
        let tools = Arc::new(crate::tools::ToolSet::new(
            vec![Box::new(ProfileScopeProbe {
                spec: crate::provider::ToolSpec {
                    kind: crate::tools::ToolKind::Read,
                    group: None,
                    name: "profile_scope_probe".into(),
                    description: "Observe profile scope".into(),
                    input_schema: serde_json::json!({"type": "object"}),
                },
                config: config.clone(),
            })],
            vec![],
            &config,
        ));
        let script = || {
            vec![
                attachment_call("profile_scope_probe", serde_json::json!({})),
                crate::provider::ChatResponse {
                    text: Some("done".into()),
                    tool_calls: vec![],
                    prompt_usage: None,
                    stop_reason: None,
                },
            ]
        };
        let ((agent, _, _), log) =
            build_test_agent_with_tools(script(), false, Some((config.clone(), tools.clone())));
        agent.handle_message(incoming("ordinary")).await.unwrap();
        assert_eq!(
            result_for(&log, "profile_scope_probe"),
            "scope=Some(\"room\"); resolved=Some(\"room\")"
        );

        let ((agent, _, _), log) =
            build_test_agent_with_tools(script(), false, Some((config, tools)));
        agent
            .trigger("task", "heartbeat", "test-room", Some("task"))
            .await
            .unwrap();
        assert_eq!(
            result_for(&log, "profile_scope_probe"),
            "scope=Some(\"task\"); resolved=Some(\"task\")"
        );
    }

    #[tokio::test]
    async fn one_resolved_profile_governs_history_prompt_and_day_boundary() {
        for unattended in [false, true] {
            let config = crate::config::Config::parse_for_test(
                "[anthropic]\napi_key='test'\n[profiles.default]\nprovider='stub'\n\
                 [discord]\nbot_token='t'\n[[discord.rooms]]\nroom_id='test-room'\nprofile='room'\n\
                 [session_profile.room]\nprofile='default'\nmemory_namespace='room_memory'\nsession_policy='none'\n\
                 [session_profile.task]\nprofile='default'\nmemory_namespace='task_memory'\nsession_policy='reset'\n",
            );
            let tools = Arc::new(crate::tools::ToolSet::new(vec![], vec![], &config));
            let reply = || crate::provider::ChatResponse {
                text: Some("done".into()),
                tool_calls: vec![],
                prompt_usage: None,
                stop_reason: None,
            };
            let (((agent, _, _), _), store) = build_test_agent_with_options(
                vec![reply(), reply()],
                false,
                Some((config, tools)),
                None,
            );
            for namespace in ["room_memory", "task_memory"] {
                let dir = agent.workspace.dir().join("memory").join(namespace);
                std::fs::create_dir_all(&dir).unwrap();
                std::fs::write(dir.join("MEMORY.md"), format!("{namespace} marker")).unwrap();
            }
            let turn = || async {
                if unattended {
                    agent
                        .trigger("task", "heartbeat", "test-room", Some("task"))
                        .await
                        .unwrap();
                } else {
                    Arc::clone(&agent)
                        .handle_message(incoming("ordinary"))
                        .await
                        .unwrap();
                }
            };
            turn().await;
            let expected = if unattended {
                "task_memory"
            } else {
                "room_memory"
            };
            let key = ("test-room".to_string(), None);
            let id = agent.active_sessions.lock().await[&key].clone();
            let meta = store
                .list_sessions()
                .into_iter()
                .find(|m| m.session_id == id)
                .unwrap();
            assert_eq!(
                meta.namespace.as_deref(),
                Some(expected),
                "unattended={unattended}"
            );
            let snapshots = agent.snapshots.lock().await;
            let prompt = &snapshots[&key].system_prompt;
            assert!(prompt.contains(&format!("{expected} marker")), "{prompt}");
            let other = if unattended {
                "room_memory"
            } else {
                "task_memory"
            };
            assert!(!prompt.contains(&format!("{other} marker")), "{prompt}");
            drop(snapshots);

            // Make the persisted session old enough to exercise the real boundary path.
            let path = store.absolute_path_for(&id).unwrap().join("session.md");
            let raw = std::fs::read_to_string(&path).unwrap();
            let old = jiff::Timestamp::now() - jiff::SignedDuration::from_hours(24 * 3);
            let raw = raw
                .lines()
                .map(|line| {
                    if line.starts_with("created_at:") {
                        format!("created_at: {}", old)
                    } else {
                        line.to_string()
                    }
                })
                .collect::<Vec<_>>()
                .join("\n");
            std::fs::write(path, raw).unwrap();
            turn().await;
            let next_id = agent.active_sessions.lock().await[&key].clone();
            assert_eq!(
                next_id != id,
                unattended,
                "only the task profile resets at the boundary"
            );
            assert_eq!(
                agent.history.lock().await[&key].len(),
                if unattended { 2 } else { 4 }
            );
        }
    }

    #[tokio::test]
    async fn heartbeat_chat_uses_the_rooms_registry_fallback_order() {
        let config = crate::config::Config::parse_for_test(
            "[anthropic]\napi_key='test'\n[profiles.default]\nprovider='local'\n[discord]\nbot_token='t'\n[[discord.rooms]]\nroom_id='test-room'\nprofile='missing'\n",
        );
        let reply = || crate::provider::ChatResponse {
            text: Some("done".into()),
            tool_calls: vec![],
            prompt_usage: None,
            stop_reason: None,
        };
        let anth = crate::serve::StubProvider::new(vec![reply(), reply()]);
        let local = crate::serve::StubProvider::new(vec![reply(), reply()]);
        let anth_log = anth.call_log();
        let local_log = local.call_log();
        let anth = Arc::new(anth) as Arc<dyn crate::provider::Provider>;
        let local = Arc::new(local) as Arc<dyn crate::provider::Provider>;
        let registry = crate::provider::registry::ProviderRegistry::for_test_distinct(
            &[("anthropic", Arc::clone(&anth)), ("local", local)],
            anth,
        );
        let ((agent, _, _), _) = build_test_agent_with_tools(
            vec![],
            false,
            Some((
                config,
                Arc::new(crate::tools::ToolSet::new(
                    vec![],
                    vec![],
                    &crate::config::Config::for_test(),
                )),
            )),
        );
        let mut agent = Arc::try_unwrap(agent)
            .ok()
            .expect("test agent has one owner");
        agent.providers = Arc::new(registry);
        let agent = Arc::new(agent);
        agent
            .clone()
            .handle_message(incoming("ordinary"))
            .await
            .unwrap();
        agent
            .trigger("task", "heartbeat", "test-room", Some("missing"))
            .await
            .unwrap();
        assert_eq!(
            local_log.calls().len(),
            2,
            "both turns route through [profiles.default]"
        );
        assert!(
            anth_log.calls().is_empty(),
            "the registry default is not the session-profile fallback"
        );
    }

    fn attachment_owner() -> crate::attachment_store::AttachmentOwner {
        crate::attachment_store::AttachmentOwner {
            platform: "matrix".into(),
            room_id: "test-room".into(),
            thread_id: None,
        }
    }

    fn attachment_call(name: &str, input: serde_json::Value) -> crate::provider::ChatResponse {
        crate::provider::ChatResponse {
            text: None,
            tool_calls: vec![ToolCall {
                id: name.into(),
                name: name.into(),
                input,
            }],
            prompt_usage: None,
            stop_reason: None,
        }
    }

    fn attachment_agent(
        store: Arc<crate::attachment_store::AttachmentStore>,
        state: Arc<WorkspaceState>,
        host: bool,
        mut script: Vec<crate::provider::ChatResponse>,
    ) -> (Arc<super::Agent>, crate::serve::ChatLog) {
        script.push(crate::provider::ChatResponse {
            text: Some("done".into()),
            tool_calls: vec![],
            prompt_usage: None,
            stop_reason: None,
        });
        let config = crate::config::Config::parse_for_test(&format!(
            "[anthropic]\napi_key = \"test\"\n[tools.fs]\nenabled = {host}\n[tools.shell]\nenabled = {host}\n"
        ));
        let tools = Arc::new(crate::tools::ToolSet::new(
            vec![
                Box::new(crate::tools::attachment_tools::AttachmentSaveTool::new(
                    store,
                    state.clone(),
                )),
                Box::new(crate::tools::attachment_tools::ImageReadTool::new(state)),
            ],
            vec![],
            &config,
        ));
        let ((agent, _, _), log) =
            build_test_agent_with_tools(script, false, Some((config, tools)));
        (agent, log)
    }

    fn result_for(log: &crate::serve::ChatLog, call: &str) -> String {
        log.messages()
            .last()
            .unwrap()
            .iter()
            .flat_map(|m| &m.parts)
            .find_map(|p| match p {
                crate::provider::ContentPart::ToolResult {
                    tool_use_id,
                    content,
                } if tool_use_id == call => Some(content.clone()),
                _ => None,
            })
            .unwrap()
    }

    fn assert_paired_refusal(log: &crate::serve::ChatLog, call: &str, expected: &str) {
        use crate::provider::ContentPart;
        let messages = log.messages();
        let parts: Vec<_> = messages
            .last()
            .unwrap()
            .iter()
            .flat_map(|m| &m.parts)
            .collect();
        assert_eq!(
            parts
                .iter()
                .filter(|p| matches!(p, ContentPart::ToolUse { id, .. } if id == call))
                .count(),
            1
        );

        assert_eq!(parts.iter().filter(|p| matches!(p, ContentPart::ToolResult { tool_use_id, .. } if tool_use_id == call)).count(), 1);
        assert_eq!(result_for(log, call), expected);
        assert!(!parts.iter().any(|p| matches!(p, ContentPart::Image { .. })));
    }

    struct ImageHistoryFixture {
        _dir: tempfile::TempDir,
        agent: Arc<super::Agent>,
        session_store: Arc<crate::session::SessionStore>,
        log: crate::serve::ChatLog,
        cache: Option<Arc<crate::image_cache::ImageCache>>,
        session_id: String,
        image_bytes: Vec<u8>,
        image_base64: String,
        marker: String,
    }

    /// Drive the real image_read tool through Agent's production turn loop.
    /// The second provider call is the same turn; persistence and the final
    /// in-memory scrub both happen before this helper returns.
    async fn image_read_history_fixture(cache_enabled: bool) -> ImageHistoryFixture {
        use crate::provider::ContentPart;

        let dir = tempfile::tempdir().unwrap();
        let cache = cache_enabled
            .then(|| crate::image_cache::ImageCache::open(dir.path().join("images")).unwrap());
        let state = test_workspace();
        let image = image::RgbImage::from_fn(2, 1, |x, _| image::Rgb([x as u8, 40, 80]));
        let mut encoded = std::io::Cursor::new(Vec::new());
        image
            .write_to(&mut encoded, image::ImageFormat::Png)
            .unwrap();
        let image_bytes = encoded.into_inner();
        std::fs::write(state.workspace.root.join("history.png"), &image_bytes).unwrap();
        let config = crate::config::Config::parse_for_test(
            "[anthropic]\napi_key = \"test\"\n[tools.fs]\nenabled = true\n[tools.shell]\nenabled = true\n",
        );
        let tools = Arc::new(crate::tools::ToolSet::new(
            vec![Box::new(
                crate::tools::attachment_tools::ImageReadTool::new(state),
            )],
            vec![],
            &config,
        ));

        let (((agent, _, _), log), session_store) = build_test_agent_with_options(
            vec![
                attachment_call("image_read", serde_json::json!({"path": "history.png"})),
                crate::provider::ChatResponse {
                    text: Some("seen".into()),
                    tool_calls: vec![],
                    prompt_usage: None,
                    stop_reason: None,
                },
            ],
            false,
            Some((config, tools)),
            cache.clone(),
        );
        agent
            .clone()
            .handle_message(incoming("read the image"))
            .await
            .unwrap();

        let recorded = log.messages();
        let same_turn = recorded[1].last().unwrap();
        assert!(same_turn.parts.iter().any(|part| matches!(
            part,
            ContentPart::ToolResult { tool_use_id, .. } if tool_use_id == "image_read"
        )));
        let image_base64 = same_turn
            .parts
            .iter()
            .find_map(|part| match part {
                ContentPart::Image {
                    media_type,
                    data_base64,
                } if media_type == "image/png" => Some(data_base64.clone()),
                _ => None,
            })
            .expect("the same turn must pass image_read's image to the provider");
        let sha256 = crate::image_cache::sha256_hex(&image_bytes);
        let marker = format!("[image: image/png sha256={sha256}]");
        let session_id = agent
            .get_or_create_session(&("test-room".into(), None), "default")
            .await;

        // Agent appends before the end-of-turn scrub, exactly as production
        // does. Check the actual JSONL and a fresh load, not just its
        // in-memory representation.
        let raw = session_store.raw_for_test(&session_id);
        assert!(!raw.contains(&image_base64));
        assert!(raw.contains(&marker), "{raw}");
        let reloaded = session_store.load_session(&session_id).unwrap();
        assert!(
            reloaded
                .iter()
                .flat_map(|msg| &msg.parts)
                .any(|part| matches!(part, ContentPart::Text(text) if text == &marker))
        );
        assert!(!reloaded.iter().flat_map(|msg| &msg.parts).any(
            |part| matches!(part, ContentPart::Image { data_base64, .. } if data_base64 == &image_base64)
        ));

        ImageHistoryFixture {
            _dir: dir,
            agent,
            session_store,
            log,
            cache,
            session_id,
            image_bytes,
            image_base64,
            marker,
        }
    }

    #[tokio::test]
    async fn image_read_history_cache_scrubs_and_hydrates_marker() {
        use crate::provider::ContentPart;

        let fixture = image_read_history_fixture(true).await;
        let history = fixture.agent.history.lock().await;
        let stored =
            history
                .get(&("test-room".into(), None))
                .unwrap()
                .iter()
                .find(|msg| {
                    msg.parts.iter().any(|part| matches!(
                part,
                ContentPart::ToolResult { tool_use_id, .. } if tool_use_id == "image_read"
            ))
                })
                .unwrap();
        let sha256 = crate::image_cache::sha256_hex(&fixture.image_bytes);
        assert!(stored.parts.iter().any(|part| matches!(
            part,
            ContentPart::ImageRef { media_type, sha256: actual }
                if media_type == "image/png" && actual == &sha256
        )));
        assert!(!stored.parts.iter().any(|part| matches!(
            part,
            ContentPart::Image { data_base64, .. } if data_base64 == &fixture.image_base64
        )));
        assert_eq!(
            fixture.cache.as_ref().unwrap().get(&sha256).unwrap(),
            fixture.image_bytes
        );
        drop(history);

        // A later turn sees the historical image marker, while the image in
        // the same turn was already checked by image_read_history_fixture.
        fixture
            .agent
            .clone()
            .handle_message(incoming("what was that image?"))
            .await
            .unwrap();
        let calls = fixture.log.messages();
        let next_provider_input =
            calls[2]
                .iter()
                .find(|msg| {
                    msg.parts.iter().any(|part| matches!(
                part,
                ContentPart::ToolResult { tool_use_id, .. } if tool_use_id == "image_read"
            ))
                })
                .unwrap();
        assert!(
            next_provider_input
                .parts
                .iter()
                .any(|part| matches!(part, ContentPart::Text(text) if text == &fixture.marker))
        );
        assert!(!next_provider_input.parts.iter().any(|part| matches!(
            part,
            ContentPart::Image { data_base64, .. } if data_base64 == &fixture.image_base64
        )));

        // The second turn does not resurrect raw image JSONL either.
        assert!(
            !fixture
                .session_store
                .raw_for_test(&fixture.session_id)
                .contains(&fixture.image_base64)
        );
    }

    #[tokio::test]
    async fn image_read_history_without_cache_keeps_persistence_marker() {
        use crate::provider::ContentPart;

        let fixture = image_read_history_fixture(false).await;
        assert!(fixture.cache.is_none());
        let history = fixture.agent.history.lock().await;
        let stored =
            history
                .get(&("test-room".into(), None))
                .unwrap()
                .iter()
                .find(|msg| {
                    msg.parts.iter().any(|part| matches!(
                part,
                ContentPart::ToolResult { tool_use_id, .. } if tool_use_id == "image_read"
            ))
                })
                .unwrap();
        // With no in-memory cache the current degradation policy remains
        // unchanged; SessionStore still persisted the marker checked above.
        assert!(stored.parts.iter().any(|part| matches!(
            part,
            ContentPart::Image { media_type, data_base64 }
                if media_type == "image/png" && data_base64 == &fixture.image_base64
        )));
        assert!(
            !stored
                .parts
                .iter()
                .any(|part| matches!(part, ContentPart::ImageRef { .. }))
        );
    }

    #[tokio::test]
    async fn channel_attachment_roundtrip_uses_original() {
        use crate::provider::ContentPart;
        use base64::{Engine, engine::general_purpose::STANDARD};
        let dir = tempfile::tempdir().unwrap();
        let store =
            crate::attachment_store::AttachmentStore::open(dir.path().join("store")).unwrap();
        let state = test_workspace();
        // Incompressible PNG exceeds the inline limit; the saved file must
        // remain PNG even though the initial inline view is resized JPEG.
        let mut seed = 0x12345678_u32;
        let image = image::RgbImage::from_fn(2000, 1200, |_, _| {
            let mut byte = || {
                seed ^= seed << 13;
                seed ^= seed >> 17;
                seed ^= seed << 5;
                seed as u8
            };
            image::Rgb([byte(), byte(), byte()])
        });
        let mut out = std::io::Cursor::new(Vec::new());
        image.write_to(&mut out, image::ImageFormat::Png).unwrap();
        let bytes = out.into_inner();
        assert!(bytes.len() > crate::channel::MAX_ATTACHMENT_BYTES);
        let (inline, notes) = crate::channel::cache_and_prepare_attachment(
            Some(store.clone()),
            attachment_owner(),
            "m1".into(),
            "original.png".into(),
            Some("image/png".into()),
            bytes.clone(),
        )
        .await;
        let id: String = serde_json::from_str(
            notes[0]
                .split("id=")
                .nth(1)
                .unwrap()
                .split(" filename=")
                .next()
                .unwrap(),
        )
        .unwrap();
        let (agent, log) = attachment_agent(
            store,
            state.clone(),
            true,
            vec![
                attachment_call(
                    "attachment_save",
                    serde_json::json!({"attachment_id": id, "path": "saved.png"}),
                ),
                attachment_call("image_read", serde_json::json!({"path": "saved.png"})),
            ],
        );
        let mut msg = incoming(&crate::channel::with_attachment_notes(
            "save and view".into(),
            &notes,
        ));
        msg.attachment_owner = Some(attachment_owner());
        msg.attachments = inline.into_iter().collect();
        agent.handle_message(msg).await.unwrap();
        assert_eq!(
            std::fs::read(state.workspace.root.join("saved.png")).unwrap(),
            bytes
        );
        assert_eq!(log.calls().len(), 3);
        assert!(log.calls()[0].1.contains(&"attachment_save".into()));
        assert!(log.calls()[0].1.contains(&"image_read".into()));
        assert!(result_for(&log, "attachment_save").contains("original bytes"));
        let messages = log.messages();
        let last = messages[2].last().unwrap();
        assert!(last.parts.iter().any(|p| matches!(p, ContentPart::Image { media_type, data_base64 }
            if media_type == "image/jpeg" && image::load_from_memory(&STANDARD.decode(data_base64).unwrap()).is_ok())));
        assert!(result_for(&log, "image_read").contains("image/jpeg"));
    }

    #[tokio::test]
    async fn channel_with_host_access_off_cannot_save() {
        let dir = tempfile::tempdir().unwrap();
        let store =
            crate::attachment_store::AttachmentStore::open(dir.path().join("store")).unwrap();
        let state = test_workspace();
        let meta = store
            .insert(
                attachment_owner(),
                "m".into(),
                "a".into(),
                "text/plain".into(),
                b"original",
                jiff::Timestamp::now().as_millisecond() as u64,
            )
            .unwrap();
        let mut response = attachment_call(
            "attachment_save",
            serde_json::json!({"attachment_id":meta.id,"path":"saved"}),
        );
        response
            .tool_calls
            .extend(attachment_call("image_read", serde_json::json!({"path":"saved"})).tool_calls);
        let (agent, log) = attachment_agent(store, state.clone(), false, vec![response]);
        let mut msg = incoming("save and read");
        msg.attachment_owner = Some(attachment_owner());
        agent.handle_message(msg).await.unwrap();
        for call in ["attachment_save", "image_read"] {
            assert!(!log.calls()[0].1.contains(&call.into()));
            let expected = if call == "image_read" {
                crate::tools::policy::unavailable_message(
                    &crate::tools::policy::ResolvedPermission::resolve(
                        &crate::config::Config::for_test(),
                        Origin::Channel {
                            session_profile: "default".into(),
                        },
                    ),
                    &crate::tools::policy::ToolEntry {
                        name: call.into(),
                        group: Some(crate::config::ToolGroup::Fs),
                        enabled: false,
                        kind: crate::tools::ToolKind::Read,
                    },
                )
            } else {
                crate::tools::policy::refusal_message(
                    call,
                    crate::tools::policy::Refusal::NotOffered,
                )
            };
            assert_paired_refusal(&log, call, &expected);
        }
        assert!(!state.workspace.root.join("saved").exists());
    }

    #[tokio::test]
    async fn foreign_owner_cannot_save_known_id() {
        let dir = tempfile::tempdir().unwrap();
        let store =
            crate::attachment_store::AttachmentStore::open(dir.path().join("store")).unwrap();
        let meta = store
            .insert(
                attachment_owner(),
                "m".into(),
                "a".into(),
                "text/plain".into(),
                b"original",
                jiff::Timestamp::now().as_millisecond() as u64,
            )
            .unwrap();
        let mut owners = vec![attachment_owner(); 3];
        owners[0].room_id = "foreign".into();
        owners[1].thread_id = Some("foreign".into());
        owners[2].platform = "discord".into();
        for owner in owners {
            let state = test_workspace();
            let (agent, log) = attachment_agent(
                store.clone(),
                state.clone(),
                true,
                vec![attachment_call(
                    "attachment_save",
                    serde_json::json!({"attachment_id":meta.id,"path":"saved"}),
                )],
            );
            let mut msg = incoming("save");
            msg.attachment_owner = Some(owner);
            agent.handle_message(msg).await.unwrap();
            assert!(
                result_for(&log, "attachment_save")
                    .contains("attachment unavailable in this conversation or expired")
            );
            assert!(!state.workspace.root.join("saved").exists());
        }
    }

    /// The tool names a channel turn in `test-room` offers under `cfg`,
    /// with the real `skill` tool registered.
    async fn channel_tool_names(cfg: &str) -> Vec<String> {
        let cfg = crate::config::Config::parse_for_test(cfg);
        let tools = Arc::new(crate::tools::ToolSet::new(
            vec![Box::new(crate::tools::skill_tools::SkillTool::new())],
            Vec::new(),
            &cfg,
        ));
        let ((agent, _, _), log) = build_test_agent_with_tools(
            vec![crate::provider::ChatResponse {
                prompt_usage: None,
                text: Some("ok".into()),
                tool_calls: vec![],
                stop_reason: None,
            }],
            false,
            Some((cfg, tools)),
        );
        agent.handle_message(incoming("hi")).await.unwrap();
        log.calls()[0].1.clone()
    }

    /// With no editor a channel can load skills now — but only where the
    /// room's permission profile lists `skills`, as on every other path.
    #[tokio::test]
    async fn a_channel_offers_skill_only_where_its_permission_lists_skills() {
        let off = channel_tool_names("[anthropic]\napi_key = \"test\"\n").await;
        assert!(
            !off.contains(&"skill".to_string()),
            "offered with skills off: {off:?}"
        );
        let on = channel_tool_names(
            "[anthropic]\napi_key = \"test\"\n[permission_profile.default]\ntools = [\"skills\"]\n",
        )
        .await;
        assert!(
            on.contains(&"skill".to_string()),
            "hidden with skills on: {on:?}"
        );
    }

    #[tokio::test]
    async fn heartbeat_does_not_offer_attachment_save() {
        let dir = tempfile::tempdir().unwrap();
        let store =
            crate::attachment_store::AttachmentStore::open(dir.path().join("store")).unwrap();
        let meta = store
            .insert(
                attachment_owner(),
                "m".into(),
                "a".into(),
                "text/plain".into(),
                b"original",
                jiff::Timestamp::now().as_millisecond() as u64,
            )
            .unwrap();
        let state = test_workspace();
        let (agent, log) = attachment_agent(
            store,
            state.clone(),
            true,
            vec![attachment_call(
                "attachment_save",
                serde_json::json!({"attachment_id":meta.id,"path":"saved"}),
            )],
        );
        agent
            .trigger(
                "test",
                "owner platform=matrix room_id=test-room; save",
                "test-room",
                None,
            )
            .await
            .unwrap();
        assert!(!log.calls()[0].1.contains(&"attachment_save".into()));
        assert!(log.calls()[0].1.contains(&"image_read".into()));
        assert_paired_refusal(
            &log,
            "attachment_save",
            &crate::tools::policy::refusal_message(
                "attachment_save",
                crate::tools::policy::Refusal::NotOffered,
            ),
        );
        assert!(!state.workspace.root.join("saved").exists());
    }

    #[tokio::test]
    async fn restart_restores_attachment_lookup() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store");
        let store = crate::attachment_store::AttachmentStore::open(path.clone()).unwrap();
        let meta = store
            .insert(
                attachment_owner(),
                "m".into(),
                "a".into(),
                "text/plain".into(),
                b"original",
                jiff::Timestamp::now().as_millisecond() as u64,
            )
            .unwrap();
        drop(store);
        let store = crate::attachment_store::AttachmentStore::open(path).unwrap();
        let state = test_workspace();
        let (agent, log) = attachment_agent(
            store,
            state.clone(),
            true,
            vec![attachment_call(
                "attachment_save",
                serde_json::json!({"attachment_id":meta.id,"path":"saved"}),
            )],
        );
        let mut msg = incoming("save");
        msg.attachment_owner = Some(attachment_owner());
        agent.handle_message(msg).await.unwrap();
        assert!(result_for(&log, "attachment_save").contains("original bytes"));
        assert_eq!(
            std::fs::read(state.workspace.root.join("saved")).unwrap(),
            b"original"
        );
    }

    fn with_consult(agent: &Arc<super::Agent>) -> Arc<crate::consult::Consult> {
        let consult = crate::consult::Consult::new(
            Arc::clone(&agent.channels),
            crate::background::BackgroundTasks::in_memory(4),
            "consult".to_string(),
            std::time::Duration::from_secs(3600),
        );
        agent.set_consult(Arc::clone(&consult));
        consult
    }

    #[tokio::test]
    async fn consult_room_messages_skip_chat() {
        let (agent, sent, _typing) = agent_with_scripted_provider(vec![]);
        with_consult(&agent);
        let mut msg = incoming("hello");
        msg.room_id = "consult".to_string();
        agent.dispatch(msg).await.unwrap();

        let bodies: Vec<String> = sent
            .lock()
            .unwrap()
            .iter()
            .map(|m| m.content.clone())
            .collect();
        assert_eq!(
            bodies,
            vec!["Reply to a question to answer it.".to_string()]
        );
        assert!(agent.history.lock().await.is_empty(), "no history entry");
        assert!(
            agent.active_sessions.lock().await.is_empty(),
            "no chat session"
        );
    }

    #[tokio::test]
    async fn other_rooms_still_reach_chat() {
        let (agent, sent, _typing) =
            agent_with_scripted_provider(vec![crate::provider::ChatResponse {
                prompt_usage: None,
                text: Some("ok".to_string()),
                tool_calls: Vec::new(),
                stop_reason: None,
            }]);
        with_consult(&agent);
        agent.dispatch(incoming("hello")).await.unwrap();
        let bodies: Vec<String> = sent
            .lock()
            .unwrap()
            .iter()
            .map(|m| m.content.clone())
            .collect();
        assert_eq!(bodies, vec!["ok".to_string()]);
        assert!(!agent.history.lock().await.is_empty());
    }

    /// The test harness itself. `Agent` gets built, `handle_message` runs
    /// one turn, and the reply lands on the stub channel. Task 6b's
    /// behaviour tests all ride on this, so nothing further proceeds
    /// until this passes.
    #[tokio::test]
    async fn the_test_harness_drives_a_turn_end_to_end() {
        let (agent, sent, _typing) =
            agent_with_scripted_provider(vec![crate::provider::ChatResponse {
                prompt_usage: None,
                text: Some("ok".to_string()),
                tool_calls: Vec::new(),
                stop_reason: None,
            }]);

        agent.handle_message(incoming("hello")).await.unwrap();

        let bodies: Vec<String> = sent
            .lock()
            .unwrap()
            .iter()
            .map(|m| m.content.clone())
            .collect();
        assert_eq!(bodies, vec!["ok".to_string()]);
    }

    /// ツールを呼ぶターンは複数メッセージに分かれる。「○○するぞ」と
    /// 「○○したぞ」が1通に潰れていたのが、この変更の直す対象である。
    #[tokio::test]
    async fn a_tool_using_turn_is_delivered_as_several_messages() {
        let (agent, sent, _typing) = agent_with_scripted_provider(vec![
            crate::provider::ChatResponse {
                prompt_usage: None,
                text: Some("調べます".to_string()),
                tool_calls: vec![crate::provider::ToolCall {
                    id: "call-1".to_string(),
                    name: "echo".to_string(),
                    input: serde_json::json!({ "text": "ping" }),
                }],
                stop_reason: None,
            },
            crate::provider::ChatResponse {
                prompt_usage: None,
                text: Some("見つかりました".to_string()),
                tool_calls: Vec::new(),
                stop_reason: None,
            },
        ]);

        agent.handle_message(incoming("なぜ遅い")).await.unwrap();

        let bodies: Vec<String> = sent
            .lock()
            .unwrap()
            .iter()
            .map(|m| m.content.clone())
            .collect();
        assert_eq!(
            bodies,
            vec!["調べます".to_string(), "見つかりました".to_string()]
        );
    }

    /// ツールを呼ばない普通の会話は、今までどおり1通のまま。この変更で
    /// 日常の会話が細切れになってはいけない。
    #[tokio::test]
    async fn an_ordinary_reply_is_still_one_message() {
        let (agent, sent, _typing) =
            agent_with_scripted_provider(vec![crate::provider::ChatResponse {
                prompt_usage: None,
                text: Some("こんにちは".to_string()),
                tool_calls: Vec::new(),
                stop_reason: None,
            }]);

        agent.handle_message(incoming("やあ")).await.unwrap();

        let bodies: Vec<String> = sent
            .lock()
            .unwrap()
            .iter()
            .map(|m| m.content.clone())
            .collect();
        assert_eq!(bodies, vec!["こんにちは".to_string()]);
    }

    /// 送信に失敗してもターンは落ちない。上限ぶんの連投がレート制限に
    /// 触れうる以上、1通の失敗でターン全体を失うのは高すぎる。
    #[tokio::test]
    async fn a_failed_send_does_not_end_the_turn() {
        let (agent, sent, _typing) = agent_with_failing_first_send(vec![
            crate::provider::ChatResponse {
                prompt_usage: None,
                text: Some("最初".to_string()),
                tool_calls: vec![crate::provider::ToolCall {
                    id: "call-1".to_string(),
                    name: "echo".to_string(),
                    input: serde_json::json!({ "text": "ping" }),
                }],
                stop_reason: None,
            },
            crate::provider::ChatResponse {
                prompt_usage: None,
                text: Some("最後".to_string()),
                tool_calls: Vec::new(),
                stop_reason: None,
            },
        ]);

        let result = agent.handle_message(incoming("やって")).await;

        assert!(result.is_ok(), "1通の失敗でターンを落とさない");
        let bodies: Vec<String> = sent
            .lock()
            .unwrap()
            .iter()
            .map(|m| m.content.clone())
            .collect();
        assert_eq!(bodies, vec!["最後".to_string()], "後続は届く");
    }

    /// A model can copy its own earlier reply into every later round of a
    /// turn — on 2026-12-08 one repeated a full answer beside each of ~20
    /// tool calls, and each copy went to the room. A round whose text is
    /// the same as the one just sent sends nothing; the final answer is
    /// held to the same rule.
    #[tokio::test]
    async fn a_round_repeating_the_last_sent_text_is_not_sent_again() {
        let tool_round = |id: &str, text: &str| crate::provider::ChatResponse {
            prompt_usage: None,
            text: Some(text.to_string()),
            tool_calls: vec![crate::provider::ToolCall {
                id: id.to_string(),
                name: "echo".to_string(),
                input: serde_json::json!({ "text": "ping" }),
            }],
            stop_reason: None,
        };
        let (agent, sent, _typing) = agent_with_scripted_provider(vec![
            tool_round("call-1", "回答です"),
            // Same text, trailing whitespace aside: still a repeat.
            tool_round("call-2", "回答です\n"),
            tool_round("call-3", "調べます"),
            tool_round("call-4", "回答です"),
            crate::provider::ChatResponse {
                prompt_usage: None,
                text: Some("回答です".to_string()),
                tool_calls: Vec::new(),
                stop_reason: None,
            },
        ]);

        agent
            .handle_message(incoming("どうしたらいい？"))
            .await
            .unwrap();

        let bodies: Vec<String> = sent
            .lock()
            .unwrap()
            .iter()
            .map(|m| m.content.clone())
            .collect();
        assert_eq!(
            bodies,
            vec![
                "回答です".to_string(),
                "調べます".to_string(),
                "回答です".to_string(),
            ],
            "直前に送った文と同じものだけを省く"
        );
    }

    /// A message that arrives while a turn is running in the same room is
    /// read by that turn at its next round, not run beside it. Both used
    /// to run at once on the one shared history: on 2026-12-08 two turns
    /// interleaved their tool rounds, compacted the same history twice,
    /// and answered twice. Then the second waited for the first to end,
    /// which left no way to say "stop, we already know" mid-investigation.
    #[tokio::test]
    async fn a_message_mid_turn_is_read_by_the_turn_in_progress() {
        let ((agent, _sent, _typing), log) = build_test_agent_with_tools(
            vec![
                tool_call("call-1", "echo", serde_json::json!({ "text": "ping" })),
                reply("first done"),
                reply("second done"),
            ],
            false,
            None,
        );
        let mut second = incoming("second");
        second.id = "m2".to_string();

        let (first, second) = tokio::join!(
            Arc::clone(&agent).handle_message(incoming("first")),
            Arc::clone(&agent).handle_message(second),
        );
        first.unwrap();
        second.unwrap();

        let calls = log.messages();
        assert_eq!(
            calls.len(),
            2,
            "one turn, two rounds; the third reply is never asked for"
        );
        assert!(
            mentions(&calls[1], "first") && mentions(&calls[1], "second"),
            "the second round sees both messages"
        );
    }

    /// The deterministic form of the test above: a message sent while a
    /// tool runs is in the very next provider call.
    #[tokio::test]
    async fn a_message_during_a_tool_is_read_next_round() {
        let gate = GateTool::new();
        let ((agent, sent, _typing), log) = build_test_agent_with_tools(
            vec![
                tool_call("call-1", "gate", serde_json::json!({})),
                reply("done"),
            ],
            false,
            Some(gate.custom()),
        );

        let turn = tokio::spawn(Arc::clone(&agent).handle_message(incoming("first")));
        gate.wait_started().await;
        let mut late = incoming("late");
        late.id = "m2".to_string();
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            Arc::clone(&agent).handle_message(late),
        )
        .await
        .expect("a queued message returns at once")
        .unwrap();
        gate.release();
        turn.await.unwrap().unwrap();

        let calls = log.messages();
        assert_eq!(calls.len(), 2);
        assert!(mentions(&calls[1], "late"));
        assert_eq!(bodies(&sent), vec!["done".to_string()]);
    }

    /// The turn's record holds the room from entry to leave: a drain takes
    /// what is queued without letting go, so a message arriving between
    /// the last drain and the leave is still caught by the leave.
    #[tokio::test]
    async fn a_turn_holds_its_room_until_it_leaves() {
        let (agent, _sent, _typing) = agent_with_scripted_provider(Vec::new());
        let key = ("test-room".to_string(), None);

        assert!(agent.enter_turn(&key, incoming("a"), None).await.is_some());
        assert!(agent.enter_turn(&key, incoming("b"), None).await.is_none());

        let late = agent.drain_inbox(&key).await;
        assert_eq!(
            late.iter().map(|m| m.content.as_str()).collect::<Vec<_>>(),
            vec!["b"]
        );
        assert!(agent.drain_inbox(&key).await.is_empty());
        assert!(
            agent.enter_turn(&key, incoming("c"), None).await.is_none(),
            "the turn holds the room until it leaves"
        );
        agent.drain_inbox(&key).await;
        agent.leave_and_redispatch(&key).await;
        assert!(
            agent.enter_turn(&key, incoming("d"), None).await.is_some(),
            "the record is gone once the turn left with nothing unread"
        );
    }

    /// A cancelled or reset-marked turn drains nothing: what it would
    /// have taken lands in a history about to be dropped, so it stays
    /// queued for the next turn instead.
    #[tokio::test]
    async fn a_cancelled_turn_drains_nothing() {
        let (agent, _sent, _typing) = agent_with_scripted_provider(Vec::new());
        let key = ("test-room".to_string(), None);

        assert!(agent.enter_turn(&key, incoming("a"), None).await.is_some());
        assert!(agent.enter_turn(&key, incoming("b"), None).await.is_none());

        // A stop cancels the turn: its inbox stays put.
        assert!(agent.stop_turn(&key).await);
        assert!(
            agent.drain_inbox(&key).await.is_empty(),
            "a cancelled turn reads nothing"
        );
        assert!(
            agent.enter_turn(&key, incoming("c"), None).await.is_none(),
            "the cancelled turn still holds the room"
        );

        // A reset-marked turn likewise, even before its cancel lands.
        let key2 = ("other-room".to_string(), None);
        assert!(agent.enter_turn(&key2, incoming("d"), None).await.is_some());
        agent.reset_by_room(&key2).await;
        assert!(agent.drain_inbox(&key2).await.is_empty());
        agent.leave_and_redispatch(&key2).await;
    }

    /// A message that arrives while a failing provider call is open is
    /// never drained by that turn, so its error exit hands it on to a new
    /// turn rather than dropping it.
    #[tokio::test]
    async fn messages_left_by_a_failed_turn_start_the_next_one() {
        let ((agent, sent, _typing), log) =
            build_test_agent_with_tools(vec![reply("second answered")], false, None);
        let key = ("test-room".to_string(), None);

        assert!(agent.enter_turn(&key, incoming("a"), None).await.is_some());
        let mut queued = incoming("queued");
        queued.id = "m2".to_string();
        assert!(agent.enter_turn(&key, queued, None).await.is_none());
        agent.leave_and_redispatch(&key).await;

        wait_until(|| bodies(&sent).contains(&"second answered".to_string())).await;
        let calls = log.messages();
        assert_eq!(calls.len(), 1);
        assert!(mentions(&calls[0], "queued"));
    }

    #[test]
    fn stop_words_are_exact() {
        assert!(super::is_stop_word("!stop"));
        assert!(super::is_stop_word(" /STOP \n"));
        assert!(!super::is_stop_word("stop"));
        assert!(!super::is_stop_word("!stop now"));
        assert!(!super::is_stop_word("please !stop"));
    }

    /// `!stop` while a tool runs ends the turn at once, and the history
    /// the next turn reads still pairs the tool call with a result.
    #[tokio::test]
    async fn stop_mid_tool_leaves_paired_history() {
        let gate = GateTool::new();
        let ((agent, sent, _typing), log) = build_test_agent_with_tools(
            vec![
                tool_call("call-1", "gate", serde_json::json!({})),
                reply("after"),
                reply("ok"),
            ],
            false,
            Some(gate.custom()),
        );

        let turn = tokio::spawn(Arc::clone(&agent).handle_message(incoming("investigate")));
        gate.wait_started().await;
        let mut stop = incoming("!stop");
        stop.id = "m2".to_string();
        Arc::clone(&agent).handle_message(stop).await.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(10), turn)
            .await
            .expect("the stopped turn ends without the gate opening")
            .unwrap()
            .unwrap();

        assert_eq!(bodies(&sent), vec!["⏹ Stopped.".to_string()]);
        assert_eq!(log.messages().len(), 1);

        let mut next = incoming("next");
        next.id = "m3".to_string();
        Arc::clone(&agent).handle_message(next).await.unwrap();
        let calls = log.messages();
        let history = calls.last().unwrap();
        let result = history
            .iter()
            .flat_map(|m| m.parts.iter())
            .find_map(|p| match p {
                crate::provider::ContentPart::ToolResult {
                    tool_use_id,
                    content,
                } if tool_use_id == "call-1" => Some(content.clone()),
                _ => None,
            })
            .expect("the cut-off call has a result");
        assert_eq!(
            result,
            "The user stopped this turn before the tool finished."
        );
        assert!(!mentions(history, "!stop"), "the stop word is not history");
    }

    /// A message queued before `!stop` is not swallowed by the stopping
    /// turn: it starts the next turn instead, so nothing sent to the room
    /// goes unanswered.
    #[tokio::test]
    async fn a_message_queued_before_the_stop_starts_the_next_turn() {
        let gate = GateTool::new();
        let ((agent, sent, _typing), log) = build_test_agent_with_tools(
            vec![
                tool_call("call-1", "gate", serde_json::json!({})),
                reply("follow-up answered"),
            ],
            false,
            Some(gate.custom()),
        );

        let turn = tokio::spawn(Arc::clone(&agent).handle_message(incoming("first")));
        gate.wait_started().await;
        let mut queued = incoming("queued note");
        queued.id = "m2".to_string();
        Arc::clone(&agent).handle_message(queued).await.unwrap();
        let mut stop = incoming("!stop");
        stop.id = "m3".to_string();
        Arc::clone(&agent).handle_message(stop).await.unwrap();
        gate.release();
        tokio::time::timeout(std::time::Duration::from_secs(10), turn)
            .await
            .expect("the stopped turn ends")
            .unwrap()
            .unwrap();

        wait_until(|| bodies(&sent).contains(&"follow-up answered".to_string())).await;
        let sent = bodies(&sent);
        assert!(
            sent.contains(&"⏹ Stopped.".to_string()),
            "the stop is acknowledged: {sent:?}"
        );
        assert!(
            sent.contains(&"follow-up answered".to_string()),
            "the queued message is answered by the next turn: {sent:?}"
        );
        let calls = log.messages();
        assert_eq!(calls.len(), 2, "one stopped turn, one follow-up turn");
        assert!(
            mentions(&calls[1], "queued note"),
            "the queued message reaches the new turn"
        );
    }

    /// `!stop` while the model is answering drops the provider call.
    #[tokio::test]
    async fn stop_during_the_provider_call() {
        let (provider, hanging) = crate::serve::StubProvider::new_hanging();
        let (agent, sent, _typing) = build_test_agent_with_provider(provider, None).0;

        let turn = tokio::spawn(Arc::clone(&agent).handle_message(incoming("investigate")));
        crate::serve::HangingChat::wait_for(&hanging.entered, 1, "the provider call").await;
        let mut stop = incoming("!stop");
        stop.id = "m2".to_string();
        Arc::clone(&agent).handle_message(stop).await.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(10), turn)
            .await
            .expect("the stopped turn ends")
            .unwrap()
            .unwrap();

        crate::serve::HangingChat::wait_for(&hanging.dropped, 1, "the call to be dropped").await;
        assert_eq!(bodies(&sent), vec!["⏹ Stopped.".to_string()]);
    }

    #[tokio::test]
    async fn stop_with_nothing_running() {
        let ((agent, sent, _typing), log) = build_test_agent_with_tools(Vec::new(), false, None);

        Arc::clone(&agent)
            .handle_message(incoming("!stop"))
            .await
            .unwrap();

        assert_eq!(bodies(&sent), vec!["Nothing is running.".to_string()]);
        assert!(log.messages().is_empty());
    }

    /// `!stop` in one room leaves another room's turn alone.
    #[tokio::test]
    async fn stop_only_reaches_its_own_room() {
        let gate = GateTool::new();
        let ((agent, sent, _typing), _log) = build_test_agent_with_tools(
            vec![
                tool_call("call-1", "gate", serde_json::json!({})),
                reply("done"),
            ],
            false,
            Some(gate.custom()),
        );

        let turn = tokio::spawn(Arc::clone(&agent).handle_message(incoming("investigate")));
        gate.wait_started().await;
        let mut stop = incoming("!stop");
        stop.id = "m2".to_string();
        stop.room_id = "other-room".to_string();
        Arc::clone(&agent).handle_message(stop).await.unwrap();
        gate.release();
        turn.await.unwrap().unwrap();

        let sent = sent.lock().unwrap();
        let to = |room: &str| -> Vec<String> {
            sent.iter()
                .filter(|m| m.room_id == room)
                .map(|m| m.content.clone())
                .collect()
        };
        assert_eq!(to("other-room"), vec!["Nothing is running.".to_string()]);
        assert_eq!(to("test-room"), vec!["done".to_string()]);
    }

    /// A panic inside a turn must not leave the room's record behind: the
    /// old per-room lock was released on unwind, and a record that is not
    /// would queue every later message forever.
    #[tokio::test]
    async fn a_panicking_turn_does_not_lock_the_room() {
        struct PanicOnce(crate::serve::StubProvider, std::sync::atomic::AtomicBool);
        #[async_trait::async_trait]
        impl crate::provider::Provider for PanicOnce {
            fn name(&self) -> &str {
                "stub"
            }
            async fn chat(
                &self,
                system: Option<&str>,
                messages: &[crate::provider::ChatMessage],
                tools: Option<&[crate::provider::ToolSpec]>,
            ) -> anyhow::Result<crate::provider::ChatResponse> {
                if !self.1.swap(true, std::sync::atomic::Ordering::SeqCst) {
                    panic!("provider bug");
                }
                self.0.chat(system, messages, tools).await
            }
        }
        let stub = crate::serve::StubProvider::new(vec![reply("ok")]);
        let log = stub.call_log();
        let provider = Arc::new(PanicOnce(stub, std::sync::atomic::AtomicBool::new(false)));
        let ((agent, sent, _typing), _log) =
            build_test_agent_on(provider, log, false, None, None).0;

        let _ = tokio::spawn(Arc::clone(&agent).handle_message(incoming("first"))).await;
        let mut second = incoming("second");
        second.id = "m2".to_string();
        let _ = Arc::clone(&agent).handle_message(second).await;

        wait_until(|| bodies(&sent).contains(&"ok".to_string())).await;
    }

    /// A `!stop` landing after the turn finished but before its record is
    /// redispatched is told nothing is running, not that a finished turn
    /// stopped (#465).
    #[tokio::test]
    async fn a_stop_after_the_turn_finished_says_nothing_is_running() {
        let (agent, _sent, _typing) = agent_with_scripted_provider(Vec::new());
        let key = ("test-room".to_string(), None);

        // A live turn stops honestly.
        assert!(agent.enter_turn(&key, incoming("a"), None).await.is_some());
        assert!(agent.stop_turn(&key).await, "a live turn stops");

        // Once the turn is marked finished, a further !stop reports
        // nothing running — the room is not told a finished turn stopped.
        agent.mark_turn_finished(&key).await;
        assert!(
            !agent.stop_turn(&key).await,
            "a finished turn is not running"
        );
    }

    /// A turn that panicked is finished too: the unwind handler marks it,
    /// so a `!stop` landing before `leave_and_redispatch` removes the
    /// record is told nothing is running, not that a dead turn stopped
    /// (#486).
    #[tokio::test]
    async fn a_panicked_turn_is_marked_finished() {
        struct PanicOnce(crate::serve::StubProvider, std::sync::atomic::AtomicBool);
        #[async_trait::async_trait]
        impl crate::provider::Provider for PanicOnce {
            fn name(&self) -> &str {
                "stub"
            }
            async fn chat(
                &self,
                system: Option<&str>,
                messages: &[crate::provider::ChatMessage],
                tools: Option<&[crate::provider::ToolSpec]>,
            ) -> anyhow::Result<crate::provider::ChatResponse> {
                if !self.1.swap(true, std::sync::atomic::Ordering::SeqCst) {
                    panic!("provider bug");
                }
                self.0.chat(system, messages, tools).await
            }
        }
        let stub = crate::serve::StubProvider::new(vec![reply("ok")]);
        let log = stub.call_log();
        let provider = Arc::new(PanicOnce(stub, std::sync::atomic::AtomicBool::new(false)));
        let ((agent, _sent, _typing), _log) =
            build_test_agent_on(provider, log, false, None, None).0;

        let key = ("test-room".to_string(), None);
        let cancel = agent
            .enter_turn(&key, incoming("first"), None)
            .await
            .expect("a free room takes the turn");
        let _ = Arc::clone(&agent)
            .run_turn_guarded(incoming("first"), None, cancel)
            .await;

        // The record is still there, waiting to be redispatched — and it
        // says the turn is over.
        assert!(
            agent.active_turns.lock().await.contains_key(&key),
            "the record survives the unwind, to be redispatched"
        );
        assert!(
            !agent.stop_turn(&key).await,
            "a panicked turn is finished, so nothing is running to stop"
        );
    }

    /// A tool whose task panics still owes the model a `tool_result`:
    /// the unpaired `tool_use` would make the next provider call in this
    /// session reject the whole history.
    #[tokio::test]
    async fn a_panicked_tool_leaves_a_paired_history() {
        struct PanicTool(crate::provider::ToolSpec);
        #[async_trait::async_trait]
        impl crate::tools::Tool for PanicTool {
            fn spec(&self) -> &crate::provider::ToolSpec {
                &self.0
            }
            async fn execute(&self, _: &serde_json::Value) -> anyhow::Result<String> {
                panic!("tool blew up")
            }
        }
        let config = crate::config::Config::parse_for_test(
            r#"
[anthropic]
api_key = "test"
"#,
        );
        let tools = Arc::new(crate::tools::ToolSet::new(
            vec![Box::new(PanicTool(crate::provider::ToolSpec {
                kind: crate::tools::ToolKind::Read,
                group: None,
                name: "panicker".into(),
                description: "Panics.".into(),
                input_schema: serde_json::json!({ "type": "object", "properties": {} }),
            }))],
            Vec::new(),
            &crate::config::Config::for_test(),
        ));
        let ((agent, _sent, _typing), log) = build_test_agent_with_tools(
            vec![
                tool_call("call-1", "panicker", serde_json::json!({})),
                reply("after the panic"),
            ],
            false,
            Some((config, tools)),
        );

        Arc::clone(&agent)
            .handle_message(incoming("go"))
            .await
            .unwrap();

        let calls = log.messages();
        assert_eq!(calls.len(), 2, "the turn continues after the panic");
        let result = calls[1]
            .iter()
            .flat_map(|m| m.parts.iter())
            .find_map(|p| match p {
                crate::provider::ContentPart::ToolResult {
                    tool_use_id,
                    content,
                } if tool_use_id == "call-1" => Some(content.clone()),
                _ => None,
            })
            .expect("the panicked call has a result");
        assert!(
            result.contains("panicked"),
            "the result says what happened: {result}"
        );
    }

    /// A message queued while the last allowed round runs is not swallowed
    /// by the round limit: it starts the next turn.
    #[tokio::test]
    async fn a_message_at_the_round_limit_starts_the_next_turn() {
        let gate = GateTool::new();
        let ((agent, sent, _typing), log) = build_test_agent_with_tools(
            vec![
                tool_call("call-1", "gate", serde_json::json!({})),
                reply("answered"),
            ],
            false,
            Some(gate.custom_with("[tools.tool_rounds]\nunattended = 1\n")),
        );

        let turn = tokio::spawn(Arc::clone(&agent).handle_message(incoming("first")));
        gate.wait_started().await;
        let mut late = incoming("late");
        late.id = "m2".to_string();
        Arc::clone(&agent).handle_message(late).await.unwrap();
        gate.release();
        turn.await.unwrap().unwrap();

        wait_until(|| bodies(&sent).contains(&"answered".to_string())).await;
        let calls = log.messages();
        assert!(mentions(calls.last().unwrap(), "late"));
    }

    /// The cron names the profile it runs under even when it is the
    /// room's own, and the room can still steer that turn.
    #[tokio::test]
    async fn a_cron_heartbeat_is_steered_by_the_room() {
        let gate = GateTool::new();
        let ((agent, _sent, _typing), log) = build_test_agent_with_tools(
            vec![
                tool_call("call-1", "gate", serde_json::json!({})),
                reply("done"),
            ],
            false,
            Some(gate.custom()),
        );

        let beat = {
            let agent = Arc::clone(&agent);
            tokio::spawn(async move {
                agent
                    .trigger(
                        "scan",
                        "look around",
                        "test-room",
                        Some(crate::config::DEFAULT_PROFILE_NAME),
                    )
                    .await
            })
        };
        gate.wait_started().await;
        let mut note = incoming("user note");
        note.id = "m2".to_string();
        Arc::clone(&agent).handle_message(note).await.unwrap();
        gate.release();
        beat.await.unwrap().unwrap();

        let calls = log.messages();
        assert_eq!(calls.len(), 2);
        assert!(mentions(&calls[1], "user note"));
    }

    /// A tool that had already finished when `!stop` arrived keeps its real
    /// result: telling the model a finished write never finished invites
    /// it to write again.
    #[tokio::test]
    async fn a_tool_finished_before_the_stop_keeps_its_result() {
        let gate = GateTool::new();
        let mut both = tool_call("call-1", "gate", serde_json::json!({}));
        both.tool_calls.push(crate::provider::ToolCall {
            id: "call-2".to_string(),
            name: "echo".to_string(),
            input: serde_json::json!({ "text": "ping" }),
        });
        let ((agent, _sent, _typing), log) =
            build_test_agent_with_tools(vec![both, reply("ok")], false, Some(gate.custom()));

        let turn = tokio::spawn(Arc::clone(&agent).handle_message(incoming("go")));
        gate.wait_started().await;
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let mut stop = incoming("!stop");
        stop.id = "m2".to_string();
        Arc::clone(&agent).handle_message(stop).await.unwrap();
        turn.await.unwrap().unwrap();
        let mut next = incoming("next");
        next.id = "m3".to_string();
        Arc::clone(&agent).handle_message(next).await.unwrap();

        let calls = log.messages();
        let result = calls
            .last()
            .unwrap()
            .iter()
            .flat_map(|m| m.parts.iter())
            .find_map(|p| match p {
                crate::provider::ContentPart::ToolResult {
                    tool_use_id,
                    content,
                } if tool_use_id == "call-2" => Some(content.clone()),
                _ => None,
            })
            .expect("call-2 has a result");
        assert_eq!(result, "ping");
    }

    #[test]
    fn reset_words_are_exact() {
        assert!(super::is_reset_word("!reset"));
        assert!(super::is_reset_word(" /RESET \n"));
        assert!(!super::is_reset_word("reset"));
        assert!(!super::is_reset_word("!reset please"));
    }

    /// `!reset` with nothing running starts the room's conversation over:
    /// the next turn sees none of what came before, nor the command.
    #[tokio::test]
    async fn reset_when_idle_starts_the_room_over() {
        let ((agent, sent, _typing), log) =
            build_test_agent_with_tools(vec![reply("a"), reply("b")], false, None);

        Arc::clone(&agent)
            .handle_message(incoming("old topic"))
            .await
            .unwrap();
        let mut reset = incoming("!reset");
        reset.id = "m2".to_string();
        Arc::clone(&agent).handle_message(reset).await.unwrap();
        let mut next = incoming("new topic");
        next.id = "m3".to_string();
        Arc::clone(&agent).handle_message(next).await.unwrap();

        assert_eq!(
            bodies(&sent),
            vec![
                "a".to_string(),
                "🔄 Session reset.".to_string(),
                "b".to_string()
            ]
        );
        let calls = log.messages();
        let last = calls.last().unwrap();
        assert!(!mentions(last, "old topic"));
        assert!(!mentions(last, "!reset"));
    }

    /// `!reset` mid-turn — a turn stuck in a loop — stops it and starts the
    /// room over once it has stopped.
    #[tokio::test]
    async fn reset_mid_turn_stops_and_starts_the_room_over() {
        let gate = GateTool::new();
        let ((agent, sent, _typing), log) = build_test_agent_with_tools(
            vec![
                tool_call("call-1", "gate", serde_json::json!({})),
                reply("fresh"),
            ],
            false,
            Some(gate.custom()),
        );

        let turn = tokio::spawn(Arc::clone(&agent).handle_message(incoming("loop forever")));
        gate.wait_started().await;
        let mut reset = incoming("!reset");
        reset.id = "m2".to_string();
        Arc::clone(&agent).handle_message(reset).await.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(10), turn)
            .await
            .expect("the reset turn ends without the gate opening")
            .unwrap()
            .unwrap();
        let mut next = incoming("new topic");
        next.id = "m3".to_string();
        Arc::clone(&agent).handle_message(next).await.unwrap();

        let sent = bodies(&sent);
        assert_eq!(
            sent[0], "🔄 Resetting the session…",
            "the immediate acknowledgement comes first: {sent:?}"
        );
        assert!(
            sent.contains(&"🔄 Session reset.".to_string()),
            "the reset is acknowledged: {sent:?}"
        );
        assert!(
            sent.contains(&"fresh".to_string()),
            "the fresh session answers: {sent:?}"
        );
        let calls = log.messages();
        assert_eq!(calls.len(), 2);
        assert!(!mentions(&calls[1], "loop forever"));
    }

    /// `!reset` while the turn is blocked in `provider.chat()` — the case
    /// #466 found untested. The reset is the riskier of the two mid-turn
    /// words: it closes the session as well as cancelling, and the turn it
    /// cancels is the one holding the hung call.
    #[tokio::test]
    async fn reset_during_the_provider_call() {
        let (provider, hanging) = crate::serve::StubProvider::new_hanging();
        let (agent, sent, _typing) = build_test_agent_with_provider(provider, None).0;
        let key = ("test-room".to_string(), None);

        let turn = tokio::spawn(Arc::clone(&agent).handle_message(incoming("investigate")));
        crate::serve::HangingChat::wait_for(&hanging.entered, 1, "the provider call").await;
        let old_session = agent.active_sessions.lock().await.get(&key).cloned();
        let mut reset = incoming("!reset");
        reset.id = "m2".to_string();
        Arc::clone(&agent).handle_message(reset).await.unwrap();
        // The hung call cannot answer for itself, so the room is
        // acknowledged at once (#463) — before the turn has unwound.
        wait_until(|| bodies(&sent).contains(&"🔄 Resetting the session…".to_string())).await;
        tokio::time::timeout(std::time::Duration::from_secs(10), turn)
            .await
            .expect("the reset turn ends")
            .unwrap()
            .unwrap();

        crate::serve::HangingChat::wait_for(&hanging.dropped, 1, "the call to be dropped").await;
        // Then the reset itself. The "stopped" reply can trail it: the
        // turn's unwind races the reset, and whichever lands second is
        // still honest — the turn did stop, and the room did reset.
        let sent = bodies(&sent);
        assert_eq!(
            sent[0], "🔄 Resetting the session…",
            "the immediate acknowledgement comes first: {sent:?}"
        );
        assert!(
            sent.contains(&"🔄 Session reset.".to_string()),
            "the reset is acknowledged: {sent:?}"
        );
        assert!(
            sent.len() <= 3 && !sent[1..].contains(&"fresh".to_string()),
            "nothing else lands in the room: {sent:?}"
        );
        // And the room really started over: a new session, not the one the
        // hung turn was running in.
        let new_session = agent.active_sessions.lock().await.get(&key).cloned();
        assert_ne!(new_session, old_session, "the room's session was closed");
    }

    /// `!reset` on a running turn (#463): the room is
    /// acknowledged at once — the hung call cannot answer for itself — and
    /// the reset reply still follows when the turn unwinds.
    #[tokio::test]
    async fn reset_while_a_turn_runs_is_acknowledged_at_once() {
        let (agent, sent, _typing) = agent_with_scripted_provider(Vec::new());
        let key = ("test-room".to_string(), None);

        assert!(agent.enter_turn(&key, incoming("a"), None).await.is_some());
        agent.reset_by_room(&key).await;
        // The ack is sent while the turn still holds the room, so it is
        // always first; the reset reply follows once the turn unwinds.
        assert_eq!(
            bodies(&sent)[0],
            "🔄 Resetting the session…",
            "the room is acknowledged before the turn unwinds"
        );

        agent.leave_and_redispatch(&key).await;
        assert_eq!(
            bodies(&sent),
            vec![
                "🔄 Resetting the session…".to_string(),
                "🔄 Session reset.".to_string()
            ],
            "the reset reply still follows when the turn leaves"
        );
    }

    /// A second `!reset` landing while the first is still under way —
    /// the turn has not yet unwound — is not acknowledged again: the room
    /// was already told that a reset is under way. This is the window the
    /// `acked_reset` flag exists for.
    ///
    /// The window is pinned structurally, not by racing two tasks: the
    /// first reset's ack send is held open on a gate (see `GateChannel`),
    /// so `reset_by_room` is still parked inside its own send — before
    /// its `leave_and_redispatch` — when the second `!reset` is
    /// delivered. That is the only way to get both resets onto the same
    /// still-held record deterministically; awaiting each call to
    /// completion, or even just spawning both without a gate, lets the
    /// first call's own `leave_and_redispatch` finish first and the
    /// second take the no-turn branch instead.
    #[tokio::test]
    async fn a_second_reset_while_one_is_under_way_is_not_acknowledged_twice() {
        let (provider, hanging) = crate::serve::StubProvider::new_hanging();
        let sent = Arc::new(Mutex::new(Vec::new()));
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let channel = GateChannel {
            sent: Arc::clone(&sent),
            entered: Arc::clone(&entered),
            release: Arc::clone(&release),
            first_gated: std::sync::atomic::AtomicBool::new(false),
        };
        let channels = crate::channel::Channels::new(
            vec![(
                "test".to_string(),
                Arc::new(channel) as Arc<dyn crate::channel::Channel>,
            )],
            std::collections::HashMap::new(),
        );
        let (config, tools) = (
            crate::config::Config::parse_for_test(
                r#"
[anthropic]
api_key = "test"
"#,
            ),
            Arc::new(crate::tools::ToolSet::new(
                vec![Box::new(crate::serve::EchoTool::new())],
                Vec::new(),
                &crate::config::Config::for_test(),
            )),
        );
        let dir = Box::leak(Box::new(tempfile::tempdir().unwrap()));
        let session_store = Arc::new(crate::session::SessionStore::new(
            dir.path().join("sessions"),
            "test",
            None,
        ));
        let agent = Arc::new(crate::agent::Agent::new(
            config,
            Arc::new(channels),
            Arc::new(crate::provider::registry::ProviderRegistry::for_test(
                &["anthropic"],
                Arc::new(provider),
            )),
            Arc::new(crate::workspace::Workspace::new(
                dir.path().join("workspace"),
                crate::config::DigestConfig::default(),
            )),
            Some(tools),
            Arc::clone(&session_store),
            None,
        ));
        let _key: ConversationKey = ("test-room".to_string(), None);

        let turn = tokio::spawn(Arc::clone(&agent).handle_message(incoming("investigate")));
        crate::serve::HangingChat::wait_for(&hanging.entered, 1, "the provider call").await;

        let mut reset1 = incoming("!reset");
        reset1.id = "m2".to_string();
        let mut reset2 = incoming("!reset");
        reset2.id = "m3".to_string();

        // The first reset's ack send parks on the gate, so it is still
        // inside `reset_by_room` — before its own `leave_and_redispatch`
        // — when the second reset lands on the same, still-held record.
        let r1 = tokio::spawn(Arc::clone(&agent).handle_message(reset1));
        entered.notified().await;
        let r2 = tokio::spawn(Arc::clone(&agent).handle_message(reset2));

        release.notify_one();
        r1.await.unwrap().unwrap();
        r2.await.unwrap().unwrap();

        let acks = bodies(&sent)
            .iter()
            .filter(|b| *b == "🔄 Resetting the session…")
            .count();
        assert_eq!(acks, 1, "the room is told once, not twice");

        tokio::time::timeout(std::time::Duration::from_secs(10), turn)
            .await
            .expect("the reset turn ends")
            .unwrap()
            .unwrap();
    }

    /// A turn that already finished is not wedged, so it is not
    /// acknowledged: `RESET_REPLY` alone follows, as with no turn at all.
    #[tokio::test]
    async fn a_reset_after_the_turn_finished_is_not_acknowledged() {
        let (agent, sent, _typing) = agent_with_scripted_provider(Vec::new());
        let key = ("test-room".to_string(), None);

        assert!(agent.enter_turn(&key, incoming("a"), None).await.is_some());
        agent.mark_turn_finished(&key).await;
        agent.reset_by_room(&key).await;
        agent.leave_and_redispatch(&key).await;
        assert_eq!(
            bodies(&sent),
            vec!["🔄 Session reset.".to_string()],
            "a finished turn is not told 'resetting' first"
        );
    }

    /// A message queued before `!reset` runs in the fresh session, not in
    /// the one being torn down: the reset happens as the turn leaves, and
    /// the queued message starts after it.
    #[tokio::test]
    async fn a_message_queued_before_the_reset_runs_in_the_new_session() {
        let gate = GateTool::new();
        let ((agent, sent, _typing), log) = build_test_agent_with_tools(
            vec![
                tool_call("call-1", "gate", serde_json::json!({})),
                reply("fresh answer"),
            ],
            false,
            Some(gate.custom()),
        );

        let turn = tokio::spawn(Arc::clone(&agent).handle_message(incoming("old topic")));
        gate.wait_started().await;
        let mut queued = incoming("queued note");
        queued.id = "m2".to_string();
        Arc::clone(&agent).handle_message(queued).await.unwrap();
        let mut reset = incoming("!reset");
        reset.id = "m3".to_string();
        Arc::clone(&agent).handle_message(reset).await.unwrap();
        gate.release();
        tokio::time::timeout(std::time::Duration::from_secs(10), turn)
            .await
            .expect("the reset turn ends")
            .unwrap()
            .unwrap();

        wait_until(|| bodies(&sent).contains(&"fresh answer".to_string())).await;
        let sent = bodies(&sent);
        assert!(
            sent.contains(&"🔄 Session reset.".to_string()),
            "the reset is acknowledged: {sent:?}"
        );
        let calls = log.messages();
        assert_eq!(calls.len(), 2, "one reset turn, one fresh turn");
        let fresh = &calls[1];
        assert!(
            mentions(fresh, "queued note"),
            "the queued message runs in the new session"
        );
        assert!(
            !mentions(fresh, "old topic"),
            "the new session carries none of the old history"
        );
    }

    /// A `!reset` that lands after the turn checked for one — while it is
    /// finishing — is still carried out when the turn leaves.
    #[tokio::test]
    async fn a_reset_arriving_as_the_turn_ends_still_resets() {
        let (agent, sent, _typing) = agent_with_scripted_provider(Vec::new());
        let key = ("test-room".to_string(), None);

        assert!(agent.enter_turn(&key, incoming("a"), None).await.is_some());
        agent.reset_by_room(&key).await;
        // The room was acknowledged at once (#463); the reset reply comes
        // as the turn leaves.
        agent.leave_and_redispatch(&key).await;

        assert_eq!(
            bodies(&sent),
            vec![
                "🔄 Resetting the session…".to_string(),
                "🔄 Session reset.".to_string()
            ]
        );
    }

    fn reply(text: &str) -> crate::provider::ChatResponse {
        crate::provider::ChatResponse {
            prompt_usage: None,
            text: Some(text.to_string()),
            tool_calls: Vec::new(),
            stop_reason: None,
        }
    }

    fn tool_call(id: &str, name: &str, input: serde_json::Value) -> crate::provider::ChatResponse {
        crate::provider::ChatResponse {
            prompt_usage: None,
            text: None,
            tool_calls: vec![crate::provider::ToolCall {
                id: id.to_string(),
                name: name.to_string(),
                input,
            }],
            stop_reason: None,
        }
    }

    fn mentions(messages: &[crate::provider::ChatMessage], needle: &str) -> bool {
        messages.iter().any(|m| {
            m.parts
                .iter()
                .any(|p| matches!(p, crate::provider::ContentPart::Text(t) if t.contains(needle)))
        })
    }

    fn bodies(sent: &Mutex<Vec<crate::channel::OutgoingMessage>>) -> Vec<String> {
        sent.lock()
            .unwrap()
            .iter()
            .map(|m| m.content.clone())
            .collect()
    }

    /// Poll `done` every 5 ms, failing after ten seconds.
    async fn wait_until(done: impl Fn() -> bool) {
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while !done() {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("timed out waiting for the condition");
    }

    /// A tool that holds its round open until the test releases it, so a
    /// test can act while a turn is provably inside a tool.
    #[derive(Clone)]
    struct GateTool {
        spec: crate::provider::ToolSpec,
        started: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
    }

    impl GateTool {
        fn new() -> Self {
            Self {
                spec: crate::provider::ToolSpec {
                    kind: crate::tools::ToolKind::Read,
                    group: None,
                    name: "gate".into(),
                    description: "Wait until released.".into(),
                    input_schema: serde_json::json!({ "type": "object", "properties": {} }),
                },
                started: Arc::new(tokio::sync::Notify::new()),
                release: Arc::new(tokio::sync::Notify::new()),
            }
        }

        /// The test agent's config and a tool set of `echo` plus this gate.
        fn custom(&self) -> (crate::config::Config, Arc<crate::tools::ToolSet>) {
            self.custom_with("")
        }

        /// Same, with `extra` appended to the config.
        fn custom_with(&self, extra: &str) -> (crate::config::Config, Arc<crate::tools::ToolSet>) {
            let config = crate::config::Config::parse_for_test(&format!(
                r#"
[anthropic]
api_key = "test"
{extra}"#
            ));
            let tools = Arc::new(crate::tools::ToolSet::new(
                vec![
                    Box::new(crate::serve::EchoTool::new()),
                    Box::new(self.clone()),
                ],
                Vec::new(),
                &crate::config::Config::for_test(),
            ));
            (config, tools)
        }

        async fn wait_started(&self) {
            tokio::time::timeout(std::time::Duration::from_secs(10), self.started.notified())
                .await
                .expect("the gate tool never started");
        }

        fn release(&self) {
            self.release.notify_one();
        }
    }

    #[async_trait::async_trait]
    impl crate::tools::Tool for GateTool {
        fn spec(&self) -> &crate::provider::ToolSpec {
            &self.spec
        }

        async fn execute(&self, _: &serde_json::Value) -> anyhow::Result<String> {
            self.started.notify_one();
            self.release.notified().await;
            Ok("released".into())
        }
    }

    /// `session_reset` starts the room over once the turn that called it
    /// has answered: the next message is the first of a new session, with
    /// none of the old history behind it. Asked for after a loop left
    /// twenty copies of one reply in a room's history, where they primed
    /// the next turn into the same loop across a restart.
    #[tokio::test]
    async fn session_reset_starts_the_room_over_after_the_turn() {
        use crate::provider::{ChatMessage, ContentPart};

        let reply = |text: &str| crate::provider::ChatResponse {
            prompt_usage: None,
            text: Some(text.to_string()),
            tool_calls: Vec::new(),
            stop_reason: None,
        };
        let config = crate::config::Config::parse_for_test(
            r#"
[anthropic]
api_key = "test"
"#,
        );
        let tools = Arc::new(crate::tools::ToolSet::new(
            vec![Box::new(
                crate::tools::session_tools::SessionResetTool::new(),
            )],
            Vec::new(),
            &crate::config::Config::for_test(),
        ));
        let ((agent, sent, _typing), log) = build_test_agent_with_tools(
            vec![
                reply("an old answer"),
                crate::provider::ChatResponse {
                    prompt_usage: None,
                    text: None,
                    tool_calls: vec![crate::provider::ToolCall {
                        id: "call-1".to_string(),
                        name: "session_reset".to_string(),
                        input: serde_json::json!({}),
                    }],
                    stop_reason: None,
                },
                reply("reset done"),
                reply("hello again"),
            ],
            false,
            Some((config, tools)),
        );

        Arc::clone(&agent)
            .handle_message(incoming("old topic"))
            .await
            .unwrap();
        Arc::clone(&agent)
            .handle_message(incoming("please reset"))
            .await
            .unwrap();
        Arc::clone(&agent)
            .handle_message(incoming("new topic"))
            .await
            .unwrap();

        let calls = log.messages();
        let mentions = |messages: &[ChatMessage], needle: &str| {
            messages.iter().any(|m| {
                m.parts
                    .iter()
                    .any(|p| matches!(p, ContentPart::Text(t) if t.contains(needle)))
            })
        };
        assert_eq!(calls.len(), 4);
        assert!(
            mentions(&calls[2], "old topic"),
            "the turn that asked for the reset still has its history"
        );
        assert!(mentions(&calls[3], "new topic"));
        assert!(
            !mentions(&calls[3], "old topic") && !mentions(&calls[3], "please reset"),
            "the next turn starts with none of the old session"
        );
        let bodies: Vec<String> = sent
            .lock()
            .unwrap()
            .iter()
            .map(|m| m.content.clone())
            .collect();
        assert!(
            bodies.contains(&"reset done".to_string()),
            "the turn that reset still answers"
        );
    }

    /// FIX 2: typing restarts after a mid-turn send (more of the turn is
    /// still coming) but must not restart after the turn's *last* send.
    /// On Discord that restart would strand the ~10s indicator with
    /// nothing left in the turn to clear it — see the doc on
    /// `send_turn_message`.
    ///
    /// `typing_started_after` records, for every restart, how many
    /// messages `sent` held at that moment: one entry for
    /// `handle_message`'s own start-of-turn call (before anything is
    /// sent, so `0`), one for the mid-turn send that follows the first,
    /// tool-calling round (so `1`) — and, if the old unconditional
    /// restart ever came back, a trailing `2` for the final send. The
    /// exact sequence `[0, 1]` is the pin.
    #[tokio::test]
    async fn typing_is_not_restarted_after_the_turns_last_send() {
        let (agent, _sent, typing) = agent_with_scripted_provider(vec![
            crate::provider::ChatResponse {
                prompt_usage: None,
                text: Some("調べます".to_string()),
                tool_calls: vec![crate::provider::ToolCall {
                    id: "call-1".to_string(),
                    name: "echo".to_string(),
                    input: serde_json::json!({ "text": "ping" }),
                }],
                stop_reason: None,
            },
            crate::provider::ChatResponse {
                prompt_usage: None,
                text: Some("見つかりました".to_string()),
                tool_calls: Vec::new(),
                stop_reason: None,
            },
        ]);

        agent.handle_message(incoming("なぜ遅い")).await.unwrap();

        assert_eq!(*typing.lock().unwrap(), vec![0, 1]);
    }

    /// Task 2 の本題: `invalidate_system_prompts` はスナップショット全消去
    /// とピン留めキャッシュ全クリアの *両方* を行う。スナップショットだけ
    /// 消えてもピンが古いままなら編集は反映されず、ピンだけ消えてもスナッ
    /// プショットが古いままなら反映されない。両方消えて初めて、ディスク上
    /// の編集がプロンプトに現れる。
    #[tokio::test]
    async fn invalidate_system_prompts_clears_snapshots_and_pins() {
        let (agent, _sent, _typing) = agent_with_scripted_provider(vec![]);
        let workspace = Arc::clone(&agent.workspace);
        let dir = workspace.dir().to_path_buf();
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("AGENTS.md"), "first content.\n").unwrap();

        let key: crate::session::ConversationKey = ("test-room".to_string(), None);
        let first = agent
            .get_system_prompt(&key, "default")
            .await
            .expect("AGENTS.md exists, so the prompt is non-empty");
        assert!(first.contains("first content."), "{first}");

        // pin とスナップショットの両方が v1 を保持している状態で編集する
        std::fs::write(dir.join("AGENTS.md"), "second content.\n").unwrap();
        let pinned = agent
            .get_system_prompt(&key, "default")
            .await
            .expect("pinned prompt");
        assert!(
            pinned.contains("first content."),
            "ピンとスナップショット中は編集が反映されない"
        );
        assert!(!pinned.contains("second content."));

        agent.invalidate_system_prompts().await;

        let refreshed = agent
            .get_system_prompt(&key, "default")
            .await
            .expect("rebuilt prompt");
        assert!(
            refreshed.contains("second content."),
            "両方のキャッシュが消えた後は編集が反映される"
        );
    }
}
