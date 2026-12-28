//! Per-device conversation state machine (pure; the caller supplies time).
//!
//! `Idle` ⇄ `Conversing`. A live utterance with a wake name starts a
//! conversation; while conversing every live utterance is enqueued for the
//! agent until an end phrase, an `end_conversation` tool call, a device
//! stop, or silence for `idle_timeout_secs`.

use chrono::{DateTime, Duration, Utc};
use tracing::debug;

use super::matcher::{contains_end_phrase, match_wake};
use crate::ambient::router::{DeviceState, Disposition, route_live};
use crate::config::ConverseConfig;

/// Sample rate of the reply audio the echo window is measured in.
const REPLY_SAMPLE_RATE: i64 = 16_000;
/// Slack after the reply audio ends, for playback latency and room echo.
const ECHO_TAIL: Duration = Duration::seconds(1);

#[derive(Debug, Clone, PartialEq)]
pub enum SpeakerLabel {
    Registered { name: String, score: f32 },
    Unregistered { id: String },
    Unattributed,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Utterance {
    pub segment: String,
    pub started_at: DateTime<Utc>,
    pub live: bool,
    pub text: String,
    pub speaker: SpeakerLabel,
}

#[derive(Debug, Clone, PartialEq)]
pub enum TrackerEvent {
    ConversationStarted,
    ConversationEnded,
    /// A name-only wake: acknowledge, but do not call the agent.
    Wake,
    Enqueue(Utterance),
}

pub struct ConversationTracker {
    cfg: ConverseConfig,
    state: DeviceState,
    last_activity: Option<DateTime<Utc>>,
    turn_in_flight: bool,
    echo_window: Option<(DateTime<Utc>, DateTime<Utc>)>,
    /// When the last turn's reply audio finishes playing on the device;
    /// taken by the turn's `on_turn_done`.
    playback_end: Option<DateTime<Utc>>,
}

/// When reply audio that started playing at `first_chunk_at` finishes:
/// the device plays it in real time, however fast it was sent.
fn playback_end(first_chunk_at: DateTime<Utc>, samples: usize) -> DateTime<Utc> {
    let ms = samples as i64 * 1000 / REPLY_SAMPLE_RATE;
    first_chunk_at + Duration::milliseconds(ms)
}

impl ConversationTracker {
    pub fn new(cfg: ConverseConfig) -> Self {
        Self {
            cfg,
            state: DeviceState::Idle,
            last_activity: None,
            turn_in_flight: false,
            echo_window: None,
            playback_end: None,
        }
    }

    #[cfg(test)]
    pub fn state(&self) -> DeviceState {
        self.state
    }

    pub fn on_utterance(&mut self, now: DateTime<Utc>, u: Utterance) -> Vec<TrackerEvent> {
        // Replayed audio never wakes or converses: only a live segment can
        // reach the conversation branch at all.
        if route_live(u.live, DeviceState::Conversing) != Disposition::RecordAndConverse {
            return Vec::new();
        }
        // The device's own TTS picked up by its microphone.
        if let Some((from, to)) = self.echo_window
            && u.started_at >= from
            && u.started_at <= to
        {
            debug!(
                "converse: dropping live segment {} as echo of the reply \
                 (started {}, echo window {from} – {to})",
                u.segment, u.started_at
            );
            return Vec::new();
        }
        match self.state {
            DeviceState::Idle => self.idle_utterance(now, u),
            DeviceState::Conversing => self.conversing_utterance(now, u),
        }
    }

    fn idle_utterance(&mut self, now: DateTime<Utc>, u: Utterance) -> Vec<TrackerEvent> {
        let Some(wake) = match_wake(&u.text, &self.cfg.wake_names) else {
            return Vec::new();
        };
        if contains_end_phrase(&wake.rest, &self.cfg.end_phrases) {
            return Vec::new();
        }
        self.state = DeviceState::Conversing;
        self.last_activity = Some(now);
        let mut events = vec![TrackerEvent::ConversationStarted];
        if wake.rest.trim().is_empty() {
            events.push(TrackerEvent::Wake);
        } else {
            // The whole utterance, name and all: the agent judges from it
            // whether it was addressed at all.
            events.push(TrackerEvent::Enqueue(u));
        }
        events
    }

    fn conversing_utterance(&mut self, now: DateTime<Utc>, u: Utterance) -> Vec<TrackerEvent> {
        if contains_end_phrase(&u.text, &self.cfg.end_phrases) {
            return self.end();
        }
        self.last_activity = Some(now);
        vec![TrackerEvent::Enqueue(u)]
    }

    /// The turn about to be reported done sent `samples` of reply audio,
    /// the first at `first_chunk_at`.
    pub fn on_reply_audio(&mut self, first_chunk_at: DateTime<Utc>, samples: usize) {
        let end = playback_end(first_chunk_at, samples);
        self.echo_window = Some((first_chunk_at, end + ECHO_TAIL));
        self.playback_end = Some(end);
    }

