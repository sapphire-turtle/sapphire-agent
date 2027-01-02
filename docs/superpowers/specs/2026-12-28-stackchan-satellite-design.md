# Design: StackChan satellite — a desk companion on CoreS3 + StackChan Body

Date: 2026-12-28

> **Partly superseded (2026-12-31).** The character is now drawn entirely on the server:
> see `2026-12-31-server-avatar-rendering-design.md`. It replaces the face parts and
> on-device compositing ("Face", §7, stage 4), the deferred realtime rendering (stage 5)
> and the device's expression declaration (§5). Where the two disagree, it wins.

## Why

The user wants something on the desk to talk to hands-free. The portable recorder
(`2026-12-04-recorder-firmware-design.md`) is a secretary that listens all day and
talks only when pressed. This one is a companion: **say its name and it turns to you
and answers; on a timer or a heartbeat it speaks up on its own.** Since it lives in a
StackChan body, it faces the speaker during a conversation, and its screen shows **the
same character as the desktop app**, blinking, moving its mouth and changing expression.

Hardware is what the user owns: an **M5Stack CoreS3** and a **StackChan Body**
(M5STACK-A180, Switch Science 11254). The official StackChan Core (C156) has the CoreS3's
schematic and spec; the only difference is that the official StackChan App connects to
it. This satellite runs its own firmware and never uses that app.

## Decided by the user

- Body: CoreS3 + StackChan Body. Development happens on another host wired to the
  device (this VM has none).
- **Audio is sent to the server all the time**, through the recorder's ingest path
  (`/audio/ingest`).
- **The wake word is detected on the server.** The device carries no wake-word model.
- **One continuing conversation with the StackChan**, not a new one per wake.
- It **speaks on its own** for timers and heartbeats.
- The face **must be the same character as the desktop**, and must blink and lip-sync.
- Face approach: **render the parts ahead of time and composite them on the device.**
- **Server-side realtime rendering is wanted later**, using the host's Radeon 780M
  through Venus. bakeneko's libvirt definition already has it (not yet booted with it).
- Firmware: **a separate firmware, not a board of the recorder.** The StackChan is a
  desktop-mascot device with a different role. The recorder is held back by hard battery
  and radio constraints and is stalling; the StackChan must not wait on it or be shaped by
  it. Push-to-talk alone can be covered by a phone client.
- **Anyone's voice can wake it; the agent is told who spoke** (a registered name,
  an unregistered voice, or unattributed) and decides from context.
- **It takes a photo and sends it to the server** when a conversation starts and when the
  agent asks for one through a tool. Turning toward the user without recognising them would
  be hollow, and the face is evidence of who is speaking.
- **Voice and face reference samples are managed together**, per person.
- **The agent may see the photo itself**, behind a setting. The user runs a local LLM and
  enables it; for everyone else it is **off by default**, since the image would go to the
  LLM provider. With it off, the agent gets only the recognition result.
- The user accepted the designer's proposals for the remaining behaviour ("おおむねそれで OK");
  they are listed under "Designer's calls" so they can still be corrected.

## Goals

1. The name starts conversation mode, after which the user talks without repeating it.
   Name and request in one breath ("ねえ〇〇、明日の予定は？") also works.
2. During a conversation the StackChan turns toward the speaker and follows their face.
3. The screen face is composited from parts rendered from the workspace's 3D avatar.
   Blinking, lip-sync and expressions run on the device and keep running offline.
