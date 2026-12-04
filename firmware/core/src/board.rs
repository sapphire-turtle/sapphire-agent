//! The hardware abstraction a board crate implements.

use std::path::PathBuf;

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct BoardError(pub String);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputEvent {
    Wake,
    TalkPressed,
    TalkReleased,
    MuteToggled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Battery {
    pub percent: u8,
    pub millivolts: u16,
    pub charging: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpoolStorage {
    pub root: PathBuf,
    pub capacity_bytes: u64,
    pub is_fallback: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StateLabel {
    Capturing,
    Muted,
    RecordingTalk,
    Thinking,
    Speaking,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Status {
    pub state: StateLabel,
    pub spool_segments: usize,
    pub spool_bytes: u64,
    pub dropped_ms: u64,
    pub battery: Option<Battery>,
    pub online: bool,
    pub error: Option<String>,
    pub storage_fallback: bool,
}

pub trait AudioIn {
    fn start(&mut self) -> Result<(), BoardError>;
    fn stop(&mut self);
    /// Blocks until `buf` is full of 16 kHz mono samples.
    fn read(&mut self, buf: &mut [i16]) -> Result<(), BoardError>;
}

pub trait AudioOut {
    fn start(&mut self) -> Result<(), BoardError>;
    fn stop(&mut self);
    fn write(&mut self, pcm: &[i16]) -> Result<(), BoardError>;
}

pub trait Rtc {
    fn now_ms(&mut self) -> Option<i64>;
    fn set_ms(&mut self, unix_ms: i64);
}

pub trait Board {
    fn mic(&mut self) -> &mut dyn AudioIn;
    fn speaker(&mut self) -> Option<&mut dyn AudioOut>;
    fn spool_storage(&self) -> SpoolStorage;
    fn poll_input(&mut self) -> Option<InputEvent>;
    fn show(&mut self, status: &Status);
    fn battery(&mut self) -> Option<Battery>;
    fn rtc(&mut self) -> Option<&mut dyn Rtc>;
}
