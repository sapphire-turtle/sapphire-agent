//! Per-device conversation hub: one conversation tracker and one serial
//! turn queue per device holding `voice/subscribe`.
//!
//! Every device turn goes through here — a timer or heartbeat push as
//! much as a conversation utterance — so a device runs one agent turn at
//! a time and always sees `thinking` … `push_done` in pairs. Utterances
//! that arrive while a turn runs queue and go to the next turn as one,
//! joined by newlines. Only a subscriber that declared `converse` (with
//! `[ambient.converse]` enabled) gets a tracker and conversation events;
//! a plain satellite gets its pushes exactly as before.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use jiff::Timestamp;
use tokio::sync::{mpsc, oneshot};
use tokio::task::AbortHandle;
use tracing::{error, warn};

use super::ServeState;
use super::VoicePushError;
use super::device_turn::{ConversationStart, DeviceTurnOutcome, Heard, TurnInput, run_device_turn};
use crate::ambient::converse::tracker::{ConversationTracker, TrackerEvent};
#[cfg(test)]
use crate::ambient::router::DeviceState;
use crate::ambient::worker::LiveUtterance;
use crate::config::ConverseConfig;
use crate::voice::VoicePushItem;

type TurnResult = Result<DeviceTurnOutcome, VoicePushError>;

/// Runs a device turn and looks up subscribers; [`run_device_turn`] and
/// `voice_subscribers` in production, a stub in tests.
#[async_trait::async_trait]
pub(crate) trait DeviceTurnRunner: Send + Sync {
    async fn run(&self, device: String, input: TurnInput) -> TurnResult;
    /// The device's push channel and whether it declared `converse`.
    async fn subscriber(&self, device: &str) -> Option<(mpsc::Sender<VoicePushItem>, bool)>;
}

/// The production runner, over the serve state.
struct ServeRunner(Weak<ServeState>);

#[async_trait::async_trait]
impl DeviceTurnRunner for ServeRunner {
    async fn run(&self, device: String, input: TurnInput) -> TurnResult {
        let Some(state) = self.0.upgrade() else {
            return Err(VoicePushError::Offline);
        };
        run_device_turn(state, device, input).await
    }

    async fn subscriber(&self, device: &str) -> Option<(mpsc::Sender<VoicePushItem>, bool)> {
        let state = self.0.upgrade()?;
        let subs = state.voice_subscribers.lock().await;
        subs.get(device).map(|s| (s.tx.clone(), s.converse))
    }
}

/// A turn waiting for its device.
enum Pending {
    Utterance {
        heard: Heard,
        start: Option<ConversationStart>,
    },
    Push {
        input: TurnInput,
        reply: oneshot::Sender<TurnResult>,
    },
}

struct Running {
    id: u64,
    was_push: bool,
    /// Aborts the turn itself; its supervisor still reports it done.
    abort: AbortHandle,
    /// The device went away while this turn ran: it finishes into the
    /// history, but its outcome no longer touches the device's state.
    orphaned: bool,
}

#[derive(Default)]
struct Device {
    tracker: Option<ConversationTracker>,
    queue: VecDeque<Pending>,
    running: Option<Running>,
    /// The next enqueued utterance is the first of a conversation,
    /// opened this way.
    next_start: Option<ConversationStart>,
}

impl Device {
    fn is_empty(&self) -> bool {
        self.tracker.is_none() && self.queue.is_empty() && self.running.is_none()
    }

    /// Turn tracker events into device events and queued utterances.
    ///
    /// `opened_by` is how a conversation these events open was started;
    /// `None` after a finished turn, where it was opened by a push and
    /// its first utterance carries no note.
    fn apply(
        &mut self,
        events: Vec<TrackerEvent>,
        opened_by: Option<ConversationStart>,
        out: &mut Vec<VoicePushItem>,
    ) {
        for ev in events {
            match ev {
                TrackerEvent::ConversationStarted => {
                    self.next_start = opened_by;
                    out.push(VoicePushItem::ConversationStarted);
                }
                TrackerEvent::ConversationEnded => {
                    self.next_start = None;
                    // Speech queued for a conversation that is over goes
                    // nowhere; pushes still run.
                    self.queue.retain(|p| matches!(p, Pending::Push { .. }));
                    out.push(VoicePushItem::ConversationEnded);
                }
                TrackerEvent::Wake => out.push(VoicePushItem::Wake),
                TrackerEvent::Enqueue(u) => self.queue.push_back(Pending::Utterance {
                    heard: Heard {
                        text: u.text,
                        speaker: u.speaker,
                    },
                    start: self.next_start.take(),
                }),
            }
        }
    }
}

/// What the hub needs from a finished turn.
struct TurnSummary {
    reply_samples: usize,
    first_chunk_at: Option<Timestamp>,
    end_requested: bool,
    /// The turn panicked, so it never sent its own `push_done`.
    panicked: bool,
}

impl TurnSummary {
    fn of(result: &TurnResult, panicked: bool) -> Self {
        match result {
            Ok(o) => Self {
                reply_samples: o.reply_samples,
                first_chunk_at: o.first_chunk_at,
                end_requested: o.end_requested,
                panicked,
            },
            Err(_) => Self {
                reply_samples: 0,
                first_chunk_at: None,
                end_requested: false,
                panicked,
            },
        }
    }
}

/// How long a device's full stream may hold up the hub before its
/// events are dropped.
const DELIVER_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

/// The error a panicked turn resolves its push with.
const PANICKED: &str = "device turn panicked";

