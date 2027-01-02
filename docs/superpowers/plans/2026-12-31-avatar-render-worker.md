# Avatar render worker (VRM, ayatsuri_2d puppet, sprite) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** `sapphire-agent render-worker` draws an avatar (VRM, ayatsuri_2d `.aom`, or sprite) without a window, serves frames over stdin/stdout, and writes still PNGs with `--snapshot`, so both kinds of asset can be made and checked.

**Architecture:** A new library crate, `sapphire-agent-render`, runs one windowless bevy app per worker process. The messages it speaks are plain types in `sapphire-agent-core`. Behaviour shared by the renderers (face blending, blink, mouth, revert, framing) is pure code that yields a `Cues` value per view each frame; each renderer only applies `Cues`. Puppets use ayatsuri_2d's MIT runtime for deformation and our own wgpu pass for drawing.

**Tech Stack:** Rust 2024, bevy 0.20 (no default features), bevy_vrm1 0.11, `ayatsuri-core` / `ayatsuri-format` (git, tag `v0.6.6`), wgpu 30, `image`, `lz4_flex`.

**Spec:** `docs/superpowers/specs/2026-12-31-server-avatar-rendering-design.md` — stages 2 and 2b. `AvatarHub` (starting, stopping and restarting the worker from `serve`), the HTTP stream and the desktop are later plans.

## Global Constraints

- `sapphire-agent-server` never depends on bevy or on `sapphire-agent-render`.
- The worker's stdout carries protocol messages only; logs go to stderr.
- No GPU must never panic: probe with wgpu before creating the bevy `App`; a `DeviceType::Cpu` adapter counts as none unless software rendering is allowed.
- bevy features must include `reflect_auto_register`: without it, spawning a VRM scene panics on an unregistered type (found in the spike). Neither `bevy_winit`, `x11` nor `wayland` may be enabled by this crate.
- License: MIT OR Apache-2.0. Do **not** read or copy `ayatsuri-render`, `ayatsuri-editor` or `ayatsuri2d-mcp` (GPL-3.0); only `ayatsuri-core` and `ayatsuri-format` (MIT) may be consulted.
- Values: expression blend 0.2 s; blink every 2–6 s lasting 0.15 s; revert after 30 s by default; at most 15 fps (`face`) and 30 fps (`full`); identical frames are not sent.
- Expressions are the six presets `neutral, happy, angry, sad, relaxed, surprised`; `neutral` is always available.
- Commit scopes: `(rpc)` for core, `(render)` for the new crate and CLI wiring, `(release)` for publishing. End every commit message with `Co-Authored-By: Claude Opus 5.6 <noreply@anthropic.com>`.
- Tests that draw are `#[ignore = "needs a GPU"]` and are run on this machine in each task that adds them.

## Review Focus

1. **A model whose blink or mouth is missing** (AI-generated single mesh) — it still draws, declares what it has, and logs the missing movement once. Tests in Tasks 4 and 6.
2. **A hostile or truncated file** (`.vrm` that is VRM 0.x, `.aom` cut short, texture index out of range) — `ViewError` with a reason; other views keep drawing. Tests in Tasks 4 and 6.
3. **A happy face that blinks** — `blink` must not close eyes the expression already closed (`overrideBlink`); for a puppet, blink multiplies the open value instead of replacing it. Tests in Tasks 3 and 6.
4. **A reader that stops reading stdout** — the worker keeps only the newest untagged frame per view and its memory stays flat. Test in Task 2.
5. **Windows paths and non-ASCII file names** (`avatar/vrm/サフィーナ.vrm`) load. Test in Task 4.

## Files

```text
crates/sapphire-agent-core/src/render.rs     messages, framing, ViewSpec
crates/sapphire-agent-render/
  src/lib.rs            run_worker(), snapshot(), Options
  src/probe.rs          is there a GPU
  src/io.rs             stdin/stdout threads, newest-frame outbox
  src/app.rs            the bevy app, views, cameras, readback, encoding
  src/cues.rs           per-view behaviour -> Cues (pure)
  src/framing.rs        camera and crop maths (pure)
  src/vrm.rs            VRM renderer
  src/sprite.rs         sprite renderer (resolve rules moved from the GUI)
  src/puppet/{mod,rig,masks,gpu}.rs   ayatsuri_2d renderer
  src/snapshot.rs       still PNGs
```