    /// A turn finished sending. The idle clock starts when its reply
    /// finishes playing, not when the last chunk was sent.
    pub fn on_turn_done(&mut self, now: DateTime<Utc>, was_push: bool) -> Vec<TrackerEvent> {
        self.turn_in_flight = false;
        let played = self.playback_end.take();
        self.last_activity = Some(played.map_or(now, |end| end.max(now)));
        if was_push && self.state == DeviceState::Idle {
            self.state = DeviceState::Conversing;
            return vec![TrackerEvent::ConversationStarted];
        }
        Vec::new()
    }

    pub fn on_device_start(&mut self, now: DateTime<Utc>) -> Vec<TrackerEvent> {
        self.last_activity = Some(now);
        if self.state == DeviceState::Idle {
            self.state = DeviceState::Conversing;
            return vec![TrackerEvent::ConversationStarted];
        }
        Vec::new()
    }

    pub fn on_device_stop(&mut self) -> Vec<TrackerEvent> {
        self.end()
    }

    pub fn on_end_tool(&mut self) -> Vec<TrackerEvent> {
        self.end()
    }

    pub fn on_tick(&mut self, now: DateTime<Utc>) -> Vec<TrackerEvent> {
        if self.state != DeviceState::Conversing || self.turn_in_flight {
            return Vec::new();
        }
        let timeout = Duration::seconds(self.cfg.idle_timeout_secs as i64);
        match self.last_activity {
            Some(last) if now - last >= timeout => self.end(),
            _ => Vec::new(),
        }
    }

    pub fn set_turn_in_flight(&mut self, in_flight: bool) {
        self.turn_in_flight = in_flight;
    }

    fn end(&mut self) -> Vec<TrackerEvent> {
        if self.state == DeviceState::Idle {
            return Vec::new();
        }
        self.state = DeviceState::Idle;
        self.last_activity = None;
        self.turn_in_flight = false;
        vec![TrackerEvent::ConversationEnded]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn t0() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 28, 9, 0, 0).unwrap()
    }
    fn secs(n: i64) -> Duration {
        Duration::seconds(n)
    }
    fn cfg() -> ConverseConfig {
        ConverseConfig {
            wake_names: vec!["サフィーナ".into()],
            ..ConverseConfig::default()
        }
    }
    fn utt(text: &str, live: bool, at: DateTime<Utc>) -> Utterance {
        Utterance {
            segment: "seg".into(),
            started_at: at,
            live,
            text: text.into(),
            speaker: SpeakerLabel::Registered {
                name: "fluo".into(),
                score: 0.9,
            },
        }
    }
    fn live(text: &str) -> Utterance {
        utt(text, true, t0())
    }
    fn woken() -> ConversationTracker {
        let mut t = ConversationTracker::new(cfg());
        t.on_utterance(t0(), live("サフィーナ"));
        t
    }

    #[test]
    fn replayed_utterance_with_the_name_does_not_wake() {
        let mut t = ConversationTracker::new(cfg());
        assert!(
            t.on_utterance(t0(), utt("サフィーナ", false, t0()))
                .is_empty()
        );
        assert_eq!(t.state(), DeviceState::Idle);
    }

    #[test]
    fn name_only_wakes_without_a_turn() {
        let mut t = ConversationTracker::new(cfg());
        let ev = t.on_utterance(t0(), live("サフィーナ"));
        assert_eq!(
            ev,
            vec![TrackerEvent::ConversationStarted, TrackerEvent::Wake]
        );
        assert_eq!(t.state(), DeviceState::Conversing);
    }

    #[test]
    fn name_and_request_wakes_and_enqueues_the_whole_utterance() {
        let mut t = ConversationTracker::new(cfg());
        let ev = t.on_utterance(t0(), live("ねえサフィーナ、明日の予定は？"));
        assert_eq!(ev.len(), 2);
        assert_eq!(ev[0], TrackerEvent::ConversationStarted);
        let TrackerEvent::Enqueue(u) = &ev[1] else {
            panic!("{ev:?}")
        };
        // The agent needs the whole sentence to judge whether it was
        // addressed at all.
        assert_eq!(u.text, "ねえサフィーナ、明日の予定は？");
        assert_eq!(
            u.speaker,
            SpeakerLabel::Registered {
                name: "fluo".into(),
                score: 0.9
            }
        );
    }

    #[test]
    fn conversing_enqueues_without_the_name() {
        let mut t = woken();
        assert_eq!(
            t.on_utterance(t0(), live("天気は？")),
            vec![TrackerEvent::Enqueue(live("天気は？"))]
        );
    }

    #[test]
    fn conversing_keeps_a_wake_name_in_the_enqueued_text() {
        let mut t = woken();
        let ev = t.on_utterance(t0(), live("サフィーナ、天気は？"));
        assert_eq!(
            ev,
            vec![TrackerEvent::Enqueue(live("サフィーナ、天気は？"))]
        );
    }

    #[test]
    fn end_phrase_ends_and_is_not_enqueued() {
        let mut t = woken();
        assert_eq!(
            t.on_utterance(t0(), live("おしまい")),
            vec![TrackerEvent::ConversationEnded]
        );
        assert_eq!(t.state(), DeviceState::Idle);
    }

