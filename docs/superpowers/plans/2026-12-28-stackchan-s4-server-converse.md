# StackChan stage 1 — server-side wake word and live conversation (ambient S4) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** A device that streams live ambient segments and holds `voice/subscribe` can be woken by name, converse in its device-default session without repeating the name, see expressions, end or interrupt the conversation, and receive timer/heartbeat speech through the same per-device turn queue.

**Architecture:** The ambient worker stays the only consumer of `/audio/ingest`; it now drains live segments ahead of replayed ones and forwards every live transcript (with its speaker) to a new `ConverseHub` in `serve`. The hub owns one pure `ConversationTracker` per device (Idle/Conversing, wake/end matching, idle timeout, echo window) and one serial turn queue per device; a generalised device-turn runner (refactored from `push_voice_text_to_subscriber`) runs each turn with a `TurnHost` that offers `set_expression` and `end_conversation` and streams the reply down `voice/subscribe`.

**Tech Stack:** Rust 2024, tokio, axum SSE, existing `run_llm_turn` / `TurnHost` / avatar-tool gating, `chrono`.

**Spec:** `docs/superpowers/specs/2026-12-28-stackchan-satellite-design.md` — sections "Server changes (ambient S4)" §1–§6. §7 (face parts), §8 (photos) and §9 (people) are other stages and are **not** in this plan.

## Global Constraints

- Wake detection and conversation input use `live=1` segments only; `live=0` is recorded only (`ambient::router::route` keeps that property and its tests).
- Only a device holding a `voice/subscribe` stream that declared `converse: true` can converse; with `wake_names` empty or `[ambient.converse]` absent every device stays `Idle`.
- One agent turn at a time per device. Utterances during a turn queue and go to the next turn as one utterance, joined by `\n` in arrival order; the running turn is not cancelled. Pushes queue behind conversation turns and vice versa.
- The device always gets `thinking` … `push_done` in pairs; no second `thinking` before `push_done`.
- Defaults: `end_phrases = ["おしまい"]`, `idle_timeout_secs = 20`, `wake_names = []`.
- A name-only wake does not call the agent: it sends `wake` (and `conversation_started`) only.
- Attribution never gates a wake or an input; it only labels it.
- State is per device, in memory only; a restart means `Idle`.
- `play_action` / `set_pose` are never offered on device turns (the device declares expressions only — the existing `specialize_specs` drops the others).
- Commit scope: `(voice)` for serve/voice changes, `(ambient)` for ambient changes (agent-internal scopes; no `cliff.toml` change). End every commit message with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`.
- Tests: `cargo test -p sapphire-agent-server` must pass; `cargo clippy -p sapphire-agent-server --all-targets` clean.

## Review Focus

1. **A wake name inside a longer word or mid-sentence mention** ("サフィーナって名前いいよね") — it wakes (by design; the agent may `end_conversation`), but `rest` must be the text after the name, not the whole sentence. Test in Task 2.
2. **Katakana vs hiragana vs romaji, full-width vs half-width, and STT punctuation around the name** ("サフィーナ、" / "さふぃーな!" / "Saphina,") all match. Test in Task 2.
3. **A device that disconnects mid-turn** — the turn finishes into history, the queue for that device is dropped, the tracker goes `Idle`, and a later reconnect starts clean. Test in Task 7.
4. **A timer push for a device that is subscribed but not `converse`** (a plain satellite) — still works exactly as today (no tracker, no `conversation_started`). Test in Task 7.
5. **The device's own TTS captured as a live segment** that slips through — dropped by the echo window. Test in Task 3.

---

### Task 1: `[ambient.converse]` configuration

**Files:**
- Modify: `crates/sapphire-agent-server/src/config.rs` (next to `AmbientConfig`, ~line 378)
- Modify: `crates/sapphire-agent-server/config.example.toml` (the `[ambient]` block)

**Interfaces:**
- Produces: `pub struct ConverseConfig { pub wake_names: Vec<String>, pub end_phrases: Vec<String>, pub idle_timeout_secs: u64 }` with `Default` = `([], ["おしまい"], 20)`; `AmbientConfig.converse: ConverseConfig` (`#[serde(default)]`); `ConverseConfig::enabled(&self) -> bool` = `!wake_names.is_empty()`.