pub(crate) struct ConverseHub {
    cfg: ConverseConfig,
    me: Weak<ConverseHub>,
    /// Bound once: by [`with_runner`](Self::with_runner) in tests, by
    /// [`bind`](Self::bind) / [`spawn`](Self::spawn) in production.
    runner: OnceLock<Arc<dyn DeviceTurnRunner>>,
    /// Never held across an `.await`; device events are sent after it
    /// is released. A device that stops reading its stream can hold up
    /// the hub loop for at most [`DELIVER_TIMEOUT`] per batch of events.
    devices: Mutex<HashMap<String, Device>>,
    next_turn: AtomicU64,
}

impl ConverseHub {
    pub(crate) fn new(cfg: ConverseConfig) -> Arc<Self> {
        Arc::new_cyclic(|me| Self {
            cfg,
            me: me.clone(),
            runner: OnceLock::new(),
            devices: Mutex::new(HashMap::new()),
            next_turn: AtomicU64::new(0),
        })
    }

    #[cfg(test)]
    pub(crate) fn with_runner(cfg: ConverseConfig, runner: Arc<dyn DeviceTurnRunner>) -> Arc<Self> {
        let hub = Self::new(cfg);
        let _ = hub.runner.set(runner);
        hub
    }

    /// Run turns against `state`. Idempotent; the first binding wins.
    pub(crate) fn bind(&self, state: Weak<ServeState>) {
        let _ = self.runner.set(Arc::new(ServeRunner(state)));
    }

