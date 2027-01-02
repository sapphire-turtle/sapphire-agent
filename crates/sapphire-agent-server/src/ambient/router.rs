//! Per-device segment routing.
//!
//! A device's [`DeviceState`] is driven by
//! [`ConversationTracker`](super::converse::tracker::ConversationTracker)
//! (server-side wake word, live conversation). The fork exists because that
//! changes what a segment *means*, and a decision point introduced later
//! would have to be threaded through the whole pipeline.

#[cfg(test)]
use super::ingest::Segment;

/// What a device is currently doing, as tracked by `ConversationTracker`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceState {
    Idle,
    Conversing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Disposition {
    /// Transcribe and store. No LLM turn.
    RecordOnly,
    /// Transcribe, store, and feed the conversation.
    RecordAndConverse,
}

/// Decide what to do with `seg`.
///
/// `live` gates the conversation branch unconditionally. This is the
/// safety property the explicit flag exists for: the agent must never
/// answer something said six hours ago because the recording of it just
/// arrived.
#[cfg(test)]
pub fn route(seg: &Segment, state: DeviceState) -> Disposition {
    route_live(seg.live, state)
}

/// [`route`] for callers that only have the `live` flag (the tracker).
pub fn route_live(live: bool, state: DeviceState) -> Disposition {
    if !live {
        return Disposition::RecordOnly;
    }
    match state {
        DeviceState::Idle => Disposition::RecordOnly,
        DeviceState::Conversing => Disposition::RecordAndConverse,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jiff::Timestamp;

    fn seg(live: bool) -> crate::ambient::ingest::Segment {
        crate::ambient::ingest::Segment {
            segment: "seg".into(),
            device: "pendant".into(),
            started_at: Timestamp::now(),
            live,
            pcm: vec![0; 16_000],
        }
    }

    #[test]
    fn replayed_audio_never_reaches_the_conversation_branch() {
        // Even if the device were somehow marked Conversing, audio recorded
        // hours ago must not be answered.
        assert_eq!(
            route(&seg(false), DeviceState::Conversing),
            Disposition::RecordOnly
        );
    }

    #[test]
    fn live_audio_from_an_idle_device_is_recorded_only() {
        assert_eq!(
            route(&seg(true), DeviceState::Idle),
            Disposition::RecordOnly
        );
    }

    #[test]
    fn live_audio_from_a_conversing_device_also_converses() {
        assert_eq!(
            route(&seg(true), DeviceState::Conversing),
            Disposition::RecordAndConverse
        );
    }
}