---

### Task 1: Protocol and config types

**Files:**
- Create: `crates/sapphire-agent-core/src/render.rs`
- Modify: `crates/sapphire-agent-core/src/lib.rs` (`pub mod render;`, `AvatarConfig`)

**Interfaces — produces:**
- `enum Framing { Face, Full }`, `enum DisplayMode { Auto, Vrm, TwoD }`, `enum Renderer { Vrm, Puppet, Sprite }`
- `struct ViewSpec { width: u32, height: u32, framing: Framing, mode: DisplayMode, background: Option<[u8; 3]>, max_fps: u32, format: FrameFormat, revert_secs: u32 }`; `enum FrameFormat { Jpeg, RgbaLz4 }`
- `struct AudioTag { reply: u32, sample: u64 }`; `enum Mood { Neutral, Listening, Thinking }`
- `enum ToWorker { Open { view: u32, spec: ViewSpec }, Update { view, spec }, Close { view }, Expression { view, name: String, intensity: f32 }, Pose { view, name }, Action { view, name }, TurnStarted { view }, TurnFinished { view }, Neutral { view }, Mood { view, mood }, Mouth { view, open: f32, tag: AudioTag }, MouthEnd { view }, Look { view, at: Option<[f32; 2]> }, Reload, Ping { n: u64 } }`
- `enum FromWorker { Ready { adapter: String }, Unavailable { reason: String }, Loaded { view, renderer: Renderer, caps: AvatarCaps }, ViewError { view, reason: String }, Frame { view, tag: Option<AudioTag>, rect: [u32; 4], format: FrameFormat }, Pong { n } }`
- `fn write_message<T: Serialize>(w: &mut impl Write, msg: &T, payload: &[u8]) -> io::Result<()>`, `fn read_message<T: DeserializeOwned>(r: &mut impl Read) -> io::Result<Option<(T, Vec<u8>)>>` — `u32` LE JSON length, `u32` LE payload length, JSON, payload. `None` at a clean end of stream. JSON over 64 KiB or a payload over 64 MiB is `InvalidData`, checked before allocating.
- `AvatarConfig` gains `prefer: Option<Renderer>` (top level of `avatar.toml`) and `puppet: Option<PuppetConfig { model: String, idle: Option<String>, actions: BTreeMap<String,String>, expressions: BTreeMap<String,String>, face: Option<[u32; 4]> }>`; `SpriteConfig` gains `face: Option<[u32; 4]>`.
- `fn choose(config: &AvatarConfig, mode: DisplayMode) -> Option<Renderer>`

- [ ] **Step 1: Write failing tests** in `render.rs` and `lib.rs`:
  - `a_message_round_trips_with_its_payload`; `the_stream_ends_cleanly_between_messages` → `Ok(None)`; `a_cut_message_is_an_error`; `an_oversized_length_is_refused_before_allocating` (header says `u32::MAX`).
  - `choose_follows_the_spec`: all three present → Auto `Vrm`, TwoD `Puppet`; `prefer = "puppet"` → Auto `Puppet`; `prefer` naming an absent section is ignored; sprite only + `Vrm` → `None`.
  - `a_puppet_config_parses_and_checks`: the spec's TOML; an empty `model` errors with `puppet.model`; an expression key outside `SPRITE_EXPRESSIONS` errors; `paths()` includes `puppet/safina.aom`; `idle`/`actions` values are not paths.
- [ ] **Step 2:** `cargo test -p sapphire-agent-core` — FAIL.
- [ ] **Step 3:** Implement. Extend `check()` and `paths()`; old configs parse unchanged.
- [ ] **Step 4:** Same command — PASS.
- [ ] **Step 5:** Commit `feat(rpc): render-worker messages and the avatar's [puppet] section`.

### Task 2: The crate, the worker loop and the subcommand

**Files:**
- Create: `crates/sapphire-agent-render/{Cargo.toml,LICENSE-MIT,LICENSE-APACHE}`, `src/{lib,probe,io,app}.rs`
- Modify: root `Cargo.toml` (member), `crates/sapphire-agent-cli/{Cargo.toml,src/lib.rs}`, `headless/Cargo.toml`, `desktop/Cargo.toml` (feature `render`, default on), `headless/Cargo.toml` + `crates/sapphire-agent-{cli,server}/Cargo.toml` (`publish = false`), `release-plz.toml` (`git_only = true` and `publish = false` for those three), `deny.toml` (`allow-git` the ayatsuri_2d URL), `README.md`, `README.ja.md`, `headless/README.md` (install commands), `CLAUDE.md` (scope row, layout row, publishing notes), `headless/CHANGELOG.md`

