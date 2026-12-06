//! Classical energy VAD over a minimum-statistics noise floor. Tuned to
//! over-capture: the server re-gates segments, so a false positive costs
//! bytes while a miss loses speech for good.

use std::collections::VecDeque;

use crate::config::{SAMPLE_RATE, VadConfig};

/// One analysis frame: 20 ms at 16 kHz.
pub const FRAME_SAMPLES: usize = 320;
pub const FRAME_MS: u32 = (FRAME_SAMPLES as u32 * 1000) / SAMPLE_RATE;

const FULL_SCALE: f32 = 32768.0;
const MIN_DB: f32 = -90.0;

/// Frame RMS energy in dBFS, clamped below at -90 so silence stays finite.
fn energy_db(frame: &[i16; FRAME_SAMPLES]) -> f32 {
    let sum: f64 = frame.iter().map(|&s| f64::from(s) * f64::from(s)).sum();
    let rms = (sum / FRAME_SAMPLES as f64).sqrt() as f32 / FULL_SCALE;
    if rms <= 0.0 {
        MIN_DB
    } else {
        (20.0 * rms.log10()).max(MIN_DB)
    }
}

pub struct Vad {
    threshold_db: f32,
    window_frames: u64,
    frame_no: u64,
    /// `(frame_no, energy)` over the window with strictly increasing energy,
    /// so the front is the window's minimum (a monotonic queue).
    mins: VecDeque<(u64, f32)>,
}

impl Vad {
    pub fn new(cfg: &VadConfig) -> Self {
        let window_frames = u64::from((cfg.floor_window_ms / FRAME_MS).max(1));
        Self {
            threshold_db: cfg.threshold_db_over_floor,
            window_frames,
            frame_no: 0,
            mins: VecDeque::with_capacity(window_frames as usize),
        }
    }

    /// Classify one frame. The floor is the minimum frame energy over the
    /// last `floor_window_ms`, speech frames included, so a sustained noise
    /// step (or a loud first frame) stops counting as speech once it has
    /// filled the window, while speech, which always has quiet gaps, keeps
    /// the floor down. O(1) amortised per frame.
    pub fn is_speech(&mut self, frame: &[i16; FRAME_SAMPLES]) -> bool {
        let e = energy_db(frame);
        let n = self.frame_no;
        self.frame_no += 1;
        while self.mins.back().is_some_and(|&(_, v)| v >= e) {
            self.mins.pop_back();
        }
        self.mins.push_back((n, e));
        while self
            .mins
            .front()
            .is_some_and(|&(i, _)| i + self.window_frames <= n)
        {
            self.mins.pop_front();
        }
        let floor = self.mins.front().map_or(e, |&(_, v)| v);
        e > floor + self.threshold_db
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn silence_energy_is_finite() {
        assert_eq!(energy_db(&[0; FRAME_SAMPLES]), MIN_DB);
    }

    #[test]
    fn default_vad_config_matches_brief() {
        let c = VadConfig::default();
        assert_eq!(
            (
                c.pre_roll_ms,
                c.hangover_ms,
                c.max_segment_ms,
                c.min_speech_ms
            ),
            (500, 1500, 30_000, 300)
        );
        assert_eq!(c.threshold_db_over_floor, 9.0);
        assert_eq!(c.floor_window_ms, 8_000);
    }
}
