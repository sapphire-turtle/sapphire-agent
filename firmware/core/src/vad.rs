//! Classical energy VAD with a tracked noise floor. Tuned to over-capture:
//! the server re-gates segments, so a false positive costs bytes while a miss
//! loses speech for good.

use crate::config::VadConfig;

/// One analysis frame: 20 ms at 16 kHz.
pub const FRAME_SAMPLES: usize = 320;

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
    floor_adapt: f32,
    floor_db: Option<f32>,
}

impl Vad {
    pub fn new(cfg: &VadConfig) -> Self {
        Self {
            threshold_db: cfg.threshold_db_over_floor,
            floor_adapt: cfg.floor_adapt,
            floor_db: None,
        }
    }

    /// Classify one frame. The floor starts at the first frame's energy,
    /// follows energy downward at once and upward (smoothed) only outside
    /// speech, so continuous speech never raises it.
    pub fn is_speech(&mut self, frame: &[i16; FRAME_SAMPLES]) -> bool {
        let e = energy_db(frame);
        let floor = self.floor_db.get_or_insert(e);
        let speech = e > *floor + self.threshold_db;
        if e < *floor {
            *floor = e;
        } else if !speech {
            *floor = self.floor_adapt * *floor + (1.0 - self.floor_adapt) * e;
        }
        speech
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
        assert_eq!(c.floor_adapt, 0.995);
    }
}