    #[test]
    fn end_phrase_in_idle_does_nothing() {
        let mut t = ConversationTracker::new(cfg());
        assert!(t.on_utterance(t0(), live("おしまい")).is_empty());
        assert_eq!(t.state(), DeviceState::Idle);
    }

    #[test]
    fn wake_with_an_end_phrase_in_the_rest_stays_idle() {
        let mut t = ConversationTracker::new(cfg());
        assert!(
            t.on_utterance(t0(), live("サフィーナ、おしまい"))
                .is_empty()
        );
        assert_eq!(t.state(), DeviceState::Idle);
    }

    #[test]
    fn idle_timeout_ends_after_20s_of_no_activity() {
        let mut t = woken();
        assert!(t.on_tick(t0() + secs(19)).is_empty());
        assert_eq!(
            t.on_tick(t0() + secs(20)),
            vec![TrackerEvent::ConversationEnded]
        );
    }

    #[test]
    fn enqueued_utterance_refreshes_the_idle_clock() {
        let mut t = woken();
        t.on_utterance(t0() + secs(15), live("天気は？"));
        assert!(t.on_tick(t0() + secs(34)).is_empty());
        assert_eq!(
            t.on_tick(t0() + secs(35)),
            vec![TrackerEvent::ConversationEnded]
        );
    }

    #[test]
    fn idle_clock_paused_during_a_turn() {
        let mut t = woken();
        t.set_turn_in_flight(true);
        assert!(t.on_tick(t0() + secs(60)).is_empty());
        assert!(t.on_turn_done(t0() + secs(60), false).is_empty());
        assert!(t.on_tick(t0() + secs(79)).is_empty());
        assert_eq!(
            t.on_tick(t0() + secs(80)),
            vec![TrackerEvent::ConversationEnded]
        );
    }

    #[test]
    fn idle_clock_counts_from_the_end_of_playback() {
        let mut t = woken();
        t.set_turn_in_flight(true);
        // A minute of reply audio, sent in a burst well before it plays out.
        t.on_reply_audio(t0() + secs(1), 60 * 16_000);
        assert!(t.on_turn_done(t0() + secs(5), false).is_empty());
        assert!(t.on_tick(t0() + secs(25)).is_empty());
        assert!(t.on_tick(t0() + secs(80)).is_empty());
        assert_eq!(
            t.on_tick(t0() + secs(81)),
            vec![TrackerEvent::ConversationEnded]
        );
    }

    #[test]
    fn push_done_enters_conversing() {
        let mut t = ConversationTracker::new(cfg());
        assert_eq!(
            t.on_turn_done(t0(), true),
            vec![TrackerEvent::ConversationStarted]
        );
        assert_eq!(t.state(), DeviceState::Conversing);
    }

    #[test]
    fn echo_window_drops_own_voice() {
        let mut t = woken();
        t.on_reply_audio(t0(), 48_000);
        let ms = |n: i64| t0() + Duration::milliseconds(n);
        assert!(
            t.on_utterance(t0() + secs(5), utt("こんにちは", true, ms(2000)))
                .is_empty()
        );
        let late = utt("天気は？", true, ms(4500));
        assert_eq!(
            t.on_utterance(t0() + secs(6), late.clone()),
            vec![TrackerEvent::Enqueue(late)]
        );
    }

    #[test]
    fn echo_window_applies_in_idle_and_does_not_refresh_the_clock() {
        let mut t = ConversationTracker::new(cfg());
        t.on_reply_audio(t0(), 16_000);
        assert!(
            t.on_utterance(t0(), utt("サフィーナ", true, t0() + secs(1)))
                .is_empty()
        );
        assert_eq!(t.state(), DeviceState::Idle);

        let mut t = woken();
        t.on_reply_audio(t0(), 16_000);
        t.on_utterance(t0() + secs(10), utt("ノイズ", true, t0() + secs(1)));
        assert_eq!(
            t.on_tick(t0() + secs(20)),
            vec![TrackerEvent::ConversationEnded]
        );
    }

    #[test]
    fn disabled_config_never_wakes() {
        let mut t = ConversationTracker::new(ConverseConfig::default());
        assert!(t.on_utterance(t0(), live("サフィーナ")).is_empty());
        assert_eq!(t.state(), DeviceState::Idle);
    }

    #[test]
    fn device_start_and_stop() {
        let mut t = ConversationTracker::new(cfg());
        assert_eq!(
            t.on_device_start(t0()),
            vec![TrackerEvent::ConversationStarted]
        );
        assert!(t.on_device_start(t0()).is_empty());
        assert_eq!(t.on_device_stop(), vec![TrackerEvent::ConversationEnded]);
        assert!(t.on_end_tool().is_empty());
    }

    #[test]
    fn end_tool_ends_a_conversation() {
        let mut t = woken();
        assert_eq!(t.on_end_tool(), vec![TrackerEvent::ConversationEnded]);
        assert_eq!(t.state(), DeviceState::Idle);
    }
}
