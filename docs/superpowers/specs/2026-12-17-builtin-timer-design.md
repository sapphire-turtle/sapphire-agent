# Built-in timer, presets as Markdown

## Intent

The timer moved out to sapphire-timer (a0e2d5d). As a record of what time
went on it overlaps sapphire-tally; without that logger role there is no
reason to keep it outside the agent. Bring it back in, and keep presets the
way heartbeat and autonomous tasks are kept: Markdown files in the
workspace, editable by the agent itself.

## Goals

- The timer runs inside the agent again: one active timer per process,
  in memory, replaced by the next start, gone on restart.
- Tools `timer_set`, `timer_preset`, `timer_cancel`, `timer_status`, as
  before a0e2d5d (fad95c7 / afe220f), announcing on the channel the timer
  was set from (chat room or voice device) through the existing origin
  capture (`scope_timer_origin`, `ChannelDispatch`).
- Presets in `<workspace>/timer/<name>.md`, the file stem being the name:

  ```markdown
  ---
  cycles: 4            # optional, default 1
  steps:
    - { label: Focus, minutes: 25 }
    - { label: Break, minutes: 5 }
  ---
  Optional body: added to the step-change / finish prompt.
  ```

- A `timer_config` tool (list / read / write; no set_enabled), the
  `ConfigTool` used by `heartbeat_config` etc., **not gated by `admin`**:
  any room that can start a timer can edit presets. Writes are validated as
  the loader validates (non-empty steps, positive finite minutes, known
  fields only).
- `init` lays down a `timer/pomodoro.md` template.

## Non-goals

- No run log, no persistence across restarts, no multiple concurrent timers.
- No sapphire-timer interop: `TimerBridge` and the MCP observer path for it go.

## Constraints

- An old config still loads: `[timer] server` and `[[timer.preset]]` are
  accepted and warned about at start-up as ignored.
- Workspace-relative paths shown with `workspace::slash_path`.
- `fs` write tools must refuse `timer/*.md` (naming `timer_config`), which
  adding the directory to `ConfigDir::ALL` provides.

## Approaches

1. **Restore the pre-a0e2d5d engine, presets from Markdown, `timer_config`
   via `ConfigDir::Timer` with the admin gate lifted for it.** Chosen:
   smallest change, reuses proven code and the definition-file machinery.
2. Admin-gated `timer_config` like heartbeat — rejected by the user:
   everyday rooms could not adjust a Pomodoro.
3. Keep presets in `config.toml` — rejected by the user's request.

## Left to the builder

How the admin exemption is expressed in `ConfigTool` / registration, whether
presets are read on each `timer_preset` call or cached (reading per call is
fine and keeps edits live), and the exact wording of tool descriptions.