**Interfaces — produces:**
- `struct Options { avatar_dir: PathBuf, allow_software: bool }`; `fn run_worker(options: Options) -> anyhow::Result<()>`
- `probe::adapter(allow_software: bool) -> Result<String, String>`
- `io::Outbox` with `push(view: u32, tag: Option<AudioTag>, frame: FrameBytes)` and `next() -> Option<FrameBytes>`: untagged frames replace the view's waiting untagged one; tagged frames queue in order, at most 30 per view, oldest dropped.
- In `app.rs`: each renderer is a bevy plugin reading the component `ViewState { spec: ViewSpec, renderer: Option<Renderer>, cues: Cues }` on a view entity (`Cues` is defined in Task 3; until then an empty struct) and drawing on that view's own `RenderLayers`.
- CLI: `Command::RenderWorker { avatar_dir: PathBuf, allow_software: bool, snapshot: Option<PathBuf> }`, `#[command(hide = true)]`, dispatched right after logging is set up and before `init_app_ctx`.

- [ ] **Step 1: Write failing tests**: `outbox_keeps_only_the_newest_untagged_frame` (10,000 pushes, one kept); `outbox_keeps_tagged_frames_in_order_and_bounded` (40 pushed → the last 30, ascending); `rows_are_unpadded` (a 300-px-wide readback with 256-byte aligned rows); `crop_finds_the_opaque_rect` and an all-transparent image gives `[0, 0, 0, 0]`; in the CLI, `render_worker_parses_and_is_hidden`.
- [ ] **Step 2:** `cargo test -p sapphire-agent-render -p sapphire-agent-cli` — FAIL.
- [ ] **Step 3: Implement.** `DefaultPlugins` with `primary_window: None`, `ExitCondition::DontExit`, `ScheduleRunnerPlugin` at the fastest open view's `max_fps`; each view is a camera rendering to its own `Rgba8UnormSrgb` image with `Readback::texture` and an observer; `Tonemapping::None`, `DebandDither::Disabled`. A view with no renderer shows its background. JPEG quality 80; `RgbaLz4` premultiplies, crops to the opaque rect, compresses. Hash each frame and skip a repeat unless it is tagged. Stdin end, or a `Broken pipe` on stdout, exits 0.
- [ ] **Step 4:** Same tests — PASS. Then an ignored GPU test, `the_worker_answers_ready_and_sends_a_frame`, driving `run_worker` as a child process: `Ready`, then after `Open` a 320×240 JPEG `Frame`. Run it with `--ignored`.
- [ ] **Step 5:** `cargo build -p sapphire-agent-headless --no-default-features` builds without bevy (`cargo tree` shows none); `cargo deny check licenses sources` passes; on Linux, `.github/scripts/assert-self-contained.sh` on the headless binary passes (CI if this host cannot).
- [ ] **Step 6:** Commit as `feat(render): …` and, separately, `chore(release): stop publishing the app's crates to crates.io`.

### Task 3: Behaviour shared by the renderers

**Files:** Create `src/cues.rs`, `src/framing.rs`.

**Interfaces — produces:**
- `struct Cues { emotions: BTreeMap<&'static str, f32>, blink: f32, mouth: f32, gaze: Vec2, pose: Option<String>, action: Option<String>, tag: Option<AudioTag> }`
- `struct Behaviour`, `fn new(revert: Duration, rng: fastrand::Rng) -> Self`, `fn apply(&mut self, now: Duration, msg: &ToWorker)`, `fn step(&mut self, now: Duration) -> Cues`; `action` is `Some` for one step only.
- `framing::full(height: f32, aspect: f32, fov_y: f32) -> Transform`, `framing::face(head: Vec3, fov_y: f32) -> Transform`, `framing::face_crop(canvas: UVec2, config: Option<[u32; 4]>) -> URect`

