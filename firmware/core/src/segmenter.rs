//! Cuts a frame stream into speech segments with pre-roll and hangover.

use std::collections::VecDeque;

use crate::config::{SAMPLE_RATE, VadConfig};
use crate::vad::{FRAME_MS, FRAME_SAMPLES, Vad};

/// Frames further apart than this are not contiguous (a stall, mute or
/// overrun lies between them).
const MAX_FRAME_STEP_MS: u64 = 2 * FRAME_MS as u64;
const SAMPLES_PER_MS: u64 = SAMPLE_RATE as u64 / 1000;

#[derive(Debug, Clone, PartialEq)]
pub struct Segment {
    /// Boot-relative capture time of the first sample.
    pub start_boot_ms: u64,
    pub pcm: Vec<i16>,
    pub speech_ms: u32,
}

struct Open {
    start_boot_ms: u64,
    pcm: Vec<i16>,
    speech_frames: u32,
    quiet_frames: u32,
}

pub struct Segmenter {
    vad: Vad,
    pre_roll_frames: usize,
    hangover_frames: u32,
    max_samples: usize,
    min_speech_ms: u32,
    /// `(boot_ms, frame)` of the latest non-speech frames.
    pre_roll: VecDeque<(u64, [i16; FRAME_SAMPLES])>,
    open: Option<Open>,
}

impl Segmenter {
    pub fn new(cfg: &VadConfig) -> Self {
        let pre_roll_frames = (cfg.pre_roll_ms / FRAME_MS) as usize;
        Self {
            vad: Vad::new(cfg),
            pre_roll_frames,
            hangover_frames: cfg.hangover_ms / FRAME_MS,
            max_samples: (cfg.max_segment_ms as usize * SAMPLE_RATE as usize) / 1000,
            min_speech_ms: cfg.min_speech_ms,
            pre_roll: VecDeque::with_capacity(pre_roll_frames),
            open: None,
        }
    }

    /// A segment buffer sized once for the longest segment, so it never
    /// regrows while recording.
    fn open_at(&self, start_boot_ms: u64) -> Open {
        Open {
            start_boot_ms,
            pcm: Vec::with_capacity(self.max_samples),
            speech_frames: 0,
            quiet_frames: 0,
        }
    }

    /// `boot_ms` is the boot-relative capture time of `frame[0]`.
    pub fn push(&mut self, boot_ms: u64, frame: &[i16; FRAME_SAMPLES]) -> Option<Segment> {
        let speech = self.vad.is_speech(frame);
        if self.open.is_none() {
            if speech {
                // Prepend only the pre-roll run that leads up to this frame
                // without a gap; anything before a gap is stale.
                let mut next = boot_ms;
                let mut keep = 0;
                for &(t, _) in self.pre_roll.iter().rev() {
                    if next.saturating_sub(t) > MAX_FRAME_STEP_MS {
                        break;
                    }
                    next = t;
                    keep += 1;
                }
                let stale = self.pre_roll.len() - keep;
                self.pre_roll.drain(..stale);
                let mut open = self.open_at(next);
                for (_, f) in self.pre_roll.drain(..) {
                    open.pcm.extend_from_slice(&f);
                }
                self.open = Some(open);
            } else {
                if self.pre_roll_frames > 0 {
                    if self.pre_roll.len() == self.pre_roll_frames {
                        self.pre_roll.pop_front();
                    }
                    self.pre_roll.push_back((boot_ms, *frame));
                }
                return None;
            }
        }
        let open = self.open.as_mut().expect("opened above");

        open.pcm.extend_from_slice(frame);
        if speech {
            open.speech_frames += 1;
            open.quiet_frames = 0;
        } else {
            open.quiet_frames += 1;
        }
        if open.quiet_frames >= self.hangover_frames {
            self.flush()
        } else if open.pcm.len() >= self.max_samples {
            // Cut without a gap: the next segment starts exactly where this
            // one ends and keeps the hangover count.
            let next_start = open.start_boot_ms + open.pcm.len() as u64 / SAMPLES_PER_MS;
            let quiet_frames = open.quiet_frames;
            let cut = self.flush();
            let mut next = self.open_at(next_start);
            next.quiet_frames = quiet_frames;
            self.open = Some(next);
            cut
        } else {
            None
        }
    }

