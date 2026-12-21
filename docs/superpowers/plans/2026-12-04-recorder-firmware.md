# Recorder Firmware Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** ESP32-S3 firmware for a portable recorder that captures speech all day into `/audio/ingest` and does hold-to-talk through `voice/pipeline_run`, plus the one server field Talk needs.

**Architecture:** A nested cargo workspace in `firmware/`: `recorder-core` holds every state machine, the VAD, the spool, the uploader and the talk protocol, with no esp-idf dependency, so it is tested on the host; `recorder-board-cores3` implements `core`'s `Board` trait for M5Stack CoreS3 using `esp_codec_dev`; `recorder-app` is the esp-idf binary that owns Wi-Fi, HTTP, SNTP and NVS and wires the board to `core`.

**Tech Stack:** Rust; `esp-idf-svc` / `esp-idf-sys` / `embuild` (std, ESP-IDF v5.x); Espressif `esp_codec_dev` IDF component; `mipidsi` + `embedded-graphics` for the LCD; host tests with the repo's pinned stable toolchain.

**Spec:** `docs/superpowers/specs/2026-12-04-recorder-firmware-design.md`

## Global Constraints

- Audio on the wire and in the spool: 16 kHz, mono, s16le. `audio/wav` for `/audio/ingest`; base64 s16le in `voice/pipeline_run`.
- Capture segments: 500 ms pre-roll, end after ~1500 ms hangover or at 30 s; segments with < 300 ms of speech frames are dropped.
- Talk utterance cap: 30 s (480 000 samples). Talk is never spooled.
- Upload flush: oldest spooled segment older than 600 000 ms (10 min), or spool bytes over a threshold (default 4 MiB), or radio already up for Talk.
- Backoff: start 1 s, double, cap 300 s.
- Default memo/capture guard: none on length (capture is continuous); capture stops on low battery and on mute.
- Spool overflow drops the oldest segments; the dropped duration is counted and persisted.
- Charge current ≈400 mA on CoreS3's AXP2101; M-Bus 5 V boost off.
- No `esp_idf_*` type, pin number or I2C address outside `firmware/boards/*` and `firmware/app`.
- Commit scope `(firmware)` for firmware, `(ambient)` for the server change. `(firmware)` is already in `cliff.toml`'s skip list (commit 86a430a).
- `firmware/` is excluded from the root workspace and carries its own `Cargo.lock`. The Xtensa `esp` toolchain and target config live in `firmware/app/` only, so `cargo test -p recorder-core` from `firmware/` uses the repo's stable toolchain on the host.

## Review Focus

1. **Card missing or full at boot** — the device must still capture (internal-flash fallback) and say so on screen, not panic or stop. Test in Task 6 (`spool_opens_on_empty_root_and_reports_zero`), Task 13 (fallback path, on-device checklist).
2. **Power cut in the middle of a segment write** — the `.part` left behind is repaired or removed at the next boot and never uploaded half-written. Test in Task 6 (`recovers_part_file_with_unfinalised_header`, `deletes_unrepairable_part_file`).
3. **Hotspot gone for hours** — capture continues, the spool fills to capacity and drops the oldest, uploads resume oldest-first when it comes back. Test in Task 6 (`overflow_drops_oldest_and_reports_duration`) and Task 7 (`pass_stops_on_connect_failure_and_keeps_file`).
4. **Talk while the radio is down** — recording starts immediately; if not online 5 s after release the turn fails visibly and capture resumes. Test in Task 9 (`talk_fails_when_not_online_within_grace`).
5. **Server error mid-reply** — an `error` after audio started stops playback and returns to Capturing; a plain JSON error (no SSE) is reported, not hung on. Test in Task 8 (`classifies_plain_json_error`, `error_after_audio_is_reported`) and Task 9 (`error_while_speaking_returns_to_capturing`).

---

### Task 1: `/audio/hello` returns the key's id

**Files:**
- Modify: `crates/sapphire-agent-server/src/ambient/ingest.rs` (`authenticate`, `handle_ingest`, `handle_hello`, test `hello_reports_ingest_parameters_without_being_required`)

**Interfaces:**
- Produces: `POST /audio/hello` JSON gains `"device_id": "<key id>"`, the same string `serve::rpc_post` compares `params.device_id` against (`r.device.id.to_string()`).

- [ ] **Step 1: Extend the existing hello test**

Add to `hello_reports_ingest_parameters_without_being_required`:

```rust
let id = v["device_id"].as_str().expect("device_id is a string");
assert!(!id.is_empty());
assert_ne!(id, "pendant", "device_id is the key id, not its name");
```

And a new test proving it is the id `rpc_post` uses:

```rust
#[tokio::test]
async fn hello_device_id_is_what_rpc_authenticates_as() {
    let auth = device_auth_fixture();
    let resolved = auth.resolve("sa-dev-good").await.unwrap();
    // build the router over this same `auth` (add `harness_with_auth(auth)`)
    // POST /audio/hello with the bearer, then:
    assert_eq!(v["device_id"], resolved.device.id.to_string());
}
```

- [ ] **Step 2: Run, expect FAIL**

Run: `cargo test -p sapphire-agent-server ambient::ingest::tests::hello`
Expected: FAIL (`device_id` is null).

- [ ] **Step 3: Implement**

`authenticate` returns `Result<crate::device_auth::Resolved, StatusCode>` instead of the name; `handle_ingest` uses `r.device.name` as before; `handle_hello` adds `"device_id": r.device.id.to_string()`. Update the doc comment on `authenticate` ("Resolve the bearer to a device") accordingly.

- [ ] **Step 4: Run, expect PASS**

Run: `cargo test -p sapphire-agent-server ambient::` then `cargo clippy -p sapphire-agent-server --all-targets -- -D warnings`
Expected: all pass, no warnings.

- [ ] **Step 5: Commit**

```bash
git add crates/sapphire-agent-server/src/ambient/ingest.rs
git commit -m "feat(ambient): report the key id from /audio/hello so devices can talk"
```

---

### Task 2: Firmware workspace and `recorder-core` skeleton