- [ ] **Step 1: Write the failing tests** in `config.rs`'s test module:
  - `ambient_converse_defaults_when_absent`: an `[ambient]` table without `converse` parses; `wake_names` empty, `end_phrases == ["おしまい"]`, `idle_timeout_secs == 20`, `enabled() == false`.
  - `ambient_converse_parses_wake_names`: `[ambient.converse] wake_names = ["さふぃーな", "saphina"]` → `enabled() == true`, the two names in order.
  - `ambient_converse_rejects_zero_idle_timeout`: `idle_timeout_secs = 0` fails validation with a message naming `ambient.converse.idle_timeout_secs`.
  - Extend the existing test that loads `config.example.toml` (via `CARGO_MANIFEST_DIR`) only if it asserts on `[ambient]` keys.
- [ ] **Step 2: Run** `cargo test -p sapphire-agent-server ambient_converse` — expect FAIL (no field).
- [ ] **Step 3: Implement** the struct and field, and the `idle_timeout_secs > 0` check in the same validation pass that checks `[voice].wake_word_model` (~line 2175). Document the section in `config.example.toml`, commented out, with the spec's example values and one line saying only `converse: true` devices on `voice/subscribe` are affected.
- [ ] **Step 4: Run** the same tests — PASS.
- [ ] **Step 5: Commit** `feat(ambient): [ambient.converse] wake names, end phrases and idle timeout`.

### Task 2: Wake-name and end-phrase matching (pure)

**Files:**
- Create: `crates/sapphire-agent-server/src/ambient/converse.rs` (module root for the pure conversation logic; `pub mod matcher; pub mod tracker;`)
- Create: `crates/sapphire-agent-server/src/ambient/converse/matcher.rs`
- Modify: `crates/sapphire-agent-server/src/ambient/mod.rs` (`pub mod converse;`)

**Interfaces:**
- Produces:
  - `pub fn normalize(s: &str) -> String` — no new dependency: lowercase ASCII, full-width ASCII (U+FF01–U+FF5E) → half-width, katakana (U+30A1–U+30F6) → hiragana, and remove whitespace and the punctuation set `、。,.!?！？・「」『』…~〜`. The long-vowel mark `ー` is kept (it is part of names).
  - `pub struct WakeMatch { pub rest: String }`
  - `pub fn match_wake(text: &str, names: &[String]) -> Option<WakeMatch>` — finds the earliest occurrence of any normalized name in the normalized text; `rest` is the **original** text after the matched span, with leading punctuation/whitespace trimmed. Needs a char-index map from normalized to original positions; build it while normalizing (each output char remembers its source byte range).
  - `pub fn contains_end_phrase(text: &str, phrases: &[String]) -> bool` — normalized substring match.

- [ ] **Step 1: Write the failing tests** in `matcher.rs`:
  - `name_alone_matches_with_empty_rest`: `match_wake("サフィーナ。", &["さふぃーな"])` → `Some`, `rest == ""`.
  - `name_and_request_in_one_breath`: `"ねえサフィーナ、明日の予定は？"` → `rest == "明日の予定は？"`.
  - `romaji_and_width_variants`: `"Ｓａｐｈｉｎａ, what time is it"` with names `["saphina"]` → `rest == "what time is it"`.
  - `mid_sentence_mention_still_wakes_with_text_after`: `"サフィーナって名前いいよね"` → `rest == "って名前いいよね"`.
  - `no_name_no_match`: `"今日は晴れ"` → `None`; empty `names` → `None`.
  - `earliest_of_several_names_wins`: names `["さふぃ", "さふぃーな"]`, text `"さふぃーなさん"` → matches at 0 with the **longer** name when both start at the same index (`rest == "さん"`).
  - `end_phrase_detected_with_punctuation`: `contains_end_phrase("じゃあおしまい！", &["おしまい"])` → true; `"おしまいって何"` → true (substring, by design); `"終わり"` → false.