    /// Close the open segment now (talk, mute, low battery). Applies min_speech.
    pub fn flush(&mut self) -> Option<Segment> {
        let open = self.open.take()?;
        let speech_ms = open.speech_frames * FRAME_MS;
        (speech_ms >= self.min_speech_ms).then_some(Segment {
            start_boot_ms: open.start_boot_ms,
            pcm: open.pcm,
            speech_ms,
        })
    }

    /// Forget pre-roll and any open segment (call after a pause so stale
    /// audio is not prepended). The VAD's noise floor is kept.
    pub fn reset(&mut self) {
        self.pre_roll.clear();
        self.open = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn silence(n: usize) -> Vec<[i16; FRAME_SAMPLES]> {
        vec![[0; FRAME_SAMPLES]; n]
    }

    /// 1 kHz sine, phase-continuous across frames.
    fn tone(n: usize, amp: f32) -> Vec<[i16; FRAME_SAMPLES]> {
        (0..n)
            .map(|f| {
                let mut fr = [0i16; FRAME_SAMPLES];
                for (i, s) in fr.iter_mut().enumerate() {
                    let t = (f * FRAME_SAMPLES + i) as f32 / SAMPLE_RATE as f32;
                    *s = (amp * (2.0 * std::f32::consts::PI * 1000.0 * t).sin()) as i16;
                }
                fr
            })
            .collect()
    }

    /// Deterministic LCG noise with the given peak.
    fn noise(n: usize, peak: i32) -> Vec<[i16; FRAME_SAMPLES]> {
        let mut x: u32 = 12345;
        (0..n)
            .map(|_| {
                let mut fr = [0i16; FRAME_SAMPLES];
                for s in fr.iter_mut() {
                    x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    let r = (x >> 16) as i32 % (2 * peak + 1) - peak;
                    *s = r as i16;
                }
                fr
            })
            .collect()
    }

    /// Pushes contiguous frames starting at `start_ms`; returns the closed
    /// segments and the capture time of the next frame.
    fn push_from(
        seg: &mut Segmenter,
        start_ms: u64,
        frames: &[[i16; FRAME_SAMPLES]],
    ) -> (Vec<Segment>, u64) {
        let mut out = Vec::new();
        let mut t = start_ms;
        for f in frames {
            out.extend(seg.push(t, f));
            t += u64::from(FRAME_MS);
        }
        (out, t)
    }

    fn run(frames: &[Vec<[i16; FRAME_SAMPLES]>]) -> (Segmenter, Vec<Segment>) {
        let mut seg = Segmenter::new(&VadConfig::default());
        let all: Vec<_> = frames.iter().flatten().copied().collect();
        let (out, _) = push_from(&mut seg, 0, &all);
        (seg, out)
    }

    #[test]
    fn silence_yields_nothing() {
        let (mut s, out) = run(&[silence(500)]);
        assert!(out.is_empty());
        assert!(s.flush().is_none());
    }

    #[test]
    fn burst_yields_segment_with_pre_roll() {
        let (mut s, out) = run(&[silence(100), tone(50, 8000.0), silence(150)]);
        assert_eq!(out.len(), 1);
        assert!(s.flush().is_none());
        let g = &out[0];
        assert_eq!(g.start_boot_ms, 2_000 - 500);
        assert!((980..=1020).contains(&g.speech_ms), "{}", g.speech_ms);
        assert_eq!(g.pcm.len(), 8_000 + 16_000 + 24_000);
    }

    #[test]
    fn blip_under_min_speech_is_dropped() {
        let (mut s, out) = run(&[silence(100), tone(10, 8000.0), silence(150)]);
        assert!(out.is_empty());
        assert!(s.flush().is_none());
    }

    /// Speech-like signal: 400 ms tone bursts separated by 100 ms of silence.
    /// The gaps are shorter than the hangover, so it stays one stream, and
    /// they let the noise floor see quiet frames the way real speech does.
    fn speech_like(n: usize) -> Vec<[i16; FRAME_SAMPLES]> {
        speech_over(silence(n))
    }

    /// The same bursts with `background` showing through the gaps.
    fn speech_over(background: Vec<[i16; FRAME_SAMPLES]>) -> Vec<[i16; FRAME_SAMPLES]> {
        tone(background.len(), 8000.0)
            .into_iter()
            .zip(background)
            .enumerate()
            .map(|(i, (t, b))| if i % 25 < 20 { t } else { b })
            .collect()
    }

    #[test]
    fn long_speech_is_cut_at_30s_without_gap() {
        let (mut s, out) = run(&[silence(100), speech_like(3500), silence(150)]);
        assert!(s.flush().is_none());
        assert_eq!(out.len(), 3);
        assert_eq!(out[0].pcm.len(), 480_000);
        for w in out.windows(2) {
            assert_eq!(
                w[1].start_boot_ms,
                w[0].start_boot_ms + w[0].pcm.len() as u64 / 16
            );
        }
    }

    #[test]
    fn flush_closes_open_segment() {
        let (mut s, out) = run(&[silence(50), tone(50, 8000.0)]);
        assert!(out.is_empty());
        let g = s.flush().expect("open segment");
        assert!((980..=1020).contains(&g.speech_ms), "{}", g.speech_ms);
        assert!(s.flush().is_none());
    }

    #[test]
    fn reset_drops_pre_roll_and_open_segment() {
        let mut seg = Segmenter::new(&VadConfig::default());
        let (_, t) = push_from(&mut seg, 0, &[silence(50), tone(50, 8000.0)].concat());
        seg.reset();
        assert!(seg.flush().is_none());
        // Pre-roll is gone too: a tone right after the reset starts at itself.
        let (_, t) = push_from(&mut seg, t, &silence(10));
        seg.reset();
        let (out, _) = push_from(&mut seg, t, &[tone(50, 8000.0), silence(150)].concat());
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].start_boot_ms, t);
        assert_eq!(out[0].pcm.len(), (50 + 75) * FRAME_SAMPLES);
    }

    #[test]
    fn pre_roll_across_a_time_gap_is_not_prepended() {
        let mut seg = Segmenter::new(&VadConfig::default());
        // 200 ms of quiet, then capture stalls until 5 s (mute, overrun).
        push_from(&mut seg, 0, &silence(10));
        // 100 ms of quiet after the gap is the only valid pre-roll.
        let (_, t) = push_from(&mut seg, 5_000, &silence(5));
        assert_eq!(t, 5_100);
        let (out, _) = push_from(&mut seg, t, &[tone(50, 8000.0), silence(150)].concat());
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].start_boot_ms, 5_000);
        assert_eq!(out[0].pcm.len(), (5 + 50 + 75) * FRAME_SAMPLES);
    }

    #[test]
    fn speech_inside_hangover_continues_the_segment() {
        let (mut s, out) = run(&[
            silence(50),
            tone(50, 8000.0),
            silence(50),
            tone(50, 8000.0),
            silence(150),
        ]);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].pcm.len(), (25 + 50 + 50 + 50 + 75) * FRAME_SAMPLES);
        assert!(s.flush().is_none());
    }

    #[test]
    fn noise_step_does_not_lock_into_speech() {
        // 5 s of quiet noise, then a +20 dB steady noise for 20 s.
        let step = 250u64;
        let (mut s, out) = run(&[noise(step as usize, 30), noise(1000, 300)]);
        assert!(out.len() <= 1, "{}", out.len());
        for g in &out {
            assert!(
                g.start_boot_ms < step * u64::from(FRAME_MS) + 8_000,
                "segment starts after the first floor window: {}",
                g.start_boot_ms
            );
        }
        // The floor has caught up: nothing is still open as "speech".
        assert!(s.flush().is_none());
    }

    #[test]
    fn speech_after_noise_onset_is_still_detected() {
        let (mut s, out) = run(&[
            noise(100, 300),
            speech_over(noise(100, 300)),
            noise(150, 300),
        ]);
        assert_eq!(out.len(), 1);
        assert!(s.flush().is_none());
    }

    #[test]
    fn floor_adapts_to_steady_noise() {
        let (mut s, out) = run(&[noise(250, 300)]);
        assert!(out.is_empty());
        assert!(s.flush().is_none());

        let (mut s, out) = run(&[noise(250, 300), tone(50, 8000.0), noise(150, 300)]);
        assert_eq!(out.len(), 1);
        assert!(s.flush().is_none());
    }
}