    /// Consume live utterances and tick the trackers every second.
    pub(crate) fn spawn(
        self: &Arc<Self>,
        state: Weak<ServeState>,
        mut live_rx: mpsc::Receiver<LiveUtterance>,
    ) {
        self.bind(state);
        let hub = Arc::clone(self);
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(std::time::Duration::from_secs(1));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut live_open = true;
            loop {
                tokio::select! {
                    lu = live_rx.recv(), if live_open => match lu {
                        Some(lu) => hub.live_at(Timestamp::now(), lu).await,
                        None => live_open = false,
                    },
                    _ = tick.tick() => hub.tick_at(Timestamp::now()).await,
                }
            }
        });
    }

    /// Queue a turn for `device_id` and wait for its outcome.
    pub(crate) async fn push(&self, device_id: String, input: TurnInput) -> TurnResult {
        let Some(runner) = self.runner.get() else {
            return Err(VoicePushError::Other("converse hub is not bound".into()));
        };
        let Some((_, converse)) = runner.subscriber(&device_id).await else {
            return Err(VoicePushError::Offline);
        };
        let (reply, rx) = oneshot::channel();
        {
            let mut devices = self.devices.lock().unwrap();
            let dev = devices.entry(device_id.clone()).or_default();
            // A push to a conversing device opens a conversation when it
            // is done, so the tracker has to exist by then.
            self.tracker(dev, converse);
            dev.queue.push_back(Pending::Push { input, reply });
        }
        self.kick(&device_id);
        // The turn's supervisor always answers, an aborted or panicked
        // turn included; a dropped sender means the runtime is going away.
        rx.await
            .unwrap_or_else(|_| Err(VoicePushError::Other("interrupted".into())))
    }

    /// The device started (`true`) or stopped (`false`) a conversation
    /// itself.
    pub(crate) async fn converse(&self, device_id: &str, start: bool) {
        let Some(converse) = self.converse_flag(device_id).await else {
            return;
        };
        let out = {
            let mut devices = self.devices.lock().unwrap();
            let dev = devices.entry(device_id.to_string()).or_default();
            let Some(tracker) = self.tracker(dev, converse) else {
                return;
            };
            let events = if start {
                tracker.on_device_start(Timestamp::now())
            } else {
                tracker.on_device_stop()
            };
            let mut out = Vec::new();
            dev.apply(events, Some(ConversationStart::Device), &mut out);
            out
        };
        self.deliver(device_id, out).await;
        self.kick(device_id);
    }

    /// Abort the running turn, leaving the queue alone. `true` if a turn
    /// was running.
    pub(crate) async fn interrupt(&self, device_id: &str) -> bool {
        let out = {
            let mut devices = self.devices.lock().unwrap();
            let Some(dev) = devices.get_mut(device_id) else {
                return false;
            };
            let Some(running) = dev.running.take() else {
                return false;
            };
            // `run_llm_turn` stores the reply before TTS starts, so an
            // abort while speaking leaves the *whole* reply text in the
            // history, not only the part the device played — a stage-1
            // limitation. An abort during `thinking` stores nothing.
            running.abort.abort();
            let mut out = Vec::new();
            if !running.orphaned {
                // The aborted turn never sends its own `push_done`.
                out.push(VoicePushItem::Done);
                if let Some(tracker) = dev.tracker.as_mut() {
                    // An interrupted push was cut off, not heard out: it
                    // opens no conversation.
                    let events = tracker.on_turn_done(Timestamp::now(), false);
                    dev.apply(events, None, &mut out);
                }
            }
            out
        };
        self.deliver(device_id, out).await;
        self.kick(device_id);
        true
    }

    /// The device's subscription closed: drop its queue (queued pushes
    /// resolve `Offline`) and its tracker. A running turn finishes into
    /// the history untouched.
    pub(crate) async fn device_gone(&self, device_id: &str) {
        let replies: Vec<_> = {
            let mut devices = self.devices.lock().unwrap();
            let Some(dev) = devices.get_mut(device_id) else {
                return;
            };
            dev.tracker = None;
            dev.next_start = None;
            let replies = dev
                .queue
                .drain(..)
                .filter_map(|p| match p {
                    Pending::Push { reply, .. } => Some(reply),
                    Pending::Utterance { .. } => None,
                })
                .collect();
            match dev.running.as_mut() {
                Some(running) => running.orphaned = true,
                None => {
                    devices.remove(device_id);
                }
            }
            replies
        };
        for reply in replies {
            let _ = reply.send(Err(VoicePushError::Offline));
        }
    }

    /// One live transcript from the ambient worker.
    pub(crate) async fn live_at(&self, now: Timestamp, lu: LiveUtterance) {
        let Some(converse) = self.converse_flag(&lu.device).await else {
            return;
        };
        let out = {
            let mut devices = self.devices.lock().unwrap();
            let dev = devices.entry(lu.device.clone()).or_default();
            let Some(tracker) = self.tracker(dev, converse) else {
                return;
            };
            let events = tracker.on_utterance(now, lu.utterance);
            let mut out = Vec::new();
            dev.apply(events, Some(ConversationStart::Name), &mut out);
            out
        };
        self.deliver(&lu.device, out).await;
        self.kick(&lu.device);
    }

    /// End conversations that went quiet.
    pub(crate) async fn tick_at(&self, now: Timestamp) {
        let ended: Vec<(String, Vec<VoicePushItem>)> = {
            let mut devices = self.devices.lock().unwrap();
            devices
                .iter_mut()
                .filter_map(|(id, dev)| {
                    let events = dev.tracker.as_mut()?.on_tick(now);
                    if events.is_empty() {
                        return None;
                    }
                    let mut out = Vec::new();
                    dev.apply(events, None, &mut out);
                    Some((id.clone(), out))
                })
                .collect()
        };
        for (device, out) in ended {
            self.deliver(&device, out).await;
        }
    }

    /// How many turns have been started, for tests asserting none was.
    #[cfg(test)]
    fn turns_started(&self) -> u64 {
        self.next_turn.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    fn queued(&self, device: &str) -> usize {
        let devices = self.devices.lock().unwrap();
        devices.get(device).map_or(0, |d| d.queue.len())
    }

    #[cfg(test)]
    pub(crate) fn tracker_state(&self, device: &str) -> Option<DeviceState> {
        let devices = self.devices.lock().unwrap();
        devices.get(device)?.tracker.as_ref().map(|t| t.state())
    }

    /// Whether the device is subscribed (`Some`) and declared `converse`.
    async fn converse_flag(&self, device_id: &str) -> Option<bool> {
        let runner = self.runner.get()?;
        runner.subscriber(device_id).await.map(|(_, c)| c)
    }

    /// The device's tracker, created on first need — only for a converse
    /// subscriber with conversation enabled.
    fn tracker<'a>(
        &self,
        dev: &'a mut Device,
        converse: bool,
    ) -> Option<&'a mut ConversationTracker> {
        if !converse || !self.cfg.enabled() {
            return None;
        }
        Some(
            dev.tracker
                .get_or_insert_with(|| ConversationTracker::new(self.cfg.clone())),
        )
    }

    /// Send device events to the device's current subscription.
    async fn deliver(&self, device_id: &str, items: Vec<VoicePushItem>) {
        if items.is_empty() {
            return;
        }
        let Some(runner) = self.runner.get() else {
            return;
        };
        let Some((tx, _)) = runner.subscriber(device_id).await else {
            return;
        };
        for item in items {
            match tx.send_timeout(item, DELIVER_TIMEOUT).await {
                Ok(()) => {}
                Err(mpsc::error::SendTimeoutError::Timeout(_)) => {
                    // The rest would wait just as long: drop them too.
                    warn!(
                        "voice stream of device {device_id} is not being read; \
                         dropping conversation events"
                    );
                    return;
                }
                Err(mpsc::error::SendTimeoutError::Closed(_)) => return,
            }
        }
    }

    /// Start the device's next turn if none is running. Called after any
    /// events were delivered, so the device never sees a turn's
    /// `thinking` ahead of the event that led to it.
    fn kick(&self, device_id: &str) {
        let Some(runner) = self.runner.get() else {
            return;
        };
        let mut devices = self.devices.lock().unwrap();
        let Some(dev) = devices.get_mut(device_id) else {
            return;
        };
        if dev.running.is_none()
            && let Some(first) = dev.queue.pop_front()
        {
            let (input, reply, was_push) = match first {
                Pending::Push { input, reply } => (input, Some(reply), true),
                Pending::Utterance { heard, mut start } => {
                    let mut segments = vec![heard];
                    while let Some(Pending::Utterance { .. }) = dev.queue.front() {
                        let Some(Pending::Utterance {
                            heard,
                            start: more_start,
                        }) = dev.queue.pop_front()
                        else {
                            unreachable!("the front was an utterance");
                        };
                        segments.push(heard);
                        start = start.or(more_start);
                    }
                    let input = TurnInput::Utterance { segments, start };
                    (input, None, false)
                }
            };
            if let Some(tracker) = dev.tracker.as_mut() {
                tracker.set_turn_in_flight(true);
            }
            let id = self.next_turn.fetch_add(1, Ordering::Relaxed);
            let runner = Arc::clone(runner);
            let hub = self.me.clone();
            let device = device_id.to_string();
            // The turn runs in its own task, so a panic or an abort ends
            // only it: the supervisor always reports it done, and the
            // device's queue moves on.
            let turn = tokio::spawn({
                let device = device.clone();
                async move { runner.run(device, input).await }
            });
            let abort = turn.abort_handle();
            tokio::spawn(async move {
                let (result, panicked) = match turn.await {
                    Ok(result) => {
                        if let Err(VoicePushError::Other(e)) = &result {
                            warn!("device turn failed (device={device}): {e}");
                        }
                        (result, false)
                    }
                    // `interrupt` aborted it and did the bookkeeping.
                    Err(e) if e.is_cancelled() => {
                        (Err(VoicePushError::Other("interrupted".into())), false)
                    }
                    Err(e) => {
                        error!("device turn panicked (device={device}): {e}");
                        (Err(VoicePushError::Other(PANICKED.into())), true)
                    }
                };
                if let Some(hub) = hub.upgrade() {
                    hub.finish(&device, id, TurnSummary::of(&result, panicked))
                        .await;
                }
                if let Some(reply) = reply {
                    let _ = reply.send(result);
                }
            });
            dev.running = Some(Running {
                id,
                was_push,
                abort,
                orphaned: false,
            });
        } else if dev.is_empty() {
            devices.remove(device_id);
        }
    }

    /// A turn ran to its end (successfully or not).
    async fn finish(&self, device_id: &str, id: u64, summary: TurnSummary) {
        let out = {
            let mut devices = self.devices.lock().unwrap();
            let Some(dev) = devices.get_mut(device_id) else {
                return;
            };
            if dev.running.as_ref().map(|r| r.id) != Some(id) {
                // Interrupted meanwhile; `interrupt` did the bookkeeping.
                return;
            }
            let running = dev.running.take().expect("checked above");
            let mut out = Vec::new();
            if !running.orphaned && summary.panicked {
                // Keep `thinking` … `push_done` paired.
                out.push(VoicePushItem::Error(PANICKED.into()));
                out.push(VoicePushItem::Done);
            }
            if !running.orphaned
                && let Some(tracker) = dev.tracker.as_mut()
            {
                if let Some(at) = summary.first_chunk_at
                    && summary.reply_samples > 0
                {
                    tracker.on_reply_audio(at, summary.reply_samples);
                }
                // Only a push the device actually heard opens a
                // conversation; one that failed or said nothing does not.
                let spoken_push = running.was_push && summary.reply_samples > 0;
                let mut events = tracker.on_turn_done(Timestamp::now(), spoken_push);
                if summary.end_requested {
                    events.extend(tracker.on_end_tool());
                }
                dev.apply(events, None, &mut out);
            }
            out
        };
        self.deliver(device_id, out).await;
        self.kick(device_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ambient::converse::tracker::{SpeakerLabel, Utterance};
    use crate::ambient::router::DeviceState;
    use std::sync::atomic::AtomicUsize;
    use std::time::Duration as StdDuration;
    use tokio::sync::Semaphore;

    const DEV: &str = "desk-1";

    fn t0() -> Timestamp {
        "2026-12-28T09:00:00Z".parse().unwrap()
    }

    /// What a turn was asked to answer.
    #[derive(Debug, Clone, PartialEq)]
    enum Started {
        Utterance {
            /// The segments' texts, joined by newlines.
            text: String,
            start: Option<ConversationStart>,
        },
        Push(String),
    }

    const NAME: Option<ConversationStart> = Some(ConversationStart::Name);
    const BY_DEVICE: Option<ConversationStart> = Some(ConversationStart::Device);

    fn said(text: &str, start: Option<ConversationStart>) -> Started {
        Started::Utterance {
            text: text.into(),
            start,
        }
    }

    /// A turn runner that speaks `thinking` … `push_done` like the real
    /// one, and holds each turn until the test releases it.
    struct Stub {
        subs: std::sync::Mutex<HashMap<String, (mpsc::Sender<VoicePushItem>, bool)>>,
        release: Semaphore,
        started: mpsc::UnboundedSender<Started>,
        finished: AtomicUsize,
        results: std::sync::Mutex<VecDeque<Result<DeviceTurnOutcome, VoicePushError>>>,
        /// Every utterance turn's segments, in turn order.
        heard: std::sync::Mutex<Vec<Vec<Heard>>>,
        /// The next turn panics once released, before its `push_done`.
        panic_next: std::sync::atomic::AtomicBool,
    }

    fn quiet() -> DeviceTurnOutcome {
        DeviceTurnOutcome {
            reply_samples: 0,
            first_chunk_at: None,
            end_requested: false,
        }
    }

    #[async_trait::async_trait]
    impl DeviceTurnRunner for Stub {
        async fn run(
            &self,
            device: String,
            input: TurnInput,
        ) -> Result<DeviceTurnOutcome, VoicePushError> {
            let tx = self.subs.lock().unwrap().get(&device).map(|s| s.0.clone());
            let Some(tx) = tx else {
                return Err(VoicePushError::Offline);
            };
            let _ = tx.send(VoicePushItem::Thinking).await;
            let _ = self.started.send(match input {
                TurnInput::Utterance { segments, start } => {
                    let texts: Vec<&str> = segments.iter().map(|h| h.text.as_str()).collect();
                    let text = texts.join("\n");
                    self.heard.lock().unwrap().push(segments);
                    Started::Utterance { text, start }
                }
                TurnInput::Push { user_text, .. } => Started::Push(user_text),
            });
            self.release.acquire().await.unwrap().forget();
            if self.panic_next.swap(false, Ordering::SeqCst) {
                panic!("stub turn panicked");
            }
            self.finished.fetch_add(1, Ordering::SeqCst);
            let _ = tx.send(VoicePushItem::Done).await;
            self.results
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| Ok(quiet()))
        }

        async fn subscriber(&self, device: &str) -> Option<(mpsc::Sender<VoicePushItem>, bool)> {
            self.subs.lock().unwrap().get(device).cloned()
        }
    }

    struct H {
        hub: Arc<ConverseHub>,
        stub: Arc<Stub>,
        started: mpsc::UnboundedReceiver<Started>,
        /// Turns the test has seen start.
        seen: u64,
    }

    fn harness_with(cfg: ConverseConfig) -> H {
        let (started_tx, started) = mpsc::unbounded_channel();
        let stub = Arc::new(Stub {
            subs: Default::default(),
            release: Semaphore::new(0),
            started: started_tx,
            finished: AtomicUsize::new(0),
            results: Default::default(),
            heard: Default::default(),
            panic_next: Default::default(),
        });
        let hub = ConverseHub::with_runner(cfg, stub.clone());
        H {
            hub,
            stub,
            started,
            seen: 0,
        }
    }

    fn harness() -> H {
        harness_with(ConverseConfig {
            wake_names: vec!["サフィーナ".into()],
            ..ConverseConfig::default()
        })
    }

    const WAIT: StdDuration = StdDuration::from_secs(2);

    /// Poll `cond` until it holds, failing after [`WAIT`].
    async fn wait_until(mut cond: impl FnMut() -> bool) {
        tokio::time::timeout(WAIT, async {
            while !cond() {
                tokio::time::sleep(StdDuration::from_millis(5)).await;
            }
        })
        .await
        .expect("condition should hold within 2 s");
    }

    fn live(device: &str, text: &str) -> LiveUtterance {
        live_from(device, text, SpeakerLabel::Unattributed)
    }

    fn live_from(device: &str, text: &str, speaker: SpeakerLabel) -> LiveUtterance {
        LiveUtterance {
            device: device.into(),
            utterance: Utterance {
                segment: "seg".into(),
                started_at: t0(),
                live: true,
                text: text.into(),
                speaker,
            },
        }
    }

    fn voice(name: &str) -> SpeakerLabel {
        SpeakerLabel::Registered {
            name: name.into(),
            score: 0.9,
        }
    }

    impl H {
        fn subscribe(&self, converse: bool) -> mpsc::Receiver<VoicePushItem> {
            let (tx, rx) = mpsc::channel(64);
            self.stub
                .subs
                .lock()
                .unwrap()
                .insert(DEV.into(), (tx, converse));
            rx
        }

        fn unsubscribe(&self) {
            self.stub.subs.lock().unwrap().remove(DEV);
        }

        async fn hear(&self, text: &str) {
            self.hub.live_at(t0(), live(DEV, text)).await;
        }

        async fn hear_from(&self, text: &str, speaker: SpeakerLabel) {
            self.hub.live_at(t0(), live_from(DEV, text, speaker)).await;
        }

        async fn next_turn(&mut self) -> Started {
            self.seen += 1;
            tokio::time::timeout(WAIT, self.started.recv())
                .await
                .expect("a turn should start")
                .expect("the stub is alive")
        }

        /// No turn beyond those seen has started. Turns start
        /// synchronously inside the hub call that queues them, so this
        /// needs no wait.
        fn no_turn(&self) {
            assert_eq!(self.hub.turns_started(), self.seen);
        }

        fn finished(&self) -> usize {
            self.stub.finished.load(Ordering::SeqCst)
        }

        fn release(&self) {
            self.stub.release.add_permits(1);
        }

        fn push(
            &self,
            text: &str,
        ) -> tokio::task::JoinHandle<Result<DeviceTurnOutcome, VoicePushError>> {
            let hub = self.hub.clone();
            let input = TurnInput::Push {
                task_name: None,
                user_text: text.into(),
                task_profile: None,
            };
            tokio::spawn(async move { hub.push(DEV.into(), input).await })
        }
    }

    fn name(item: VoicePushItem) -> &'static str {
        match item {
            VoicePushItem::Start { .. } => "start",
            VoicePushItem::AssistantText(_) => "text",
            VoicePushItem::AudioChunk(_) => "audio",
            VoicePushItem::Done => "done",
            VoicePushItem::Error(_) => "error",
            VoicePushItem::ConversationStarted => "conversation_started",
            VoicePushItem::ConversationEnded => "conversation_ended",
            VoicePushItem::Wake => "wake",
            VoicePushItem::Thinking => "thinking",
            VoicePushItem::Expression { .. } => "expression",
        }
    }

    /// Everything the device has been sent so far.
    fn names(rx: &mut mpsc::Receiver<VoicePushItem>) -> Vec<&'static str> {
        std::iter::from_fn(|| rx.try_recv().ok())
            .map(name)
            .collect()
    }

    /// The next `n` events, each waited for up to [`WAIT`].
    async fn take(rx: &mut mpsc::Receiver<VoicePushItem>, n: usize) -> Vec<&'static str> {
        let mut out = Vec::new();
        for _ in 0..n {
            let item = tokio::time::timeout(WAIT, rx.recv())
                .await
                .expect("an event should arrive")
                .expect("the channel is open");
            out.push(name(item));
        }
        out
    }

    #[tokio::test]
    async fn utterances_during_a_turn_merge_into_the_next() {
        let mut h = harness();
        let _rx = h.subscribe(true);
        h.hear("サフィーナ、最初").await;
        assert_eq!(h.next_turn().await, said("サフィーナ、最初", NAME));
        h.hear_from("a", voice("alice")).await;
        h.hear_from("b", voice("bob")).await;
        h.hear_from("c", voice("bob")).await;
        h.no_turn();
        h.release();
        assert_eq!(h.next_turn().await, said("a\nb\nc", None));
        // Each segment keeps its own speaker.
        let heard = h.stub.heard.lock().unwrap().last().cloned().unwrap();
        let speakers: Vec<_> = heard.into_iter().map(|h| h.speaker).collect();
        assert_eq!(speakers, [voice("alice"), voice("bob"), voice("bob")]);
        // Turn 1 ran to its end rather than being cancelled.
        assert_eq!(h.finished(), 1);
        h.release();
        wait_until(|| h.finished() == 2).await;
    }

    /// The agent judges whether it was addressed from the whole sentence,
    /// not only what followed the name.
    #[tokio::test]
    async fn a_name_wake_hands_the_agent_the_whole_sentence() {
        let mut h = harness();
        let _rx = h.subscribe(true);
        h.hear("昨日サフィーナが言ってた").await;
        assert_eq!(h.next_turn().await, said("昨日サフィーナが言ってた", NAME));
        h.release();
        // Later speech is passed on as heard.
        h.hear("それでね").await;
        assert_eq!(h.next_turn().await, said("それでね", None));
        h.release();
    }

    #[tokio::test]
    async fn a_push_waits_behind_a_running_turn_and_vice_versa() {
        let mut h = harness();
        let _rx = h.subscribe(true);
        h.hear("サフィーナ、天気は？").await;
        assert_eq!(h.next_turn().await, said("サフィーナ、天気は？", NAME));
        let push = h.push("タイマーです");
        wait_until(|| h.hub.queued(DEV) == 1).await;
        h.no_turn();
        h.release();
        assert_eq!(h.next_turn().await, Started::Push("タイマーです".into()));
        h.hear("ありがとう").await;
        h.no_turn();
        h.release();
        assert!(push.await.unwrap().is_ok());
        assert_eq!(h.next_turn().await, said("ありがとう", None));
        h.release();
    }

    #[tokio::test]
    async fn tracker_events_reach_the_device() {
        let h = harness();
        let mut rx = h.subscribe(true);
        h.hear("サフィーナ").await;
        h.hear("おしまい").await;
        assert_eq!(
            names(&mut rx),
            vec!["conversation_started", "wake", "conversation_ended"]
        );
        h.no_turn();
    }

    #[tokio::test]
    async fn the_first_utterance_after_a_name_only_wake_starts_the_conversation() {
        let mut h = harness();
        let _rx = h.subscribe(true);
        h.hear("サフィーナ").await;
        h.hear("明日の予定は？").await;
        assert_eq!(h.next_turn().await, said("明日の予定は？", NAME));
        h.release();
        h.hear("天気は？").await;
        assert_eq!(h.next_turn().await, said("天気は？", None));
        h.release();
    }

    #[tokio::test]
    async fn end_conversation_from_a_turn_ends_the_conversation() {
        let mut h = harness();
        let mut rx = h.subscribe(true);
        h.stub
            .results
            .lock()
            .unwrap()
            .push_back(Ok(DeviceTurnOutcome {
                end_requested: true,
                ..quiet()
            }));
        h.hear("サフィーナ、テレビの音だよ").await;
        h.next_turn().await;
        h.release();
        assert_eq!(
            take(&mut rx, 4).await,
            vec![
                "conversation_started",
                "thinking",
                "done",
                "conversation_ended"
            ]
        );
        assert_eq!(h.hub.tracker_state(DEV), Some(DeviceState::Idle));
    }

    #[tokio::test]
    async fn a_failed_turn_still_finishes_and_the_queue_runs() {
        let mut h = harness();
        let _rx = h.subscribe(true);
        h.stub
            .results
            .lock()
            .unwrap()
            .push_back(Err(VoicePushError::Other("tts".into())));
        h.hear("サフィーナ、一つ目").await;
        h.next_turn().await;
        h.hear("二つ目").await;
        h.release();
        assert_eq!(h.next_turn().await, said("二つ目", None));
        h.release();
        wait_until(|| h.finished() == 2).await;
        assert_eq!(h.hub.tracker_state(DEV), Some(DeviceState::Conversing));
    }

    /// A turn that spoke: one second of reply audio.
    fn spoke() -> DeviceTurnOutcome {
        DeviceTurnOutcome {
            reply_samples: 16_000,
            first_chunk_at: Some(Timestamp::now()),
            end_requested: false,
        }
    }

    #[tokio::test]
    async fn a_push_that_failed_or_said_nothing_opens_no_conversation() {
        for result in [Err(VoicePushError::Other("tts".into())), Ok(quiet())] {
            let mut h = harness();
            let mut rx = h.subscribe(true);
            h.stub.results.lock().unwrap().push_back(result);
            let push = h.push("タイマーです");
            h.next_turn().await;
            h.release();
            let _ = push.await.unwrap();
            assert_eq!(names(&mut rx), vec!["thinking", "done"]);
            assert_eq!(h.hub.tracker_state(DEV), Some(DeviceState::Idle));
            // Speech without the name still goes nowhere.
            h.hear("ありがとう").await;
            h.no_turn();
        }
    }

    #[tokio::test]
    async fn a_conversation_opened_by_a_push_carries_no_woken_note() {
        let mut h = harness();
        let mut rx = h.subscribe(true);
        h.stub.results.lock().unwrap().push_back(Ok(spoke()));
        let push = h.push("タイマーです");
        h.next_turn().await;
        h.release();
        assert!(push.await.unwrap().is_ok());
        assert_eq!(
            names(&mut rx),
            vec!["thinking", "done", "conversation_started"]
        );
        h.hear("ありがとう").await;
        assert_eq!(h.next_turn().await, said("ありがとう", None));
        h.release();
    }

    #[tokio::test]
    async fn queued_speech_is_dropped_when_the_conversation_ends() {
        let mut h = harness();
        let _rx = h.subscribe(true);
        h.hear("サフィーナ、一つ目").await;
        h.next_turn().await;
        h.hear("二つ目").await;
        let push = h.push("タイマーです");
        wait_until(|| h.hub.queued(DEV) == 2).await;
        h.hub.converse(DEV, false).await;
        assert_eq!(h.hub.queued(DEV), 1);
        h.release();
        // The push still runs; the speech for the ended conversation never does.
        assert_eq!(h.next_turn().await, Started::Push("タイマーです".into()));
        h.release();
        assert!(push.await.unwrap().is_ok());
        h.no_turn();
    }

    #[tokio::test]
    async fn queued_speech_is_dropped_when_the_agent_ends_the_conversation() {
        let mut h = harness();
        let mut rx = h.subscribe(true);
        h.stub
            .results
            .lock()
            .unwrap()
            .push_back(Ok(DeviceTurnOutcome {
                end_requested: true,
                ..quiet()
            }));
        h.hear("サフィーナ、テレビの音だよ").await;
        h.next_turn().await;
        h.hear("まだテレビ").await;
        h.release();
        assert_eq!(
            take(&mut rx, 4).await,
            vec![
                "conversation_started",
                "thinking",
                "done",
                "conversation_ended"
            ]
        );
        h.no_turn();
        assert_eq!(h.hub.queued(DEV), 0);
    }

    #[tokio::test]
    async fn interrupt_aborts_the_running_turn_only() {
        let mut h = harness();
        let mut rx = h.subscribe(true);
        assert!(!h.hub.interrupt(DEV).await);
        h.hear("サフィーナ、長い話をして").await;
        h.next_turn().await;
        h.hear("やっぱりいいや").await;
        assert!(h.hub.interrupt(DEV).await);
        assert_eq!(h.next_turn().await, said("やっぱりいいや", None));
        h.release();
        // `thinking` … `push_done` stay paired across the abort.
        assert_eq!(
            take(&mut rx, 5).await,
            vec![
                "conversation_started",
                "thinking",
                "done",
                "thinking",
                "done"
            ]
        );
        // The aborted turn never reached its own `push_done`.
        assert_eq!(h.finished(), 1);
    }

    #[tokio::test]
    async fn interrupting_a_push_resolves_its_caller() {
        let mut h = harness();
        let mut rx = h.subscribe(true);
        let push = h.push("タイマーです");
        h.next_turn().await;
        assert!(h.hub.interrupt(DEV).await);
        assert!(matches!(
            push.await.unwrap(),
            Err(VoicePushError::Other(m)) if m == "interrupted"
        ));
        // Cut off, not heard out: no conversation opens.
        assert_eq!(names(&mut rx), vec!["thinking", "done"]);
        assert_eq!(h.hub.tracker_state(DEV), Some(DeviceState::Idle));
    }

    #[tokio::test]
    async fn a_panicking_turn_does_not_wedge_the_device() {
        let mut h = harness();
        let mut rx = h.subscribe(true);
        h.stub.panic_next.store(true, Ordering::SeqCst);
        let push = h.push("タイマーです");
        h.next_turn().await;
        h.release();
        assert!(matches!(
            push.await.unwrap(),
            Err(VoicePushError::Other(m)) if m == "device turn panicked"
        ));
        // The device still gets its `push_done`, and no conversation.
        assert_eq!(names(&mut rx), vec!["thinking", "error", "done"]);
        assert_eq!(h.hub.tracker_state(DEV), Some(DeviceState::Idle));
        // The queue still runs.
        let push = h.push("二回目");
        assert_eq!(h.next_turn().await, Started::Push("二回目".into()));
        h.release();
        assert!(push.await.unwrap().is_ok());
    }

    #[tokio::test]
    async fn a_non_converse_subscriber_gets_pushes_without_conversation_events() {
        let mut h = harness();
        let mut rx = h.subscribe(false);
        h.hear("サフィーナ、聞こえる？").await;
        h.no_turn();
        let push = h.push("タイマーです");
        assert_eq!(h.next_turn().await, Started::Push("タイマーです".into()));
        h.release();
        assert!(push.await.unwrap().is_ok());
        assert_eq!(names(&mut rx), vec!["thinking", "done"]);
        assert_eq!(h.hub.tracker_state(DEV), None);
    }

    #[tokio::test]
    async fn a_push_to_an_unsubscribed_device_is_offline() {
        let h = harness();
        assert!(matches!(
            h.push("タイマーです").await.unwrap(),
            Err(VoicePushError::Offline)
        ));
    }

    #[tokio::test]
    async fn conversation_disabled_keeps_a_converse_device_idle() {
        let mut h = harness_with(ConverseConfig::default());
        let mut rx = h.subscribe(true);
        h.hub.converse(DEV, true).await;
        h.hear("サフィーナ、聞こえる？").await;
        let push = h.push("タイマーです");
        h.next_turn().await;
        h.release();
        assert!(push.await.unwrap().is_ok());
        assert_eq!(names(&mut rx), vec!["thinking", "done"]);
        assert_eq!(h.hub.tracker_state(DEV), None);
    }

    #[tokio::test]
    async fn converse_starts_and_stops_a_conversation() {
        let mut h = harness();
        let mut rx = h.subscribe(true);
        h.hub.converse(DEV, true).await;
        h.hear("天気は？").await;
        assert_eq!(h.next_turn().await, said("天気は？", BY_DEVICE));
        h.release();
        assert_eq!(
            take(&mut rx, 3).await,
            vec!["conversation_started", "thinking", "done"]
        );
        h.hub.converse(DEV, false).await;
        assert_eq!(names(&mut rx), vec!["conversation_ended"]);
    }

    #[tokio::test]
    async fn device_gone_mid_turn_drops_the_queue_and_resets() {
        let mut h = harness();
        let _old = h.subscribe(true);
        h.hear("サフィーナ、長い話をして").await;
        h.next_turn().await;
        let push = h.push("タイマーです");
        wait_until(|| h.hub.queued(DEV) == 1).await;
        h.unsubscribe();
        h.hub.device_gone(DEV).await;
        assert!(matches!(push.await.unwrap(), Err(VoicePushError::Offline)));
        assert_eq!(h.hub.tracker_state(DEV), None);

        let mut rx = h.subscribe(true);
        h.release();
        // The turn ran to its end, so its history is whole.
        wait_until(|| h.finished() == 1).await;
        // Nothing of the old conversation reaches the new subscription,
        // and the device starts idle: speech without the name is ignored.
        h.hear("天気は？").await;
        h.no_turn();
        assert_eq!(names(&mut rx), Vec::<&str>::new());
        assert_eq!(h.hub.tracker_state(DEV), Some(DeviceState::Idle));
    }

    /// What `voice/subscribe` does when a subscription replaces a live
    /// one: register the new channel, then `device_gone`.
    #[tokio::test]
    async fn a_replaced_subscription_starts_clean() {
        let mut h = harness();
        let _old = h.subscribe(true);
        h.hear("サフィーナ、長い話をして").await;
        h.next_turn().await;
        h.hear("二つ目").await;
        assert_eq!(h.hub.queued(DEV), 1);

        let mut rx = h.subscribe(false);
        h.hub.device_gone(DEV).await;
        assert_eq!(h.hub.queued(DEV), 0);
        assert_eq!(h.hub.tracker_state(DEV), None);

        // The running turn finishes into the history, and nothing of the
        // old conversation reaches the new stream.
        h.release();
        wait_until(|| h.finished() == 1).await;
        h.no_turn();
        assert_eq!(names(&mut rx), Vec::<&str>::new());
        assert!(!h.hub.interrupt(DEV).await);

        // A plain satellite now: a push brings no conversation events.
        let push = h.push("タイマーです");
        h.next_turn().await;
        h.release();
        assert!(push.await.unwrap().is_ok());
        assert_eq!(names(&mut rx), vec!["thinking", "done"]);
        assert_eq!(h.hub.tracker_state(DEV), None);
    }

    #[tokio::test]
    async fn live_utterances_for_unknown_or_unsubscribed_devices_are_ignored() {
        let h = harness();
        let mut rx = h.subscribe(true);
        let (live_tx, live_rx) = mpsc::channel(8);
        h.hub.spawn(Weak::new(), live_rx);
        live_tx
            .send(live("ghost", "サフィーナ、天気は？"))
            .await
            .unwrap();
        live_tx.send(live(DEV, "サフィーナ")).await.unwrap();
        // The loop is sequential: the ghost was handled before these.
        assert_eq!(take(&mut rx, 2).await, vec!["conversation_started", "wake"]);
        h.no_turn();
        assert_eq!(h.hub.tracker_state("ghost"), None);
    }

    /// A device that stops reading its stream holds up the hub loop for
    /// a bounded time only; the next device still hears its wake.
    #[tokio::test(start_paused = true)]
    async fn a_stalled_device_does_not_block_the_others() {
        let h = harness();
        let (stalled_tx, _stalled_rx) = mpsc::channel(1);
        stalled_tx.try_send(VoicePushItem::Thinking).unwrap();
        h.stub
            .subs
            .lock()
            .unwrap()
            .insert(DEV.into(), (stalled_tx, true));
        let (tx, mut other) = mpsc::channel(8);
        h.stub
            .subs
            .lock()
            .unwrap()
            .insert("desk-2".into(), (tx, true));
        let (live_tx, live_rx) = mpsc::channel(8);
        h.hub.spawn(Weak::new(), live_rx);
        live_tx.send(live(DEV, "サフィーナ")).await.unwrap();
        live_tx.send(live("desk-2", "サフィーナ")).await.unwrap();
        let got = tokio::time::timeout(StdDuration::from_secs(30), other.recv()).await;
        assert!(
            matches!(got, Ok(Some(VoicePushItem::ConversationStarted))),
            "{got:?}"
        );
    }

    #[tokio::test]
    async fn the_tick_ends_an_idle_conversation() {
        let h = harness();
        let mut rx = h.subscribe(true);
        h.hear("サフィーナ").await;
        h.hub
            .tick_at(t0() + jiff::SignedDuration::from_secs(19))
            .await;
        assert_eq!(names(&mut rx), vec!["conversation_started", "wake"]);
        h.hub
            .tick_at(t0() + jiff::SignedDuration::from_secs(20))
            .await;
        assert_eq!(names(&mut rx), vec!["conversation_ended"]);
    }
}
