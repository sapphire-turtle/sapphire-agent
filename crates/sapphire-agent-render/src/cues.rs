//! What the character does over time, whichever renderer draws it.
//!
//! A [`Behaviour`] takes a view's commands and yields the [`Cues`] of each
//! frame. Times are measured from one start, by whoever calls.

use std::collections::BTreeMap;
use std::ops::Range;
use std::time::Duration;

use bevy::math::Vec2;
use sapphire_agent_core::SPRITE_EXPRESSIONS;
use sapphire_agent_core::render::{AudioTag, Mood, ToWorker};

/// How long an expression takes to arrive.
const BLEND: Duration = Duration::from_millis(200);
/// How long the eyes take to turn.
const TURN: Duration = Duration::from_millis(150);
const BLINK: Duration = Duration::from_millis(150);
/// Seconds from one blink to the next.
const BLINK_EVERY: Range<f32> = 2.0..6.0;
/// How long the mouth takes to close after a reply.
const MOUTH_CLOSE: Duration = Duration::from_millis(100);
/// Where the eyes go while thinking.
const AWAY: Vec2 = Vec2::new(0.35, 0.5);

/// What the character does this frame.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Cues {
    /// The weight of each expression that shows; empty is neutral.
    pub emotions: BTreeMap<&'static str, f32>,
    /// The same as if each expression were at full intensity, for a renderer
    /// that shows one or not: half of a still picture is a ghost.
    pub shares: BTreeMap<&'static str, f32>,
    /// 0 open, 1 closed.
    pub blink: f32,
    /// 0 closed, 1 open.
    pub mouth: f32,
    /// -1 to 1 on each axis, x to the viewer's right and y up.
    pub gaze: Vec2,
    pub pose: Option<String>,
    /// An action to start, for one frame only.
    pub action: Option<String>,
    /// The place in the reply `mouth` belongs to.
    pub tag: Option<AudioTag>,
}

/// How far `now` is through `length` from `since`, 0 to 1.
fn progress(since: Duration, length: Duration, now: Duration) -> f32 {
    (now.saturating_sub(since).as_secs_f32() / length.as_secs_f32()).min(1.0)
}

fn finite(x: f32, min: f32, max: f32) -> f32 {
    if x.is_finite() {
        x.clamp(min, max)
    } else {
        0.0
    }
}

/// Weights on their way from some expressions to one.
#[derive(Clone, Default)]
struct Blend {
    /// The weights when the last change began, and the one they move to.
    from: BTreeMap<&'static str, f32>,
    to: Option<(&'static str, f32)>,
    since: Duration,
}

impl Blend {
    fn turn(&mut self, now: Duration, to: Option<(&'static str, f32)>) {
        self.from = self.at(now);
        self.to = to;
        self.since = now;
    }

    fn at(&self, now: Duration) -> BTreeMap<&'static str, f32> {
        let p = progress(self.since, BLEND, now);
        let mut weights = self.from.clone();
        for weight in weights.values_mut() {
            *weight *= 1.0 - p;
        }
        if let Some((name, weight)) = self.to {
            *weights.entry(name).or_default() += weight * p;
        }
        weights.retain(|_, weight| *weight > 0.0);
        weights
    }
}

/// One view's state between frames.
pub struct Behaviour {
    revert: Duration,
    rng: fastrand::Rng,

    emotions: Blend,
    shares: Blend,
    /// When expression and pose go back to their defaults.
    revert_at: Option<Duration>,

    /// When the current or next blink starts.
    blink_at: Duration,

    mouth: f32,
    mouth_end: Option<Duration>,
    tag: Option<AudioTag>,

    look: Option<Vec2>,
    mood: Mood,
    gaze_from: Vec2,
    gaze_to: Vec2,
    gaze_since: Duration,

    pose: Option<String>,
    action: Option<String>,
}

impl Behaviour {
    /// `revert` is how long expression and pose outlast their turn.
    pub fn new(revert: Duration, mut rng: fastrand::Rng) -> Self {
        let blink_at = blink_gap(&mut rng);
        Self {
            revert,
            rng,
            emotions: Blend::default(),
            shares: Blend::default(),
            revert_at: None,
            blink_at,
            mouth: 0.0,
            mouth_end: None,
            tag: None,
            look: None,
            mood: Mood::Neutral,
            gaze_from: Vec2::ZERO,
            gaze_to: Vec2::ZERO,
            gaze_since: Duration::ZERO,
            pose: None,
            action: None,
        }
    }