**Files:**
- Modify: `Cargo.toml` (root) — add `exclude = ["firmware"]` under `[workspace]`
- Modify: `CLAUDE.md` — scope table row `(firmware)` → `firmware/` (ESP32-S3 recorder firmware, nested workspace, not released); directory table row `firmware/` | — | nested workspace
- Create: `firmware/Cargo.toml` (`[workspace] resolver = "3"`, `members = ["core"]` for now)
- Create: `firmware/.gitignore` (`target/`, `cfg.toml`)
- Create: `firmware/core/Cargo.toml` (package `recorder-core`, edition 2024, deps: `thiserror`, `serde` + `serde_json` (talk JSON), `base64`; dev-deps: `tempfile`)
- Create: `firmware/core/src/lib.rs`, `firmware/core/src/config.rs`, `firmware/core/src/board.rs`, `firmware/core/src/store.rs`

**Interfaces:**
- Produces (`config.rs`):
  ```rust
  pub const SAMPLE_RATE: u32 = 16_000;
  pub struct Config {
      pub vad: VadConfig,          // Task 4
      pub flush_interval_ms: u64,  // 600_000
      pub flush_bytes: u64,        // 4 * 1024 * 1024
      pub talk_max_samples: usize, // 480_000
      pub talk_min_ms: u64,        // 500: shorter talk presses are dropped
      pub talk_connect_grace_ms: u64, // 5_000
      pub live_window_ms: i64,     // 5_000
      pub language: Option<String>,
  }
  impl Default for Config { /* the values above */ }
  ```
  (`VadConfig` is declared here with its defaults and filled in by Task 4.)
- Produces (`board.rs`), types only:
  ```rust
  pub enum InputEvent { Wake, TalkPressed, TalkReleased, MuteToggled }
  pub struct Battery { pub percent: u8, pub millivolts: u16, pub charging: bool }
  pub struct SpoolStorage { pub root: std::path::PathBuf, pub capacity_bytes: u64, pub is_fallback: bool }
  pub struct Status { pub state: StateLabel, pub spool_segments: usize, pub spool_bytes: u64,
                      pub dropped_ms: u64, pub battery: Option<Battery>, pub online: bool,
                      pub error: Option<String>, pub storage_fallback: bool }
  pub enum StateLabel { Capturing, Muted, RecordingTalk, Thinking, Speaking }
  pub trait AudioIn { fn start(&mut self) -> Result<(), BoardError>; fn stop(&mut self);
                      /// Blocks until `buf` is full of 16 kHz mono samples.
                      fn read(&mut self, buf: &mut [i16]) -> Result<(), BoardError>; }
  pub trait AudioOut { fn start(&mut self) -> Result<(), BoardError>; fn stop(&mut self);
                       fn write(&mut self, pcm: &[i16]) -> Result<(), BoardError>; }
  pub trait Rtc { fn now_ms(&mut self) -> Option<i64>; fn set_ms(&mut self, unix_ms: i64); }
  pub trait Board { fn mic(&mut self) -> &mut dyn AudioIn; fn speaker(&mut self) -> Option<&mut dyn AudioOut>;
                    fn spool_storage(&self) -> SpoolStorage; fn poll_input(&mut self) -> Option<InputEvent>;
                    fn show(&mut self, status: &Status); fn battery(&mut self) -> Option<Battery>;
                    fn rtc(&mut self) -> Option<&mut dyn Rtc>; }
  #[derive(Debug, thiserror::Error)] #[error("{0}")] pub struct BoardError(pub String);
  ```
  `Board` is not `Send`-bound here; the app decides threading.
- Produces (`store.rs`): persistent counters, NVS on device, memory in tests:
  ```rust
  #[derive(Debug, thiserror::Error)] #[error("{0}")] pub struct StoreError(pub String);
  pub trait Store { fn get_u64(&self, key: &str) -> Option<u64>;
                    fn set_u64(&mut self, key: &str, v: u64) -> Result<(), StoreError>; }
  pub struct MemStore(pub std::collections::HashMap<String, u64>); // impl Store, never fails
  pub const KEY_BOOT: &str = "boot"; pub const KEY_MUTED: &str = "muted"; pub const KEY_DROPPED_MS: &str = "dropped_ms";
  /// Reads KEY_BOOT (0 if absent), stores +1 (saturating at u32::MAX), returns the new value;
  /// a failed write is returned so the app can show it.
  pub fn next_boot(store: &mut dyn Store) -> Result<u32, StoreError>;
  ```

- [ ] **Step 1: Write the failing tests** (`store.rs` `#[cfg(test)]`)

```rust
#[test] fn next_boot_starts_at_one_and_increments() {
    let mut s = MemStore::default();
    assert_eq!(next_boot(&mut s).unwrap(), 1);
    assert_eq!(next_boot(&mut s).unwrap(), 2);
    assert_eq!(s.get_u64(KEY_BOOT), Some(2));
}
#[test] fn config_defaults_match_spec() {
    let c = crate::config::Config::default();
    assert_eq!(c.flush_interval_ms, 600_000);
    assert_eq!(c.talk_max_samples, 480_000);
    assert_eq!(c.talk_connect_grace_ms, 5_000);
}
```

- [ ] **Step 2: Run, expect FAIL** — `cd firmware && cargo test -p recorder-core` → compile errors.
- [ ] **Step 3: Implement** the files above.
- [ ] **Step 4: Run, expect PASS** — `cd firmware && cargo test -p recorder-core`; also `cargo build` at the repo root still works (exclude is effective).
- [ ] **Step 5: Commit** — `chore(firmware): scaffold the recorder firmware workspace and core types` (include root `Cargo.toml`, `CLAUDE.md`, `firmware/`).

---

### Task 3: WAV encoding and repair

**Files:**
- Create: `firmware/core/src/wav.rs`

**Interfaces:**
- Produces:
  ```rust
  pub const HEADER_LEN: usize = 44;
  pub fn header(num_samples: u32) -> [u8; HEADER_LEN];          // PCM, 1 ch, 16 kHz, 16-bit
  /// Rewrites the RIFF/data sizes from the file length. Ok(Some(samples)) if the
  /// file has a valid 44-byte header prefix ("RIFF"…"WAVE"…"fmt "…"data") and
  /// at least one whole sample; Ok(None) if it cannot be repaired.
  pub fn repair(file: &mut std::fs::File) -> std::io::Result<Option<u32>>;
  ```

