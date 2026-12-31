# Design: portable recorder firmware — always-on capture and push-to-talk on ESP32-S3

Date: 2026-12-04

## Context

The goal, stated by the user: a portable satellite that works like a secretary —
it listens all day and keeps what matters without being told, and it can be
spoken to when the user wants to talk to the agent.

The server half of the listening already exists (S1 of
`2026-08-26-ambient-audio-ingest-design.md`): `POST /audio/ingest` admits audio
segments, re-gates them with Silero VAD, transcribes them, and attributes a
speaker against `voices/` with unknown voices enrolled as candidates. What does
not exist is the device. This firmware is that device: **S3 of the ambient
design** (always-on capture, offline spool, replay) plus a **push-to-talk client**
for the existing `voice/pipeline_run` pipeline.

1. **Capture (always on)** — the device records continuously, cuts speech into
   segments with a classical on-device VAD, spools them to microSD and uploads
   them to `/audio/ingest` in batches. No user action.
2. **Talk (explicit)** — the only thing the user triggers: hold the screen, speak,
   release; the reply is played on the speaker.

Both endpoints share one device bearer token (`DeviceAuth`). **One small server
change is needed** (see "Server change"): Talk must send the API key's id, and
nothing tells the device that id today.

### Hardware

The prototype runs on hardware the user already owns: **M5Stack CoreS3**
(ESP32-S3, 16 MB flash, 8 MB PSRAM, AXP2101 PMU, AW9523B IO expander, ES7210
dual-mic codec, AW88298 I2S amp, microSD, ILI9342 LCD with FT6336 touch, BM8563
RTC) on a **Base Dual 16340** (2 × 700 mAh in parallel on M-Bus BAT, DW01A
protection, INA226 at I2C 0x45, slide switch, no charger of its own; the user
confirmed on the stock firmware that the CoreS3 charges it over USB-C). Network is
**Wi-Fi via phone tethering**; LTE is deferred.

The final product may not be M5Stack. **Swapping the board must not touch the
application logic.** This is the main structural requirement and the reason the
user asked for esp-idf rather than M5Unified.

## Goals

- Capture: continuous mic → on-device VAD → segments with pre-roll → bounded
  spool → batched, idempotent upload to `/audio/ingest`, surviving reboots and
  offline stretches up to the spool's capacity.
- Talk: hold → record → `voice/pipeline_run` → stream the reply to the speaker.
  Online only.
- All board-specific code behind a trait; the application logic builds and is
  unit tested on the host.
- Rust on esp-idf (`esp-idf-svc`, std). Codec and amp drivers borrowed from
  Espressif's `esp_codec_dev` IDF component through `esp-idf-sys`.
- A battery day: roughly 16 h of waking use on the 1400 mAh base (estimate, to be
  measured; see "Power budget").

## Non-goals

- Wake word, on device or on server.
- Server-pushed audio (`voice/subscribe`, heartbeat pushes). The user does not
  need server → device; any future need is met by the device polling.
- Deciding on the device what is important. The device over-captures; the server
  decides (Silero re-gate, speaker ID, and the future S2 summary).
- Opus. v1 sends 16 kHz s16le mono, which is what the server accepts. Opus is
  the **next step** and the precondition for boards without microSD (see
  "Spool"); it needs the server to accept `audio/opus` and the device to encode.
- LTE / Stamp CatM, OTA updates, provisioning UI. Build-time config only.
- Server changes beyond the one `/audio/hello` field below.

## Anti-goals

- **Losing captured speech silently.** A segment is written to the spool before
  any upload is attempted, and deleted only after the server answered `200`. A
  reboot, a dropped hotspot, a `429` or a `5xx` leaves it in the spool. The one
  deliberate loss — the spool overflowing during a long outage — drops the oldest
  segments and is counted and reported, never silent.
- **Clipping the start of speech.** Segments carry pre-roll from before the VAD
  triggered (the ambient design's hard firmware requirement, kept for the future
  server-side wake word).