4. Timer and heartbeat speech reaches the StackChan, and the user can answer it.
5. Always-on capture (the recorder's S3) keeps working; conversation audio is recorded too.
6. The agent knows who is in front of it: a photo at the start of each conversation, and
   on demand, is recognised on the server against the same people the voices belong to.

## Non-goals

- On-device wake-word detection.
- Voice barge-in (stopping it mid-sentence by speaking). Only a head touch stops it.
- NFC, IR, video streaming to the server (stills only), OTA, a provisioning UI (build-time
  config, as in the recorder).
- Face recognition on the device. The device only detects faces; recognition is the server's.
- Face parts for 2D-only avatars (the sprite format has no eye/mouth variants).
- **Implementing** server-side realtime rendering. This design fixes its seam and
  requirements only; implementation follows a measurement spike (stage 5).
- Changing the recorder or its firmware. The recorder keeps push-to-talk only, with no wake
  word and no conversation mode, and none of its code changes for the StackChan.
- A push-to-talk mode on the StackChan. Push-to-talk is the phone's job.

## Anti-goals

- **Answering stale speech.** Wake detection and conversation input use `live=1` segments
  only. Replayed spool (`live=0`) is recorded only (the ambient design's existing rule).
- **Reacting to its own voice.** Audio captured while the device is speaking is used for
  neither wake detection nor conversation.
- **Breaking the servos.** The vertical servo never leaves 5–85° (M5Stack's warning).
- **Camera images leaving the device except as the stills this design names.** A still goes
  up only at conversation start and on the agent's `take_photo`; never a stream, never
  while muted, never in Listening otherwise. Face tracking frames stay on the device.
- **Photos reaching the LLM provider unasked.** Showing photos to the model is off unless
  the config turns it on.
- **Listening or watching while muted.** Mute stops the mic and the camera, not just the upload.
- **Losing captured speech silently.** The recorder's guarantees carry over unchanged.

## Approaches

### Firmware structure

- A. Add a board to the recorder firmware: reuses the recorder's whole stack, but ties the
  StackChan to a project held back by battery and radio constraints, and forces one state
  machine to serve two devices with different roles. First chosen, then reversed by the user.
- **B. A separate firmware (chosen).** Its own nested workspace with its own host-testable
  core and esp-idf app. It starts from copies of the recorder's finished, host-tested signal pieces
  (VAD, segmenter, WAV, spool), and shares nothing else: its own `Board` trait, its
  own controller, its own upload policy.

### Repository layout (designer's call)

```text
stackchan/                 nested workspace, own Cargo.lock, in the root [workspace] exclude
  core/                    stackchan-core: Board trait, controller, face compositor,
                           head control, downlink client logic; host-tested
  app/                     esp-idf binary (rust-toolchain.toml, .cargo/config.toml here)
```

- `stackchan-core` starts from **copies** of the recorder's `vad`, `segmenter`, `wav` and
  `spool` modules (with the `config` and `clock` types they take), taken from the
  `feat/recorder-firmware` branch with their tests. A path dependency is not possible:
  `firmware/` exists only on that unmerged branch, and the StackChan must not wait on it.
  From then on the copies are the StackChan's own; neither project follows the other's changes.
- Commits use a new scope `(stackchan)`. Like `(firmware)`, it is not released, so the
  first such commit adds `stackchan` to `cliff.toml`'s skip alternation and a row to
  CLAUDE.md's scope table.

### Face

- **Pre-rendered parts composited on the device (chosen, stage 4).** Same character,
  30 fps on the device alone, works offline. The servos turn the head, so only a frontal
  view is needed.
- Server-side realtime rendering (stage 5, later). Most faithful, but needs bandwidth,
  audio sync and a GPU on the server. Layered on top as "use it when available".
- Live2D-style on the device (rejected). The Rust options (Cubism bindings, Inox2D) all
  need a GPU and would not run on an ESP32-S3, and they need a new model format.

### Wake detection (designer's call)

- **The name appears in the transcript (chosen).** Ambient already transcribes live
  segments, so no new model is needed. Several spellings (hiragana, katakana, romaji,
  common misrecognitions) can be configured. Latency: the segment closing (~1.5 s of
  silence) plus transcription. Kept behind one function so it can be swapped.
- sherpa-onnx keyword spotting: names can change freely, but accuracy on Japanese names
  is unverified. The fallback if transcript matching proves too weak.
- openWakeWord (`[voice].wake_word_model`): needs `ort`, which hits the two-ONNX-Runtimes
  link problem in CLAUDE.md. Rejected.

## Overall flow

```text
                 ┌──────────── StackChan (CoreS3 + Body) ────────────┐
 mic ─► VAD/segmenter ─► spool ─► POST /audio/ingest?live=1 ──────────────► ambient worker
                                                                              │ STT + speaker
                                                                              ▼
                                                    router: Idle ─ name? ─► Conversing
                                                                              │
                                 voice/subscribe (SSE) ◄── replies, events ◄─ agent turn
                                 (one device-default session)                 ▲
 speaker ◄─ PCM ◄────────────────────┤                          timers / heartbeats
 face compositor ◄─ expression/state ┤
 head ◄─ sound direction + face detection (on device)
```

- **Uplink** is only the existing `/audio/ingest`. Conversation speech goes up as ambient
  segments; `voice/pipeline_run` is not used.
- **Downlink** is the existing `voice/subscribe` SSE, one stream: conversation replies,
  timer and heartbeat speech, expressions and state events.
- The conversation runs in the **device-default session** (`device_default_session_store`,
  one per `(device_id, session_profile)`). `push_voice_text_to_subscriber` already uses it,
  so after a timer fires the user can say "about that…".

## Server changes (ambient S4)

### 1. Live segments first

The recorder uploads in ~10-minute batches; the StackChan uploads each segment **as soon
as it closes** (a device setting). The server processes `live=1` segments ahead of any
batch of `live=0` ones (a live-first worker queue).

### 2. Router states (`ambient/router.rs`)

Uses the existing `DeviceState::{Idle, Conversing}` and
`Disposition::{RecordOnly, RecordAndConverse}`.

- `Idle`, a `live=1` segment whose transcript contains a wake name → `Conversing`. If text
  follows the name, it is the first utterance. If nothing follows, the agent is not called;
  only a `Wake` event is sent.
- In `Conversing`, every `live=1` segment is `RecordAndConverse`.
- `Conversing` → `Idle` when:
  - no live segment arrives for **20 s** after the last reply finished (or the last
    utterance) — configurable;
  - an end phrase (default "おしまい", configurable) appears in the transcript;
  - the device ends it (`voice/converse`, below);
  - the agent calls `end_conversation` (§5).
- The device does not send segments captured while it speaks (see "Device"). As a second
  guard, the server feeds no live segment to the conversation while it knows a reply is
  playing.
- State is per device, in memory only. A server restart means `Idle`.

### 2a. Who spoke

Every utterance fed to the conversation carries the speaker attribution ambient already
computes: a registered speaker's name, an unregistered voice (its candidate id), or
"unattributed" (too short to embed, below `min_embed_ms`). Attribution never gates the
wake or the input; it only labels it. A name-only wake is usually unattributed, and that
is fine.

The agent decides from that and the context whether the speech was meant for it (a TV, a
guest, someone mentioning the name in passing). It can:

- reply with nothing: no TTS, just `Done`;
- call `end_conversation` to go back to `Idle`.

The device session's prompt gets a short note explaining the label and these two options.
The label format in the user message is left to the builder (it must be unambiguous and
not mistakable for spoken text).

### 2b. Overlapping turns

One agent turn at a time per device (one device-default session), through a per-device
serial queue.

- Utterances arriving while a turn runs (`Thinking`) are not dropped. They queue and go
  to the next turn as one utterance, joined by newlines in arrival order. The running turn
  is not cancelled.
- Timer and heartbeat pushes queue behind a running conversation turn, and utterances
  queue behind a running push.
- So the device always gets `Thinking` … `Done` in pairs; no second `Thinking` before `Done`.
- `voice/interrupt` stops the running turn only, not what is queued.
- `push_voice_text_to_subscriber` and the ambient worker go through this queue. The worker
  stays sequential, but runs conversation turns as separate tasks so it does not block.

### 3. Configuration

Placement follows the existing `[ambient]` layout (the builder's call):

```toml
[ambient.converse]
wake_names = ["さふぃーな", "サフィーナ", "saphina"]   # example: spellings and misrecognitions
end_phrases = ["おしまい"]
idle_timeout_secs = 20
```

**Only a device holding a `voice/subscribe` stream that declared `converse: true` can
converse.** `[device.*]` is gone and identity comes from the API key, so config cannot
differ per device; the device's declaration does. The recorder never subscribes, so it
stays `Idle` even with `[ambient.converse]` set. With `wake_names` empty or the section
absent, every device stays `Idle`.

The conversation runs under the session profile the device's key resolves to, the same
one `voice/subscribe` binds.

### 4. Downlink events (extending `VoicePushItem`)

Added to the existing `Start` / `AssistantText` / `AudioChunk` / `Done` / `Error`:

| Event | Meaning |
|---|---|
| `ConversationStarted` | Entered `Conversing` (name, touch, or after a push) |
| `ConversationEnded` | Back to `Idle` |
| `Wake` | Name only; the agent has not run. The device turns and shows a listening face |
| `Thinking` | An agent turn started |
| `Expression { name, intensity }` | The agent's `set_expression` |
| `CapturePhoto { request }` | `take_photo` asks for a still; the device uploads it with that id |

After `Done`, the device goes back to conversation listening (the "follow-up listen" the
existing comment describes). Audio chunks carry no lip-sync timing; the device derives it
from the PCM it plays (see "Face"). For stage 5, `AudioChunk` should be able to carry its
start sample offset within the reply (unused for now).

### 5. Tools for device turns

> Superseded by `2026-12-31-server-avatar-rendering-design.md`.

As in the desktop companion design, `set_expression` is offered only on turns whose client
declared expressions. The StackChan declares them in `voice/subscribe`'s params:

```json
{ "device_id": "...", "converse": true, "avatar": { "expressions": ["neutral", "happy", "angry", "sad", "relaxed", "surprised"] } }
```

The list matches the expressions the device has face parts for. `play_action` and
`set_pose` are not offered; the device decides how the body moves.

`end_conversation` and `take_photo` (§8), both without arguments, are offered on
conversation turns of `converse` devices.

### 6. Device-initiated calls (`/rpc`, DeviceAuth)

- `voice/converse { action: "start" | "stop" }`: a head touch enters or leaves
  conversation mode.
- `voice/interrupt`: stops the reply in progress. TTS generation and sending stop, and what
  was said so far stays in the history, as in the channel turn interrupt
  (`2026-12-17-channel-turn-interrupt-design.md`).

These are HTTP `/rpc` additions; `APP_API` versions the IPC methods and is not involved.

### 7. Serving face parts

> Superseded by `2026-12-31-server-avatar-rendering-design.md`.

- Parts live in the workspace at `avatar/stackchan/`: `manifest.json` plus images (see
  "Face"). Workspace sync brings them to the server.
- `GET /device/face/manifest` and `GET /device/face/<file>` (DeviceAuth). The manifest
  lists each file's sha256; the device refetches only what changed.

### 8. Photos

- Upload: `POST /device/photo?purpose=converse|tool&request=<id>` (DeviceAuth), body a JPEG
  (QVGA, or VGA if the builder finds QVGA too coarse to recognise), plus the device's face
  detections (boxes) as a query parameter or a multipart part — the builder's call, `curl`
  must be able to send it.
- When: once per `ConversationStarted`, after the head has centred a face or ~1.5 s has
  passed, whichever is first; and whenever the server sends `CapturePhoto { request }`
  (below). No photo while muted; a `CapturePhoto` while muted answers "muted" instead.
- `take_photo` (no arguments) is offered on turns of `converse` devices. It sends
  `CapturePhoto` on the downlink, waits for the upload (timeout ~5 s, then a tool error),
  runs recognition, and returns the recognition result — plus the image itself when
  `share_photos_with_llm` is on, as an image tool result the way `image_read` returns one.
- The conversation-start photo is recognised and its result attached to the next utterance's
  label (§2a). With `share_photos_with_llm` on, the photo is attached to that turn as an
  image too.
- Retention: the photo itself is not kept after recognition, except where it entered the
  session history as an image (sharing on). Face crops are kept only as samples (§9).

```toml
[ambient.converse]
share_photos_with_llm = false   # default; true sends the photo to the LLM as an image
```

### 9. People: voice and face samples together

`voices/<name>/` becomes `people/<name>/`:

```text
people/
  tanaka-san/
    id            # the person id (unchanged from the speaker id), so renames stay safe
    voice/*.wav   # what voices/<name>/*.wav held
    face/*.jpg    # face crops
```

- One person id covers both. The rules of `voices/` carry over unchanged: the directory
  name is the display name, `id` is the identity, a rename keeps past transcripts reading
  back as the same person, promoting onto an existing directory merges.
- Migration: at startup, if `voices/` exists and `people/` does not, move each
  `voices/<name>/` to `people/<name>/` with its files under `voice/`, keeping `id`. With
  both present, refuse to start with a message naming the conflict (no silent merge).
- Face candidates mirror voice candidates: unknown faces are embedded, clustered and kept as
  candidates in the ambient cache, not the workspace. When an unattributed or candidate
  voice and an unknown face occur in the same conversation-start photo window, they are
  linked as one candidate person. `speaker_promote` (renamed or aliased to a person
  promote, the builder's call) exports both to `people/<name>/`.
- `speaker_candidates` lists face samples alongside voice samples (count, last seen; no
  images unless `share_photos_with_llm` is on).
- Recognition: the device sends face boxes, so the server only embeds. The embedding model
  runs on `tract` (pure-Rust ONNX), not `ort`, to stay clear of the two-ONNX-Runtimes link
  problem; a MobileFaceNet/ArcFace-class model is the builder's choice. If the image has no
  boxes, the server runs no detector and reports "no face".
- Labels given to the agent keep voice and view apart, because the person in front is not
  always the one speaking: e.g. voice = tanaka-san (0.82) or unregistered or unattributed;
  in view = tanaka-san, an unknown face, or nobody.

## Device changes (firmware)

### Board

`stackchan-core` defines its own `Board` trait, with the recorder's rule that no esp-idf
type, pin or I2C address appears in `core`. It is written for one board (CoreS3 + Body),
so capabilities are not optional, but they stay behind the trait so the logic is host-tested.
Besides mic, speaker, display, RTC, battery and microSD storage:

- `head()`: horizontal servo (360° continuous, angle feedback) and vertical servo (90°,
  feedback). SCS0009, Servo TX=G6 / RX=G7. Servo power `VM_EN` via the PY32L020 IO expander.
- `leds()`: 12 RGB LEDs (via the PY32L020).
- `head_touch()`: 3-zone touch on top (Si12T, I2C 0x68), as `HeadTouched { zone }` inputs.
  The power button gives `MuteToggled`. There is no talk button.
- `camera()`: GC0308. Returns face detections (position and size) for tracking, and on
  request a JPEG still with the detections of that frame (for §8). Tracking frames never
  reach `core`.
- `mic_pair()`: raw stereo from the two mics, for sound direction. `AudioIn` keeps
  returning mono.
- Besides `show(&Status)`, a way to write the face compositor's frame buffer.

I2C is G11/G12. The battery monitor is an INA226 at 0x41.

### Upload policy

Immediate, not batched. Each segment is written to the spool (the copied recorder spool) and sent with `live=1` as soon as it closes; failures stay in the spool and are
resent later with `live=0`. Spool first, delete only after `200`, oldest dropped (counted,
shown) on overflow: the recorder's guarantees, kept. The spool is sized for a server or
Wi-Fi outage at the desk, not for a day away.

### State machine (`stackchan-core`'s controller)

Its own controller, not an extension of the recorder's:

| State | Entered on | Mic / upload | Head / camera | Face |
|---|---|---|---|---|
| Listening (`Capturing`) | default | always capturing, immediate upload | idle motion near front, camera off | neutral, occasional blink and glance |
| Conversing | `ConversationStarted` | same | turn, then follow the face; camera on | listening face |
| Thinking | `Thinking` | same | follow the face | thinking face |
| Speaking | first `AudioChunk` | **capture paused** (never sends its own voice) | follow the face | lip-sync, expression |
| Muted | power button short press | off | camera off, face front | muted indicator |

- `Done` → play out what is buffered, then back to Conversing (`segmenter.reset()` first).
- `ConversationEnded` → face front, back to Listening.
- Head touch: in Listening, `voice/converse start`; in Speaking, stop playback at once and
  call `voice/interrupt`.
- The `voice/subscribe` stream is always held and reconnected with exponential backoff.
  While it is down, face and LEDs show that conversation is unavailable; capture and spool
  continue.

### Head

1. On `Wake`, `ConversationStarted` or a push's `Start`: estimate left/right from the time
   difference between the two mics over the latest speech, and turn roughly with the
   horizontal servo. Both mics face forward and cannot tell front from back, so the
   estimate covers ±90° in front. Without an estimate, turn to where a face was last
   seen, else to the front.
2. Find a face with the camera and centre it with fine horizontal and vertical moves. If
   none is found, sweep left and right a little (extent and count are the builder's).
3. Keep following the face during the conversation. With several faces, the largest.
4. When the conversation ends, return to the front. In Listening, small occasional idle
   head motion.
5. Vertical is always clamped to 5–85°. Horizontal is continuous, so it must not keep
   turning past ±180° from the front, to avoid winding the cable (the builder checks this
   on the device).

Face detection runs on the device with a light detector (ESP-WHO / esp-dl class), chosen
by the builder: at most QVGA, at least 5 fps on the CoreS3, frames stay on the device.

### LEDs

| State | Display |
|---|---|
| Listening | off (or very dim) |
| Conversing / Speaking | on |
| Thinking | slow pulse |
| Muted | red |
| Server unreachable | builder's call, distinguishable from Muted |

## Face (stage 4)

> Superseded by `2026-12-31-server-avatar-rendering-design.md`.

### Rendering the parts (desktop)

The desktop app renders the StackChan parts from the workspace's VRM avatar. It already
loads VRM with `bevy_vrm1` and drives VRM 1.0 expressions (emotions, blink, vowel mouth
shapes), so the same machinery renders the images.

- Rendered, per expression:
  - **Base face**: 320×240, eyes open, mouth closed.
  - **Eye patches**: half and closed, cut to the rectangle that differs from the base.
  - **Mouth patches**: small and open (v1 lip-sync uses three volume levels). The five
    vowels (a, i, u, e, o) are rendered too, unused in v1, for when TTS returns phoneme
    timing.
- Expressions: the desktop's six VRM 1.0 emotion presets (neutral, happy, angry, sad,
  relaxed, surprised). Expressions the model lacks are not rendered and not listed in the
  manifest, so the device does not declare them.
- Framing (face size and position) is the builder's call and part of the manifest version.
- Output: `avatar/stackchan/manifest.json` and images in a form the device uses directly
  (RGB565 little-endian, uncompressed or lightly compressed; compositing one frame must
  take under 33 ms on the device).
- Trigger: an "Export for StackChan" action in the desktop's avatar settings. Whether it
  also re-exports automatically when the avatar changes is the builder's call.
- The change must include a `(desktop)` commit: a change to the GUI crate alone does not
  release the desktop (CLAUDE.md).

`manifest.json` shape (example):

```json
{
  "version": 1,
  "size": [320, 240],
  "pixel_format": "rgb565le",
  "expressions": {
    "neutral": {
      "base": { "file": "neutral/base.bin", "sha256": "…" },
      "eyes":  { "half":   { "rect": [96, 70, 128, 40], "file": "…", "sha256": "…" },
                 "closed": { "rect": [96, 70, 128, 40], "file": "…", "sha256": "…" } },
      "mouth": { "small": { "rect": [130, 150, 60, 30], "file": "…", "sha256": "…" },
                 "open":  { "rect": [130, 150, 60, 30], "file": "…", "sha256": "…" },
                 "a": { … }, "i": { … }, "u": { … }, "e": { … }, "o": { … } }
    }
  }
}
```

### Compositing on the device

- At boot and on reconnect, fetch the manifest and refetch files whose sha256 changed into
  microSD. The base faces and patches in use live in PSRAM (8 MB): six base faces are about
  0.9 MB, patches are small.
- Each frame: the current expression's base face, plus the eye patch while blinking, plus
  the mouth patch while speaking.
- Blink: at irregular 2–6 s intervals, open → half → closed → half → open over ~150 ms.
- Lip-sync: the volume of ~30 ms windows of the PCM being played, in three levels
  (closed, small, open). Thresholds are tuned on the device by the builder.
- Expression: switch on `Expression` (instant in v1), hold until the next one, back to
  neutral on `ConversationEnded`.
- Without parts (2D-only avatar, not exported yet, fetch failed): a simple drawn face
  (shapes for eyes and mouth) with a corner mark saying the face parts are missing.

## Server-side realtime rendering (stage 5, later)

> Superseded by `2026-12-31-server-avatar-rendering-design.md`.

Requirements only. Before implementing, a throwaway spike measures how many fps bakeneko
gets rendering the VRM at 320×240, on llvmpipe and again with Venus enabled.

- Role: a "use it when available" layer over compositing. The device shows the stream
  while frames arrive and falls back to compositing the moment they stop. Compositing stays.
- A connection separate from `voice/subscribe`, carrying JPEG frames (~15 fps, ~300 KB/s).
  Each frame carries the reply's audio sample offset to align the mouth (the same base as
  `AudioChunk`'s offset in §4).
- Rendering happens on the headless server. Whether bevy enters the server crate is a
  separate design after the spike (behind a feature, to keep the default build light).
- bakeneko: its libvirt definition has memfd shared memory and `blob` / `venus` /
  `hostmem=4GiB`, not yet booted (needs `virsh shutdown` then `virsh start` on the host;
  the previous definition is `rabbit:/root/libvirt-backup/bakeneko-20261228123206.xml`).

## Stages and order

Each gets its own implementation plan.

1. **Server S4**: live-first processing, router states, wake-name matching, speaker
   labels, the per-device turn queue, downlink events, `voice/converse` /
   `voice/interrupt`, `end_conversation`, expression declaration. Verifiable with `curl`
   and tests, no device needed.
2. **StackChan board and conversation**: board capabilities (except servos), immediate
   upload, `voice/subscribe`, playback, the conversation state machine, head touch, LEDs,
   mute. The face is the simple drawn one.
3. **Head**: sound direction, face detection, servo control and idle motion.
4. **Face parts**: desktop export, server serving, device compositing, blink, lip-sync,
   expressions.
5. **Realtime rendering**: measurement spike, then its own design.

Photos and people (§8, §9) form stage **1b**, after stage 1 on the server: the `people/`
migration, face embedding on `tract`, face candidates and linking, `/device/photo`,
`take_photo`, the voice/view labels and `share_photos_with_llm`. Its device half
(capturing and uploading stills) lands in stage 3 with the camera.

No esp-idf app exists for the CoreS3 anywhere yet (`firmware/` on `feat/recorder-firmware`
has only `recorder-core`, and `main` has no `firmware/` at all).
**Stage 2 builds the StackChan's esp-idf app from scratch** in `stackchan/app/`: toolchain
config, I2S codec and amp, Wi-Fi, HTTP and SSE, microSD, display. It is the StackChan's
own and owes nothing to the recorder plan's app tasks. The esp toolchain and the device are
on another host, so stage 2's plan separates host-testable work (`stackchan-core`) from
work that needs the device.

## Designer's calls (correct any of these)

- A photo at conversation start goes up after the face is centred or ~1.5 s, whichever first.
- The photo itself is dropped after recognition unless it entered the history as an image.
- `voices/` migrates to `people/` automatically; with both present, startup refuses.
- Voice and face candidates seen together are linked as one candidate person.
- Face embedding on `tract`, with detection left to the device.
- The agent gets voice and view as separate labels.
- `stackchan/` as its own nested workspace; `stackchan-core` starts from copies of the
  recorder's VAD, segmenter, WAV and spool, and owns them from then on.
- A new, unreleased `(stackchan)` commit scope.

- One turn at a time per device; utterances during Thinking merge into the next turn;
  pushes queue behind.
- Only a device that declared `converse: true` on `voice/subscribe` can converse.
- Wake detection by the name appearing in the transcript.
- Conversation mode ends after 20 s of silence or on "おしまい", both configurable, or when
  the agent calls `end_conversation`.
- A name-only wake does not call the agent; the device just turns and listens.
- Conversation speech goes up as ambient segments, not `pipeline_run`; everything comes
  down over `voice/subscribe`.
- Capture pauses while speaking (no voice barge-in); a head touch stops it.
- Head touch: starts a conversation in Listening, stops speech in Speaking.
- The camera runs only during conversations and while turning to look.
- Sound direction is estimated left/right over ±90° in front only.
- The LED table above.
- Power button short press mutes (as in the recorder).
- USB-powered normally; the internal 550 mAh only bridges a move.
- Lip-sync uses three volume levels in v1; vowel patches are rendered but unused.
- Face parts are rendered by the desktop (the server is a GPU-less VM; no bevy in the server).
- Without parts, a simple drawn face stands in.
- Face parts live in the workspace at `avatar/stackchan/` and the server serves them.

## Left to the builder

- The face detector (constraints under "Head").
- Servo control (tracking speed, sweep extent and count, idle motion).
- Export framing, image compression, the split between PSRAM and microSD.
- Lip-sync thresholds.
- Exact placement of `[ambient.converse]`.
- The speaker label format in the agent's input.
- The face embedding model and its match threshold; the photo resolution.
- How face boxes travel with the photo upload.
- LED and face display while the server is unreachable.
- The horizontal rotation limit (cable winding).