    pub fn set_revert(&mut self, revert: Duration) {
        self.revert = revert;
    }

    /// Take a command meant for this view; others change nothing.
    pub fn apply(&mut self, now: Duration, msg: &ToWorker) {
        match msg {
            ToWorker::Expression {
                name, intensity, ..
            } => {
                let known = SPRITE_EXPRESSIONS.into_iter().find(|e| e == name);
                self.show(now, known.map(|e| (e, finite(*intensity, 0.0, 1.0))));
            }
            ToWorker::Neutral { .. } => self.show(now, None),
            ToWorker::Pose { name, .. } => self.pose = Some(name.clone()),
            ToWorker::Action { name, .. } => self.action = Some(name.clone()),
            ToWorker::TurnStarted { .. } => self.revert_at = None,
            ToWorker::TurnFinished { .. } => self.revert_at = Some(now + self.revert),
            ToWorker::Mood { mood, .. } => {
                self.mood = *mood;
                self.turn_eyes(now);
            }
            ToWorker::Look { at, .. } => {
                self.look = at.map(|at| Vec2::from_array(at.map(|x| finite(x, -1.0, 1.0))));
                self.turn_eyes(now);
            }
            ToWorker::Mouth { open, tag, .. } => {
                self.mouth = finite(*open, 0.0, 1.0);
                self.mouth_end = None;
                self.tag = Some(*tag);
            }
            ToWorker::MouthEnd { .. } => {
                self.mouth_end = Some(now);
                self.tag = None;
            }
            _ => {}
        }
    }

    /// The cues at `now`.
    pub fn step(&mut self, now: Duration) -> Cues {
        if let Some(at) = self.revert_at.filter(|at| now >= *at) {
            // From when it was due, however late this frame is.
            self.show(at, None);
            self.pose = None;
            self.revert_at = None;
        }
        Cues {
            emotions: self.emotions.at(now),
            shares: self.shares.at(now),
            blink: self.blink(now),
            mouth: self.mouth
                * self
                    .mouth_end
                    .map_or(1.0, |end| 1.0 - progress(end, MOUTH_CLOSE, now)),
            gaze: self.gaze(now),
            pose: self.pose.clone(),
            action: self.action.take(),
            tag: self.tag,
        }
    }

    fn show(&mut self, now: Duration, emotion: Option<(&'static str, f32)>) {
        self.emotions.turn(now, emotion);
        let share = emotion.filter(|(_, intensity)| *intensity > 0.0);
        self.shares.turn(now, share.map(|(name, _)| (name, 1.0)));
    }

    fn blink(&mut self, now: Duration) -> f32 {
        if now >= self.blink_at + BLINK {
            let gap = blink_gap(&mut self.rng);
            self.blink_at += gap;
            // Nothing was drawn for a while: do not make up for it.
            if now >= self.blink_at {
                self.blink_at = now + gap;
            }
        }
        match now.checked_sub(self.blink_at) {
            Some(into) => 1.0 - (into.as_secs_f32() / BLINK.as_secs_f32() * 2.0 - 1.0).abs(),
            None => 0.0,
        }
    }

    /// Start turning the eyes to where they belong now.
    fn turn_eyes(&mut self, now: Duration) {
        let to = match self.mood {
            Mood::Thinking => AWAY,
            Mood::Neutral | Mood::Listening => self.look.unwrap_or_default(),
        };
        if to != self.gaze_to {
            self.gaze_from = self.gaze(now);
            self.gaze_to = to;
            self.gaze_since = now;
        }
    }

    fn gaze(&self, now: Duration) -> Vec2 {
        self.gaze_from
            .lerp(self.gaze_to, progress(self.gaze_since, TURN, now))
    }
}

fn blink_gap(rng: &mut fastrand::Rng) -> Duration {
    let Range { start, end } = BLINK_EVERY;
    Duration::from_secs_f32(start + rng.f32() * (end - start))
}

#[cfg(test)]
mod tests {
    use super::*;
    use sapphire_agent_core::render::{AudioTag, Mood};

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    fn behaviour() -> Behaviour {
        Behaviour::new(Duration::from_secs(30), fastrand::Rng::with_seed(7))
    }

    fn expression(name: &str, intensity: f32) -> ToWorker {
        ToWorker::Expression {
            view: 1,
            name: name.into(),
            intensity,
        }
    }

    fn emotion(cues: &Cues, name: &str) -> f32 {
        cues.emotions.get(name).copied().unwrap_or(0.0)
    }

