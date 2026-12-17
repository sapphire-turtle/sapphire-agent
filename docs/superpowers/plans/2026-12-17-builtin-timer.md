# Built-in Timer Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Bring the single-slot timer back into the agent, with presets as `<workspace>/timer/*.md` and a `timer_config` tool any room can use.

**Architecture:** `timer_config.rs` loads presets (frontmatter + optional body). `timer.rs` keeps `TimerOrigin` / `scope_timer_origin` / `TimerDispatch` / `ChannelDispatch` and replaces `TimerBridge` with a `TimerManager` engine (restored from `git show a0e2d5d^:cli/src/timer.rs`, adapted). `tools/timer_tools.rs` (restored from `git show a0e2d5d^:cli/src/tools/timer_tools.rs`, adapted to today's `ToolSpec { kind, group }`) exposes the four timer tools; `timer_config` is a `ConfigTool` with a new `ConfigDir::Timer` that skips the admin gate.

**Tech Stack:** Rust, tokio (paused-time tests via `test-util`), serde_yaml frontmatter through `crate::frontmatter::split`, jiff for wall-clock times.

**Spec:** `docs/superpowers/specs/2026-12-17-builtin-timer-design.md`

## Global Constraints

- One active timer per process, in memory; a new start replaces (aborts) the previous one; nothing persists across restarts; no run log.
- Presets live in `<workspace>/timer/<stem>.md`; the stem is the preset name, matched case-insensitively.
- Frontmatter: `cycles` (optional, default 1, must be ≥ 1), `steps` (non-empty list of `{ label: String, minutes: f64 }`, minutes finite and > 0); `deny_unknown_fields`. Body optional.
- `timer_config` has actions `list`, `read`, `write` only, and **no admin gate** (`group: None`, no `gate()` check), registered regardless of `[tools.admin]`.
- `[timer] server` and `[[timer.preset]]` still load; start-up warns each is ignored.
- New wall-clock code uses jiff, not chrono (`Cargo.toml` keeps chrono only for cron and A2A).
- Show workspace-relative paths with `workspace::slash_path`.
- Commit scope `timer`; the engine-switch commit is `feat(timer)!:` with a `BREAKING CHANGE:` footer (announcements from sapphire-timer stop).
- Commits end with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`.
- Run tests as `cargo test -p sapphire-agent-server <filter>`; finish with `cargo test --workspace` and `cargo clippy --workspace --all-targets -- -D warnings`.

## Review Focus

1. **The LLM starts a new timer in the very turn a fire triggered.** The new timer must survive: the finishing task must not clear a slot that now holds a newer timer (generation check, not label match), and dispatch must stay detached (`ChannelDispatch` already spawns). → Task 2 test `a_timer_started_after_a_fire_is_not_cleared_by_the_old_run`.
2. **Absurd durations** (`minutes: 1e20`, `NaN`, `0`, negative) must be an error, never a panic: use `Duration::try_from_secs_f64`. → Task 2 test `huge_or_invalid_minutes_are_errors_not_panics`; Task 1 loader rejects them too.
3. **A preset edited or deleted while it runs** keeps running as it was started (the run owns a copy). → Task 2 test `a_running_preset_is_a_copy`.
4. **Unknown preset name** answers with the known names, so the model can retry. → Task 3 test `unknown_preset_lists_known_ones`.
5. **A bad file written by hand** (no frontmatter, empty steps, typo key) is skipped with a warning by the loader and refused by `timer_config write` with the reason. → Tasks 1 and 4.

---

### Task 1: Preset loader

**Files:**
- Create: `crates/sapphire-agent-server/src/timer_config.rs` (tests in a `#[cfg(test)] mod tests` at the bottom, as `autonomous_config.rs` does)
- Modify: `crates/sapphire-agent-server/src/lib.rs` (`mod timer_config;`)

**Interfaces:**
- Produces:
  - `pub struct TimerStep { pub label: String, pub minutes: f64 }` (`Debug, Clone, PartialEq, Deserialize`)
  - `pub struct TimerPreset { pub name: String, pub cycles: u32, pub steps: Vec<TimerStep>, pub body: String }` (`Debug, Clone, PartialEq`); `body` is trimmed, empty when absent.
  - `pub fn parse_definition(name: &str, raw: &str) -> Result<TimerPreset, String>` — the error names the problem (no frontmatter / YAML error / empty steps / bad minutes with the step label / cycles 0).
  - `pub fn load_timer_dir(dir: &Path) -> Vec<TimerPreset>` — every `*.md`, sorted by name; unreadable or invalid files skipped with `warn!`; a missing dir is empty.
  - `pub fn find_preset(dir: &Path, name: &str) -> Result<TimerPreset>` (anyhow) — case-insensitive on the stem; error text `unknown timer preset '<name>'. Known presets: [..]`.

- [ ] **Step 1: Write failing tests** `parses_steps_cycles_and_body` (the spec's pomodoro example → cycles 4, two steps, body text), `cycles_defaults_to_one_and_body_is_optional`, `parse_definition_refuses_what_the_loader_would_skip` (each of: no frontmatter, `steps: []`, `minutes: 0`, `minutes: -1`, `minutes: .nan`, `cycles: 0`, unknown key `cycle: 2`), `the_loader_skips_bad_files_and_sorts`, `a_missing_directory_is_no_presets`, `find_preset_ignores_case_and_lists_known_names_when_missing`.
- [ ] **Step 2:** `cargo test -p sapphire-agent-server timer_config` → fails to compile.
- [ ] **Step 3:** Implement, mirroring `autonomous_config.rs` (private `#[serde(deny_unknown_fields)]` meta struct, `crate::frontmatter::split`).
- [ ] **Step 4:** Same command → PASS.
- [ ] **Step 5:** Commit `feat(timer): load timer presets from <workspace>/timer/*.md`.

### Task 2: The engine

**Files:**
- Modify: `crates/sapphire-agent-server/src/timer.rs` — delete everything sapphire-timer specific (`ACTIVE_TIMER_URI`, `TimerState/TimerRun/TimerEvent/EventKind`, `started_run_id`, `prompt_for`, `Origins`, `Cursor`, `TimerBridge`, its `ToolCallObserver` impl); keep `TimerOrigin`, `scope_timer_origin`, `current_origin`, `TimerDispatch`, `ChannelDispatch`; add `TimerManager`. Rewrite the module doc.
- Replace: `crates/sapphire-agent-server/src/timer/tests.rs` (keep the `Recorder` dispatch; drop the rest).
- Modify: `crates/sapphire-agent-server/src/mcp_client/mod.rs` — remove `ToolCallObserver`, the `observer` field and `set_observer` (TimerBridge was the only user; check `grep -rn observer` first); fix the comment in `tools/acp_client.rs` line ~10.
- Modify: `crates/sapphire-agent-server/src/lib.rs` — drop the `TimerBridge` start-up block (~line 768); build `let timer_manager = timer::TimerManager::new(Arc::clone(&timer_dispatch) as _);` in its place. Do not yet register tools.

**Interfaces:**
- Consumes: `timer_config::{TimerPreset, TimerStep}`.
- Produces:
  - `pub struct TimerSnapshot { pub label: String, pub fires_at: jiff::Zoned, pub kind: TimerKind }`
  - `pub enum TimerKind { Single, Preset { name: String, step_index: usize, total_steps: usize, cycle: u32, total_cycles: u32 } }`
  - `impl TimerManager { pub fn new(dispatch: Arc<dyn TimerDispatch>) -> Arc<Self>; pub async fn set_single(self: &Arc<Self>, minutes: f64, label: String, origin: TimerOrigin) -> Result<TimerSnapshot>; pub async fn set_preset(self: &Arc<Self>, preset: TimerPreset, cycles_override: Option<u32>, origin: TimerOrigin) -> Result<TimerSnapshot>; pub async fn cancel(&self) -> Option<TimerSnapshot>; pub async fn current(&self) -> Option<TimerSnapshot> }`

Behaviour carried over from a0e2d5d^ (read it): the step loop, the single/step/final prompt wording (keep the "do NOT call timer_set / timer_preset" line), `task_name` = step or single label. Changes:
- Each `ActiveTimer` carries a `generation: u64`; the run clears the slot only if the generation still matches (replaces the old label match).
- Durations via `Duration::try_from_secs_f64(minutes * 60.0)`; reject non-finite, ≤ 0 and conversion errors with `minutes must be a positive finite number`; also check `jiff` span arithmetic does not overflow.
- `cycles_override` is `.max(1)`.
- When `preset.body` is non-empty, append `\n\nPreset notes:\n{body}` to each step and final prompt.

- [ ] **Step 1: Write failing tests** (all `#[tokio::test(start_paused = true)]`, `Recorder` dispatch, `TimerOrigin::Chat { room_id: "!r".into() }`):
  - `a_single_timer_fires_once_to_its_origin_and_clears` — `set_single(1.0, "tea")`; advance 59 s → nothing sent; advance 2 s → one message to `!r`, task name `tea`, prompt contains `'tea'`; `current()` is `None`.
  - `a_new_timer_replaces_the_old_one` — set 1 min "a", then 2 min "b"; advance 3 min → only "b" sent.
  - `cancel_returns_the_snapshot_and_nothing_fires`.
  - `a_preset_announces_each_step_and_a_final_wrap_up` — steps Focus 1 / Break 0.5, cycles 2 → 4 messages; first three contain `Next step`, the last contains `All 2 cycle(s) complete`; `current()` reports `cycle` / `step_index` correctly between fires; slot empty at the end.
  - `preset_notes_are_added_to_the_prompts` — body "stretch" appears in every prompt.
  - `a_timer_started_after_a_fire_is_not_cleared_by_the_old_run` — a `Recorder` variant whose `dispatch` calls back into the manager is awkward; instead: single 1 min "a"; advance to the fire; immediately `set_single(5.0, "b")`; `yield_now` a few times; `current()` is `Some` with label `b`.
  - `a_running_preset_is_a_copy` — start a preset from a value, mutate/drop the original; all steps still fire.
  - `huge_or_invalid_minutes_are_errors_not_panics` — `1e20`, `f64::NAN`, `0.0`, `-1.0` → `Err`; a preset with a `1e20` step → `Err`.
- [ ] **Step 2:** `cargo test -p sapphire-agent-server timer::` → fails.
- [ ] **Step 3:** Implement.
- [ ] **Step 4:** Same → PASS; `cargo build -p sapphire-agent-server` clean (no dead-code warnings from the removed observer).
- [ ] **Step 5:** Commit `feat(timer)!: run timers in the agent again` with body naming the drop of `TimerBridge` and footer `BREAKING CHANGE: [timer] server is no longer read; the agent runs timers itself and announces them, presets live in <workspace>/timer/*.md.`

### Task 3: Timer tools

**Files:**
- Create: `crates/sapphire-agent-server/src/tools/timer_tools.rs` (tests at the bottom)
- Modify: `crates/sapphire-agent-server/src/tools/mod.rs` (`pub mod timer_tools;`)

**Interfaces:**
- Consumes: `TimerManager`, `TimerSnapshot`, `TimerKind`, `current_origin` (Task 2); `timer_config::find_preset`, `load_timer_dir` (Task 1).
- Produces: `TimerSetTool::new(Arc<TimerManager>)`, `TimerPresetTool::new(Arc<TimerManager>, PathBuf /* <workspace>/timer */)`, `TimerCancelTool::new(Arc<TimerManager>)`, `TimerStatusTool::new(Arc<TimerManager>)`; `pub async fn register_timer_tools(tool_set: &Arc<ToolSet>, manager: Arc<TimerManager>, workspace_root: &Path)`.

Restore from `a0e2d5d^:cli/src/tools/timer_tools.rs`; specs use `kind` (`timer_set`/`timer_preset` → `ToolKind::Edit`, `timer_cancel` → `Delete`, `timer_status` → `Search`) and `group: None`. `timer_preset` reads the preset from disk on every call (edits are live); its description lists the preset names found at construction time and tells the model to use `timer_config` to see or change them. Snapshot formatting uses jiff (`%H:%M:%S`).

- [ ] **Step 1: Write failing tests** `timer_set_outside_a_turn_is_an_error`, `timer_set_inside_a_chat_turn_starts_a_timer` (wrap in `scope_timer_origin`), `timer_preset_reads_the_file_on_each_call` (write `pomodoro.md`, start; rewrite with other steps, start again → new snapshot shows the new first step), `unknown_preset_lists_known_ones`, `timer_status_and_cancel_report_none_when_idle`.
- [ ] **Step 2:** `cargo test -p sapphire-agent-server timer_tools` → fails.
- [ ] **Step 3:** Implement.
- [ ] **Step 4:** → PASS.
- [ ] **Step 5:** Commit `feat(timer): timer_set, timer_preset, timer_cancel and timer_status`.

### Task 4: `timer_config`, open to every room

**Files:**
- Modify: `crates/sapphire-agent-server/src/tools/config_tools.rs`

**Interfaces:**
- Produces: `ConfigDir::Timer` (`dir_name` `"timer"`, `tool_name` `"timer_config"`), `ConfigDir::ALL` gains it (so `definition_owner` protects `timer/*.md` from `fs` writes); `pub fn admin_gated(&self) -> bool` (false only for `Timer`); `register_timer_config(tool_set: &Arc<ToolSet>, workspace_root: &Path, config: Config, ws: Arc<WorkspaceState>)`.

Changes inside `ConfigTool`:
- `supports_enabled` false for `Timer`; `actions_help` gets a Timer wording ("a preset has no on/off state").
- For `Timer`: `spec.group = None`, `gate()` passes, the description drops the admin sentence and instead says presets are what `timer_preset` starts and edits take effect on the next start.
- `validate` arm: `crate::timer_config::parse_definition(name, content)`.
- `register_admin_tools` skips `ConfigDir::Timer`.

- [ ] **Step 1: Write failing tests** (reuse this file's `fixture` / `in_room` helpers): `timer_config_works_in_a_room_without_admin` (list/write/read in a room whose profile has no `admin`, with `[tools.admin]` off), `timer_config_refuses_a_bad_preset` (empty steps → error naming it, file not created), `timer_config_has_no_set_enabled`, `admin_registration_does_not_include_timer_config`. Extend the existing `all_fs_write_verbs_protect_all_definitions_…` loop — it walks `ConfigDir::ALL`, so confirm it now covers `timer/` and passes.
- [ ] **Step 2:** `cargo test -p sapphire-agent-server config_tools` → new tests fail.
- [ ] **Step 3:** Implement.
- [ ] **Step 4:** → PASS (whole `config_tools` module).
- [ ] **Step 5:** Commit `feat(timer): timer_config edits presets from any room`.

### Task 5: Wiring, config, template, docs

**Files:**
- Modify: `crates/sapphire-agent-server/src/lib.rs` — after `default_tool_set`, call `tools::timer_tools::register_timer_tools(&tool_set, Arc::clone(&timer_manager), &workspace_dir)` and `tools::config_tools::register_timer_config(...)`; keep `timer_dispatch.set_agent` / `set_serve_state`. Start-up warnings: `[timer] server` → "ignored: timers run in the agent now; presets are <workspace>/timer/*.md"; `[[timer.preset]]` → "ignored: move each preset to <workspace>/timer/<name>.md".
- Modify: `crates/sapphire-agent-server/src/config.rs` — `TimerConfig` doc comments say both fields are retired and only kept so old configs load (`server` gains `skip_serializing`).
- Modify: `crates/sapphire-agent-server/src/config_layer.rs` test fixture (~line 735) only if it asserts `server` is used.
- Create: `crates/sapphire-agent-server/templates/workspace/timer-pomodoro.md` (the spec's example, Focus 25 / Break 5, cycles 4, a one-line body).
- Modify: `crates/sapphire-agent-server/src/cli_init.rs` — install it as `timer/pomodoro.md` alongside the heartbeat/autonomous examples (both lists, ~lines 53 and 200).
- Modify: `README.md` "Timers" section (~line 617) and `crates/sapphire-agent-server/config.example.toml` timer block (~line 881): describe the built-in timer, the preset file format, `timer_config`, and that the old keys are ignored.

- [ ] **Step 1: Write failing tests**: in `cli_init.rs` tests, `init_writes_the_pomodoro_preset` (file exists and `timer_config::parse_definition("pomodoro", ..)` is `Ok`); in `tools/mod.rs` or `lib.rs` tests if a registry test lists tool names, add the five new names.
- [ ] **Step 2:** Run them → fail.
- [ ] **Step 3:** Implement wiring, template, warnings, docs.
- [ ] **Step 4:** `cargo test --workspace` and `cargo clippy --workspace --all-targets -- -D warnings` → both clean; `cargo run -p sapphire-agent-headless -- verify` (or the repo's equivalent config check) on `config.example.toml` loads without error.
- [ ] **Step 5:** Commit `feat(timer): wire the built-in timer, ship a pomodoro preset and document it`.
