//! Pure controller state machine: events in, actions out.

use crate::board::{InputEvent, StateLabel};
use crate::config::Config;

#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    Input(InputEvent),
    Online,
    Offline,
    TalkAudioStarted,
    TalkDone,
    TalkError(String),
    BatteryLow,
    BatteryOk,
    Tick { now_ms: u64 },
}

#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    /// `segmenter.reset()`, then turn the mic on, so no audio from before
    /// the pause becomes pre-roll.
    StartCapture,
    /// Flush the segment, `segmenter.reset()`, then turn the mic off.
    StopCapture,
    /// Flush the segment; the mic stays on for the talk.
    PauseCapture,
    /// `segmenter.reset()` then continue.
    ResumeCapture,
    BeginTalkRecording,
    EndTalkRecording,
    BringRadioUp,
    SendTalk,
    StopPlayback,
    ShowError(String),
    PersistMuted(bool),
}

#[derive(Debug)]
pub struct Controller {
    state: StateLabel,
    user_muted: bool,
    battery_low: bool,
    online: bool,
    now_ms: u64,
    /// Release time of a talk whose send is waiting for the radio.
    pending_send: Option<u64>,
    grace_ms: u64,
    /// Tick time of the latest TalkPressed.
    talk_pressed_at: u64,
    talk_min_ms: u64,
}

impl Controller {
    pub fn new(muted: bool, cfg: &Config) -> (Self, Vec<Action>) {
        let c = Self {
            state: if muted {
                StateLabel::Muted
            } else {
                StateLabel::Capturing
            },
            user_muted: muted,
            battery_low: false,
            online: false,
            now_ms: 0,
            pending_send: None,
            grace_ms: cfg.talk_connect_grace_ms,
            talk_pressed_at: 0,
            talk_min_ms: cfg.talk_min_ms,
        };
        let actions = if muted {
            vec![]
        } else {
            vec![Action::StartCapture]
        };
        (c, actions)
    }

    pub fn state(&self) -> StateLabel {
        self.state
    }

    pub fn handle(&mut self, ev: Event) -> Vec<Action> {
        match ev {
            Event::Input(i) => self.input(i),
            Event::Online => {
                self.online = true;
                if self.pending_send.take().is_some() {
                    vec![Action::SendTalk]
                } else {
                    vec![]
                }
            }
            Event::Offline => {
                self.online = false;
                vec![]
            }
            Event::TalkAudioStarted => {
                if self.state == StateLabel::Thinking {
                    self.state = StateLabel::Speaking;
                }
                vec![]
            }
            Event::TalkDone if self.in_reply() => self.end_talk(vec![]),
            Event::TalkError(msg) if self.in_reply() => {
                self.end_talk(vec![Action::StopPlayback, Action::ShowError(msg)])
            }
            Event::TalkDone | Event::TalkError(_) => vec![],
            Event::BatteryLow => {
                self.battery_low = true;
                if self.state == StateLabel::Capturing {
                    self.state = StateLabel::Muted;
                    vec![Action::StopCapture]
                } else {
                    vec![]
                }
            }
            Event::BatteryOk => {
                self.battery_low = false;
                if self.state == StateLabel::Muted && !self.user_muted {
                    self.state = StateLabel::Capturing;
                    vec![Action::StartCapture]
                } else {
                    vec![]
                }
            }
            Event::Tick { now_ms } => {
                self.now_ms = now_ms;
                match self.pending_send {
                    Some(t) if now_ms > t.saturating_add(self.grace_ms) => {
                        self.end_talk(vec![Action::ShowError("offline".into())])
                    }
                    _ => vec![],
                }
            }
        }
    }

    fn in_reply(&self) -> bool {
        matches!(self.state, StateLabel::Thinking | StateLabel::Speaking)
    }

