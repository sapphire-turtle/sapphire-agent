//! One agent turn for a device holding `voice/subscribe`: a timer or
//! heartbeat push, or one utterance of a conversation the device is
//! holding. Either way the reply is spoken down the subscription, between
//! a `thinking` and a `push_done`.

use std::sync::Arc;

use jiff::Timestamp;
use tokio::sync::mpsc;
use tracing::{error, warn};

use super::{
    ServeState, TurnHost, VoicePipelineLookup, VoicePushError, resolve_voice_pipeline, run_llm_turn,
};
use crate::ambient::converse::tracker::SpeakerLabel;
use crate::provider::{ChatMessage, ContentPart, Role, UserInputKind};
use crate::tools::avatar_tools::{AvatarSink, AvatarTurn};
use crate::tools::device_tools::DeviceTurn;
use crate::voice::VoicePushItem;

/// One stretch of speech and who said it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Heard {
    pub text: String,
    pub speaker: SpeakerLabel,
}

/// How the conversation a first utterance opens was started.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConversationStart {
    /// A wake name was heard: the agent is told so and may decline.
    Name,
    /// The person started it on the device (a touch, a button).
    Device,
}

/// What a device turn answers.
pub(crate) enum TurnInput {
    /// Speech the device heard while conversing: one utterance, or
    /// several that queued behind a running turn, in arrival order.
    Utterance {
        segments: Vec<Heard>,
        /// `Some` on the first utterance of a conversation, saying how it
        /// was opened.
        start: Option<ConversationStart>,
    },
    /// A server-initiated line (timer, heartbeat).
    Push {
        /// Echoed in the `Start` event so the device can label it.
        task_name: Option<String>,
        user_text: String,
        /// The session profile the task declares: the turn runs under it,
        /// unattended. `None` runs on the device session's own profile.
        task_profile: Option<String>,
    },
}

/// How a device turn went, for the conversation tracker.
#[derive(Debug)]
pub(crate) struct DeviceTurnOutcome {
    /// Samples of reply audio sent to the device.
    pub reply_samples: usize,
    /// When the first `AudioChunk` was sent; `None` with no audio.
    pub first_chunk_at: Option<Timestamp>,
    /// The agent called `end_conversation`.
    pub end_requested: bool,
}

/// The note that leads the first utterance of a conversation.
const WOKEN_NOTE: &str = "[you were woken by name on a desk device that hears everything \
                          nearby; if this was not meant for you, reply with nothing or call \
                          end_conversation]";

/// The note that leads the first utterance of a conversation the person
/// started on the device itself.
const DEVICE_NOTE: &str = "[the person started this conversation on the desk device itself \
                           (a touch or a button), so it is meant for you]";

/// How a speaker reads in the `[speaker: …]` line.
fn speaker_label(speaker: &SpeakerLabel) -> String {
    match speaker {
        SpeakerLabel::Registered { name, score } => format!("{name} ({score:.2})"),
        SpeakerLabel::Unregistered { id } => format!("unregistered voice {id}"),
        SpeakerLabel::Unattributed => "unattributed".to_string(),
    }
}

/// The user message of an utterance turn.
fn utterance_body(segments: &[Heard], start: Option<ConversationStart>) -> String {
    let mut lines: Vec<String> = Vec::new();
    match start {
        Some(ConversationStart::Name) => lines.push(WOKEN_NOTE.to_string()),
        Some(ConversationStart::Device) => lines.push(DEVICE_NOTE.to_string()),
        None => {}
    }
    // A `[speaker: …]` line wherever the speaker changes; consecutive
    // segments of one speaker share it.
    let mut current: Option<String> = None;
    for heard in segments {
        let label = speaker_label(&heard.speaker);
        if current.as_ref() != Some(&label) {
            lines.push(format!("[speaker: {label}]"));
            current = Some(label);
        }
        lines.push(heard.text.clone());
    }
    lines.join("\n")
}

/// Sends the avatar's expressions to the device; the device declares
/// expressions only, so actions and poses are never offered and go nowhere.
struct DeviceAvatarSink {
    tx: mpsc::Sender<VoicePushItem>,
}