- [ ] **Step 1: Write failing tests:** `an_expression_arrives_in_200_ms`; `switching_fades_the_old_one_out`; `it_reverts_after_the_turn` (finished at 10 s, revert 30 → holds at 39.9 s, neutral by 40.2 s) and `a_new_turn_cancels_the_revert`; `blinks_come_2_to_6_s_apart` over 200 blinks; `a_blink_closes_and_opens` (0 → 1 at 75 ms → 0 at 150 ms); `the_mouth_follows_and_closes` (`MouthEnd` → 0 within 100 ms, tag cleared); `thinking_looks_away` (`gaze.y > 0`) and `listening_blinks_but_looks_ahead`; `an_action_shows_once`; `an_unknown_expression_is_neutral`; `gaze_is_clamped`; `full_fits_a_body_with_margin`; `the_default_face_crop_is_4_3_at_the_top_centre` (1000×2000 → x 200..800, y 0..450) and a config rect outside the canvas is clamped.
- [ ] **Step 2:** `cargo test -p sapphire-agent-render cues framing` — FAIL. **Step 3:** Implement. **Step 4:** PASS.
- [ ] **Step 5:** Commit `feat(render): blending, blinking, mouth and framing shared by the renderers`.

### Task 4: VRM

**Files:** Create `src/vrm.rs`, `tests/vrm.rs`. Modify `src/app.rs`.

**Interfaces — consumes:** `Cues`, `framing`, `ViewState`. **Produces:** `VrmRenderer` plugin; `fn vrm_version(glb: &[u8]) -> Result<(), String>`; `fn declared(presets: &[String], actions: &[String]) -> AvatarCaps`.

- [ ] **Step 1: Write failing tests:** `vrm_0_is_refused` (a minimal GLB with `VRM` → an error containing "VRM 0.x"); `a_cut_glb_is_refused`; `declared_keeps_only_presets` (`["happy","blink","aa","Joy"]` → `["neutral","happy"]`; actions sorted); `missing_blink_is_reported_once`. Ignored GPU tests against a model named by `SAPPHIRE_TEST_VRM`: `blink_changes_the_eyes_only` (the difference between open and closed stays inside the top half of a face view), `arms_hang_without_an_idle` (opaque width of a full view under 60% of its T-pose width), `a_japanese_file_name_loads`.
- [ ] **Step 2:** FAIL. **Step 3: Implement.** One `VrmHandle` instance per view, sharing assets, on the view's render layer. Emotions, `blink` and `aa` go out in one `SetExpressions`; bevy_vrm1 applies `overrideBlink`. Gaze is `LookAt::Target` at an entity in front of the head. `idle` loops; without one, rotate the upper arms down 70° once on load. An action plays once with a 0.2 s transition and returns to idle; another arriving meanwhile is ignored. One directional light plus ambient.
- [ ] **Step 4:** Tests and ignored tests — PASS (Seed-san from `vrm-c/vrm-specification`, not committed).
- [ ] **Step 5:** Commit `feat(render): draw a VRM model`.

### Task 5: Sprites and snapshots

**Files:** Create `src/sprite.rs`, `src/snapshot.rs`. Modify `src/lib.rs`. The rules in `crates/sapphire-agent-gui/src/avatar/sprite/resolve.rs` are copied with their tests; the GUI's copy goes in the desktop stage.

**Interfaces — produces:** `SpriteRenderer` plugin; `fn snapshot(options: Options, mode: DisplayMode, out: &Path) -> anyhow::Result<Vec<PathBuf>>`.

- [ ] **Step 1: Write failing tests:** the moved `resolve` tests; `snapshot_names` → `face-neutral.png`, `face-happy.png`, `face-blink.png`, `face-mouth.png`, `full-neutral.png`, `full-action-wave-0.25.png` / `-0.50` / `-0.75`. Ignored GPU test `a_sprite_shows_its_overlay` with two generated PNGs.
- [ ] **Step 2:** FAIL. **Step 3:** Implement: expression overlays cross-fade by emotion weight; blink, mouth and gaze do nothing. Snapshot writes one PNG per declared expression, one with `blink` 1, one with `mouth` 1, a full view, and three moments of each action; `--mode vrm|2d` picks the renderer; it prints the paths.
- [ ] **Step 4:** PASS. Look at the snapshot of Seed-san and of the default sprite avatar.
- [ ] **Step 5:** Commit `feat(render): draw sprites, and write still PNGs with --snapshot`.

### Task 6: The puppet's rig

**Files:** Create `src/puppet/mod.rs`, `src/puppet/rig.rs`, `src/puppet/masks.rs`.