- [ ] **Step 2: Run** `cargo test -p sapphire-agent-server ambient::converse::matcher` — FAIL.
- [ ] **Step 3: Implement** the three functions.
- [ ] **Step 4: Run** — PASS.
- [ ] **Step 5: Commit** `feat(ambient): match wake names and end phrases in transcripts`.

### Task 3: Per-device conversation tracker (pure state machine)

**Files:**
- Create: `crates/sapphire-agent-server/src/ambient/converse/tracker.rs`
- Modify: `crates/sapphire-agent-server/src/ambient/router.rs` (doc comments only: `DeviceState` is now driven by `ConversationTracker`; remove the two `#[allow(dead_code)]` and their "delete this attribute" comments)

**Interfaces:**
- Consumes: `ConverseConfig` (Task 1), `match_wake`, `contains_end_phrase` (Task 2), `router::{route, DeviceState, Disposition}`.
- Produces:
  - `pub struct Utterance { pub segment: String, pub started_at: DateTime<Utc>, pub live: bool, pub text: String, pub speaker: SpeakerLabel }`
  - `pub enum SpeakerLabel { Registered { name: String, score: f32 }, Unregistered { id: String }, Unattributed }`
  - `pub enum TrackerEvent { ConversationStarted, ConversationEnded, Wake, Enqueue(Utterance) }`
  - `pub struct ConversationTracker` with:
    - `pub fn new(cfg: ConverseConfig) -> Self` (starts `Idle`)
    - `pub fn state(&self) -> DeviceState`
    - `pub fn on_utterance(&mut self, now: DateTime<Utc>, u: Utterance) -> Vec<TrackerEvent>`
    - `pub fn on_reply_audio(&mut self, first_chunk_at: DateTime<Utc>, samples: usize)` — sets the echo window to `[first_chunk_at, first_chunk_at + samples/16000 s + 1 s]`
    - `pub fn on_turn_done(&mut self, now: DateTime<Utc>, was_push: bool) -> Vec<TrackerEvent>` — refreshes the idle clock; after a push in `Idle`, enters `Conversing` (returns `[ConversationStarted]`)
    - `pub fn on_device_start(&mut self, now) -> Vec<TrackerEvent>` / `on_device_stop(&mut self) -> Vec<TrackerEvent>` / `on_end_tool(&mut self) -> Vec<TrackerEvent>`
    - `pub fn on_tick(&mut self, now) -> Vec<TrackerEvent>` — `Conversing` with `now - last_activity >= idle_timeout_secs` and no turn in flight → `[ConversationEnded]`
    - `pub fn set_turn_in_flight(&mut self, in_flight: bool)` — the idle clock does not run while a turn is in flight.

Rules (each is a test):