#[async_trait::async_trait]
impl AvatarSink for DeviceAvatarSink {
    async fn expression(&self, name: &str, intensity: f32) {
        let _ = self
            .tx
            .send(VoicePushItem::Expression {
                name: name.to_string(),
                intensity,
            })
            .await;
    }

    async fn action(&self, _name: &str) {}

    async fn pose(&self, _name: &str) {}
}

/// The host of a device turn: no progress to show, the device's face, and
/// — on a conversation turn — the conversation.
struct DeviceHost {
    avatar: Option<Arc<AvatarTurn>>,
    device_turn: Option<Arc<DeviceTurn>>,
    /// The profile a pushed task declares, which the turn runs under.
    task_profile: Option<String>,
}

#[async_trait::async_trait]
impl TurnHost for DeviceHost {
    async fn tool_start(&self, _id: &str, _name: &str, _input: &serde_json::Value) {}
    async fn tool_end(&self, _id: &str, _name: &str) {}
    async fn turn_error(&self, _message: &str) {}

    fn origin(&self) -> crate::tools::policy::Origin {
        crate::tools::policy::Origin::Unattended {
            session_profile: self
                .task_profile
                .clone()
                .unwrap_or_else(|| "default".into()),
        }
    }

    fn session_profile_override(&self) -> Option<String> {
        self.task_profile.clone()
    }

    fn avatar(&self) -> Option<Arc<AvatarTurn>> {
        self.avatar.clone()
    }

    fn device_turn(&self) -> Option<Arc<DeviceTurn>> {
        self.device_turn.clone()
    }
}

/// Send `Error(msg)` then `Done`, and hand `msg` back as the error.
async fn fail(tx: &mpsc::Sender<VoicePushItem>, msg: String) -> VoicePushError {
    let _ = tx.send(VoicePushItem::Error(msg.clone())).await;
    let _ = tx.send(VoicePushItem::Done).await;
    VoicePushError::Other(msg)
}