**Interfaces — produces:**
- `struct Rig`, `fn load(bytes: &[u8], config: &PuppetConfig) -> Result<Rig, String>`, `fn caps(&self) -> AvatarCaps`, `fn missing(&self) -> &[&'static str]`, `fn step(&mut self, cues: &Cues, dt: f32)`, `fn puppet(&self) -> &ayatsuri_core::Puppet`, `fn textures(&self) -> &[RgbaImage]`
- `masks::plan(puppet: &Puppet) -> MaskPlan { sets: Vec<Vec<u32>>, of_mesh: Vec<Vec<(usize, bool)>> }`: distinct mask sets, and for each drawable the sets it must be inside, or outside when `true`.

- [ ] **Step 1: Write failing tests**, on `.aom` files built in the test with `ayatsuri_format::writer::write` (the spike's face: `ParamEyeLOpen`, `ParamEyeROpen`, `ParamMouthOpenY`):
  - `blink_closes_both_eyes` (blink 1 → both at 0); `blink_multiplies_the_expression` (an expression holding the eyes at 0.4, blink 0.5 → 0.2); `the_mouth_opens`; `gaze_moves_eyes_and_a_little_of_the_head` (gaze (1,0) → `ParamEyeBallX` 1, `ParamAngleX` 10).
  - `a_param_target_respects_its_range`; `a_rig_without_eye_params_loads_and_says_so` (`missing() == ["ParamEyeLOpen", "ParamEyeROpen"]`).
  - `expressions_come_from_the_config_then_by_name`; `a_custom_expression_is_not_declared`; expression blends add, multiply and overwrite each checked.
  - `idle_loops_and_an_action_returns_to_it`; `an_action_naming_no_animation_is_an_error` naming the key.
  - `a_cut_file_is_an_error`; `a_texture_index_out_of_range_is_an_error`; `a_texture_over_16384_px_is_an_error`; `a_zero_size_canvas_is_an_error`.
  - `mask_sets_are_shared`; `inherited_and_inverted_masks_are_planned`.
- [ ] **Step 2:** FAIL. **Step 3: Implement.** Order each step: parameters to defaults, animation (`ayatsuri_core::anim::sample`), expression weighted by its emotion, blink, gaze, mouth, `step_physics(dt)`, `update()`. Clamp `dt` to 0.1 s.
- [ ] **Step 4:** PASS. **Step 5:** Commit `feat(render): drive an ayatsuri_2d puppet`.

### Task 7: Drawing the puppet

**Files:** Create `src/puppet/gpu.rs`, `src/puppet/{puppet,mask}.wgsl`, `tests/puppet.rs`. Modify `src/puppet/mod.rs`, `src/app.rs`.

**Interfaces — consumes:** `Rig`, `MaskPlan`. **Produces:** `PuppetRenderer` plugin.

- [ ] **Step 1: Write failing ignored GPU tests**, each drawing a generated `.aom` of coloured discs and checking pixels: `eyes_open_then_close`; `draw_order_decides_what_covers`; `opacity_and_multiply_and_screen_tint`; `additive_and_multiplicative_blend`; `a_mask_clips`, `an_inverted_mask_cuts_out`, `an_inherited_mask_clips_twice`; `edges_carry_no_dark_fringe` (white disc over transparent: every edge pixel, unpremultiplied, stays above 250); `face_uses_the_configured_crop`. And one unit test: `an_unsupported_blend_is_drawn_as_normal_and_named_once`.
- [ ] **Step 2:** FAIL. **Step 3: Implement** a system in bevy's `RenderGraph` schedule that records our own passes into the view's image: first each mask set's texture alpha into one layer of an `R8Unorm` array texture at view size, then the drawables back to front from one dynamic vertex buffer, with premultiplied alpha and 4× MSAA. Colour is `rgb * multiply + screen - rgb * multiply * screen`, then times opacity. Coverage is the product over the drawable's sets of `a` or `1 - a`. Three pipelines: normal, additive, multiplicative.
- [ ] **Step 4:** PASS with `--ignored`. Snapshot a real `.aom` (ayatsuri_2d's own example, if its license allows) and look at it.
- [ ] **Step 5:** Measure 320×240 and 600×900 with it as the spike did, and write the numbers in the PR. Commit `feat(render): draw an ayatsuri_2d puppet`.