- **Board details leaking into `core`.** No `esp_idf_*` type, pin number or I2C
  address appears outside the board crate.
- **Talk replies answering stale speech.** Talk is never spooled or replayed; if
  the device cannot get online, a talk turn fails visibly instead of queueing.
- **Recording when the user said stop.** Mute stops the mic, not just the upload.

## Approaches considered

| | Shape | Trade-off |
|---|---|---|
| **A (chosen)** | Nested workspace: host-testable `core` crate + per-board crates behind a `Board` trait + thin `app` binary | More crates; but board swap is adding a crate, and VAD/segmenting/spool/retry logic is tested on the PC |
| B | One crate, boards selected by cargo features | Fastest start; logic not host-testable, `cfg` spreads as boards are added |
| C | ESP-ADF or similar framework | C-centric, heavy to bind from Rust, works against swappability |

The user picked A.

## Repository layout

```text
firmware/                    nested cargo workspace; root Cargo.toml lists it in [workspace] exclude
  Cargo.toml                 [workspace] members = core, boards/*, app
  rust-toolchain.toml        channel = "esp"   (espup; Xtensa needs it)
  .cargo/config.toml         target xtensa-esp32s3-espidf, ldproxy, espflash runner,
                             ESP_IDF_VERSION pinned
  sdkconfig.defaults         PSRAM, FATFS long names, mbedTLS cert bundle, etc.
  core/                      no esp-idf dependency; host-testable
  boards/cores3/             impl Board for M5Stack CoreS3 (+ Base Dual 16340)
  app/                       esp-idf binary: picks the board, wires it to core
  README.md                  toolchain setup, flashing, server-side setup, device checklist
```

`firmware/` is excluded from the root workspace, as `CLAUDE.md` already anticipates
for ESP32-S3 firmware, so its own `Cargo.lock` and toolchain never touch the
agent's build or release-plz. Commits use a new `(firmware)` scope, which **must be
added to the `cliff.toml` skip alternation in the same PR** as the first commit
using it (CLAUDE.md, "Extending the changelog filter").

Host testing of `core`: the `esp` toolchain is a full rustc and builds the host
target, so `cargo test -p <core crate> --target x86_64-unknown-linux-gnu` works
from `firmware/`. Whether CI runs it is left to the builder.

## The `Board` trait (in `core`)

The seam that makes the board swappable. Roughly:

```rust
pub trait Board {
    type Error: core::fmt::Debug;

    /// 16 kHz mono s16le capture, running continuously while not muted.
    fn mic(&mut self) -> &mut dyn AudioIn;
    /// 16 kHz mono s16le playback; `None` for a board without a speaker.
    fn speaker(&mut self) -> Option<&mut dyn AudioOut>;
    /// The mounted spool filesystem and how much of it the spool may use:
    /// microSD on CoreS3, an internal-flash partition on a board without one.
    fn spool_storage(&self) -> SpoolStorage;   // { root: PathBuf, capacity_bytes: u64 }
    /// User input, already debounced into events.
    fn poll_input(&mut self) -> Option<InputEvent>;
    /// Optional status output (LCD on CoreS3, LED elsewhere).
    fn show(&mut self, status: &Status);
    fn battery(&mut self) -> Option<Battery>;   // percent, mV, charging
    /// Battery-backed wall clock, if the board has one.
    fn rtc(&mut self) -> Option<&mut dyn Rtc>;
}

pub enum InputEvent { Wake, TalkPressed, TalkReleased, MuteToggled }
```

`InputEvent` is deliberately abstract: on CoreS3 it comes from the touch screen
and the power button, on a later board from physical buttons, and `core` cannot
tell. The exact shape is the builder's; the constraints are: `core` owns all state
machines and the VAD and never sees a pin; Wi-Fi, HTTP and SNTP are **not** in
`Board` (they are esp-idf generic and live in `app` behind small traits `core`
defines, so `core` can test the uploader against a fake transport).

## Behaviour

### State machine (in `core`)