    #[test]
    fn an_expression_arrives_in_200_ms() {
        let mut b = behaviour();
        b.apply(ms(1000), &expression("happy", 0.8));
        assert_eq!(emotion(&b.step(ms(1000)), "happy"), 0.0);
        assert!((emotion(&b.step(ms(1100)), "happy") - 0.4).abs() < 0.01);
        assert_eq!(emotion(&b.step(ms(1200)), "happy"), 0.8);
        assert_eq!(emotion(&b.step(ms(5000)), "happy"), 0.8);
    }

    #[test]
    fn a_weak_expression_still_arrives_whole() {
        let mut b = behaviour();
        b.apply(ms(0), &expression("happy", 0.3));
        assert!((b.step(ms(100)).shares["happy"] - 0.5).abs() < 0.01);
        assert_eq!(b.step(ms(200)).shares, [("happy", 1.0)].into());
        // Of no intensity at all, it is neutral.
        b.apply(ms(200), &expression("sad", 0.0));
        assert!(b.step(ms(400)).shares.is_empty());
    }

    #[test]
    fn switching_fades_the_old_one_out() {
        let mut b = behaviour();
        b.apply(ms(0), &expression("happy", 1.0));
        b.step(ms(500));
        b.apply(ms(500), &expression("sad", 1.0));
        let half = b.step(ms(600));
        assert!((emotion(&half, "happy") - 0.5).abs() < 0.01);
        assert!((emotion(&half, "sad") - 0.5).abs() < 0.01);
        let done = b.step(ms(700));
        assert_eq!(done.emotions, [("sad", 1.0)].into());
        // Interrupted half way: nothing jumps.
        b.apply(ms(700), &expression("angry", 1.0));
        b.step(ms(800));
        b.apply(ms(800), &expression("sad", 1.0));
        let turned = b.step(ms(800));
        assert!((emotion(&turned, "sad") - 0.5).abs() < 0.01);
        assert!((emotion(&turned, "angry") - 0.5).abs() < 0.01);
    }

    #[test]
    fn it_reverts_after_the_turn() {
        let mut b = behaviour();
        b.apply(ms(0), &ToWorker::TurnStarted { view: 1 });
        b.apply(ms(0), &expression("happy", 1.0));
        b.apply(ms(10_000), &ToWorker::TurnFinished { view: 1 });
        assert_eq!(emotion(&b.step(ms(39_900)), "happy"), 1.0);
        b.step(ms(40_000));
        assert!(b.step(ms(40_200)).emotions.is_empty());
    }

    #[test]
    fn a_new_turn_cancels_the_revert() {
        let mut b = behaviour();
        b.apply(ms(0), &expression("happy", 1.0));
        b.apply(ms(10_000), &ToWorker::TurnFinished { view: 1 });
        b.apply(ms(20_000), &ToWorker::TurnStarted { view: 1 });
        b.step(ms(40_000));
        assert_eq!(emotion(&b.step(ms(100_000)), "happy"), 1.0);
    }

    /// As the GUI did: a pose holds as long as an expression.
    #[test]
    fn a_pose_reverts_with_the_expression() {
        let mut b = behaviour();
        b.apply(
            ms(0),
            &ToWorker::Pose {
                view: 1,
                name: "sit".into(),
            },
        );
        b.apply(ms(0), &ToWorker::TurnFinished { view: 1 });
        assert_eq!(b.step(ms(29_000)).pose.as_deref(), Some("sit"));
        assert_eq!(b.step(ms(30_000)).pose, None);
    }

    #[test]
    fn neutral_does_not_wait() {
        let mut b = behaviour();
        b.apply(ms(0), &expression("happy", 1.0));
        b.step(ms(300));
        b.apply(ms(300), &ToWorker::Neutral { view: 1 });
        assert!(b.step(ms(500)).emotions.is_empty());
    }

    #[test]
    fn blinks_come_2_to_6_s_apart() {
        let mut b = behaviour();
        let mut starts = Vec::new();
        let (mut now, mut closed) = (0, false);
        while starts.len() < 201 {
            now += 5;
            let blinking = b.step(ms(now)).blink > 0.0;
            if blinking && !closed {
                starts.push(now);
            }
            closed = blinking;
        }
        let gaps: Vec<u64> = starts.windows(2).map(|w| w[1] - w[0]).collect();
        assert!(gaps.iter().all(|g| (1_990..=6_010).contains(g)), "{gaps:?}");
        // Irregular, over the whole range.
        assert!(gaps.iter().any(|g| *g < 3_000) && gaps.iter().any(|g| *g > 5_000));
    }