/// Run one turn for `device_id` against its device-default session and
/// speak the reply down its `voice/subscribe` stream.
///
/// The device supplied its `session_profile` when it subscribed; that value
/// is the authoritative reverse index, so the caller never duplicates it.
pub(crate) async fn run_device_turn(
    state: Arc<ServeState>,
    device_id: String,
    input: TurnInput,
) -> Result<DeviceTurnOutcome, VoicePushError> {
    // Look up the subscription up front — if the device is offline,
    // surface that without burning an LLM call.
    let (session_profile, push_tx, converse, caps) = {
        let subs = state.voice_subscribers.lock().await;
        match subs.get(&device_id) {
            Some(sub) => (
                sub.session_profile.clone(),
                sub.tx.clone(),
                sub.converse,
                sub.avatar.clone(),
            ),
            None => return Err(VoicePushError::Offline),
        }
    };
    if state.config.session_profile(&session_profile).is_none() {
        return Err(VoicePushError::NotConfigured);
    }

    // Resolve / lazily-create the device-default session for this
    // `(device_id, session_profile)` pair under that profile's memory
    // namespace, then pin the session_profile so `resolve_voice_pipeline`
    // and `run_llm_turn` find the right config. See #122.
    let namespace = state
        .config
        .namespace_for_session_profile(&session_profile)
        .to_string();
    let session_id = state
        .device_default_session_store
        .find_or_create_for_device(
            &device_id,
            &session_profile,
            &namespace,
            state.config.day_boundary_hour,
        )
        .map_err(|e| VoicePushError::Other(format!("device-default lookup: {e}")))?;
    state
        .pin_session_profile(&session_id, Some(&session_profile), "")
        .await;

    let pipeline = match resolve_voice_pipeline(&state, &session_id).await {
        Ok(p) => p,
        Err(VoicePipelineLookup::NoVoice) => return Err(VoicePushError::NoVoice),
        Err(VoicePipelineLookup::NotConfigured) => return Err(VoicePushError::NotConfigured),
    };
    let voice_registry = state.voice.as_ref().ok_or(VoicePushError::NoVoice)?.clone();
    let tts = voice_registry.tts(&pipeline.tts_provider).ok_or_else(|| {
        VoicePushError::Other(format!(
            "tts_provider '{}' not instantiated",
            pipeline.tts_provider
        ))
    })?;

    let is_push = matches!(input, TurnInput::Push { .. });
    let (user_msg, device_turn, task_profile) = match input {
        TurnInput::Push {
            task_name,
            user_text,
            task_profile,
        } => {
            // Notify the device that a push is starting so it can mute
            // the mic before the first audio chunk lands.
            let _ = push_tx.send(VoicePushItem::Start { task: task_name }).await;
            // Synthesised by the timer pipeline, not authored by a human,
            // so no input modality applies.
            let msg = ChatMessage {
                role: Role::User,
                parts: vec![ContentPart::Text(user_text)],
                input_kind: None,
                user_id: None,
            };
            (msg, None, task_profile)
        }
        TurnInput::Utterance { segments, start } => {
            let body = utterance_body(&segments, start);
            let msg = ChatMessage {
                role: Role::User,
                parts: vec![ContentPart::Text(body)],
                input_kind: Some(UserInputKind::Voice),
                user_id: None,
            };
            (msg, converse.then(DeviceTurn::new), None)
        }
    };
    let _ = push_tx.send(VoicePushItem::Thinking).await;

    // The device's face: expressions only, whatever else it declared.
    let avatar = caps.map(|caps| {
        let caps = sapphire_agent_core::AvatarCaps {
            actions: Vec::new(),
            poses: Vec::new(),
            ..caps
        };
        AvatarTurn::new(
            caps,
            Arc::new(DeviceAvatarSink {
                tx: push_tx.clone(),
            }),
        )
    });
    let host: Arc<dyn TurnHost> = Arc::new(DeviceHost {
        avatar,
        device_turn: device_turn.clone(),
        task_profile,
    });

    let outcome = run_llm_turn(
        Arc::clone(&state),
        session_id,
        user_msg,
        host,
        Some(crate::timer::TimerOrigin::Voice {
            device_id: device_id.clone(),
        }),
    )
    .await;
    let end_requested = device_turn.as_ref().is_some_and(|t| t.end_requested());
    let reply_text = match outcome.text {
        Some(t) if !t.trim().is_empty() => t,
        // Speech the agent chose not to answer is a valid turn: nothing
        // to say, nothing to speak.
        Some(_) if !is_push => {
            let _ = push_tx.send(VoicePushItem::Done).await;
            return Ok(DeviceTurnOutcome {
                reply_samples: 0,
                first_chunk_at: None,
                end_requested,
            });
        }
        // A push exists to say something, so silence there is a failure.
        _ => return Err(fail(&push_tx, "LLM turn produced no text".to_string()).await),
    };
    let _ = push_tx
        .send(VoicePushItem::AssistantText(reply_text.clone()))
        .await;

    // TTS: stream chunks to the subscriber as soon as they're synthesised.
    let (pcm_tx, mut pcm_rx) = mpsc::channel::<Vec<i16>>(32);
    let synth_handle =
        tokio::spawn(async move { tts.synthesize_stream(&reply_text, pcm_tx).await });
    let mut reply_samples = 0usize;
    let mut first_chunk_at = None;
    while let Some(chunk) = pcm_rx.recv().await {
        let samples = chunk.len();
        if push_tx
            .send(VoicePushItem::AudioChunk(chunk))
            .await
            .is_err()
        {
            // Device disconnected mid-stream; abort the synth task.
            synth_handle.abort();
            return Err(VoicePushError::Offline);
        }
        first_chunk_at.get_or_insert_with(Timestamp::now);
        reply_samples += samples;
    }
    match synth_handle.await {
        Ok(Ok(())) if first_chunk_at.is_none() => {
            let msg = format!("TTS provider '{}' produced no audio", pipeline.tts_provider);
            warn!("{msg}");
            return Err(fail(&push_tx, msg).await);
        }
        Ok(Ok(())) => {}
        Ok(Err(e)) => {
            let msg = format!("TTS synthesis failed: {e:#}");
            error!("{msg}");
            return Err(fail(&push_tx, msg).await);
        }
        Err(join_err) => {
            let msg = format!("TTS task panicked: {join_err}");
            error!("{msg}");
            return Err(fail(&push_tx, msg).await);
        }
    }

    let _ = push_tx.send(VoicePushItem::Done).await;
    Ok(DeviceTurnOutcome {
        reply_samples,
        first_chunk_at,
        end_requested,
    })
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::provider::{ChatResponse, ContentPart, Role, ToolCall};
    use crate::serve::{ChatLog, ServeState, StubProvider, VoiceSubscriber};
    use crate::voice::VoicePushItem;
    use serde_json::json;
    use tokio::sync::mpsc;

    const DEVICE: &str = "desk-1";

    pub(in crate::serve) fn reply(text: &str) -> ChatResponse {
        ChatResponse {
            prompt_usage: None,
            text: Some(text.to_string()),
            tool_calls: Vec::new(),
            stop_reason: None,
        }
    }

    fn silent() -> ChatResponse {
        ChatResponse {
            prompt_usage: None,
            text: None,
            tool_calls: Vec::new(),
            stop_reason: None,
        }
    }

    fn call(name: &str, input: serde_json::Value) -> ChatResponse {
        ChatResponse {
            prompt_usage: None,
            text: None,
            tool_calls: vec![ToolCall {
                id: "c1".into(),
                name: name.into(),
                input,
            }],
            stop_reason: None,
        }
    }

    /// A state whose `developer` room profile has a mock voice pipeline
    /// (60 ms of tone per reply, three 20 ms chunks) and whose tool set
    /// carries the avatar and device tools.
    fn voice_state(responses: Vec<ChatResponse>) -> (Arc<ServeState>, ChatLog) {
        voice_state_with(responses, |_| {})
    }

    /// [`voice_state`] with a further tweak to the config.
    pub(in crate::serve) fn voice_state_with(
        responses: Vec<ChatResponse>,
        tweak: impl FnOnce(&mut crate::config::Config),
    ) -> (Arc<ServeState>, ChatLog) {
        let provider = StubProvider::new(responses);
        let log = provider.call_log();
        let mut state = ServeState::build_for_test_with_config(
            false,
            provider,
            crate::config::ToolRounds::default(),
            0,
            |config| {
                config.stt_providers.insert(
                    "mock".into(),
                    crate::config::SttProviderConfig::Mock {
                        transcript: "unused".into(),
                    },
                );
                config.tts_providers.insert(
                    "mock".into(),
                    crate::config::TtsProviderConfig::Mock {
                        duration_ms: 60,
                        frequency_hz: 440,
                    },
                );
                config.voice_pipelines.insert(
                    "mock".into(),
                    crate::config::VoicePipelineConfig {
                        stt_provider: "mock".into(),
                        tts_provider: "mock".into(),
                        language: None,
                        capture_max_ms: 30_000,
                    },
                );
                config
                    .session_profiles
                    .get_mut("developer")
                    .unwrap()
                    .voice_pipeline = Some("mock".into());
                tweak(config);
            },
        );
        let s = Arc::get_mut(&mut state).expect("a fresh state has one owner");
        s.voice = Some(Arc::new(
            crate::voice::VoiceProviders::from_config(&s.config).unwrap(),
        ));
        s.tools = Arc::new(crate::tools::ToolSet::new(
            vec![
                Box::new(crate::tools::avatar_tools::SetExpressionTool),
                Box::new(crate::tools::avatar_tools::PlayActionTool),
                Box::new(crate::tools::avatar_tools::SetPoseTool),
                Box::new(crate::tools::device_tools::EndConversationTool),
            ],
            Vec::new(),
            &s.config,
        ));
        (state, log)
    }

    async fn subscribe(
        state: &ServeState,
        converse: bool,
        avatar: Option<sapphire_agent_core::AvatarCaps>,
    ) -> mpsc::Receiver<VoicePushItem> {
        let (tx, rx) = mpsc::channel(256);
        state.voice_subscribers.lock().await.insert(
            DEVICE.into(),
            VoiceSubscriber {
                session_profile: "developer".into(),
                tx,
                converse,
                avatar,
            },
        );
        rx
    }

    fn caps() -> sapphire_agent_core::AvatarCaps {
        sapphire_agent_core::AvatarCaps {
            expressions: vec!["neutral".into(), "happy".into()],
            actions: vec!["wave".into()],
            poses: vec!["arms".into()],
        }
    }

    /// Every item the device has received so far, one short label each.
    fn drain(rx: &mut mpsc::Receiver<VoicePushItem>) -> Vec<String> {
        let mut out = Vec::new();
        while let Ok(item) = rx.try_recv() {
            out.push(match item {
                VoicePushItem::Start { task } => format!("start {task:?}"),
                VoicePushItem::AssistantText(t) => format!("text {t}"),
                VoicePushItem::AudioChunk(_) => "audio".into(),
                VoicePushItem::Done => "done".into(),
                VoicePushItem::Error(e) => format!("error {e}"),
                VoicePushItem::ConversationStarted => "conversation_started".into(),
                VoicePushItem::ConversationEnded => "conversation_ended".into(),
                VoicePushItem::Wake => "wake".into(),
                VoicePushItem::Thinking => "thinking".into(),
                VoicePushItem::Expression { name, intensity } => {
                    format!("expression {name} {intensity}")
                }
            });
        }
        out
    }

    fn utterance(text: &str, conversation_start: bool) -> TurnInput {
        TurnInput::Utterance {
            segments: vec![Heard {
                text: text.into(),
                speaker: SpeakerLabel::Registered {
                    name: "me".into(),
                    score: 0.9,
                },
            }],
            start: conversation_start.then_some(ConversationStart::Name),
        }
    }

    fn push(text: &str) -> TurnInput {
        TurnInput::Push {
            task_name: Some("morning".into()),
            user_text: text.into(),
            task_profile: None,
        }
    }

    /// The text of the last user message the first provider call saw.
    fn last_user_text(log: &ChatLog) -> String {
        let messages = log.messages();
        let first = messages.first().expect("the provider was called");
        let msg = first
            .iter()
            .rev()
            .find(|m| m.role == Role::User)
            .expect("a user message");
        match msg.parts.first() {
            Some(ContentPart::Text(t)) => t.clone(),
            other => panic!("unexpected first part {other:?}"),
        }
    }

    /// A pushed task that declares a profile runs under it, unattended;
    /// everything else runs on the device session's own.
    #[test]
    fn a_push_runs_under_the_profile_its_task_declares() {
        use crate::tools::policy::Origin;
        let host = |task_profile: Option<&str>| DeviceHost {
            avatar: None,
            device_turn: None,
            task_profile: task_profile.map(Into::into),
        };
        let declared = host(Some("night"));
        assert_eq!(
            declared.session_profile_override().as_deref(),
            Some("night")
        );
        assert_eq!(
            declared.origin(),
            Origin::Unattended {
                session_profile: "night".into()
            }
        );
        assert_eq!(host(None).session_profile_override(), None);
    }

    #[tokio::test]
    async fn an_offline_device_is_reported_without_calling_the_agent() {
        let (state, log) = voice_state(vec![reply("hi")]);
        let err = run_device_turn(state, DEVICE.into(), push("wake up"))
            .await
            .unwrap_err();
        assert!(matches!(err, VoicePushError::Offline));
        assert!(log.calls().is_empty());
    }

    #[tokio::test]
    async fn a_push_sends_start_thinking_audio_done() {
        let (state, _log) = voice_state(vec![reply("good morning")]);
        let mut rx = subscribe(&state, false, None).await;
        let outcome = run_device_turn(Arc::clone(&state), DEVICE.into(), push("wake up"))
            .await
            .unwrap_or_else(|_| panic!("push failed"));
        assert_eq!(
            drain(&mut rx),
            [
                "start Some(\"morning\")",
                "thinking",
                "text good morning",
                "audio",
                "audio",
                "audio",
                "done"
            ]
        );
        assert_eq!(outcome.reply_samples, 960);
        assert!(outcome.first_chunk_at.is_some());
        assert!(!outcome.end_requested);
    }

    #[tokio::test]
    async fn an_empty_push_reply_is_still_an_error() {
        let (state, _log) = voice_state(vec![silent()]);
        let mut rx = subscribe(&state, false, None).await;
        let err = run_device_turn(Arc::clone(&state), DEVICE.into(), push("wake up"))
            .await
            .unwrap_err();
        assert!(matches!(err, VoicePushError::Other(_)));
        let events = drain(&mut rx);
        assert_eq!(
            events.first().map(String::as_str),
            Some("start Some(\"morning\")")
        );
        assert!(events.iter().any(|e| e.starts_with("error ")), "{events:?}");
        assert_eq!(events.last().map(String::as_str), Some("done"));
    }

    #[tokio::test]
    async fn a_push_through_the_old_entry_point_still_streams() {
        let (state, _log) = voice_state(vec![reply("tick")]);
        let mut rx = subscribe(&state, false, None).await;
        assert!(
            crate::serve::push_voice_text_to_subscriber(
                Arc::clone(&state),
                DEVICE.into(),
                None,
                "timer fired".into(),
                None,
            )
            .await
            .is_ok()
        );
        let events = drain(&mut rx);
        assert_eq!(events[..2], ["start None", "thinking"]);
        assert_eq!(events.last().map(String::as_str), Some("done"));
    }

    #[tokio::test]
    async fn an_utterance_is_labelled_with_its_speaker() {
        let (state, log) = voice_state(vec![reply("hello")]);
        let mut rx = subscribe(&state, true, None).await;
        run_device_turn(
            Arc::clone(&state),
            DEVICE.into(),
            utterance("hi there", false),
        )
        .await
        .unwrap_or_else(|_| panic!("turn failed"));
        assert_eq!(
            last_user_text(&log),
            "[voice input]\n[speaker: me (0.90)]\nhi there"
        );
        let events = drain(&mut rx);
        assert_eq!(events.first().map(String::as_str), Some("thinking"));
        assert!(!events.iter().any(|e| e.starts_with("start")), "{events:?}");
        assert_eq!(events.last().map(String::as_str), Some("done"));
    }

    #[test]
    fn every_speaker_label_reads_as_specified() {
        assert_eq!(
            speaker_label(&SpeakerLabel::Registered {
                name: "tanaka-san".into(),
                score: 0.82
            }),
            "tanaka-san (0.82)"
        );
        assert_eq!(
            speaker_label(&SpeakerLabel::Unregistered { id: "v7".into() }),
            "unregistered voice v7"
        );
        assert_eq!(speaker_label(&SpeakerLabel::Unattributed), "unattributed");
    }

    #[tokio::test]
    async fn the_first_utterance_of_a_conversation_carries_the_note() {
        let (state, log) = voice_state(vec![reply("yes?")]);
        let _rx = subscribe(&state, true, None).await;
        run_device_turn(Arc::clone(&state), DEVICE.into(), utterance("hey", true))
            .await
            .unwrap_or_else(|_| panic!("turn failed"));
        assert_eq!(
            last_user_text(&log),
            "[voice input]\n[you were woken by name on a desk device that hears everything \
             nearby; if this was not meant for you, reply with nothing or call \
             end_conversation]\n[speaker: me (0.90)]\nhey"
        );
    }

    #[tokio::test]
    async fn a_device_started_conversation_carries_the_device_note() {
        let (state, log) = voice_state(vec![reply("yes?")]);
        let _rx = subscribe(&state, true, None).await;
        let input = TurnInput::Utterance {
            segments: vec![Heard {
                text: "hey".into(),
                speaker: SpeakerLabel::Unattributed,
            }],
            start: Some(ConversationStart::Device),
        };
        run_device_turn(Arc::clone(&state), DEVICE.into(), input)
            .await
            .unwrap_or_else(|_| panic!("turn failed"));
        let text = last_user_text(&log);
        assert!(!text.contains(WOKEN_NOTE), "{text}");
        assert_eq!(
            text,
            format!("[voice input]\n{DEVICE_NOTE}\n[speaker: unattributed]\nhey")
        );
    }

    #[test]
    fn a_merged_utterance_labels_each_change_of_speaker() {
        let seg = |text: &str, name: &str| Heard {
            text: text.into(),
            speaker: SpeakerLabel::Registered {
                name: name.into(),
                score: 0.9,
            },
        };
        let body = utterance_body(
            &[
                seg("a", "alice"),
                seg("b", "bob"),
                seg("c", "bob"),
                seg("d", "alice"),
            ],
            None,
        );
        assert_eq!(
            body,
            "[speaker: alice (0.90)]\na\n\
             [speaker: bob (0.90)]\nb\nc\n\
             [speaker: alice (0.90)]\nd"
        );
    }

    #[tokio::test]
    async fn an_empty_utterance_reply_sends_only_thinking_and_done() {
        let (state, _log) = voice_state(vec![silent()]);
        let mut rx = subscribe(&state, true, None).await;
        let outcome = run_device_turn(Arc::clone(&state), DEVICE.into(), utterance("mm", false))
            .await
            .unwrap_or_else(|_| panic!("an empty reply is valid"));
        assert_eq!(drain(&mut rx), ["thinking", "done"]);
        assert_eq!(outcome.reply_samples, 0);
        assert!(outcome.first_chunk_at.is_none());
    }

    #[tokio::test]
    async fn set_expression_reaches_the_device_as_an_expression_event() {
        let (state, _log) = voice_state(vec![
            call("set_expression", json!({"expression": "happy"})),
            reply("yay"),
        ]);
        let mut rx = subscribe(&state, true, Some(caps())).await;
        run_device_turn(Arc::clone(&state), DEVICE.into(), utterance("hi", false))
            .await
            .unwrap_or_else(|_| panic!("turn failed"));
        let events = drain(&mut rx);
        assert_eq!(events[..2], ["thinking", "expression happy 1"]);
    }

    #[tokio::test]
    async fn a_device_turn_offers_expressions_only() {
        let (state, log) = voice_state(vec![reply("hi")]);
        let _rx = subscribe(&state, true, Some(caps())).await;
        run_device_turn(Arc::clone(&state), DEVICE.into(), utterance("hi", false))
            .await
            .unwrap_or_else(|_| panic!("turn failed"));
        let tools = &log.calls()[0].1;
        assert!(tools.iter().any(|t| t == "set_expression"), "{tools:?}");
        assert!(!tools.iter().any(|t| t == "play_action"), "{tools:?}");
        assert!(!tools.iter().any(|t| t == "set_pose"), "{tools:?}");
    }

    #[tokio::test]
    async fn without_caps_no_avatar_tool_is_offered() {
        let (state, log) = voice_state(vec![reply("hi")]);
        let _rx = subscribe(&state, true, None).await;
        run_device_turn(Arc::clone(&state), DEVICE.into(), utterance("hi", false))
            .await
            .unwrap_or_else(|_| panic!("turn failed"));
        let tools = &log.calls()[0].1;
        assert!(
            !tools
                .iter()
                .any(|t| crate::tools::avatar_tools::is_avatar_tool(t)),
            "{tools:?}"
        );
    }

    #[tokio::test]
    async fn end_conversation_is_offered_only_on_converse_utterance_turns() {
        let (state, log) = voice_state(vec![reply("a"), reply("b"), reply("c")]);
        let _rx = subscribe(&state, true, None).await;
        run_device_turn(Arc::clone(&state), DEVICE.into(), push("tick"))
            .await
            .unwrap_or_else(|_| panic!("push failed"));
        run_device_turn(Arc::clone(&state), DEVICE.into(), utterance("hi", false))
            .await
            .unwrap_or_else(|_| panic!("turn failed"));
        // A plain satellite (no `converse`) never gets it, even for speech.
        let _rx = subscribe(&state, false, None).await;
        run_device_turn(Arc::clone(&state), DEVICE.into(), utterance("hi", false))
            .await
            .unwrap_or_else(|_| panic!("turn failed"));
        let offered: Vec<bool> = log
            .calls()
            .iter()
            .map(|(_, tools)| tools.iter().any(|t| t == "end_conversation"))
            .collect();
        assert_eq!(offered, [false, true, false]);
    }

    #[tokio::test]
    async fn end_conversation_sets_end_requested() {
        let (state, _log) = voice_state(vec![call("end_conversation", json!({})), silent()]);
        let mut rx = subscribe(&state, true, None).await;
        let outcome = run_device_turn(Arc::clone(&state), DEVICE.into(), utterance("bye", false))
            .await
            .unwrap_or_else(|_| panic!("turn failed"));
        assert!(outcome.end_requested);
        assert_eq!(drain(&mut rx), ["thinking", "done"]);
    }
}