    fn input(&mut self, i: InputEvent) -> Vec<Action> {
        match (self.state, i) {
            (StateLabel::Capturing, InputEvent::TalkPressed) => {
                self.state = StateLabel::RecordingTalk;
                self.talk_pressed_at = self.now_ms;
                vec![
                    Action::PauseCapture,
                    Action::BeginTalkRecording,
                    Action::BringRadioUp,
                ]
            }
            (StateLabel::RecordingTalk, InputEvent::TalkReleased)
                if self.now_ms.saturating_sub(self.talk_pressed_at) < self.talk_min_ms =>
            {
                // Too short to be meant: drop it quietly.
                self.end_talk(vec![Action::EndTalkRecording])
            }
            (StateLabel::RecordingTalk, InputEvent::TalkReleased) => {
                self.state = StateLabel::Thinking;
                if self.online {
                    vec![Action::EndTalkRecording, Action::SendTalk]
                } else {
                    self.pending_send = Some(self.now_ms);
                    vec![Action::EndTalkRecording]
                }
            }
            (StateLabel::Capturing, InputEvent::MuteToggled) => {
                self.user_muted = true;
                self.state = StateLabel::Muted;
                vec![Action::StopCapture, Action::PersistMuted(true)]
            }
            (StateLabel::Muted, InputEvent::MuteToggled) => {
                self.user_muted = !self.user_muted;
                let persist = Action::PersistMuted(self.user_muted);
                if self.battery_low || self.user_muted {
                    // Capture stays off.
                    vec![persist]
                } else {
                    self.state = StateLabel::Capturing;
                    vec![Action::StartCapture, persist]
                }
            }
            _ => vec![],
        }
    }