- [ ] **Step 1: Tests**

```rust
#[test] fn header_is_16k_mono_s16() {
    let h = header(16_000);
    assert_eq!(&h[0..4], b"RIFF"); assert_eq!(u32::from_le_bytes(h[4..8].try_into().unwrap()), 36 + 32_000);
    assert_eq!(&h[8..16], b"WAVEfmt "); assert_eq!(u16::from_le_bytes([h[22], h[23]]), 1);
    assert_eq!(u32::from_le_bytes(h[24..28].try_into().unwrap()), 16_000);
    assert_eq!(u16::from_le_bytes([h[34], h[35]]), 16); assert_eq!(&h[36..40], b"data");
    assert_eq!(u32::from_le_bytes(h[40..44].try_into().unwrap()), 32_000);
}
#[test] fn repair_fixes_sizes_from_length() { /* write header(0) + 100 samples → repair → Some(100), sizes updated */ }
#[test] fn repair_drops_trailing_odd_byte() { /* header(0) + 201 bytes → Some(100), file truncated to 44+200 */ }
#[test] fn repair_rejects_garbage() { /* 10 random bytes → None */ }
```

- [ ] **Step 2: Run, expect FAIL.** `cargo test -p recorder-core wav`
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run, expect PASS.**
- [ ] **Step 5: Commit** — `feat(firmware): wav header and crash repair`

---

### Task 4: VAD and segmenter

**Files:**
- Create: `firmware/core/src/vad.rs`, `firmware/core/src/segmenter.rs`
- Modify: `firmware/core/src/config.rs` (fill `VadConfig`)

**Interfaces:**
- Produces:
  ```rust
  pub const FRAME_SAMPLES: usize = 320;  // 20 ms at 16 kHz
  pub struct VadConfig { pub pre_roll_ms: u32 /*500*/, pub hangover_ms: u32 /*1500*/,
      pub max_segment_ms: u32 /*30_000*/, pub min_speech_ms: u32 /*300*/,
      pub threshold_db_over_floor: f32 /*9.0*/, pub floor_window_ms: u32 /*8_000*/ }
  pub const FRAME_MS: u32 = 20;
  pub struct Vad { /* noise floor tracker */ }
  impl Vad { pub fn new(cfg: &VadConfig) -> Self; pub fn is_speech(&mut self, frame: &[i16; FRAME_SAMPLES]) -> bool; }
  pub struct Segment { pub start_boot_ms: u64, pub pcm: Vec<i16>, pub speech_ms: u32 }
  pub struct Segmenter { /* Vad, pre-roll ring, current segment */ }
  impl Segmenter {
      pub fn new(cfg: &VadConfig) -> Self;
      /// `boot_ms` is the boot-relative capture time of frame[0].
      pub fn push(&mut self, boot_ms: u64, frame: &[i16; FRAME_SAMPLES]) -> Option<Segment>;
      /// Close the open segment now (talk, mute, low battery). Applies min_speech.
      pub fn flush(&mut self) -> Option<Segment>;
      /// Forget pre-roll and any open segment (the VAD floor is kept).
      pub fn reset(&mut self);
  }
  ```
- VAD algorithm (amended after the final review): frame energy in dBFS (clamped at -90); the noise floor is the minimum frame energy over the last `floor_window_ms` (400 frames), taken over all frames including speech (monotonic queue, O(1) amortised), so a sustained noise step stops being "speech" once it fills the window; speech when energy > floor + threshold. Attack is one frame (over-capture). A continuous steady tone longer than the window is, by design, no longer speech: tests use a speech-like signal (1 kHz tone in 400 ms bursts with 100 ms gaps).
- Segment rules: open on first speech frame, prepend up to `pre_roll_ms` of earlier frames, but only the run contiguous with the opening frame (frames 20 ms apart; a step over 40 ms is a gap and what lies before it is dropped); `start_boot_ms` = time of the first prepended frame; close after `hangover_ms` of consecutive non-speech (trailing hangover audio included); at `max_segment_ms` close and immediately continue with a new segment whose `start_boot_ms` = previous `start_boot_ms + pcm.len() / 16` (no pre-roll overlap, no gap); discard on close if `speech_ms < min_speech_ms`. The open buffer is reserved once for `max_segment_ms`.

- [ ] **Step 1: Tests** (`segmenter.rs`; helpers `silence(n_frames)`, `tone(n_frames, amplitude)` generating 1 kHz sine)

```rust
#[test] fn silence_yields_nothing() { /* 10 s silence → no Segment from push or flush */ }
#[test] fn burst_yields_segment_with_pre_roll() {
    // 2 s silence, 1 s tone, 3 s silence
    // exactly one Segment; start_boot_ms == 2_000 - 500; speech_ms in 980..=1020;
    // pcm.len() == 8_000 + 16_000 + 24_000 (pre-roll + tone + 1.5 s hangover)
}
#[test] fn blip_under_min_speech_is_dropped() { /* 200 ms tone between silences → none */ }
#[test] fn long_speech_is_cut_at_30s_without_gap() {
    // 2 s silence, 70 s speech-like bursts, 3 s silence → 3 segments;
    // seg[1].start_boot_ms == seg[0].start_boot_ms + seg[0].pcm.len() as u64 / 16; same for seg[2]
    // seg[0].pcm.len() == 480_000
}
#[test] fn flush_closes_open_segment() { /* 1 s silence, 1 s tone, flush() → Some, speech_ms ≈ 1000 */ }
#[test] fn floor_adapts_to_steady_noise() { /* 5 s low noise (amplitude 300) then 1 s tone (8000) → one segment; noise alone → none */ }
#[test] fn noise_step_does_not_lock_into_speech()   // quiet noise, then +20 dB steady noise 20 s → ≤ 1 segment, none starting after the first floor window, nothing left open
#[test] fn speech_after_noise_onset_is_still_detected()
#[test] fn pre_roll_across_a_time_gap_is_not_prepended()
#[test] fn reset_drops_pre_roll_and_open_segment()  // tone right after reset → start_boot_ms == that frame's time
#[test] fn speech_inside_hangover_continues_the_segment()
```

- [ ] **Step 2: Run, expect FAIL.** `cargo test -p recorder-core segmenter`
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run, expect PASS.**
- [ ] **Step 5: Commit** — `feat(firmware): classical VAD and pre-rolled speech segmenter`