```text
                 ┌──────────── MuteToggled ────────────┐
                 ▼                                     │
Capturing ──MuteToggled──▶ Muted (mic off) ────────────┘
    │
    └─TalkPressed─▶ RecordingTalk (capture paused; Wi-Fi connects in parallel)
                      ──TalkReleased──▶ Thinking ──first audio_chunk──▶ Speaking
                      ──result──▶ Capturing
                      any error, or not online within a grace period after release
                      ──▶ Capturing (error shown)
```

- **Capturing is the default state** from boot. The VAD runs on every frame; see
  "Capture".
- **Talk is hold-to-talk.** Recording starts on press, without waiting for
  Wi-Fi; the radio connects while the user speaks. If it is not connected a few
  seconds after release, the turn fails visibly and the audio is discarded.
  Wi-Fi stays up for a while after a turn, since a follow-up is likely. Talk
  utterances are capped at **30 s** (the `/rpc` body is base64 JSON under axum's
  default 2 MB limit; 30 s ≈ 1.3 MB).
- **Capture pauses during Talk** (RecordingTalk → Speaking): the user's words go to
  the voice pipeline and are kept in the agent's session; recording them again,
  and the TTS reply with them, would only duplicate the conversation in the
  ambient transcript. A capture segment in progress at TalkPressed is closed and
  spooled normally.
- While Thinking/Speaking, a new press is ignored (no barge-in in v1).
- **Muted**: mic and codec off, nothing recorded, status shows it plainly. Mute
  persists across reboots (NVS), so a device muted for privacy does not come back
  up listening.

### Capture

- **VAD**: classical, in `core`, on 16 kHz frames (10–30 ms) — an adaptive
  energy threshold over a tracked noise floor with attack and hangover, or a
  port of WebRTC's VAD; the builder picks. **Tuned to over-capture**: the server's
  Silero re-gate drops noise-only segments, so a false positive costs only bytes,
  while a miss loses speech for good.
- **Pre-roll**: a ring buffer of the last **500 ms** is always kept; a segment
  starts with it.
- **Segment end**: after a hangover of **~1.5 s** of non-speech, or at **30 s**
  (`/audio/ingest` reads the body under axum's default 2 MB limit, ~65 s of
  16 kHz s16le; 30 s keeps a margin). A 30 s cut starts the next segment at once,
  with no gap; consecutive segments are separate transcript lines server-side,
  which is acceptable.
- **Drop very short blips** (< ~300 ms of speech-classified frames) before
  spooling; they cannot be attributed (`min_embed_ms` defaults to 1500) and only
  cost radio time.
- **Stops** that close the current segment: TalkPressed, mute, low battery.

### Spool (in `core`, filesystem via `std::fs`)

**The spool is the batching buffer, not an offline feature.** Holding audio so
the radio can sleep between uploads is needed even when the device is always
reachable (the user expects near-continuous LTE later), and an offline stretch is
simply the same buffer filling for longer. There is one path, not an online path
and an offline one.

**Storage is the board's choice, bounded by a capacity.** `core` sees a directory
and a byte budget, nothing else. Sizing, for 16 kHz s16le (≈1.9 MB per minute of
speech; with VAD, speech is roughly 15–25 % of wall time):

| Backing | Usable | Speech held (PCM) | Wall time (approx.) |
|---|---|---|---|
| PSRAM only | ~5 MB | ~2.5 min | 10–15 min; lost on reboot |
| Internal flash partition | ~12 MB | ~6 min | 25–40 min |
| microSD (CoreS3) | GBs | days | days |

A 10-minute flush interval fits any of them, so **microSD is not required by the
design**; it is what CoreS3 happens to have. With Opus (≈24 kbps) an internal
flash partition holds about an hour of speech, i.e. several hours of wall time,
which is why Opus is the precondition for dropping microSD on a future LTE board.
Internal flash wear is acceptable through a wear-levelled filesystem (FATFS with
wear levelling, or LittleFS): ~200 MB/day of raw PCM on a 12 MB partition is
~17 full rewrites a day, decades at typical NOR endurance.

