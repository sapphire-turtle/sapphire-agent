# Avatar hub and desktop display Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** The desktop window shows the character that the server draws (VRM, ayatsuri_2d puppet or sprite), with expressions, actions, poses and gaze, so that real assets can be checked in the app.

**Architecture:** `AvatarHub` in the server starts `render-worker` when the first view opens, restarts it after a crash and hands each view its newest frame. The desktop opens a view over IPC and reads its frames from a second local socket. The agent's avatar tools act on the view on the server; the GUI loses its own renderers.

**Tech Stack:** Rust 2024, tokio (`process`, `watch`), `sapphire-framework-ipc` 0.31 raw streams (`bind`, `accept_raw`, `connect_raw`), `lz4_flex`, bevy 0.20 + bevy_egui.

**Spec:** `docs/superpowers/specs/2026-12-31-server-avatar-rendering-design.md`: "The worker's life", "Declaring tools", "Delivery to the desktop", "Errors"; the hub half of stage 3, and stage 4.

**Left for the next plan:** the StackChan's HTTP stream, lip-sync, `voice/subscribe`'s `{ "view": true }`, and the mouth tag that stays on every frame until `MouthEnd`. Nothing here sends `Mouth`.

## Global Constraints

- `sapphire-agent-server` never depends on bevy or on `sapphire-agent-render`. `serve` starts normally with no GPU, no desktop and no avatar; the worker starts only when a view opens.
- The worker is the running executable: `std::env::current_exe()` with `render-worker <workspace>/avatar [--allow-software]`. On Windows it is started with `CREATE_NO_WINDOW`, so that no console flashes up.
- Times: restart after 1, 5, then 30 s; 3 crashes in 5 minutes give up for 10 minutes or until `avatar/` changes; a worker silent for 10 s is killed (30 s until its first `Ready`); stopped 60 s after the last view closes; a crash becomes `Unavailable` to clients when it is not back in 3 s.
- Only the newest frame is kept per view. Nothing that waits for a client may hold up the worker's reader or another view.
- Config: `[avatar_render] enabled = true, allow_software = false`.
- `APP_API` becomes 5. Nothing of the desktop's avatar has been released, so there is no compatibility with API 4's `client.avatar`.
- Desktop views: `Framing::Full`, transparent, `RgbaLz4`, 30 fps, sized in physical pixels, each side at most 2048.
- A change in `crates/sapphire-agent-gui` ships with one in `desktop/` (CLAUDE.md's release rule).
- Commit scopes: `(rpc)` core, `(render)` worker and hub, `(gui)`, `(desktop)`. End every message with `Co-Authored-By: Claude Opus 5.6 <noreply@anthropic.com>`.
- Build with `CARGO_BUILD_JOBS=4` and `nice -n 10`; 2 jobs when the whole workspace links.

## Review Focus

1. **A desktop that stops reading, or is killed.** The worker and the other views go on, memory stays flat, and the view closes. Tests in Tasks 2 and 4.
2. **The window is resized while frames are on their way.** A frame drawn for the old size must not be stretched or misplaced: each frame says which size it was drawn for. Tests in Tasks 1 and 6.
3. **Files edited by hand or by sync, not through the app**, and caught half-written. The character reloads once the files are still, and the old picture stays if the new one is broken. Test in Task 3.
4. **A turn running when the view goes away** (window closed, worker crashed). The turn finishes normally; its cues go nowhere. Test in Task 5.
5. **The server restarts while the desktop is open.** The desktop says why there is no picture and gets it back by itself, without a click. Test in Task 6.

## Files

```text
crates/sapphire-agent-core/src/render.rs        Frame.size; ViewEvent; async read and write
crates/sapphire-agent-core/src/lib.rs           method names, AvatarView, ChatClient::view_*, APP_API 5
crates/sapphire-agent-server/src/avatar_hub/
  mod.rs        AvatarHub, View: what the rest of the server uses
  worker.rs     starting a worker and talking to it; the Launch trait tests replace
  life.rs       restart, give-up and idle rules (pure)
  watch.rs      noticing changes under avatar/
crates/sapphire-agent-server/src/serve/avatar_view.rs   view_* methods and the frame socket
crates/sapphire-agent-gui/src/avatar/
  view.rs       the client: open, read, reconnect
  picture.rs    drawing the newest frame, bounds
  config.rs     the avatar's config for the settings page (what is left of assets.rs)
crates/sapphire-agent-gui/src/companion/panels/{mod,sprite,vrm,puppet}.rs   settings sections
removed: crates/sapphire-agent-gui/src/avatar/{assets,state}.rs, avatar/vrm/, avatar/sprite/
```

---

### Task 1: What the processes say to each other

**Files:** Modify `crates/sapphire-agent-core/src/{render,lib}.rs`, `crates/sapphire-agent-core/Cargo.toml` (tokio `io-util` if missing), `crates/sapphire-agent-render/src/{app,io}.rs` and its tests (the new field).

**Interfaces — produces:**
- `FromWorker::Frame` gains `size: [u32; 2]`, the size of the view the picture was drawn for.
- `enum ViewEvent { Loading, Loaded { renderer: Renderer, caps: AvatarCaps }, Unavailable { reason: String }, Frame { size: [u32; 2], rect: [u32; 4], format: FrameFormat } }` (serde like `FromWorker`): what a client reads from the frame socket, in the same framing, a `Frame`'s picture being the payload.
- `async fn write_message_async<T: Serialize>(w: &mut (impl AsyncWrite + Unpin), msg: &T, payload: &[u8]) -> io::Result<()>` and `async fn read_message_async<T: DeserializeOwned>(r: &mut (impl AsyncRead + Unpin)) -> io::Result<Option<(T, Vec<u8>)>>`, byte for byte the synchronous ones' format and limits.
- `AVATAR_VIEW_OPEN`, `_UPDATE`, `_CLOSE` = `"sapphire-agent.avatar.view_open"` and so on; `struct ViewOpened { view_id: String, endpoint: String, token: String }`; `struct ViewUpdate { view_id: String, spec: Option<ViewSpec>, look: Option<Look> }`, `enum Look { Ahead, At([f32; 2]) }`.
- `ChatClient::{view_open(&ViewSpec) -> Result<ViewOpened>, view_update(&ViewUpdate), view_close(&str)}`; `APP_API = 5`.

- [ ] **Step 1: Write failing tests:** `async_and_sync_messages_are_the_same_bytes` (each reads the other's); `an_async_reader_refuses_an_oversized_length` (`[u32::MAX, 0]` → `InvalidData`); `a_cut_async_message_is_an_error`; `look_survives_the_wire` (`Ahead` and `At([0.5, -1.0])`, and an absent `look` is `None`). In the render crate, extend the ignored worker test that resizes a view: every frame's `size` equals the spec it was drawn for, and its `rect` lies inside `size`.
- [ ] **Step 2:** `cargo test -p sapphire-agent-core -p sapphire-agent-render` — FAIL. **Step 3:** Implement. The frame's `size` is that of the texture it was read from, not of the view's current spec.
- [ ] **Step 4:** Same, and the ignored render tests — PASS.
- [ ] **Step 5:** Commit `feat(rpc): avatar views over IPC, and the size a frame was drawn for`.

### Task 2: The hub

**Files:** Create `crates/sapphire-agent-server/src/avatar_hub/{mod,worker,life}.rs`. Modify `src/lib.rs` (`mod avatar_hub`).

**Interfaces — produces:**
- `trait Launch: Send + Sync { fn launch(&self) -> io::Result<Link>; }`, `struct Link { input: Box<dyn AsyncWrite + Send + Unpin>, output: Box<dyn AsyncRead + Send + Unpin>, kill: Box<dyn FnOnce() + Send> }`. `struct Exe { avatar_dir: PathBuf, allow_software: bool }` implements it with `tokio::process` (`kill_on_drop`), copying stderr into the log line by line. Tests implement it with `tokio::io::duplex`.
- `AvatarHub::new(launch: Arc<dyn Launch>) -> Arc<AvatarHub>`; `AvatarHub::disabled(reason: String) -> Arc<AvatarHub>`, whose views are all `Unavailable`.
- `fn open(self: &Arc<Self>, spec: ViewSpec) -> View`; `fn reload(&self)`; `fn view(&self, id: &str) -> Option<ViewHandle>` (weak: it does not keep a view open).
- `View { id: String, .. }` with `fn handle(&self) -> ViewHandle`, `fn status(&self) -> watch::Receiver<Status>`, `fn frames(&self) -> watch::Receiver<Option<Arc<Frame>>>`; dropping it closes the view.
- `ViewHandle` (clone) with `fn update(&self, spec: ViewSpec)`, `fn cue(&self, make: impl FnOnce(u32) -> ToWorker)`, `fn caps(&self) -> Option<AvatarCaps>` (`None` unless loaded).
- `enum Status { Loading, Loaded { renderer: Renderer, caps: AvatarCaps }, Unavailable(String) }`, `struct Frame { size: [u32; 2], rect: [u32; 4], format: FrameFormat, bytes: Vec<u8> }`.
- In `life.rs`: `struct Life`, `fn crashed(&mut self, now: Duration) -> Next`, `fn retry(&mut self, now: Duration) -> Next`, `fn changed(&mut self)`, `enum Next { After(Duration), GiveUp }`.

- [ ] **Step 1: Write failing tests.** In `life.rs`: `restarts_after_1_5_and_30_s`; `three_crashes_in_5_minutes_give_up`; `a_crash_long_after_starts_over_at_1_s`; `a_change_or_10_minutes_allow_another_try`. In `mod.rs`, with a fake worker and `tokio::time::pause`:
  - `no_worker_before_the_first_view`; `two_views_share_one_worker`; `the_worker_stops_60_s_after_the_last_view` and `a_view_opened_meanwhile_keeps_it`.
  - `unavailable_reaches_every_view_and_is_logged_once` — and it is not a crash: no restart until the next `open`.
  - `a_crash_brings_the_views_back` (the new worker gets an `Open` with each view's latest spec; status stays `Loaded` and the last frame stays); `unavailable_when_not_back_in_3_s`.
  - `a_silent_worker_is_killed_after_10_s`; `a_worker_that_answers_pings_is_left_alone`; `a_slow_start_gets_30_s`.
  - `a_view_nobody_reads_keeps_one_frame` (1,000 frames sent; another view's frames all arrive; the receiver then sees the last).
  - `a_view_error_is_that_view_only`; `a_handle_of_a_closed_view_does_nothing`.
- [ ] **Step 2:** `cargo test -p sapphire-agent-server avatar_hub` — FAIL. **Step 3: Implement** one tokio task that owns the worker and the table of views and takes commands over an unbounded channel. Ping every 3 s; any message counts as a sign of life. Views are numbered by the hub and named by a random UUID outside it. After `ViewError` on a view that has been `Loaded` (a broken reload), keep its frame and caps, and set `Unavailable` only if it never loaded; log the reason either way.
- [ ] **Step 4:** PASS. **Step 5:** Commit `feat(render): start, watch and restart the render worker from the server`.

### Task 3: Settings, and noticing changed files

**Files:** Create `avatar_hub/watch.rs`. Modify `src/config.rs`, `config.example.toml`, `src/lib.rs` (build the hub with the workspace and put it in `ServeState`), `src/serve/mod.rs`.

**Interfaces — produces:** `struct AvatarRenderConfig { enabled: bool, allow_software: bool }` as `Config::avatar_render`; `ServeState::avatar_hub: Arc<AvatarHub>`; `struct Watch`, `fn look(&mut self, seen: Snapshot, now: Duration) -> bool` (pure: true once when a changed tree has been still for 1 s), `type Snapshot = BTreeMap<PathBuf, (u64, SystemTime)>`, `fn snapshot(dir: &Path) -> Snapshot`.

- [ ] **Step 1: Write failing tests:** `avatar_render_defaults_to_on_without_software`; `the_example_config_parses` covers the new section; `a_change_counts_once_it_is_still_for_1_s`; `a_growing_file_is_waited_for`; `an_unchanged_tree_never_counts`; `a_missing_folder_is_an_empty_tree`; `hidden_and_uploading_names_are_ignored` (the rule of `avatar_store::is_transient`); in the hub, `changed_files_reload_an_open_view` and `a_change_ends_giving_up`; `a_disabled_hub_says_so` (reason contains `avatar_render.enabled`).
- [ ] **Step 2:** FAIL. **Step 3: Implement.** Take a snapshot every second on a blocking thread, and only while a view is open; compare once on `open` too. No file-watcher dependency.
- [ ] **Step 4:** PASS; `serve`'s existing start-up tests too. **Step 5:** Commit `feat(render): [avatar_render], and reload the avatar when its files change`.

### Task 4: Views over IPC and the frame socket

**Files:** Create `src/serve/avatar_view.rs`. Modify `src/serve/chat_ipc.rs` (register), `src/serve/mod.rs`.

**Interfaces — consumes:** Task 1's types, `AvatarHub::open`. **Produces:** `fn register(router: Router, hub: Arc<OnceLock<Arc<AvatarHub>>>, agentless: Agentless) -> Router`; the endpoint `Endpoint::for_app("sapphire-agent-avatar")`.

- [ ] **Step 1: Write failing tests** with a fake worker, over an endpoint in a temp folder:
  - `a_client_opens_a_view_and_reads_its_frames` (`Loading`, `Loaded`, then a `Frame` with its payload).
  - `a_token_works_once`; `a_wrong_token_is_disconnected`; `a_view_nobody_connects_to_closes_after_10_s`.
  - `closing_the_socket_closes_the_view`; `view_close_ends_the_stream`.
  - `a_client_that_stops_reading_gets_the_newest_frame_later` and does not delay a second client.
  - `an_update_changes_the_size_and_the_gaze` (the worker gets `Update` and `Look`); `a_silly_size_is_refused` (0 or over 2048 → `INVALID_PARAMS`); `an_unknown_view_is_invalid_params`.
- [ ] **Step 2:** FAIL. **Step 3: Implement.** The listener is bound at the first `view_open` and kept. The client's first bytes are the token as one message (`String`, no payload), within 5 s. One task per socket waits on both watches and on the client's end closing; it writes the status before the frame.
- [ ] **Step 4:** PASS on this machine; CI covers Unix sockets. **Step 5:** Commit `feat(render): avatar views over IPC`.

### Task 5: The agent's cues go to the view

**Files:** Modify `crates/sapphire-agent-core/src/lib.rs` (`ClientCaps`, `ChatEvent`), `src/serve/chat_ipc.rs`, `crates/sapphire-agent-gui/src/chat/{bridge,mod}.rs`.

**Interfaces — produces:** `ClientCaps { avatar: Option<AvatarView> }`, `struct AvatarView { view_id: String }`; `ChatEvent` loses `Expression`, `Action` and `Pose`. `AvatarTurn` and the tools are unchanged: their caps now come from `ViewHandle::caps()` at the start of the turn, and their `AvatarSink` is the handle. Device turns are not touched.

- [ ] **Step 1: Write failing tests:** rewrite `an_expression_tool_call_reaches_the_client_as_an_event` as `an_expression_tool_call_reaches_the_view` (the fake worker gets `TurnStarted`, `Expression { name: "happy", intensity: 1.0 }`, `TurnFinished`, in that order); `tools_offered_are_those_of_the_loaded_avatar`; `an_unavailable_view_offers_no_avatar_tools`; `an_unknown_view_id_is_a_turn_without_an_avatar`; `a_view_closed_during_the_turn_does_not_fail_it`; `a_failed_turn_still_finishes_on_the_view`.
- [ ] **Step 2:** FAIL. **Step 3:** Implement; `TurnFinished` is sent from a guard's `Drop`, so a cancelled turn sends it too. The GUI sends `avatar: None` until Task 6.
- [ ] **Step 4:** `cargo test -p sapphire-agent-core -p sapphire-agent-server -p sapphire-agent-gui` — PASS. **Step 5:** Commit `feat(rpc)!: avatar cues act on the server's view`.

### Task 6: The desktop shows the view

**Files:** Create `avatar/{view,picture,config}.rs`. Delete `avatar/{assets,state}.rs`, `avatar/vrm/`, and of `avatar/sprite/` all but `panel.rs` and `header.rs`, which move to `companion/panels/` (Task 7 finishes them; `LeftOut` goes). Modify `avatar/{mod,mode,placeholder,default_install}.rs`, `chat/`, `companion/{mod,view,prefs,character_page}.rs`, `Cargo.toml` (drop `bevy_vrm1`, `bevy_sprite`, `bevy_sprite_render`, `bevy_pbr`, `bevy_gltf`, `bevy_animation`, `tonemapping_luts`, `ktx2`, `zstd_rust`, `jpeg`; add `lz4_flex`), `desktop/src/main.rs` (no asset source), `desktop/CHANGELOG.md`.

**Interfaces — produces:**
- `struct AvatarViewClient` (resource): `fn want(&self, spec: ViewSpec)`, `fn look(&self, at: Look)`, `fn view_id(&self) -> Option<String>`, `fn newest(&self) -> Option<Picture>`, `fn status(&self) -> ViewStatus`; `struct Picture { size: [u32; 2], rect: [u32; 4], image: egui::ColorImage }`, unpacked off the main thread.
- `fn placed(picture: &Picture, window: egui::Rect) -> egui::Rect` (pure): where the picture goes in the window, in points.
- `fn view_size(physical: UVec2) -> [u32; 2]` (pure): at most 2048 a side, aspect kept, at least 1.
- `fn gaze(cursor: Vec2, bounds: Rect) -> [f32; 2]` (pure): from the middle of the top quarter of the bounds, one bounds height away being 1, clamped, y up.
- `DisplayMode` becomes `sapphire_agent_core::render::DisplayMode`; the prefs still read the old `"Vrm"`, `"Sprite"` and `"Auto"`.
- `AvatarConfigState { config: Option<AvatarConfig>, error: Option<String> }` from `AVATAR_MANIFEST`, in place of the synced cache. `AvatarBounds`, `RendererError`, `AvatarOps` and the placeholder keep their meaning.

- [ ] **Step 1: Write failing tests:**
  - `a_picture_lands_where_it_was_drawn` (size 600×900, rect `[150, 90, 300, 810]`, window 300×450 points → `(75, 45)..(225, 450)`); `a_picture_of_the_old_size_keeps_its_shape` (drawn for 600×900, window now 400×450: scaled by one factor, standing centred on the bottom edge).
  - `a_big_window_is_capped`; `gaze_follows_the_cursor_and_is_clamped`; `old_display_modes_still_load`.
  - Against a fake server: `it_opens_a_view_and_shows_the_newest_picture`; `it_opens_again_after_the_stream_ends` (after 1, 2, 5, then every 5 s, no click); `a_lost_server_says_why`; `resizing_sends_at_most_10_updates_a_second_and_the_last_one`; `a_still_cursor_sends_nothing`.
  - `bounds_follow_the_picture`; `the_placeholder_stands_in_without_a_picture`; `a_turn_names_the_view`.
- [ ] **Step 2:** `cargo test -p sapphire-agent-gui -p sapphire-agent-desktop` — FAIL. **Step 3: Implement.** Paint in an egui area at `Order::Background`, as the placeholder does; the picture's bytes are premultiplied sRGB, so use `Color32::from_rgba_premultiplied`. Each new picture calls the `Waker` once; no picture, no frame. Keep the last picture through a reconnect of up to 3 s, then the placeholder and the reason. The window only needs `UiCamera`, which now always clears. After a dropped connection to the agent, reconnect the chat too without opening a new session over the user's.
- [ ] **Step 4:** PASS; `cargo tree -p sapphire-agent-gui` names no `bevy_vrm1`, `bevy_pbr` or `bevy_gltf`.
- [ ] **Step 5:** Commit `feat(gui)!: show the character the server draws` and `feat(desktop): the character is drawn by the agent`.

### Task 7: The Character page's sections

**Files:** Create `companion/panels/{vrm,puppet}.rs`; finish `panels/{mod,sprite}.rs`. Modify `companion/character_page.rs`.

**Interfaces — consumes:** `RendererPanel`, `AvatarOps::apply`. **Produces:** `VrmPanel` ("3D"), `PuppetPanel` ("2D puppet"), `SpritePanel` ("2D images"); the pure edits `with_model`, `with_idle`, `with_action`, `rename_action`, `remove_action` in each of `vrm.rs` and `puppet.rs`.

- [ ] **Step 1: Write failing tests**, for both kinds: `a_model_creates_the_section`; `removing_the_model_removes_the_section`; `idle_can_be_set_and_cleared`; `actions_are_added_renamed_and_removed`; `a_taken_or_empty_action_name_is_refused`; `uploads_do_not_overwrite_each_other` (names carry the first 8 characters of the hash, as sprites do); `the_other_sections_are_left_alone`. And `the_page_shows_which_renderer_draws`.
- [ ] **Step 2:** FAIL. **Step 3: Implement.** 3D: a `.vrm`, an optional idle `.vrma`, and name → `.vrma`. Puppet: an `.aom`, and the names of its animations for idle and for each action, typed in (the GUI does not read `.aom`). The mode choice reads Auto, 3D, 2D. Show `RendererError` beside the section it is about.
- [ ] **Step 4:** PASS. **Step 5:** Commit `feat(gui): set up a 3D model or a 2D puppet on the Character page`.

### Task 8: The whole thing, with a real character

**Files:** Modify the spec (what changed while building), `CLAUDE.md` (`APP_API`, where rendering is started), `headless/README.md`, `headless/CHANGELOG.md`, the PR's description.

- [ ] **Step 1:** An ignored GPU test in `avatar_hub/mod.rs` (the server crate cannot link the worker), `a_view_shows_the_avatar_through_the_real_worker`: the built `sapphire-agent` named by `SAPPHIRE_TEST_AGENT` as worker, a temp workspace with a sprite avatar, a view opened through the IPC router, a non-empty frame within 20 s, and no worker process left once the hub is dropped. Run it.
- [ ] **Step 2:** Run the desktop app against a temporary workspace holding a copy of the `default-chibi` avatar, never the user's own workspace. Look at screenshots of: the character standing, `set_expression` and `play_action` in a turn, the gaze on the cursor, a resize, a click passing through beside the character, and edges over a light and a dark background (no fringe).
- [ ] **Step 3:** In the running app: kill the worker (back within 3 s), stop and start the server (back by itself), replace the model by a broken file (the old picture stays and the page says why), and set `enabled = false` (the placeholder, with the reason).
- [ ] **Step 4:** Measure, release build, 600×900, for one minute each: fps, and CPU and GPU use of the worker, the server and the window, with the character idle. Write the numbers in the PR.
- [ ] **Step 5:** fmt, clippy as CI runs it, `cargo test --workspace --all-features --locked`, `cargo deny check licenses sources bans`, and `cargo build -p sapphire-agent-headless --no-default-features`. Commit `docs(avatar): the desktop shows the server's character`. Push, and check CI.