---

### Task 5: Wall clock for `started_at`

**Files:**
- Create: `firmware/core/src/clock.rs`

**Interfaces:**
- Produces:
  ```rust
  /// When a segment started: wall time if known when recorded, else boot-relative.
  #[derive(Clone, Copy, Debug, PartialEq, Eq)]
  pub enum StartedAt { Wall(i64), Boot { boot: u32, boot_ms: u64 } }
  pub struct WallClock { boot: u32, offset_ms: Option<i64> } // wall = boot_ms + offset
  impl WallClock {
      pub fn new(boot: u32) -> Self;
      /// From SNTP or a valid RTC (unix ms ≥ 1_735_689_600_000, i.e. 2025-01-01).
      pub fn sync(&mut self, now_boot_ms: u64, unix_ms: i64) -> bool; // false if unix_ms < that floor
      pub fn stamp(&self, boot_ms: u64) -> StartedAt;
      /// Resolve for upload. Boot-relative from this boot → exact; from an older
      /// boot → `now_wall` (best estimate) and `false` so the caller logs it.
      pub fn resolve(&self, at: StartedAt, now_boot_ms: u64) -> Option<(i64, bool)>; // None if not synced and not Wall
  }
  ```

- [ ] **Step 1: Tests** — `unsynced_stamps_boot_relative`; `rtc_before_2025_is_rejected` (`sync(…, 1_600_000_000_000)` → false); `resolve_same_boot_is_exact` (stamp at boot_ms 1000 unsynced, sync at boot_ms 5000 to 1_800_000_000_000 → resolve = (1_799_999_996_000, true)); `resolve_older_boot_uses_now_and_flags` (Boot{boot: 1,…} with clock boot 2 → (now_wall, false)); `wall_passes_through`.
- [ ] **Step 2: Run, expect FAIL.** `cargo test -p recorder-core clock`
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run, expect PASS.**
- [ ] **Step 5: Commit** — `feat(firmware): wall clock with boot-relative fallback`

---

### Task 6: Spool

**Files:**
- Create: `firmware/core/src/spool.rs`

**Interfaces:**
- Consumes: `wav::{header, repair}`, `clock::StartedAt`, `segmenter::Segment` (only `pcm`).
- Produces:
  ```rust
  pub struct SpoolEntry { pub id: String, pub started_at: StartedAt, pub path: PathBuf, pub bytes: u64, pub duration_ms: u64 }
  pub struct Spool { /* root/spool, root/rejected, capacity, boot, boot_tag, seq, entries sorted oldest-first */ }
  pub struct WriteOutcome { pub entry: SpoolEntry, pub dropped_ms: u64 }
  impl Spool {
      /// Creates dirs, repairs or deletes `.part` files, indexes `.wav` files; a file that
      /// cannot be listed, repaired, renamed or read is skipped (only dir errors fail).
      /// `boot_tag` is a random word drawn each boot (`esp_random`).
      pub fn open(root: &Path, capacity_bytes: u64, boot: u32, boot_tag: u32) -> io::Result<Spool>;
      pub fn write(&mut self, started_at: StartedAt, pcm: &[i16]) -> io::Result<WriteOutcome>;
      pub fn oldest(&self) -> Option<&SpoolEntry>;
      pub fn remove(&mut self, id: &str) -> io::Result<()>;
      pub fn reject(&mut self, id: &str) -> io::Result<()>;   // move to rejected/
      pub fn take_dropped_ms(&mut self) -> u64; // drops made by a write that then failed
      pub fn len(&self) -> usize; pub fn bytes(&self) -> u64;
  }
  ```
- Naming: id = `format!("{boot:08x}-{boot_tag:08x}-{seq:08x}")` (fixed width, so lexical order = chronological across boots; the random tag keeps ids unique if the boot counter repeats, since the server answers 200 and discards a repeated id). Names in any other shape, including old two-field ids, are ignored. New seqs continue from the highest on disk with the same boot and boot_tag. File = `<id>_<t>.wav` where `t` is `w<unix_ms>` for `Wall` or `b<boot_ms>` for `Boot` (the id carries the boot). Write `<name>.part` with `header(n)` + PCM, `sync_all`, rename. Writes go through one `write_all` of a pre-built buffer (one large write per segment).
- Overflow: before writing, delete oldest entries until `bytes() + new_len <= capacity`; sum their `duration_ms` into `dropped_ms`. A single segment larger than capacity is still written after emptying the spool.

- [ ] **Step 1: Tests** (tempfile dirs)

```rust
#[test] fn spool_opens_on_empty_root_and_reports_zero()
#[test] fn write_then_reopen_preserves_order_and_metadata()   // 3 writes, reopen with boot+1 → same ids, oldest first, StartedAt round-trips
#[test] fn ids_are_unique_across_boots()                     // boot 1 write, reopen boot 2 write → ids differ, boot-2 sorts after
#[test] fn recovers_part_file_with_unfinalised_header()     // place `<id>_w1.wav.part` = header(0)+100 samples → after open: one entry, duration 6 ms
#[test] fn deletes_unrepairable_part_file()
#[test] fn overflow_drops_oldest_and_reports_duration()     // capacity for ~2 one-second segments; 3rd write → oldest gone, dropped_ms == 1000
#[test] fn reject_moves_file_out_of_queue()
#[test] fn same_boot_with_another_tag_never_repeats_an_id()
#[test] fn old_two_field_names_are_ignored()
#[test] fn open_skips_part_whose_rename_fails()
```

- [ ] **Step 2: Run, expect FAIL.** `cargo test -p recorder-core spool`
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run, expect PASS.**
- [ ] **Step 5: Commit** — `feat(firmware): bounded crash-safe segment spool`

---

### Task 7: Uploader, flush policy and backoff

**Files:**
- Create: `firmware/core/src/upload.rs`

