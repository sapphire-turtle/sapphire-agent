# Design: server-side character rendering for the StackChan and the desktop

Date: 2026-12-31

Replaces:

- in `2026-12-28-stackchan-satellite-design.md`: "Face", stage 4 (compositing parts),
  stage 5 (server rendering, deferred), the expression declaration in §5, and §7
  (serving face parts);
- in `2026-10-28-desktop-companion-design.md`: the parts of §13 and §14 that draw inside
  the GUI process, and plan 4-3D's (#354) approach of building the VRM renderer in the GUI.

Unchanged: stage 1 (conversation, implemented), 1b (photos and people), and the design of
the head, LEDs and microphones.

## Why

The StackChan and the desktop show the same character. If each client draws it, the same
thing is built several times: exporting parts, compositing on the device, rendering on the
desktop. Rendering moves to the server alone, and clients only show the pictures they get.

## Decided by the user

- The StackChan does not composite eye and mouth parts. The server draws everything.
- The desktop's character is drawn on the server too; the client only displays it.
- Rendering may require a GPU (the production server has a virtual one).
- Without a GPU or a desktop environment the headless server still starts normally; only
  rendering is unavailable.
- Rendering runs in a separate process started from the same binary.
- Between VRM and ayatsuri_2d, whichever Claude can author assets for more easily comes
  first (VRM; the reasons are under "Approaches").

## Goals

1. A VRM character is drawn on the server and shown on the StackChan and the desktop.
2. Expressions, blinking, idle, actions, gaze (desktop) and lip-sync (StackChan) work.
3. The existing PNG / WebP sprites reach both clients by the same path.
4. With no GPU, a crashed render process, or a build without rendering, conversation,
   voice, chat and timers are unaffected.
5. Another renderer (ayatsuri_2d) can be added without changing the clients or the protocol.

## Non-goals

- Implementing ayatsuri_2d.
- Rendering on the CPU alone.
- Voice output and lip-sync on the desktop (it does not play TTS yet).
- Per-vowel mouth shapes (TTS returns no phoneme timing, so volume drives the mouth).
- The mobile app. Some mobile systems cannot start another process, so the render crate
  only has to stay usable in-process.

## Anti-goals

- A rendering failure that brings `serve` down or delays its start.
- Using the GPU while nobody is watching.
- Audio delivery waiting on picture delivery.
- A client queueing old frames and playing them late.

## Approaches

### Where rendering runs

- A. Inside the server: simple, but a GPU driver crash takes the agent with it.
- **B. A separate process of the same binary (chosen).** The server survives a rendering
  crash, and the process can stop while unused. It costs an inter-process protocol.
- C. A dedicated render binary: one more file to ship, against one app, one binary.

### The first renderer

- **VRM (chosen).** Bone and expression names are standardised. Poses and motions can be
  written as numbers and reused across models, and rigging can be scripted in Blender. The
  dependencies are all on crates.io. The weak point is the face: an AI-generated
  single-mesh model may have no eyelids or mouth interior, which leaves nothing to build a
  blink or mouth shapes from.
