//! Tunable settings shared by the recorder's components.

pub const SAMPLE_RATE: u32 = 16_000;

#[derive(Debug, Clone, PartialEq)]
pub struct VadConfig {
    pub pre_roll_ms: u32,
    pub hangover_ms: u32,
    pub max_segment_ms: u32,
    pub min_speech_ms: u32,
    pub threshold_db_over_floor: f32,
    /// Span of the minimum-statistics noise floor.
    pub floor_window_ms: u32,
}

impl Default for VadConfig {
    fn default() -> Self {
        Self {
            pre_roll_ms: 500,
            hangover_ms: 1500,
            max_segment_ms: 30_000,
            min_speech_ms: 300,
            threshold_db_over_floor: 9.0,
            floor_window_ms: 8_000,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    pub vad: VadConfig,
    pub flush_interval_ms: u64,
    pub flush_bytes: u64,
    pub talk_max_samples: usize,
    /// A talk press shorter than this is treated as accidental and dropped.
    pub talk_min_ms: u64,
    pub talk_connect_grace_ms: u64,
    pub live_window_ms: i64,
    pub language: Option<String>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            vad: VadConfig::default(),
            flush_interval_ms: 600_000,
            flush_bytes: 4 * 1024 * 1024,
            talk_max_samples: 480_000,
            talk_min_ms: 500,
            talk_connect_grace_ms: 5_000,
            live_window_ms: 5_000,
            language: None,
        }
    }
}