- [ ] **Step 1: Write the failing tests** in `tracker.rs` (use fixed `DateTime<Utc>` values):
  - `replayed_utterance_with_the_name_does_not_wake`: `live=false`, text contains the name → `[]`, still `Idle`.
  - `name_only_wakes_without_a_turn`: → `[ConversationStarted, Wake]`, `Conversing`, no `Enqueue`.
  - `name_and_request_wakes_and_enqueues_the_rest`: `"ねえサフィーナ、明日の予定は？"` → `[ConversationStarted, Enqueue(u)]` with `u.text == "明日の予定は？"` and the original speaker label kept.
  - `conversing_enqueues_without_the_name`: after a wake, `"天気は？"` → `[Enqueue(..)]` with the full text.
  - `end_phrase_ends_and_is_not_enqueued`: in `Conversing`, `"おしまい"` → `[ConversationEnded]`, `Idle`.
  - `idle_timeout_ends_after_20s_of_no_activity`: wake at t0; tick at t0+19s → `[]`; t0+20s → `[ConversationEnded]`.
  - `idle_clock_paused_during_a_turn`: `set_turn_in_flight(true)` at t0, tick at t0+60s → `[]`; `on_turn_done(t0+60s,false)`, tick at t0+79s → `[]`, t0+80s → `[ConversationEnded]`.
  - `push_done_enters_conversing`: `Idle`, `on_turn_done(t, true)` → `[ConversationStarted]`.
  - `echo_window_drops_own_voice`: `on_reply_audio(t0, 48_000)` (3 s); utterance with `started_at = t0+2s` → `[]`; `started_at = t0+4.5s` → `[Enqueue(..)]`.
  - `disabled_config_never_wakes`: `wake_names` empty → name utterance gives `[]`.
  - `device_start_and_stop`: `on_device_start` in `Idle` → `[ConversationStarted]`; again → `[]`; `on_device_stop` → `[ConversationEnded]`; `on_end_tool` in `Idle` → `[]`.
- [ ] **Step 2: Run** `cargo test -p sapphire-agent-server ambient::converse::tracker` — FAIL.
- [ ] **Step 3: Implement** `ConversationTracker`. Use `router::route(&live, state)` semantics for the `live` gate (call it through a small `route_live(live: bool, state)` helper added to `router.rs` so the existing `route(&Segment, _)` and its tests stay).
- [ ] **Step 4: Run** — PASS, including the existing `router` tests.
- [ ] **Step 5: Commit** `feat(ambient): per-device conversation tracker for wake, end and idle timeout`.

### Task 4: Live-first worker queue and live transcript forwarding

**Files:**
- Modify: `crates/sapphire-agent-server/src/ambient/ingest.rs` (`AmbientState` gets `live_tx` beside `tx`; `handle_ingest` sends `live=1` to `live_tx`)
- Modify: `crates/sapphire-agent-server/src/ambient/worker.rs` (`run` drains both; `Worker` gains `converse_tx`)
- Modify: `crates/sapphire-agent-server/src/ambient/startup.rs` (two channels; `max_queue` applies to each)

**Interfaces:**
- Consumes: `Utterance`, `SpeakerLabel` (Task 3); `SpeakerNames::scan` / `display_name` (`ambient/speaker/registry.rs`).
- Produces:
  - `AmbientState::new(config, devices, tx, live_tx)`.
  - `pub struct LiveUtterance { pub device: String, pub utterance: Utterance }`
  - `Worker.converse_tx: Option<mpsc::Sender<LiveUtterance>>` (set by startup from `AmbientRuntime::set_converse_sink(tx)` before `spawn`).
  - `pub async fn run(worker, live_rx, replay_rx)` using `tokio::select! { biased; Some(s) = live_rx.recv() => …, Some(s) = replay_rx.recv() => … }`, stopping when both are closed.

- [ ] **Step 1: Write the failing tests**:
  - `ingest.rs`: `a_live_segment_goes_to_the_live_queue` (`live=1` lands on `live_rx`, not `rx`); `a_replayed_segment_goes_to_the_replay_queue`; keep `answers_429_when_the_queue_is_full` passing for each queue.
  - `worker.rs`: `live_segments_are_processed_before_queued_replays` — pre-fill `replay` with 3 segments and `live` with 1, run until 4 transcripts; the live one's is first.
  - `worker.rs`: `a_live_transcript_is_forwarded_with_its_speaker` — registered `"me"` ⇒ `SpeakerLabel::Registered { name: "me", score > 0.99 }`; a short segment ⇒ `Unattributed`; a new voice ⇒ `Unregistered { id }`. A `live=false` segment is **not** forwarded. A segment the gate drops is not forwarded.
  - `worker.rs`: `no_converse_sink_means_nothing_is_forwarded` (existing behaviour).