- ayatsuri_2d: a good-looking face is easier, but every model needs its own meshes and
  deformations, made while looking at the art. Its render crate is GPL-3.0, so we would
  write our own, and it is not on crates.io (requested: Ayatsuri2D/ayatsuri_2d#129).

### Aligning the StackChan's mouth

- **Tag frames with an audio position; the device shows each when playback reaches it
  (chosen).**
- Show frames on arrival: the mouth runs ahead by however much audio is buffered.

## Structure

```text
 avatar/ (VRM, VRMA, PNG)
        │ paths
        ▼
 ┌─ serve ─────────────────────┐  stdin/stdout  ┌─ render-worker ──────┐
 │ AvatarHub                   │ ── commands ─► │ bevy, no window      │
 │  views, start and restart   │ ◄─ frames ──── │ vrm / sprite         │
 └──────┬───────────────┬──────┘    and status  └──────────────────────┘
        │ HTTP, JPEG    │ local socket, with alpha
        ▼               ▼
    StackChan        desktop
```

### Crates

- New `crates/sapphire-agent-render/` (lib, MIT OR Apache-2.0, only dependencies that can
  be published to crates.io). It holds bevy, bevy_vrm1, the `vrm` and `sprite` renderers
  and the worker's body.
- `sapphire-agent-cli` calls it from a hidden subcommand, `render-worker`, dispatched
  before any config is read or workspace opened.
- `sapphire-agent-server` does not depend on bevy. It starts `current_exe()` with
  `render-worker` (tests substitute the command). The inter-process types live in
  `sapphire-agent-core`.
- A `render` feature on `headless` and `cli`, on by default. A build without it behaves as
  "rendering unavailable".
- Commit scope `(render)`. It is an agent feature and belongs in the changelog, so
  `cliff.toml` does not change; add it to CLAUDE.md's table.

### Views

A view is one picture one client is watching. Clients hold different conversations, so
expression, pose, action, mouth, gaze, size and framing belong to the view. The worker
loads the model once.

| | StackChan | Desktop |
|---|---|---|
| Size | 320×240 | follows the window (can change) |
| Framing | `face` (chest up) | `full` (whole body) |
| Background | solid colour | transparent |
| Highest fps | 15 | 30 |
| Format | JPEG | RGBA, premultiplied alpha, cropped to what is opaque, compressed |

- A frame identical to the last one is not sent.
- A slow receiver loses old frames; only the newest is kept. Frames tagged with an audio
  position keep their order.
- For a sprite, `face` uses `[sprite] face = [x, y, width, height]` in `avatar.toml`
  (optional). Without it, a 4:3 area at the top centre of the image.
- The existing rule (auto / 3D / 2D) picks the renderer. The StackChan uses auto.

### The worker's life

1. It starts when the first view is requested. `serve` does nothing about it at startup.
2. It looks for a GPU before creating bevy's app, because bevy panics without one. If there
   is none, it answers `unavailable` with the reason and exits.
3. Software rendering (llvmpipe and the like) counts as no GPU, unless
   `allow_software = true`.
4. It is stopped 60 seconds after the last view closes.
5. After a crash it restarts after 1, 5, then 30 seconds, and the views are recreated.
   Three crashes in 5 minutes and the server gives up; the next request after 10 minutes,
   or after `avatar/` changes, tries again.
6. A worker silent for 10 seconds is killed and treated as crashed.
7. When the server exits, stdin closes and the worker exits.

```toml
[avatar_render]
enabled = true          # false: never render
allow_software = false
```

The worker's stdout carries frames and status only. Logs go to stderr, and the server
copies them into its own log.

### How the character behaves

The values are those of §8 of the desktop design and plan 4-3D, moved from the GUI to the
worker.

- Expressions blend over 0.2 s. The time before they revert is a setting of the view,
  30 s by default. On the StackChan the end of a conversation also returns to `neutral`.
- Blinks come at irregular 2–6 s intervals and respect `overrideBlink`.
- A model without `idle` stands with its arms lowered (a VRM's rest pose is a T-pose).
- Gaze follows the cursor on the desktop, whose client sends its position, and looks
  straight ahead on the StackChan.
- The server draws the StackChan's listening and thinking looks from the conversation state.

### Declaring tools

The expressions, poses and actions that clients used to declare now come from what the
worker actually loaded. A client only says that it is showing the picture. While rendering
is unavailable, the agent is not offered `set_expression` and the like.

- `avatar` in `voice/subscribe` becomes `{ "view": true }` (unreleased, so no
  compatibility is needed).
- `client.avatar` in `chat.send` becomes `{ "view_id": "…" }`.
- `chat.progress` no longer carries expressions, poses and actions; the server applies them
  to the view directly.
- `play_action` and `set_pose` are still not offered on the StackChan's turns.

## Delivery to the StackChan

- `GET /device/avatar/stream` (DeviceAuth). The response is an endless HTTP body on its own
  connection, apart from `voice/subscribe`, so that audio never waits for pictures.
- Each item is a fixed-length little-endian header (length, kind, reply number, audio
  sample position) and a payload. Kinds: `frame` (JPEG), `unavailable` (with the reason),
  `keepalive` (every 10 s).
- While rendering is unavailable the connection stays open and carries `unavailable`;
  `frame`s follow once it works.
- Lip-sync: the server turns the TTS PCM into a volume about every 30 ms and opens the
  mouth by it. Frames of a reply carry their sample position, and `audio_chunk` gains the
  reply number and its start position.
- The device holds a tagged frame until playback reaches it and drops those already passed.
  Untagged frames are shown at once. It buffers at most 1 second ahead.
- On `voice/interrupt` the server discards the rest of that reply's frames and closes the
  mouth.

The device shows one of three things. No item for 25 seconds means disconnected.

| State | Shown |
|---|---|
| Frames arriving | the frame |
| `unavailable` | the simple face, with a "no rendering" mark |
| Disconnected | the simple face, with a "not connected" mark |

The simple face is eyes and a mouth drawn as shapes, with blinking and three-level lip-sync.

## Delivery to the desktop

- `APP_API` becomes 5. New methods:
  - `sapphire-agent.avatar.view_open` (size, framing, display mode, revert time) →
    `view_id`, the local socket's name and a single-use token
  - `sapphire-agent.avatar.view_update` (size, settings, cursor position)
  - `sapphire-agent.avatar.view_close`
- Frames travel over a local socket of their own (a named pipe on Windows). A 600×900
  transparent picture at 30 fps is about 65 MB/s, too much for base64 in JSON-RPC.
- Each frame says where it sits in the window. The client uses that as `AvatarBounds`.
- `RendererError` and the placeholder stay, and show the server's `unavailable` reason.
- When the socket closes, its view closes. The client opens a new one.

Removed from the GUI: the drawing in `avatar/sprite` and `avatar/vrm`, the cache that syncs
the images, the expression state, bevy's PBR, glTF and animation features, and `bevy_vrm1`.
Kept: the Character settings page, uploads, installing the default avatar, gestures and the
bubble. The page's 3D section (model, idle, actions) is built as plan 4-3D describes it.

A GUI change ships with a `desktop/` change in the same PR (CLAUDE.md's release rule).

## Errors

| What happens | Result |
|---|---|
| No GPU | `unavailable`; `serve` runs normally; logged once |
| VRM 0.x or a broken file | that view is `unavailable` with the reason; the worker goes on |
| `avatar/` changed | reload, and swap on success; on failure keep the old picture and report why |
| `avatar/` empty | `unavailable` (not set up); the desktop goes on to install the default avatar |
| The worker crashes | clients keep the last frame; `unavailable` if it is not back in 3 s |

## Verification

- Pure logic (expression blending, blinking, framing, volume to mouth, the frame header,
  restart delays, dropping frames) is unit-tested without a GPU.
- `AvatarHub` is tested against a fake worker: no GPU, crash, silence, reconnection.
- CI has no GPU. Tests that really draw are `#[ignore]` and run where there is one.
- `sapphire-agent render-worker --snapshot <dir>` writes a still PNG of each expression and
  action, for checking by eye and for Claude to check assets while making them.
- The existing `assert-self-contained.sh` confirms that the Linux release binaries need no
  extra shared libraries.

## Order of work

Each stage gets its own implementation plan.

0. Merge main (339 commits, 5 conflicting files) and settle duplicates such as the
   `stackchan` scope.
1. **Spike** (throwaway): draw a VRM without a window, and measure 320×240 JPEG and
   600×900 with alpha, on the development machine and on the production virtual GPU. If
   320×240 does not reach 15 fps in production, talk to the user before going on.
2. **The render crate and worker**: VRM, sprite, start and stop, `--snapshot`.
3. **Delivery to the StackChan**: the stream, lip-sync, the declaration change. `curl` can
   verify it.
4. **The desktop**: views, the socket, removing the GUI's renderers, the 3D settings.
5. **Firmware**: stages 2 and 3 of the original design, showing JPEGs instead of
   compositing parts. Measure JPEG decoding on the ESP32-S3 first.

1b (photos and people) is independent of 1–4 and can land at any time.

## Claude's calls (correct any of these)

- VRM first, ayatsuri_2d later. Whether to stop publishing to crates.io is decided when
  ayatsuri_2d goes in; everything needed now is on crates.io.
- Software rendering is off by default.
- Expression state is per client: smiling on the StackChan does not smile on the desktop.
- The worker runs only while a client is watching.
- At most 15 fps on the StackChan and 30 fps on the desktop.
- The StackChan falls back to the simple face while it cannot reach the server.
- `render` is on by default in the headless edition too, at the cost of build time and
  binary size.

## Left to the builder

- Encoding of the inter-process messages, compression of transparent frames, JPEG quality.
- Camera distance, background colour, lighting.
- The mapping from volume to mouth opening.
- The local socket crate (`interprocess`, which the framework already uses, is a candidate).
