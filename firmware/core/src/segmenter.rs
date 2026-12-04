//! Cuts a frame stream into speech segments with pre-roll and hangover.

use std::collections::VecDeque;

use crate::config::{SAMPLE_RATE, VadConfig};
use crate::vad::{FRAME_MS, FRAME_SAMPLES, Vad};

#[derive(Debug, Clone, PartialEq)]
pub struct Segment {
    pub start_sample: u64,
    pub pcm: Vec<i16>,
    pub speech_ms: u32,
}

struct Open {
    start_sample: u64,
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
    pre_roll: VecDeque<(u64, [i16; FRAME_SAMPLES])>,
    open: Option<Open>,
}

impl Segmenter {
    pub fn new(cfg: &VadConfig) -> Self {
        Self {
            vad: Vad::new(cfg),
            pre_roll_frames: (cfg.pre_roll_ms / FRAME_MS) as usize,
            hangover_frames: cfg.hangover_ms / FRAME_MS,
            max_samples: (cfg.max_segment_ms as usize * SAMPLE_RATE as usize) / 1000,
            min_speech_ms: cfg.min_speech_ms,
            pre_roll: VecDeque::new(),
            open: None,
        }
    }

    /// `sample_index` is the absolute index of frame[0] since capture start.
    pub fn push(&mut self, sample_index: u64, frame: &[i16; FRAME_SAMPLES]) -> Option<Segment> {
        let speech = self.vad.is_speech(frame);
        let Some(open) = self.open.as_mut() else {
            if speech {
                let start_sample = self.pre_roll.front().map_or(sample_index, |f| f.0);
                let mut pcm = Vec::with_capacity((self.pre_roll.len() + 1) * FRAME_SAMPLES);
                for (_, f) in self.pre_roll.drain(..) {
                    pcm.extend_from_slice(&f);
                }
                pcm.extend_from_slice(frame);
                self.open = Some(Open {
                    start_sample,
                    pcm,
                    speech_frames: 1,
                    quiet_frames: 0,
                });
            } else if self.pre_roll_frames > 0 {
                if self.pre_roll.len() == self.pre_roll_frames {
                    self.pre_roll.pop_front();
                }
                self.pre_roll.push_back((sample_index, *frame));
            }
            return None;
        };

        open.pcm.extend_from_slice(frame);
        if speech {
            open.speech_frames += 1;
            open.quiet_frames = 0;
        } else {
            open.quiet_frames += 1;
        }
        if open.quiet_frames >= self.hangover_frames || open.pcm.len() >= self.max_samples {
            self.flush()
        } else {
            None
        }
    }

    /// Close the open segment now (talk, mute, low battery). Applies min_speech.
    pub fn flush(&mut self) -> Option<Segment> {
        let open = self.open.take()?;
        let speech_ms = open.speech_frames * FRAME_MS;
        (speech_ms >= self.min_speech_ms).then_some(Segment {
            start_sample: open.start_sample,
            pcm: open.pcm,
            speech_ms,
        })
    }

    /// Forget pre-roll and any open segment (call after a pause so stale
    /// audio is not prepended).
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

    fn run(frames: &[Vec<[i16; FRAME_SAMPLES]>]) -> (Segmenter, Vec<Segment>) {
        let mut seg = Segmenter::new(&VadConfig::default());
        let mut out = Vec::new();
        let mut idx = 0u64;
        for f in frames.iter().flatten() {
            out.extend(seg.push(idx, f));
            idx += FRAME_SAMPLES as u64;
        }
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
        assert_eq!(g.start_sample, 2 * 16_000 - 8_000);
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
            assert_eq!(w[1].start_sample, w[0].start_sample + w[0].pcm.len() as u64);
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
        let mut idx = 0u64;
        for f in silence(50).iter().chain(tone(50, 8000.0).iter()) {
            seg.push(idx, f);
            idx += FRAME_SAMPLES as u64;
        }
        seg.reset();
        assert!(seg.flush().is_none());
    }

    #[test]
    fn noise_step_does_not_lock_into_speech() {
        // 5 s of quiet noise, then a +20 dB steady noise for 20 s.
        let step = 250u64;
        let (mut s, out) = run(&[noise(step as usize, 30), noise(1000, 300)]);
        assert!(out.len() <= 1, "{}", out.len());
        let window_samples = 8_000 * 16;
        for g in &out {
            assert!(
                g.start_sample < step * FRAME_SAMPLES as u64 + window_samples,
                "segment starts after the first floor window: {}",
                g.start_sample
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