    #[test]
    fn a_blink_closes_and_opens() {
        let mut b = behaviour();
        let start = (1..).find(|n| b.step(ms(*n)).blink > 0.0).unwrap() - 1;
        assert!((b.step(ms(start + 75)).blink - 1.0).abs() < 0.02);
        assert!(b.step(ms(start + 151)).blink < 0.02);
        // A long pause leaves no blink half way, nor a burst of them.
        assert_eq!(b.step(ms(start + 3_600_000)).blink, 0.0);
        assert_eq!(b.step(ms(start + 3_600_100)).blink, 0.0);
    }

    #[test]
    fn the_mouth_follows_and_closes() {
        let mut b = behaviour();
        let tag = AudioTag {
            reply: 2,
            sample: 480,
        };
        b.apply(
            ms(0),
            &ToWorker::Mouth {
                view: 1,
                open: 0.7,
                tag,
            },
        );
        let cues = b.step(ms(10));
        assert_eq!((cues.mouth, cues.tag), (0.7, Some(tag)));
        b.apply(ms(20), &ToWorker::MouthEnd { view: 1 });
        let closing = b.step(ms(70));
        assert!(closing.mouth > 0.0 && closing.mouth < 0.7);
        assert_eq!(closing.tag, None);
        assert_eq!(b.step(ms(120)).mouth, 0.0);
    }

    #[test]
    fn thinking_looks_away() {
        let mut b = behaviour();
        let mood = |mood| ToWorker::Mood { view: 1, mood };
        b.apply(ms(0), &mood(Mood::Thinking));
        assert!(b.step(ms(1000)).gaze.y > 0.2);
        b.apply(ms(1000), &mood(Mood::Neutral));
        assert_eq!(b.step(ms(2000)).gaze, Vec2::ZERO);
    }

    #[test]
    fn listening_blinks_but_looks_ahead() {
        let mut b = behaviour();
        b.apply(
            ms(0),
            &ToWorker::Mood {
                view: 1,
                mood: Mood::Listening,
            },
        );
        let mut blinked = false;
        for n in 0..700 {
            let cues = b.step(ms(n * 10));
            blinked |= cues.blink > 0.0;
            assert_eq!(cues.gaze, Vec2::ZERO);
        }
        assert!(blinked);
    }

    #[test]
    fn an_action_shows_once() {
        let mut b = behaviour();
        b.apply(
            ms(0),
            &ToWorker::Action {
                view: 1,
                name: "wave".into(),
            },
        );
        b.apply(
            ms(0),
            &ToWorker::Pose {
                view: 1,
                name: "sit".into(),
            },
        );
        let first = b.step(ms(10));
        assert_eq!(
            (first.action.as_deref(), first.pose.as_deref()),
            (Some("wave"), Some("sit"))
        );
        let second = b.step(ms(20));
        assert_eq!((second.action, second.pose.as_deref()), (None, Some("sit")));
    }

    #[test]
    fn an_unknown_expression_is_neutral() {
        let mut b = behaviour();
        b.apply(ms(0), &expression("happy", 1.0));
        b.step(ms(500));
        b.apply(ms(500), &expression("smug", 1.0));
        assert!(b.step(ms(700)).emotions.is_empty());
    }

    #[test]
    fn values_out_of_range_are_clamped() {
        let mut b = behaviour();
        b.apply(ms(0), &expression("happy", 9.0));
        assert_eq!(emotion(&b.step(ms(200)), "happy"), 1.0);
        b.apply(ms(200), &expression("happy", f32::NAN));
        assert!(b.step(ms(400)).emotions.is_empty());
    }

    #[test]
    fn gaze_is_clamped() {
        let mut b = behaviour();
        let look = |at| ToWorker::Look { view: 1, at };
        b.apply(ms(0), &look(Some([5.0, -9.0])));
        assert_eq!(b.step(ms(1000)).gaze, Vec2::new(1.0, -1.0));
        b.apply(ms(1000), &look(Some([f32::NAN, 0.5])));
        assert_eq!(b.step(ms(2000)).gaze, Vec2::new(0.0, 0.5));
        b.apply(ms(2000), &look(None));
        assert_eq!(b.step(ms(3000)).gaze, Vec2::ZERO);
    }
}