- [ ] **Step 2: Run** `cargo test -p sapphire-agent-server ambient::` — FAIL.
- [ ] **Step 3: Implement.** Remove the `route(&seg, DeviceState::Idle)` stub and its warning from `Worker::process` (the tracker owns that decision now). Resolve the display name with `SpeakerNames::scan(&self.voices_dir).display_name(id)` per forwarded record (scanned per call for the same rename reason `transcript_read` gives); a speaker with a score is `Registered`, an id with no score (fresh enrolment) is `Unregistered`. Forward with `try_send`; a full converse channel logs a warning and drops the forward (never blocks transcription).
- [ ] **Step 4: Run** — PASS.
- [ ] **Step 5: Commit** `feat(ambient): drain live segments first and forward live transcripts`.

### Task 5: Subscriber declarations and new downlink events

**Files:**
- Modify: `crates/sapphire-agent-server/src/serve/mod.rs` (`VoiceSubscribers`, `handle_voice_subscribe`, `translate_voice_pushes`)
- Modify: `crates/sapphire-agent-server/src/voice/mod.rs` (`VoicePushItem`)
- Modify: `crates/sapphire-agent-server/src/heartbeat.rs` (~line 413, `contains_key` keeps working on the new map)

**Interfaces:**
- Produces:
  - `pub struct VoiceSubscriber { pub room_profile: String, pub tx: mpsc::Sender<VoicePushItem>, pub converse: bool, pub avatar: Option<sapphire_agent_core::AvatarCaps> }`; `pub type VoiceSubscribers = tokio::sync::Mutex<HashMap<String, VoiceSubscriber>>`.
  - `VoicePushItem` gains `ConversationStarted`, `ConversationEnded`, `Wake`, `Thinking`, `Expression { name: String, intensity: f32 }`.
  - SSE `notifications/voice_push` kinds: `conversation_started`, `conversation_ended`, `wake`, `thinking`, `expression` (`{"kind":"expression","name":…,"intensity":…}`). Existing kinds unchanged.
  - `voice/subscribe` params: optional `converse: bool` (default false) and `avatar: { expressions: [..] }` parsed as `AvatarCaps` (unknown fields ignored; malformed `avatar` → `-32602`).