**Overflow drops the oldest.** When a new segment would exceed the capacity, the
oldest spooled segments are deleted until it fits — for a secretary, recent
speech is worth more than old. Each drop adds the dropped duration to a counter
that is shown on the status screen and persisted (NVS), so a long outage is
visible after the fact; reporting it to the server is left for later.

- One file per segment under `<root>/spool/`, written as `<id>.wav.part` then
  renamed to `<id>.wav` after the header is finalised and the file synced.
  `.part` files found at boot are finalised if their header can be repaired,
  else deleted.
- **Segment id**: unique per device across reboots without coordination —
  `<boot_counter>-<seq>` with `boot_counter` persisted in NVS, or a UUIDv7; the
  builder picks. It is the server's idempotency key, so it must never be reused.
- **`started_at`** (unix ms, wall clock of the first sample, pre-roll included) is
  stored with the segment, in the filename or a sidecar, so a replay sends the
  original time.

### Upload (in `core` + transport in `app`)

- **Batched, to let the radio sleep**: Wi-Fi comes up when the spool's oldest
  segment is older than a flush interval (default **10 min**) or the spool holds
  more than a size threshold, or when Talk brings the radio up anyway; it drains
  the spool, then goes down after an idle timeout. A missing hotspot is the normal
  case, not an error: back off and keep capturing.
- Oldest first, `POST /audio/ingest?segment=<id>&started_at=<ms>&rate=16000&live=<0|1>`
  with `Content-Type: audio/wav`, `Authorization: Bearer <token>`.
  - `200` → delete the file (a duplicate id also answers `200`).
  - `429`, `503`, other `5xx`, timeout, connect failure → keep; exponential
    backoff (cap ~5 min); stop the pass.
  - `400`/`415` → malformed; move to `<root>/rejected/` so it neither blocks the
    queue nor is silently lost.
  - `401`/`403` → stop uploading and show an auth error; keep the spool.
- `live=1` only for a segment uploaded within a few seconds of being recorded;
  with batching that is rare, and replayed spool is `live=0`. (Nothing
  server-side acts on `live` yet; send it correctly anyway.)

### Talk protocol

`POST /rpc`, `Authorization: Bearer <token>`, JSON-RPC:

```json
{"jsonrpc":"2.0","id":1,"method":"voice/pipeline_run",
 "params":{"device_id":"<key id from /audio/hello>","audio":"<base64 s16le 16k mono>",
           "device":{"name":"<label>","description":"portable recorder"}}}
```

- `device_id` must equal the **id** of the API key the bearer resolves to
  (`r.device.id`, a UUID), not its name; anything else is refused with -32602.
  The firmware learns it from `POST /audio/hello` once per boot (the new
  `device_id` field, see "Server change") and caches it for the boot.
- **Two response shapes**, told apart by `Content-Type`:
  - `application/json` — a failure found before the turn starts: unknown token
    (JSON-RPC error, HTTP 200), missing params or device id mismatch (JSON-RPC
    error, HTTP 200), no voice providers or no `voice_pipeline` on the profile
    (JSON-RPC error). A missing bearer is HTTP 401 and a key whose profile is no
    room profile is HTTP 403, both with plain-text bodies.
  - `text/event-stream` — the turn. Each `data:` line is a JSON-RPC message.
    `notifications/progress` carries `{"kind": ...}`: `stage`, `stt_final`
    (text), `assistant_text` (text), `audio_chunk` (`data`: base64 s16le 16 kHz).
    The stream ends with a `result` message (`{"transcript", "assistant_text"}`)
    on success or an `error` message on failure. **An `error` can arrive after
    audio has started playing** (TTS failing part-way): stop playback, show the
    error, return to Capturing.
- Audio chunks are decoded and pushed to the speaker as they arrive (stream, do
  not buffer the whole reply); a small jitter buffer in PSRAM is enough.