    /// A talk is over: clear any pending send, then go back to capturing,
    /// or stay stopped if the battery went low meanwhile.
    fn end_talk(&mut self, mut actions: Vec<Action>) -> Vec<Action> {
        self.pending_send = None;
        if self.battery_low {
            self.state = StateLabel::Muted;
            actions.push(Action::StopCapture);
        } else {
            self.state = StateLabel::Capturing;
            actions.push(Action::ResumeCapture);
        }
        actions
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Action::*;

    fn ctl(muted: bool) -> Controller {
        Controller::new(muted, &Config::default()).0
    }

    fn input(c: &mut Controller, e: InputEvent) -> Vec<Action> {
        c.handle(Event::Input(e))
    }

    fn tick(c: &mut Controller, now_ms: u64) -> Vec<Action> {
        c.handle(Event::Tick { now_ms })
    }

    /// Releases the talk button once the minimum talk length has passed.
    fn release(c: &mut Controller) -> Vec<Action> {
        let t = c.now_ms + Config::default().talk_min_ms;
        tick(c, t);
        input(c, InputEvent::TalkReleased)
    }

    #[test]
    fn boots_capturing_unless_persisted_muted() {
        let (c, a) = Controller::new(false, &Config::default());
        assert_eq!(c.state(), StateLabel::Capturing);
        assert_eq!(a, vec![StartCapture]);
        let (c, a) = Controller::new(true, &Config::default());
        assert_eq!(c.state(), StateLabel::Muted);
        assert!(a.is_empty());
    }

    #[test]
    fn talk_happy_path() {
        let mut c = ctl(false);
        c.handle(Event::Online);
        assert_eq!(
            input(&mut c, InputEvent::TalkPressed),
            vec![PauseCapture, BeginTalkRecording, BringRadioUp]
        );
        assert_eq!(c.state(), StateLabel::RecordingTalk);
        assert_eq!(release(&mut c), vec![EndTalkRecording, SendTalk]);
        assert_eq!(c.state(), StateLabel::Thinking);
        assert!(c.handle(Event::TalkAudioStarted).is_empty());
        assert_eq!(c.state(), StateLabel::Speaking);
        assert_eq!(c.handle(Event::TalkDone), vec![ResumeCapture]);
        assert_eq!(c.state(), StateLabel::Capturing);
    }

    #[test]
    fn talk_waits_for_radio_then_sends() {
        let mut c = ctl(false);
        tick(&mut c, 10_000);
        input(&mut c, InputEvent::TalkPressed);
        assert_eq!(release(&mut c), vec![EndTalkRecording]);
        assert_eq!(c.state(), StateLabel::Thinking);
        assert!(tick(&mut c, 11_000).is_empty());
        tick(&mut c, 12_000);
        assert_eq!(c.handle(Event::Online), vec![SendTalk]);
        assert_eq!(c.state(), StateLabel::Thinking);
        // Sent: the grace no longer applies.
        assert!(tick(&mut c, 60_000).is_empty());
        assert_eq!(c.state(), StateLabel::Thinking);
    }

    #[test]
    fn talk_fails_when_not_online_within_grace() {
        let mut c = ctl(false);
        tick(&mut c, 1_000);
        input(&mut c, InputEvent::TalkPressed);
        release(&mut c); // at 1_500
        assert!(
            tick(&mut c, 6_500).is_empty(),
            "exactly at grace still waits"
        );
        assert_eq!(
            tick(&mut c, 6_501),
            vec![ShowError("offline".into()), ResumeCapture]
        );
        assert_eq!(c.state(), StateLabel::Capturing);
        // A late Online must not send a stale talk.
        assert!(c.handle(Event::Online).is_empty());
    }

    #[test]
    fn error_while_speaking_returns_to_capturing() {
        let mut c = ctl(false);
        c.handle(Event::Online);
        input(&mut c, InputEvent::TalkPressed);
        release(&mut c);
        c.handle(Event::TalkAudioStarted);
        assert_eq!(
            c.handle(Event::TalkError("boom".into())),
            vec![StopPlayback, ShowError("boom".into()), ResumeCapture]
        );
        assert_eq!(c.state(), StateLabel::Capturing);
    }

    #[test]
    fn error_while_thinking_returns_to_capturing() {
        let mut c = ctl(false);
        c.handle(Event::Online);
        input(&mut c, InputEvent::TalkPressed);
        release(&mut c);
        assert_eq!(
            c.handle(Event::TalkError("timeout".into())),
            vec![StopPlayback, ShowError("timeout".into()), ResumeCapture]
        );
        assert_eq!(c.state(), StateLabel::Capturing);
    }

    #[test]
    fn talk_events_ignored_in_other_states() {
        let mut c = ctl(false);
        assert!(c.handle(Event::TalkDone).is_empty());
        assert!(c.handle(Event::TalkAudioStarted).is_empty());
        assert!(c.handle(Event::TalkError("x".into())).is_empty());
        assert_eq!(c.state(), StateLabel::Capturing);
    }

    #[test]
    fn mute_toggles_and_persists() {
        let mut c = ctl(false);
        assert_eq!(
            input(&mut c, InputEvent::MuteToggled),
            vec![StopCapture, PersistMuted(true)]
        );
        assert_eq!(c.state(), StateLabel::Muted);
        assert_eq!(
            input(&mut c, InputEvent::MuteToggled),
            vec![StartCapture, PersistMuted(false)]
        );
        assert_eq!(c.state(), StateLabel::Capturing);
    }

    #[test]
    fn mute_ignored_while_talking() {
        let mut c = ctl(false);
        c.handle(Event::Online);
        input(&mut c, InputEvent::TalkPressed);
        assert!(input(&mut c, InputEvent::MuteToggled).is_empty());
        release(&mut c);
        assert!(input(&mut c, InputEvent::MuteToggled).is_empty());
        c.handle(Event::TalkAudioStarted);
        assert!(input(&mut c, InputEvent::MuteToggled).is_empty());
        assert_eq!(c.state(), StateLabel::Speaking);
    }

    #[test]
    fn press_ignored_while_muted_or_busy() {
        let mut c = ctl(true);
        assert!(input(&mut c, InputEvent::TalkPressed).is_empty());
        assert_eq!(c.state(), StateLabel::Muted);

        let mut c = ctl(false);
        c.handle(Event::Online);
        input(&mut c, InputEvent::TalkPressed);
        release(&mut c);
        assert!(input(&mut c, InputEvent::TalkPressed).is_empty());
        assert_eq!(c.state(), StateLabel::Thinking);
        c.handle(Event::TalkAudioStarted);
        assert!(input(&mut c, InputEvent::TalkPressed).is_empty());
        assert_eq!(c.state(), StateLabel::Speaking);
    }

    #[test]
    fn wake_does_nothing() {
        for muted in [false, true] {
            let mut c = ctl(muted);
            let before = c.state();
            assert!(input(&mut c, InputEvent::Wake).is_empty());
            assert_eq!(c.state(), before);
        }
    }

    #[test]
    fn low_battery_stops_and_recovery_restarts_capture() {
        let mut c = ctl(false);
        assert_eq!(c.handle(Event::BatteryLow), vec![StopCapture]);
        assert_eq!(c.state(), StateLabel::Muted);
        assert!(input(&mut c, InputEvent::TalkPressed).is_empty());
        assert_eq!(c.handle(Event::BatteryOk), vec![StartCapture]);
        assert_eq!(c.state(), StateLabel::Capturing);
    }

    #[test]
    fn battery_ok_does_not_unmute_a_user_mute() {
        let mut c = ctl(true);
        assert!(c.handle(Event::BatteryLow).is_empty());
        assert!(c.handle(Event::BatteryOk).is_empty());
        assert_eq!(c.state(), StateLabel::Muted);
    }

    #[test]
    fn online_before_release_sends_immediately_on_release() {
        let mut c = ctl(false);
        input(&mut c, InputEvent::TalkPressed);
        assert!(c.handle(Event::Online).is_empty());
        assert_eq!(release(&mut c), vec![EndTalkRecording, SendTalk]);
    }

    #[test]
    fn offline_after_online_makes_release_wait() {
        let mut c = ctl(false);
        c.handle(Event::Online);
        input(&mut c, InputEvent::TalkPressed);
        assert!(c.handle(Event::Offline).is_empty());
        assert_eq!(release(&mut c), vec![EndTalkRecording]);
        assert_eq!(c.handle(Event::Online), vec![SendTalk]);
    }

    #[test]
    fn battery_low_during_talk_ends_in_muted() {
        let mut c = ctl(false);
        c.handle(Event::Online);
        input(&mut c, InputEvent::TalkPressed);
        assert!(c.handle(Event::BatteryLow).is_empty());
        assert_eq!(c.state(), StateLabel::RecordingTalk);
        release(&mut c);
        assert_eq!(c.handle(Event::TalkDone), vec![StopCapture]);
        assert_eq!(c.state(), StateLabel::Muted);
        assert_eq!(c.handle(Event::BatteryOk), vec![StartCapture]);
        assert_eq!(c.state(), StateLabel::Capturing);
    }

    #[test]
    fn battery_low_during_talk_error_ends_in_muted() {
        let mut c = ctl(false);
        c.handle(Event::Online);
        input(&mut c, InputEvent::TalkPressed);
        release(&mut c);
        c.handle(Event::BatteryLow);
        assert_eq!(
            c.handle(Event::TalkError("e".into())),
            vec![StopPlayback, ShowError("e".into()), StopCapture]
        );
        assert_eq!(c.state(), StateLabel::Muted);
    }

    #[test]
    fn mute_toggled_during_battery_low_only_persists() {
        let mut c = ctl(false);
        c.handle(Event::BatteryLow);
        assert_eq!(
            input(&mut c, InputEvent::MuteToggled),
            vec![PersistMuted(true)]
        );
        assert_eq!(c.state(), StateLabel::Muted);
        // Battery recovers but the user mute holds.
        assert!(c.handle(Event::BatteryOk).is_empty());
        assert_eq!(c.state(), StateLabel::Muted);
        assert_eq!(
            input(&mut c, InputEvent::MuteToggled),
            vec![StartCapture, PersistMuted(false)]
        );
        assert_eq!(c.state(), StateLabel::Capturing);
    }

    #[test]
    fn unmute_during_battery_low_stays_off_until_battery_ok() {
        let mut c = ctl(true);
        c.handle(Event::BatteryLow);
        assert_eq!(
            input(&mut c, InputEvent::MuteToggled),
            vec![PersistMuted(false)]
        );
        assert_eq!(c.state(), StateLabel::Muted);
        assert_eq!(c.handle(Event::BatteryOk), vec![StartCapture]);
        assert_eq!(c.state(), StateLabel::Capturing);
    }

    #[test]
    fn short_press_is_dropped_and_capture_resumes() {
        let mut c = ctl(false);
        c.handle(Event::Online);
        tick(&mut c, 1_000);
        input(&mut c, InputEvent::TalkPressed);
        tick(&mut c, 1_499);
        assert_eq!(
            input(&mut c, InputEvent::TalkReleased),
            vec![EndTalkRecording, ResumeCapture]
        );
        assert_eq!(c.state(), StateLabel::Capturing);
        // Nothing is pending: a later Online or tick sends nothing.
        assert!(c.handle(Event::Online).is_empty());
        assert!(tick(&mut c, 60_000).is_empty());
    }

    #[test]
    fn press_of_exactly_talk_min_is_sent() {
        let mut c = ctl(false);
        c.handle(Event::Online);
        tick(&mut c, 1_000);
        input(&mut c, InputEvent::TalkPressed);
        tick(&mut c, 1_500);
        assert_eq!(
            input(&mut c, InputEvent::TalkReleased),
            vec![EndTalkRecording, SendTalk]
        );
        assert_eq!(c.state(), StateLabel::Thinking);
    }

    #[test]
    fn short_press_with_battery_low_ends_muted() {
        let mut c = ctl(false);
        input(&mut c, InputEvent::TalkPressed);
        c.handle(Event::BatteryLow);
        assert_eq!(
            input(&mut c, InputEvent::TalkReleased),
            vec![EndTalkRecording, StopCapture]
        );
        assert_eq!(c.state(), StateLabel::Muted);
    }
}