**Interfaces:**
- Consumes: `Spool`, `WallClock`, `Config`.
- Produces:
  ```rust
  pub struct IngestRequest<'a> { pub segment: &'a str, pub started_at_ms: i64, pub live: bool }
  impl IngestRequest<'_> { pub fn query(&self) -> String; } // "segment=<id>&started_at=<ms>&rate=16000&live=<0|1>"
  pub enum TransportError { Connect, Timeout, Io(String) }
  pub trait IngestTransport {
      /// POST {base}/audio/ingest?{query}, Content-Type audio/wav, Bearer auth, body = the file.
      fn post_ingest(&mut self, req: &IngestRequest, wav: &Path) -> Result<u16, TransportError>;
  }
  pub enum PassOutcome { Drained, Backoff, AuthFailed, NotSynced }
  pub fn run_pass(spool: &mut Spool, t: &mut dyn IngestTransport, clock: &WallClock,
                  now_boot_ms: u64, live_window_ms: i64, log: &mut dyn FnMut(&str)) -> PassOutcome;
  pub struct Backoff { /* 1 s .. 300 s */ }
  impl Backoff { pub fn new() -> Self; pub fn next_delay_ms(&mut self) -> u64; pub fn reset(&mut self); }
  pub enum OldestAge { Empty, Unknown, Known(u64) }
  /// Boot stamp from this boot → Known(now - boot_ms) even unsynced; Wall stamp with a
  /// synced clock → Known(now_wall - ms, saturating at 0); otherwise Unknown.
  pub fn oldest_age(spool: &Spool, clock: &WallClock, now_boot_ms: u64) -> OldestAge;
  /// Empty → false; Unknown → true (bringing the radio up is what syncs the clock);
  /// Known(a) → a >= flush_interval_ms || bytes > flush_bytes || radio_up.
  pub fn flush_due(age: OldestAge, spool_bytes: u64, radio_up: bool, cfg: &Config) -> bool;
  ```
- `run_pass` loops oldest-first: resolve `started_at` via `clock.resolve` (None → `NotSynced`, stop; resolved-with-false → call `log` with the id); `live = exact && now_wall - (started_at + duration_ms) < live_window_ms` (exact start only, measured from the segment end); status `200` → `remove`; `400 | 415` → `reject` and continue; `401 | 403` → `AuthFailed`; anything else or `Err` → `Backoff`. Empty spool → `Drained`.

- [ ] **Step 1: Tests** (fake transport scripted with a `VecDeque<Result<u16, TransportError>>` that records requests)

```rust
#[test] fn query_string_is_exact()  // segment=00000001-0000000a-00000002&started_at=1800000000000&rate=16000&live=0
#[test] fn drains_oldest_first_and_deletes_on_200()
#[test] fn pass_stops_on_connect_failure_and_keeps_file()
#[test] fn bad_request_rejects_and_continues()          // [400, 200] → first rejected, second removed, Drained
#[test] fn auth_failure_stops_and_keeps_spool()         // [401] → AuthFailed, len unchanged
#[test] fn too_many_requests_backs_off()                 // [429] → Backoff
#[test] fn live_flag_only_within_window()
#[test] fn unsynced_boot_relative_waits()                // Boot stamp, clock unsynced → NotSynced, nothing sent
#[test] fn backoff_doubles_to_cap()                      // 1000, 2000, 4000, … , 300_000, 300_000; reset → 1000
#[test] fn flush_due_rules()                             // Known(600_000) → true; Known(599_999) → false; bytes > 4 MiB → true; radio_up && Known → true; Empty → false; Unknown → true
#[test] fn unsynced_after_reboot_is_unknown_and_due()    // Boot stamp from an older boot, clock unsynced → Unknown → due
#[test] fn older_boot_estimate_is_never_live()
#[test] fn live_window_is_measured_from_segment_end()   // 8 s segment ending now → live
```

- [ ] **Step 2: Run, expect FAIL.** `cargo test -p recorder-core upload`
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run, expect PASS.**
- [ ] **Step 5: Commit** — `feat(firmware): batched ingest uploader with backoff`

---

### Task 8: Talk protocol

**Files:**
- Create: `firmware/core/src/talk.rs`

**Interfaces:**
- Produces:
  ```rust
  /// Streamed JSON-RPC body; `len()` is exact, `Read` yields prefix + base64(pcm) + suffix.
  pub struct TalkBody<'a> { /* prefix: String, pcm: &'a [i16], suffix: String, pos */ }
  impl<'a> TalkBody<'a> {
      pub fn new(device_id: &str, device_name: &str, language: Option<&str>, pcm: &'a [i16]) -> Self;
      pub fn len(&self) -> u64;
  }
  impl std::io::Read for TalkBody<'_> {}
  pub enum TalkEvent { Stage(String), SttFinal(String), AssistantText(String), Audio(Vec<i16>),
                       Done { transcript: String, assistant_text: String },
                       Error { code: i64, message: String } }
  pub struct SseParser { /* line buffer */ }
  impl SseParser { pub fn new() -> Self; pub fn feed(&mut self, bytes: &[u8]) -> Vec<TalkEvent>; }
  /// For a non-SSE response: HTTP 401/403 → Error{code: status, message: body};
  /// JSON-RPC error object → Error; anything else → Error{code: -1, message: "unexpected response"}.
  pub fn classify_plain(status: u16, body: &[u8]) -> TalkEvent;
  pub fn is_event_stream(content_type: Option<&str>) -> bool;
  ```
- Body: `{"jsonrpc":"2.0","id":1,"method":"voice/pipeline_run","params":{"device_id":…,"device":{"name":…,"description":"portable recorder"},["language":…,]"audio":"` + base64 + `"}}` — strings escaped with `serde_json::to_string`. Base64 streamed in 3-sample-aligned chunks (encode 3 bytes → 4 chars; PCM bytes chunked in multiples of 3).
- SSE: split on `\n`, accept `\r\n`, collect `data:` lines until a blank line, parse the JSON; `method == "notifications/progress"` → by `params.kind` (`stage` uses `params.stage`, `audio_chunk` decodes `params.data` to s16le); a `result` member → `Done`; an `error` member → `Error`. Unknown kinds are ignored.

- [ ] **Step 1: Tests**