- The request body is streamed: JSON prefix, base64 of the PCM held in PSRAM,
  JSON suffix, with an exact `Content-Length` — no second full copy in memory.

### Time

- SNTP on every connect; write the result to the RTC. Offline, `started_at`
  comes from the RTC. If the RTC has never been set (year < 2025), capture anyway
  and keep boot-relative time; resolve it to wall time once SNTP succeeds in the
  same boot. A segment whose time could not be resolved before a reboot is
  uploaded with the best estimate and logged — the builder decides the exact
  fallback, but the segment itself must not be dropped.

### TLS

The esp-idf certificate bundle, so `https://` servers work; plain `http://` is
allowed for LAN testing.

### Configuration

Build-time, from a gitignored `firmware/cfg.toml` (the `toml-cfg` pattern common
in esp-rs) or environment variables: Wi-Fi SSID/password, server base URL, device
bearer token, optional language, VAD and flush tunables. NVS-backed runtime config
is deferred; keep the config behind one struct so moving it is local.

Server-side setup, documented in `firmware/README.md`:

- `sapphire-agent api-key add <name> --profile <session profile>`; the token goes
  into the firmware config. (`[keys]` and `[device.*]` blocks are retired and
  make the server refuse to start.)
- That session profile sets `voice_pipeline = "<name>"`, with a
  `[voice_pipeline.<name>]` block naming the STT and TTS providers; otherwise
  Talk fails with "no voice_pipeline configured".
- `[ambient]` enabled, with its STT provider, VAD and speaker-embedding models,
  and reference audio of the user in `voices/me/` so their speech is attributed.
- The HTTP listener is on: a `[serve]` table (or `--bind`). Without it neither
  endpoint exists.

## Server change

`POST /audio/hello` adds the key's id to its response:

```json
{"device": "<key name>", "device_id": "<key id (UUID)>", "sample_rate": 16000, ...}
```

One field, additive, in `crates/sapphire-agent-server/src/ambient/ingest.rs`
(`handle_hello` currently returns only `r.device.name`). It lands as its own PR
under the `(ambient)` scope, before the firmware's Talk path is tested. It is an
HTTP response field, not an IPC method, so `APP_API` is unaffected. The user
chose this over configuring the id at build time so that the token is the only
per-device secret and re-minting a key needs no second edit.

## CoreS3 board crate

Reference for init sequences: M5Unified/M5GFX sources (MIT) and the CoreS3
schematic. The builder verifies pins against the schematic; the ones below are
from the M5Stack docs page.

- **Internal I2C** (SDA G12, SCL G11): AXP2101 0x34, AW9523B 0x58, ES7210 0x40,
  AW88298 0x36, BM8563 0x51, FT6336 0x38; INA226 0x45 on the base (M-Bus I2C;
  verify which bus).
- **Power (AXP2101)**: enable the rails the codec, SD and LCD need; set the charge
  current to **≈400 mA** (two 700 mAh cells at their 0.2 C standard charge is
  280 mA; 400 mA still finishes 1400 mAh well inside the user's 9 h overnight
  window); keep the M-Bus 5 V boost (`BOOST_EN`/`BUS_OUT_EN`) **off** — nothing on
  the bus needs it and it costs current. Battery percent from the AXP2101 gauge;
  INA226 optional (useful for measuring the power budget).
- **AW9523B**: releases codec/amp/LCD/touch resets and the amp enable.
- **Audio**: one I2S bus shared by ES7210 (in) and AW88298 (out); drive both
  through `esp_codec_dev` (`es7210` and `aw88298` codec drivers, `esp_codec_dev`
  I2C/I2S data interfaces). Capture both mics and keep one channel (or average).
  The amp is powered only while Speaking.
- **microSD** on SPI (G35/G37/G36, CS G4; shares MISO/DC with the LCD), FATFS via
  `esp_vfs_fat_sdspi_mount`. Writes are buffered in PSRAM and flushed in large
  blocks; continuous small writes cost both power and card wear. Spool capacity
  defaults to a configurable fraction of the card's free space. Without a card
  inserted the board falls back to an internal flash partition (reserve one in
  the partition table), so the device still works.