- [ ] **Step 1: Write the failing tests** (in `serve/mod.rs`'s test module, beside the existing `voice/subscribe` tests):
  - `subscribe_records_converse_and_avatar`: params `{device_id, converse: true, avatar: {expressions: ["neutral","happy"]}}` → the map entry has `converse == true` and those expressions.
  - `subscribe_without_declarations_is_a_plain_satellite`: `converse == false`, `avatar == None`.
  - `subscribe_rejects_a_malformed_avatar`: `avatar: {expressions: 3}` → error `-32602`.
  - `translate_emits_the_new_kinds`: feed each new item into `translate_voice_pushes`, assert the JSON `kind` (and `name`/`intensity` for expression).
- [ ] **Step 2: Run** `cargo test -p sapphire-agent-server voice_subscribe translate_emits` — FAIL.
- [ ] **Step 3: Implement**; update every reader of the old tuple (`push_voice_text_to_subscriber`, `heartbeat.rs`, cleanup in `handle_voice_subscribe`).
- [ ] **Step 4: Run** `cargo test -p sapphire-agent-server` — PASS.
- [ ] **Step 5: Commit** `feat(voice): voice/subscribe declares converse and avatar; new push events`.

### Task 6: Device turn runner, its `TurnHost`, and `end_conversation`

**Files:**
- Create: `crates/sapphire-agent-server/src/serve/device_turn.rs`
- Create: `crates/sapphire-agent-server/src/tools/device_tools.rs`
- Modify: `crates/sapphire-agent-server/src/serve/mod.rs` (`mod device_turn;`; `push_voice_text_to_subscriber` body moves into `device_turn::run_device_turn`; gate `device_tools` in the tool-spec assembly next to `avatar_tools::specialize_specs` ~line 3413, and scope `current_device_turn` where `scope_avatar_turn` is applied ~line 3016)
- Modify: `crates/sapphire-agent-server/src/tools/mod.rs` (`pub mod device_tools;`), `crates/sapphire-agent-server/src/lib.rs` (register `EndConversationTool` beside the avatar tools ~line 955), `crates/sapphire-agent-server/src/tools/subagent.rs` (~line 196: also drop device tools from subagent specs)

**Interfaces:**
- Consumes: `VoiceSubscriber`, new `VoicePushItem`s (Task 5); `SpeakerLabel` (Task 3); `run_llm_turn`, `TurnHost`, `AvatarTurn`/`AvatarSink`.
- Produces:
  - `pub(crate) enum TurnInput { Utterance { text: String, speaker: SpeakerLabel, conversation_start: bool }, Push { task_name: Option<String>, user_text: String, task_profile: Option<String> } }`
  - `pub(crate) struct DeviceTurnOutcome { pub reply_samples: usize, pub first_chunk_at: Option<DateTime<Utc>>, pub end_requested: bool }`
  - `pub(crate) async fn run_device_turn(state: Arc<ServeState>, device_id: String, input: TurnInput) -> Result<DeviceTurnOutcome, VoicePushError>`
  - `tools::device_tools`: `pub(crate) const END_CONVERSATION: &str = "end_conversation"`, `is_device_tool(name) -> bool`, `pub(crate) struct DeviceTurn { end_requested: AtomicBool }`, `scope_device_turn(Option<Arc<DeviceTurn>>, fut)`, `current_device_turn()`, `specialize_specs(&mut Vec<ToolSpec>, has_device_turn: bool)`, `pub struct EndConversationTool` (no arguments; returns `"ok"`; sets `end_requested`; `ToolKind::Other` is wrong for an unattended device turn — use the same kind the avatar tools use).
  - `TurnHost` gains `fn device_turn(&self) -> Option<Arc<DeviceTurn>> { None }`.

Behaviour of `run_device_turn` (each a test):

- Looks up the subscriber; offline → `VoicePushError::Offline` (as today).
- `Push`: sends `Start { task }` then `Thinking`; an empty reply is still an error (today's behaviour, kept for timers/heartbeats).
- `Utterance`: sends `Thinking`; builds the user message with `input_kind: Some(UserInputKind::Voice)` and the text `"[speaker: {label}]\n{text}"` where `{label}` is `tanaka-san (0.82)` / `unregistered voice {id}` / `unattributed`. When `conversation_start`, the line `"[you were woken by name on a desk device that hears everything nearby; if this was not meant for you, reply with nothing or call end_conversation]"` goes first. An **empty reply is valid**: no TTS, `Done`, `Ok`.
- Expressions: the host's `avatar()` returns an `AvatarTurn` built from the subscriber's `avatar` caps whose sink sends `VoicePushItem::Expression`. No caps → no avatar tools (existing gating).
- `end_conversation` is offered only when the host's `device_turn()` is `Some` — i.e. only on `Utterance` turns of a `converse` subscriber.
- TTS streaming, error items and the final `Done` are today's code; `first_chunk_at` is the time the first `AudioChunk` was sent and `reply_samples` the total samples.

- [ ] **Step 1: Write the failing tests** in `device_turn.rs`, reusing the mock-provider and `MockTts`/`MockStt` harness the existing `push_voice_text_to_subscriber` tests use (find them with `grep -n push_voice_text_to_subscriber src/serve/mod.rs` in the test module and move them here):
  - `a_push_sends_start_thinking_audio_done` (event order).
  - `an_utterance_is_labelled_with_its_speaker` (the recorded provider request's last user text starts with `"[voice input]\n[speaker: me (0.90)]\n"`).
  - `the_first_utterance_of_a_conversation_carries_the_note`.
  - `an_empty_utterance_reply_sends_only_thinking_and_done`.
  - `set_expression_reaches_the_device_as_an_expression_event` (mock provider calls `set_expression {expression:"happy"}`).
  - `end_conversation_is_offered_only_on_converse_utterance_turns` (inspect the recorded tool specs for a `Push` turn and an `Utterance` turn).
  - `end_conversation_sets_end_requested`.
  - The moved existing push tests still pass unchanged in substance.
- [ ] **Step 2: Run** `cargo test -p sapphire-agent-server device_turn` — FAIL.
- [ ] **Step 3: Implement.** `push_voice_text_to_subscriber` stays as the public entry point for timers/heartbeats but now goes through the hub (Task 7); in this task make it a thin call to `run_device_turn(.., TurnInput::Push { .. })` so its callers compile and its tests pass.
- [ ] **Step 4: Run** `cargo test -p sapphire-agent-server` — PASS.
- [ ] **Step 5: Commit** `feat(voice): device turns with speaker labels, expressions and end_conversation`.

### Task 7: `ConverseHub` — per-device tracker, serial queue, interrupt

**Files:**
- Create: `crates/sapphire-agent-server/src/serve/converse_hub.rs`
- Modify: `crates/sapphire-agent-server/src/serve/mod.rs` (`ServeState.converse_hub: Arc<ConverseHub>`; `push_voice_text_to_subscriber` enqueues a `Push` and awaits its result; `handle_voice_subscribe`'s cleanup calls `hub.device_gone(device_id)`)

**Interfaces:**
- Consumes: `ConversationTracker`, `TrackerEvent`, `LiveUtterance` (Tasks 3–4), `ConverseConfig` (Task 1), `run_device_turn`, `TurnInput`, `DeviceTurnOutcome` (Task 6).
- Produces:
  - `pub(crate) struct ConverseHub` with
    - `pub(crate) fn new(cfg: ConverseConfig) -> Arc<Self>`
    - `pub(crate) fn spawn(self: &Arc<Self>, state: Weak<ServeState>, live_rx: mpsc::Receiver<LiveUtterance>)` — one task that consumes `live_rx`, ticks every 1 s, and dispatches.
    - `pub(crate) async fn push(&self, device_id: String, input: TurnInput) -> Result<DeviceTurnOutcome, VoicePushError>` (enqueue + await via `oneshot`)
    - `pub(crate) async fn converse(&self, device_id: &str, start: bool)`
    - `pub(crate) async fn interrupt(&self, device_id: &str) -> bool` (true if a turn was running)
    - `pub(crate) async fn device_gone(&self, device_id: &str)`
  - Per device: a tracker (only for subscribers with `converse == true`; created on first need, removed by `device_gone`), a `VecDeque` of pending items, and the running turn's `JoinHandle` + `AbortHandle`.

Rules (each a test, driving the hub with a stub turn runner injected through a `trait DeviceTurnRunner { async fn run(&self, device: String, input: TurnInput) -> Result<DeviceTurnOutcome, VoicePushError> }` that `run_device_turn` implements; the stub blocks on a `Notify` so concurrency is deterministic):

- [ ] **Step 1: Write the failing tests** in `converse_hub.rs`:
  - `utterances_during_a_turn_merge_into_the_next`: two utterances arrive while turn 1 runs → turn 2's text is `"a\nb"`; turn 1 not cancelled.
  - `a_push_waits_behind_a_running_turn_and_vice_versa`.
  - `tracker_events_reach_the_device` (`ConversationStarted`, `Wake`, `ConversationEnded` are sent to the subscriber's `tx` in order).
  - `end_conversation_from_a_turn_ends_the_conversation` (stub returns `end_requested: true` → `conversation_ended`).
  - `interrupt_aborts_the_running_turn_only`: queued item still runs; the device gets `push_done` for the aborted turn so pairs stay balanced.
  - `a_non_converse_subscriber_gets_pushes_without_conversation_events` (Review Focus 4).
  - `device_gone_mid_turn_drops_the_queue_and_resets`: running turn completes (not aborted, so history is whole), queued items resolve `Err(Offline)`, tracker removed; a new subscribe starts `Idle` (Review Focus 3).
  - `live_utterances_for_unknown_or_unsubscribed_devices_are_ignored`.
  - `the_tick_ends_an_idle_conversation`.
- [ ] **Step 2: Run** `cargo test -p sapphire-agent-server converse_hub` — FAIL.
- [ ] **Step 3: Implement.** After each turn: `tracker.on_reply_audio(first_chunk_at, reply_samples)` when audio was sent, `on_turn_done(now, was_push)`, `on_end_tool()` when `end_requested`, and forward resulting events. `interrupt` aborts the `JoinHandle` and sends `VoicePushItem::Done`.
- [ ] **Step 4: Run** `cargo test -p sapphire-agent-server` — PASS (including timer and heartbeat tests, which now pass through the hub).
- [ ] **Step 5: Commit** `feat(voice): per-device converse hub with a serial turn queue and interrupt`.

### Task 8: `voice/converse`, `voice/interrupt`, and wiring

**Files:**
- Modify: `crates/sapphire-agent-server/src/serve/mod.rs` (`rpc_post` dispatch ~line 587; handlers)
- Modify: `crates/sapphire-agent-server/src/lib.rs` (~lines 882–944: create the `LiveUtterance` channel, hand the sender to `AmbientRuntime::set_converse_sink` before `ambient::startup::spawn`, and the receiver to `ConverseHub::spawn` once `ServeState` exists)
- Modify: `crates/sapphire-agent-server/src/ambient/startup.rs` (`set_converse_sink`)

**Interfaces:**
- Consumes: `ConverseHub::{converse, interrupt, spawn}` (Task 7), `AmbientConfig.converse` (Task 1).
- Produces:
  - `voice/converse` params `{ "action": "start" | "stop" }` → result `{}`; other actions → `-32602`.
  - `voice/interrupt` params none → result `{ "interrupted": bool }`.
  - Both require the authenticated device to hold a `converse: true` subscription; otherwise `-32602` with message `"device has no converse subscription"`.
  - The hub is wired only when `[ambient]` is enabled **and** `converse.enabled()`; otherwise both methods answer `-32601`-free `-32602` `"conversation is not enabled"` and the worker gets no sink.

- [ ] **Step 1: Write the failing tests** (serve test module, with a device token fixture like the existing `voice/subscribe` tests):
  - `converse_start_sends_conversation_started_down_the_subscription`.
  - `converse_without_subscription_is_refused`.
  - `interrupt_with_nothing_running_returns_false`.
  - `converse_is_refused_when_not_enabled`.
  - `ingest_and_subscribe_resolve_the_same_device_name` — the `device` an ingest segment carries for a token equals that token's `authenticated_device_id` in `voice/subscribe` (both come from `DeviceAuth::resolve`; this pins it).
  - End-to-end (one test, `#[tokio::test]`): enabled config with `wake_names = ["さふぃーな"]`, mock STT returning `"さふぃーな、天気は？"`, `MockTts`; subscribe with `converse: true`; POST one `live=1` segment → the subscription receives `conversation_started`, `thinking`, `assistant_text`, `audio_chunk`+, `push_done` in that order.
- [ ] **Step 2: Run** `cargo test -p sapphire-agent-server converse interrupt ingest_and_subscribe` — FAIL.
- [ ] **Step 3: Implement** handlers and wiring.
- [ ] **Step 4: Run** `cargo test --workspace` and `cargo clippy -p sapphire-agent-server --all-targets` — PASS / clean.
- [ ] **Step 5: Commit** `feat(voice): voice/converse and voice/interrupt; wire the converse hub to ambient`.

---

Not in this plan, by the spec: the `AudioChunk` sample offset for stage 5 ("should be able to carry", unused now) — add it with stage 5; face parts (§7), photos (§8) and people (§9) — stage 1b and stage 4 plans.