```rust
#[test] fn body_len_matches_bytes_read_and_is_valid_json()  // pcm of 1, 2, 3, 1000 samples; read_to_end → len equal; serde_json parses; audio decodes back to pcm
#[test] fn body_omits_language_when_none()
#[test] fn parses_events_split_across_feeds()              // feed a full stream byte-by-byte → Stage, SttFinal, AssistantText, Audio, Done in order
#[test] fn parses_crlf_lines()
#[test] fn error_after_audio_is_reported()                 // audio_chunk event then error message → [Audio, Error]
#[test] fn classifies_plain_json_error()                   // 200 + {"jsonrpc":"2.0","id":1,"error":{"code":-32602,"message":"params.device_id does not match the authenticated device"}} → Error{-32602,…}
#[test] fn classifies_401_plain_text()
#[test] fn detects_event_stream_content_type()             // "text/event-stream; charset=utf-8" → true; "application/json" → false
```

- [ ] **Step 2: Run, expect FAIL.** `cargo test -p recorder-core talk`
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run, expect PASS.**
- [ ] **Step 5: Commit** — `feat(firmware): voice/pipeline_run request streaming and SSE parsing`

---

### Task 9: Controller state machine

**Files:**
- Create: `firmware/core/src/controller.rs`

**Interfaces:**
- Consumes: `InputEvent`, `StateLabel`, `Config`.
- Produces (pure; the app executes actions):
  ```rust
  pub enum Event { Input(InputEvent), Online, TalkAudioStarted, TalkDone, TalkError(String),
                   BatteryLow, BatteryOk, Tick { now_ms: u64 } }
  pub enum Action { StartCapture /* segmenter.reset(), then mic on */, StopCapture /* flush segment, segmenter.reset(), mic off */, PauseCapture /* flush segment, mic stays on for talk */,
                    ResumeCapture /* segmenter.reset() then continue */, BeginTalkRecording, EndTalkRecording,
                    BringRadioUp, SendTalk, StopPlayback, ShowError(String), PersistMuted(bool) }
  pub struct Controller { state: StateLabel, muted_by_battery: bool, released_at: Option<u64>, online: bool, now_ms: u64 }
  impl Controller {
      pub fn new(muted: bool, cfg: &Config) -> (Self, Vec<Action>); // muted → [] else [StartCapture]
      pub fn state(&self) -> StateLabel;
      pub fn handle(&mut self, ev: Event) -> Vec<Action>;
  }
  ```
- Transitions (spec "State machine"): Capturing + TalkPressed → RecordingTalk `[PauseCapture, BeginTalkRecording, BringRadioUp]`; RecordingTalk + TalkReleased less than `talk_min_ms` after the press (Tick time) → `[EndTalkRecording, ResumeCapture]` (or `StopCapture` if the battery went low), Capturing, nothing sent; otherwise RecordingTalk + TalkReleased → `[EndTalkRecording]` then `SendTalk` immediately if `online`, else wait; `Online` while waiting → `[SendTalk]`, state Thinking; Tick past release + `talk_connect_grace_ms` without Online → `[ShowError("offline"), ResumeCapture]`, Capturing; Thinking + TalkAudioStarted → Speaking; TalkDone → `[ResumeCapture]`; TalkError in Thinking/Speaking → `[StopPlayback, ShowError(msg), ResumeCapture]`; MuteToggled in Capturing → Muted `[StopCapture, PersistMuted(true)]`, in Muted → `[StartCapture, PersistMuted(false)]`, ignored in talk states; TalkPressed in Muted/Thinking/Speaking ignored; `Wake` → no action (board handles backlight); BatteryLow in Capturing → `[StopCapture]` (not persisted), BatteryOk → `[StartCapture]` if it was stopped by battery. RecordingTalk auto-ends at `talk_max_samples` via the app calling `handle(Input(TalkReleased))`.

- [ ] **Step 1: Tests**

```rust
#[test] fn boots_capturing_unless_persisted_muted()
#[test] fn talk_happy_path()                               // press, release (online) → SendTalk; AudioStarted → Speaking; Done → ResumeCapture, Capturing
#[test] fn talk_waits_for_radio_then_sends()               // release offline, Online at +2 s → SendTalk
#[test] fn talk_fails_when_not_online_within_grace()       // release at t, Tick(t+5_001) → ShowError + ResumeCapture
#[test] fn error_while_speaking_returns_to_capturing()
#[test] fn mute_toggles_and_persists()
#[test] fn press_ignored_while_muted_or_busy()
#[test] fn low_battery_stops_and_recovery_restarts_capture()
#[test] fn short_press_is_dropped_and_capture_resumes()   // release < talk_min_ms after press → [EndTalkRecording, ResumeCapture]
```

- [ ] **Step 2: Run, expect FAIL.** `cargo test -p recorder-core controller`
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run, expect PASS.** Run the whole crate: `cargo test -p recorder-core` and `cargo clippy -p recorder-core --all-targets -- -D warnings`.
- [ ] **Step 5: Commit** — `feat(firmware): recorder controller state machine`

---

### Task 10: esp-idf app scaffold, toolchain and config

**Prerequisite (ask the user before running — it installs a toolchain outside the repo, several GB):** `cargo install espup ldproxy espflash --locked && espup install` and `source ~/export-esp.sh`.