- **LCD**: ILI9342 (driver changed to ILI9342E in the 2026-08 revision); minimal
  status screen (capturing / muted, spool size, battery, online, talk state);
  backlight off after a few seconds — it is the largest load on this board.
- **Input** (user's decision: no zone distinction on the screen):
  - **Touch, anywhere**: with the backlight off, a touch only produces `Wake`
    (it lights the screen; it never starts a turn, so a touch in a pocket
    cannot). With the screen lit, pressing anywhere and holding is Talk. The FT6336
    stays powered with its interrupt armed (its low-power monitor mode if usable).
  - **Power button short press → `MuteToggled`**, via the AXP2101 short-press
    IRQ. Long press keeps its hardware meaning (power off). Mute needs no screen
    position and works in the dark.

## Power budget (estimate, to be measured)

The mic and I2S DMA keep the CPU from light sleep, so the ESP32-S3 runs
continuously; the radio is off between batches; the backlight is off most of the
time. Rough cell-side figures:

| Load | Estimate |
|---|---|
| ESP32-S3 awake (DFS down to 80 MHz where possible) + ES7210 + VAD | 35–50 mA |
| Wi-Fi batch (~30 s per 10 min, ~120 mA) | ~6 mA averaged |
| microSD writes (buffered) | a few mA averaged |
| LCD/touch idle (backlight off) | a few mA |

About **50–70 mA** → **20–28 h** on ~1400 mAh (≈1200 mAh usable). Measuring this
with the INA226 is part of bring-up; if it misses a day, the first levers are CPU
frequency, the flush interval and the backlight timeout.

## Testing

- `core` unit tests on the host: VAD on synthetic signals (silence, tone, noise
  floor drift, speech-like bursts), pre-roll inclusion, hangover and 30 s cuts
  without gaps, blip dropping, WAV header correctness, spool ordering and crash
  recovery (`.part` handling), uploader outcomes per status code with a fake
  transport, flush policy and backoff, capture pause/resume around Talk, mute
  persistence, talk response handling for both shapes (JSON error, SSE with split
  lines, `result`, `error` before and after audio), streamed base64 body length.
- Server change: a test that `/audio/hello` returns the key's id.
- On device: a manual checklist in `firmware/README.md` — a day of capture
  offline then online (spool drains, transcripts appear with `speaker: me`),
  reboot mid-spool, talk round trip including a press while Wi-Fi is down, touch
  in the dark only wakes, mute via power button and across reboot, battery
  readout and measured average current.

## Left to the builder

Crate names, exact trait signatures, VAD algorithm and constants, segment-id
scheme, spool metadata encoding, backoff/flush/idle constants, the status
screen's look, LCD driver crate (`mipidsi` + `embedded-graphics` or an esp-idf
component), ESP-IDF minor version, whether CI runs `core` tests.

## Decisions

By the user:

- Rust on esp-idf; codec/amp drivers from `esp_codec_dev`.
- Approach A (core / boards / app).
- Capture is always on; the only explicit action is starting Talk.
- Talk is triggered by touch, anywhere on the screen, held while speaking.
- `/audio/hello` gains `device_id` rather than a second build-time value.
- The CoreS3 charges the base's cells (confirmed on the stock firmware).
- The spool is the batching buffer, not an offline mode; storage is per board and
  bounded; overflow drops the oldest, counted and shown.
- Opus is the next step, and the precondition for a board without microSD.

The designer's calls (correct any of these):

- Mute on the power button's short press, persisted across reboots.
- A touch with the screen dark only wakes it.
- Capture pauses during a Talk turn.
- Talk starts recording immediately and connects Wi-Fi in parallel.
- 500 ms pre-roll, ~1.5 s hangover, 30 s cuts, blips under ~300 ms dropped.
- Uploads batched every ~10 min (or on size, or with Talk).
- Charge current ≈400 mA.
