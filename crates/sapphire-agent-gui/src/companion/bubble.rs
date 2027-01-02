//! The speech bubble: what it shows and for how long (spec §5).
//!
//! Pure. Times are the time since the app started, as the system calling
//! in measures it.

use std::time::Duration;

use sapphire_agent_core::AvatarConfig;
use sapphire_agent_core::render::{DisplayMode, choose};

const BASE: Duration = Duration::from_secs(3);
const PER_CHAR: Duration = Duration::from_millis(60);
const LONGEST: Duration = Duration::from_secs(20);

/// How long a reply of `text` stays in the bubble: 3 s plus 60 ms a
/// character, within 3–20 s. Characters, not bytes, so Japanese reads as
/// long as English.
pub fn bubble_duration(text: &str) -> Duration {
    let chars = u32::try_from(text.chars().count()).unwrap_or(u32::MAX);
    BASE.saturating_add(PER_CHAR.saturating_mul(chars))
        .clamp(BASE, LONGEST)
}

/// A reply in the bubble, shown until `until`.
#[derive(Clone, Debug, PartialEq)]
pub struct Bubble {
    pub text: String,
    pub until: Duration,
}

/// What the bubble says.
#[derive(Clone, Debug, PartialEq)]
pub enum BubbleContent {
    /// A turn is in flight.
    Thinking,
    Reply(String),
}

/// The bubble at `now`: thinking while a turn is `sending`, else the
/// latest reply until its time is up.
pub fn content(sending: bool, bubble: Option<&Bubble>, now: Duration) -> Option<BubbleContent> {
    if sending {
        return Some(BubbleContent::Thinking);
    }
    bubble
        .filter(|b| now < b.until)
        .map(|b| BubbleContent::Reply(b.text.clone()))
}

/// Why no character shows, which the bubble says while nothing else is
/// in it (spec, error handling). The placeholder stands in for each.
#[derive(Clone, Debug, PartialEq)]
pub enum Absence {
    /// The avatar has nothing for the display mode: none is set up, or not
    /// the section the mode asks for.
    NotSetUp,
    /// The avatar's config has not been read yet, and the latest try failed
    /// so.
    NotFetched(String),
    /// The agent cannot draw the avatar, so.
    CannotDraw(String),
}

/// What keeps the character from showing; `None` while it is `drawn`, or on
/// its way. `config` is the avatar's, once fetched, and `mode` how it is to
/// be drawn.
pub fn absence(
    drawn: bool,
    config: Option<&AvatarConfig>,
    mode: DisplayMode,
    cannot_draw: Option<&str>,
    cannot_fetch: Option<&str>,
) -> Option<Absence> {
    if drawn {
        return None;
    }
    if config.is_some_and(|config| choose(config, mode).is_none()) {
        return Some(Absence::NotSetUp);
    }
    if let Some(why) = cannot_draw {
        return Some(Absence::CannotDraw(why.to_owned()));
    }
    cannot_fetch
        .filter(|_| config.is_none())
        .map(|why| Absence::NotFetched(why.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_bubble_says_why_no_character_shows() {
        let auto = DisplayMode::Auto;
        let sprite = AvatarConfig {
            sprite: Some(Default::default()),
            ..Default::default()
        };
        // Drawn: nothing to say, even if the avatar has since broken.
        assert_eq!(absence(true, Some(&sprite), auto, Some("bad"), None), None);
        assert_eq!(absence(true, None, auto, None, Some("offline")), None);
        // On its way.
        assert_eq!(absence(false, Some(&sprite), auto, None, None), None);
        assert_eq!(absence(false, None, auto, None, None), None);
        assert_eq!(
            absence(false, Some(&sprite), auto, Some("no GPU"), Some("offline")),
            Some(Absence::CannotDraw("no GPU".into()))
        );
        // No avatar, or none for the mode.
        assert_eq!(
            absence(false, Some(&AvatarConfig::default()), auto, None, None),
            Some(Absence::NotSetUp)
        );
        assert_eq!(
            absence(false, Some(&sprite), DisplayMode::Vrm, Some("none"), None),
            Some(Absence::NotSetUp)
        );
        assert_eq!(
            absence(false, None, auto, None, Some("offline")),
            Some(Absence::NotFetched("offline".into()))
        );
    }

    #[test]
    fn duration_grows_with_text_and_is_clamped() {
        assert_eq!(bubble_duration(""), Duration::from_secs(3));
        assert_eq!(bubble_duration(&"a".repeat(50)), Duration::from_secs(6));
        assert_eq!(bubble_duration(&"a".repeat(1000)), Duration::from_secs(20));
        // Characters, not bytes.
        assert_eq!(bubble_duration(&"あ".repeat(50)), Duration::from_secs(6));
    }

    #[test]
    fn thinking_outranks_the_reply_which_shows_until_its_time() {
        let s = Duration::from_secs;
        let bubble = Bubble {
            text: "hi".into(),
            until: s(10),
        };
        assert_eq!(
            content(true, Some(&bubble), s(5)),
            Some(BubbleContent::Thinking)
        );
        assert_eq!(
            content(false, Some(&bubble), s(5)),
            Some(BubbleContent::Reply("hi".into()))
        );
        assert_eq!(content(false, Some(&bubble), s(10)), None);
        assert_eq!(content(false, None, s(5)), None);
        assert_eq!(content(true, None, s(5)), Some(BubbleContent::Thinking));
    }
}