**Files:**
- Modify: `firmware/Cargo.toml` (`members` += `"app"`)
- Create: `firmware/app/Cargo.toml` (package `recorder-app`; deps `recorder-core`, `esp-idf-svc`, `log`, `anyhow`, `toml-cfg`; build-deps `embuild`; `[[package.metadata.esp-idf-sys.extra_components]] remote_component = { name = "espressif/esp_codec_dev", version = "1.3" }`, `bindings_header = "components/bindings.h"`, `bindings_module = "codec"`)
- Create: `firmware/app/rust-toolchain.toml` (`channel = "esp"`), `firmware/app/.cargo/config.toml` (target `xtensa-esp32s3-espidf`, `linker = "ldproxy"`, `runner = "espflash flash --monitor"`, `[unstable] build-std = ["std", "panic_abort"]`, `[env] MCU = "esp32s3"`, `ESP_IDF_VERSION` pinned to the release `esp-idf-svc`'s README recommends)
- Create: `firmware/app/build.rs` (`embuild::espidf::sysenv::output()`), `firmware/app/sdkconfig.defaults` (PSRAM octal/quad per CoreS3 = quad, `CONFIG_SPIRAM_USE_MALLOC`, FATFS LFN, `CONFIG_MBEDTLS_CERTIFICATE_BUNDLE`, main task stack 16 KiB, custom partition table), `firmware/app/partitions.csv` (nvs, phy, factory 4 MiB, `spool` FAT data partition ~10 MiB), `firmware/app/components/bindings.h` (`#include "esp_codec_dev.h"`, `esp_codec_dev_defaults.h`)
- Create: `firmware/app/cfg.toml.example`; `firmware/app/src/config.rs` with `#[toml_cfg::toml_config] pub struct Settings { wifi_ssid, wifi_psk, server_url, token, device_label, language }`
- Create: `firmware/app/src/main.rs` (logs "recorder-app boot", prints `Settings` with the token redacted)

- [ ] **Step 1: Build** — `cd firmware/app && cp cfg.toml.example cfg.toml && cargo build --release`. Expected: links `recorder-app` for `xtensa-esp32s3-espidf`, and `esp_idf_sys::codec` contains `esp_codec_dev_open`.
- [ ] **Step 2: Confirm host tests unaffected** — `cd firmware && cargo test -p recorder-core` (stable toolchain, host target).
- [ ] **Step 3: Commit** — `chore(firmware): esp-idf app scaffold with esp_codec_dev bindings`

---

### Task 11: App services — NVS store, Wi-Fi, SNTP, HTTP transports

**Files:**
- Create: `firmware/app/src/nvs_store.rs` (`impl recorder_core::store::Store` over `EspNvs`, namespace `"recorder"`)
- Create: `firmware/app/src/net.rs` — `pub struct Net` with `up(&mut self, timeout_ms) -> bool` (connect STA, wait for IP, start SNTP), `down(&mut self)`, `is_up()`, `sntp_unix_ms() -> Option<i64>`; Wi-Fi power save `WIFI_PS_MIN_MODEM` while up.
- Create: `firmware/app/src/http.rs` — `impl IngestTransport for HttpIngest` (`EspHttpConnection`, `crt_bundle_attach`, streams the file in 4 KiB chunks with `Content-Length`); `pub fn hello(&cfg) -> anyhow::Result<String>` returning `device_id`; `pub fn talk(&cfg, device_id, body: TalkBody, on_event: impl FnMut(TalkEvent))` that sends the body with exact length, checks `Content-Type` with `is_event_stream`, and feeds `SseParser` from 1 KiB reads, else `classify_plain`.

Verification is on device (no host tests: these are thin esp-idf wrappers over `core`'s tested logic).

- [ ] **Step 1: Build** — `cd firmware/app && cargo build --release` passes; `cargo clippy --release -- -D warnings` clean.
- [ ] **Step 2: Smoke on device** — temporary `main` path: bring Wi-Fi up, call `hello`, log `device_id`; then POST a generated 1 s 440 Hz WAV through `HttpIngest` and log the status. Expected on a configured server: `device_id` is a UUID-like id; status `200`; the server log shows the segment admitted. Ask the user to flash (`cargo run --release`) and report the monitor output.
- [ ] **Step 3: Commit** — `feat(firmware): wifi, sntp, nvs and http transports`

---

### Task 12: CoreS3 board — power, IO expander, RTC, battery, storage

**Files:**
- Create: `firmware/boards/cores3/Cargo.toml` (package `recorder-board-cores3`; deps `recorder-core`, `esp-idf-svc`, `log`); add to `firmware/Cargo.toml` members and as an `app` dependency
- Create: `firmware/boards/cores3/src/lib.rs` (`pub struct CoreS3`, `pub fn init(peripherals) -> anyhow::Result<CoreS3>`), `i2c.rs` (shared bus on SDA G12 / SCL G11, 400 kHz, `Arc<Mutex<I2cDriver>>`), `axp2101.rs`, `aw9523.rs`, `bm8563.rs` (`impl Rtc`), `storage.rs`

**Interfaces:**
- `axp2101.rs`: `init(&bus)` enables the codec/SD/LCD rails as M5Unified's CoreS3 init does (ALDO1–4, BLDO1–2 values copied from M5Unified `Power_Class` CoreS3 branch, with a comment naming the source file and commit), sets **charge current 400 mA** (`ICC_CHG_SET`), leaves BOOST_EN/BUS_OUT_EN off, enables the PWRKEY short-press IRQ and clears IRQ status; `battery() -> Battery` from the gauge registers; `take_short_press() -> bool`.
- `aw9523.rs`: `init(&bus)` sets the CoreS3 port directions and releases LCD/touch/codec resets and keeps the amp disabled; `set_amp(on: bool)`; `set_backlight` if the backlight path needs it.
- `storage.rs`: `mount() -> SpoolStorage` — try `esp_vfs_fat_sdspi_mount` at `/sd` (SPI host shared with the LCD: SCK G36, MOSI G37, MISO G35, CS G4); capacity = 80 % of free space; on failure mount the `spool` flash partition with wear levelling at `/flash`, capacity = 90 % of its size, `is_fallback = true`.
- `bm8563.rs`: `now_ms()` returns `None` when the VL (voltage-low) bit is set or year < 2025; `set_ms`.

- [ ] **Step 1: Build** — `cd firmware/app && cargo build --release`.
- [ ] **Step 2: On-device bring-up check** (user flashes, reports log): AXP2101 charge current register reads back 400 mA; with USB in, `battery().charging == true`; RTC readback after `set_ms`; storage mounts `/sd` with a card and `/flash` without one.
- [ ] **Step 3: Commit** — `feat(firmware): CoreS3 power, rtc and storage`

---

### Task 13: CoreS3 board — audio, display, input; full wiring

**Files:**
- Create: `firmware/boards/cores3/src/audio.rs` — one I2S port (MCLK G0, BCLK G34, WS G33, DOUT G13, DIN G14; verify against the schematic) as `esp_codec_dev` data interface; ES7210 `esp_codec_dev` in-device at 16 kHz, 2 ch, keep ch 0 (`impl AudioIn`); AW88298 out-device at 16 kHz mono, amp enabled only between `start`/`stop` (`impl AudioOut`).
- Create: `firmware/boards/cores3/src/display.rs` — ILI9342 via `mipidsi` (`ILI9342CRgb565` model, colour inversion on) over the shared SPI bus (CS G3, DC G35); `show(&Status)` draws state, spool count/bytes, dropped time, battery, online, storage fallback, error; backlight off after 8 s idle, dimmed on while RecordingTalk/Thinking/Speaking.
- Create: `firmware/boards/cores3/src/input.rs` — FT6336 on I2C with INT armed; when backlight off, touch-down → `Wake` (and backlight on); when on, touch-down → `TalkPressed`, touch-up → `TalkReleased`; AXP short press → `MuteToggled`.
- Modify: `firmware/boards/cores3/src/lib.rs` — `impl Board for CoreS3`.
- Modify: `firmware/app/src/main.rs` — threads (the audio thread never blocks on storage or network):
  - **audio**: reads `FRAME_SAMPLES` frames, stamps each with its boot-ms capture time → `Segmenter::push`; sends closed `Segment`s over a bounded channel (`sync_channel`, capacity ~4 segments, buffers in PSRAM) to the spool thread; while RecordingTalk writes into the talk buffer instead and enforces `talk_max_samples`. If the channel is full it drops the segment and adds its duration to `dropped_ms` (counted, never silent).
  - **spool**: owns `Spool` exclusively; writes each received segment (stamped via `WallClock::stamp(start_boot_ms)`), records dropped ms in the store, and between writes applies the flush policy (`oldest_age` → `flush_due`) and runs `run_pass` with backoff, performing the uploads itself through the net service.
  - **net/talk**: Wi-Fi up/down and SNTP (the net service), talk send and playback to `AudioOut`; emits `Online`/`Offline`/`TalkAudioStarted`/`TalkDone`/`TalkError`.
  - **ui**: polls input every 20 ms, ticks the controller, `show` every 500 ms, battery low < 5 % / ok > 10 %.
  The controller lives behind a `Mutex`; actions are dispatched to threads over `std::sync::mpsc`.
- Create: `firmware/README.md` — toolchain install, `cfg.toml`, flash/monitor, server setup (from the spec's "Configuration": `api-key add … --profile`, `voice_pipeline`, `[ambient]` with models and `voices/me/`, `[serve]`), and the device checklist below.

- [ ] **Step 1: Build** — `cd firmware/app && cargo build --release && cargo clippy --release -- -D warnings`; `cd firmware && cargo test -p recorder-core`.
- [ ] **Step 2: Device checklist** (user runs, reports; also in README):
  1. Boot with card: screen shows Capturing, `/sd`; speak → spool count rises.
  2. Hotspot off 20 min, speak; hotspot on → spool drains within ~10 min; server transcripts show the speech with `speaker: me`.
  3. Pull power mid-speech, reboot → no `.part` uploaded; spool intact.
  4. Screen dark: touch only lights it. Lit: hold, ask a question, release → reply plays; capture resumes.
  5. Hotspot off, hold-to-talk → "offline" error within ~5 s of release; capture resumes.
  6. Power button short press → Muted; reboot → still Muted; press again → Capturing.
  7. Boot without card → `/flash` fallback shown; capture works.
  8. INA226 or AXP readout: average current over 10 min of Capturing, screen off.
- [ ] **Step 3: Commit** — `feat(firmware): CoreS3 audio, display and touch; wire the recorder`

---

## Execution notes

- Tasks 1–9 run entirely on the host. Tasks 10–13 need the esp toolchain (ask before installing) and the user's device for the checks; their code builds without a device, but their verification steps are the user flashing and reporting.
- Task 1 is an independent server PR-sized change; it may ship first.

### Progress (2026-12-21)

- **Task 10 done** (62d5515): builds against ESP-IDF v5.5.5 / esp-idf-svc 0.54; flashed to the CoreS3, it boots and finds 8 MB quad PSRAM. Deviations from the task text: settings are read by `build.rs` into `RECORDER_CFG_*` env vars instead of toml-cfg (toml-cfg misses `cfg.toml` when `CARGO_TARGET_DIR` moves `target/`); `cfg.toml` is flat keys (a `[recorder-app]` table still works); the partition table is applied by espflash via `espflash.toml` (`[idf_format_args] partition_table`), since esp-idf-sys ignores a custom one in `sdkconfig.defaults`.
- **Task 11 code written, builds and passes clippy, not yet verified on device.** `main` runs a temporary smoke path: NVS boot counter, Wi-Fi up, SNTP, `/audio/hello`, one `/audio/ingest` of a 1 s 440 Hz tone written to the `spool` flash partition (mounted at `/flash`), then a talk turn with the same tone. Next step: fill in `firmware/app/cfg.toml`, flash, check the log (expect `device_id`, ingest `Ok(200)`, a talk `Done` or a plain JSON-RPC error), then mark Task 11 done.
- Windows host notes: the esp-idf CMake tree overruns the 260-character path limit, so build with a short `CARGO_TARGET_DIR` (e.g. `C:\esp-t`); esp-idf-sys needs a real Python 3 on `PATH`; source `~/export-esp.ps1` (or `~/export-esp.sh` on Linux/macOS) first. Flash with `espflash flash --monitor <elf>` from `firmware/app` so `espflash.toml` applies.

## Notes for Tasks 10–13 (app obligations)

Added after the final review of Tasks 1–9. The core leaves these to the app; each is required, not optional.

- After any `Spool::write` error, drain `Spool::take_dropped_ms` and add the failed segment's own duration to `dropped_ms` (store `KEY_DROPPED_MS`, shown on screen).
- Treat an SSE stream that ends without `Done` or `Error`, and any HTTP timeout, as `TalkError`.
- Send `Tick` (every ~20 ms) before any input is processed, so the controller's clock (talk grace, `talk_min_ms`) is current.
- Emit `TalkDone` only after playback has drained, not when the stream ends.
- Synthesize `TalkReleased` when the talk buffer reaches `talk_max_samples`.
- Spool capacity = budget fraction × (free space + current spool bytes), as a total budget (the spool's own files count as available room).
- Bound `rejected/` (e.g. delete the oldest beyond 1 MiB) and surface persistent reject failures on screen.
- Show Store (NVS) write failures on screen (`next_boot`, `PersistMuted`, `dropped_ms`).
- Draw `boot_tag` from the hardware RNG (`esp_random`) each boot and pass it to `Spool::open`.
- If SNTP is unreachable, the HTTP `Date` response header may be used to sync the `WallClock`.
