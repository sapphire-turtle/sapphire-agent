//! The timer tools: `timer_set`, `timer_preset`, `timer_cancel`,
//! `timer_status`.
//!
//! One timer at a time, in memory (see `crate::timer`). Where a timer
//! announces itself is the turn's origin, read from the task-local the
//! turn loops scope around tool calls; a call from outside a chat or voice
//! turn is an error rather than a guess.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, anyhow};
use async_trait::async_trait;
use serde_json::json;

use crate::provider::ToolSpec;
use crate::timer::{TimerKind, TimerManager, TimerSnapshot, current_origin};
use crate::timer_config::{find_preset, load_timer_dir};
use crate::tools::{Tool, ToolKind, ToolSet};

/// `fires_at` as the model reads it: the clock time and what is left.
fn format_snapshot(s: &TimerSnapshot) -> String {
    let remaining = jiff::ZonedDateTime::now()
        .duration_until(&s.fires_at)
        .as_secs()
        .max(0);
    let (mins, secs) = (remaining / 60, remaining % 60);
    let at = s.fires_at.strftime("%H:%M:%S");
    match &s.kind {
        TimerKind::Single => format!(
            "Active timer '{}' fires at {at} (~{mins}m{secs:02}s remaining).",
            s.label
        ),
        TimerKind::Preset {
            name,
            step_index,
            total_steps,
            cycle,
            total_cycles,
        } => format!(
            "Active preset '{name}' (cycle {cycle}/{total_cycles}, step {}/{total_steps}): \
             waiting on '{}', fires at {at} (~{mins}m{secs:02}s remaining).",
            step_index + 1,
            s.label
        ),
    }
}

fn origin_for(tool: &str) -> Result<crate::timer::TimerOrigin> {
    current_origin().ok_or_else(|| anyhow!("{tool} can only be called from a chat or voice turn"))
}

// ---------------------------------------------------------------------------
// timer_set
// ---------------------------------------------------------------------------

pub struct TimerSetTool {
    manager: Arc<TimerManager>,
    spec: ToolSpec,
}

impl TimerSetTool {
    pub fn new(manager: Arc<TimerManager>) -> Self {
        Self {
            manager,
            spec: ToolSpec {
                kind: ToolKind::Edit,
                group: None,
                name: "timer_set".into(),
                description: "Set a single-shot timer. The timer lives ONLY in the agent \
                    process — the user has no visual indicator, no notification, no way to see \
                    it. When you set, replace, or cancel a timer you MUST tell the user in your \
                    text reply (label + when it will fire), otherwise they have no idea anything \
                    happened. When the timer fires you are invoked again — ALWAYS reply with a \
                    short text message to actually deliver the notification (tool-only replies \
                    are silent to the user). ONE timer runs at a time: setting one while another \
                    is active cancels the previous one. Use 'timer_preset' for Pomodoro-style \
                    multi-step routines."
                    .into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "minutes": {
                            "type": "number",
                            "description": "Duration in minutes (fractional allowed, e.g. 0.5 = 30 seconds).",
                            "exclusiveMinimum": 0
                        },
                        "label": {
                            "type": "string",
                            "description": "Short label describing what this timer is for (e.g. 'tea steep', 'meeting in 5'). Surfaced in the fire message.",
                            "default": "timer"
                        }
                    },
                    "required": ["minutes"]
                }),
            },
        }
    }
}

#[async_trait]
impl Tool for TimerSetTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    async fn execute(&self, input: &serde_json::Value) -> Result<String> {
        let minutes = input["minutes"]
            .as_f64()
            .context("'minutes' must be a number")?;
        let label = input["label"].as_str().unwrap_or("timer").to_string();
        let origin = origin_for("timer_set")?;
        let snap = self
            .manager
            .set_single(minutes, label.clone(), origin)
            .await?;
        Ok(format!(
            "Timer set: '{label}' will fire at {} (in {minutes:.1} min).",
            snap.fires_at.strftime("%H:%M:%S"),
        ))
    }
}

// ---------------------------------------------------------------------------
// timer_preset
// ---------------------------------------------------------------------------

pub struct TimerPresetTool {
    manager: Arc<TimerManager>,
    /// `<workspace>/timer`, read on every call so edits apply at once.
    dir: PathBuf,
    spec: ToolSpec,
}

impl TimerPresetTool {
    pub fn new(manager: Arc<TimerManager>, dir: PathBuf) -> Self {
        let names: Vec<String> = load_timer_dir(&dir).into_iter().map(|p| p.name).collect();
        let description = format!(
            "Start a timer preset (Pomodoro-style work/break cycles). The preset's ordered steps \
             fire one by one AUTOMATICALLY — once started, do NOT call timer_set or timer_preset \
             again to advance steps; the next step is already scheduled. Cancels any active \
             timer. The timer lives ONLY in the agent process — the user has no visible \
             indicator. Always confirm in your text reply (which preset, how many cycles, when \
             the first step fires); and when each step ends you are invoked again, so ALWAYS \
             reply with a short text message to actually notify the user. Presets are the \
             Markdown files under <workspace>/timer/; `timer_config` lists, reads and edits \
             them. Presets at start-up: {names:?}. Use 'timer_set' for simple one-shot timers."
        );
        Self {
            manager,
            dir,
            spec: ToolSpec {
                kind: ToolKind::Edit,
                group: None,
                name: "timer_preset".into(),
                description: description.into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "name": {
                            "type": "string",
                            "description": "Preset name (case-insensitive): the file stem of a <workspace>/timer/*.md preset."
                        },
                        "cycles": {
                            "type": "integer",
                            "description": "Override the preset's own cycle count. Optional; at most 24.",
                            "minimum": 1,
                            "maximum": 24
                        }
                    },
                    "required": ["name"]
                }),
            },
        }
    }
}

#[async_trait]
impl Tool for TimerPresetTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    async fn execute(&self, input: &serde_json::Value) -> Result<String> {
        let name = input["name"].as_str().context("missing 'name'")?;
        let cycles_override = input["cycles"]
            .as_u64()
            .map(|n| u32::try_from(n).unwrap_or(u32::MAX));
        let preset = find_preset(&self.dir, name)?;
        let origin = origin_for("timer_preset")?;
        // Same zero-means-one rule `set_preset` applies, for the
        // confirmation message only. No clamp: an out-of-range override
        // is refused by `set_preset` before this number is ever shown,
        // so clamping here would only hide that.
        let total_cycles = cycles_override.unwrap_or(preset.cycles).max(1);
        let total_min: f64 =
            preset.steps.iter().map(|s| s.minutes).sum::<f64>() * f64::from(total_cycles);
        let (preset_name, steps) = (preset.name.clone(), preset.steps.len());
        let snap = self
            .manager
            .set_preset(preset, cycles_override, origin)
            .await?;
        Ok(format!(
            "Preset '{preset_name}' started: {total_cycles} cycle(s) of {steps} step(s) \
             (~{total_min:.1} min total). First step '{}' fires at {}.",
            snap.label,
            snap.fires_at.strftime("%H:%M:%S"),
        ))
    }
}

// ---------------------------------------------------------------------------
// timer_cancel
// ---------------------------------------------------------------------------

pub struct TimerCancelTool {
    manager: Arc<TimerManager>,
    spec: ToolSpec,
}

impl TimerCancelTool {
    pub fn new(manager: Arc<TimerManager>) -> Self {
        Self {
            manager,
            spec: ToolSpec {
                kind: ToolKind::Delete,
                group: None,
                name: "timer_cancel".into(),
                description: "Cancel the active timer (single-shot or preset). No-op if no \
                    timer is running. The user can't see the timer state, so confirm the \
                    cancellation in your text reply."
                    .into(),
                input_schema: json!({ "type": "object", "properties": {} }),
            },
        }
    }
}

#[async_trait]
impl Tool for TimerCancelTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    async fn execute(&self, _input: &serde_json::Value) -> Result<String> {
        Ok(match self.manager.cancel().await {
            Some(snap) => format!("Cancelled timer: '{}'.", snap.label),
            None => "No timer was active.".to_string(),
        })
    }
}

// ---------------------------------------------------------------------------
// timer_status
// ---------------------------------------------------------------------------

pub struct TimerStatusTool {
    manager: Arc<TimerManager>,
    spec: ToolSpec,
}

impl TimerStatusTool {
    pub fn new(manager: Arc<TimerManager>) -> Self {
        Self {
            manager,
            spec: ToolSpec {
                kind: ToolKind::Search,
                group: None,
                name: "timer_status".into(),
                description: "Report the currently active timer (label, kind, time remaining), \
                    or that none is set. The tool result is for your eyes only — relay it to the \
                    user in your text reply, since they have no other way to see timer state."
                    .into(),
                input_schema: json!({ "type": "object", "properties": {} }),
            },
        }
    }
}

#[async_trait]
impl Tool for TimerStatusTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    async fn execute(&self, _input: &serde_json::Value) -> Result<String> {
        Ok(match self.manager.current().await {
            Some(snap) => format_snapshot(&snap),
            None => "No timer is active.".to_string(),
        })
    }
}

/// Register the four timer tools. Ungrouped: every session can use them.
pub async fn register_timer_tools(
    tool_set: &Arc<ToolSet>,
    manager: Arc<TimerManager>,
    workspace_root: &Path,
) {
    tool_set
        .register_tool(Box::new(TimerSetTool::new(Arc::clone(&manager))))
        .await;
    tool_set
        .register_tool(Box::new(TimerPresetTool::new(
            Arc::clone(&manager),
            workspace_root.join("timer"),
        )))
        .await;
    tool_set
        .register_tool(Box::new(TimerCancelTool::new(Arc::clone(&manager))))
        .await;
    tool_set
        .register_tool(Box::new(TimerStatusTool::new(manager)))
        .await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::timer::{TimerDispatch, TimerOrigin, scope_timer_origin};

    struct Silent;
    impl TimerDispatch for Silent {
        fn dispatch(&self, _: &str, _: &str, _: &TimerOrigin) {}
    }

    fn manager() -> Arc<TimerManager> {
        TimerManager::new(Arc::new(Silent))
    }

    fn room() -> TimerOrigin {
        TimerOrigin::Chat {
            room_id: "!r".into(),
        }
    }

    const POMODORO: &str = "---\ncycles: 4\nsteps:\n  - { label: Focus, minutes: 25 }\n  - { label: Break, minutes: 5 }\n---\n";

    #[tokio::test]
    async fn timer_set_outside_a_turn_is_an_error() {
        let m = manager();
        let err = TimerSetTool::new(Arc::clone(&m))
            .execute(&json!({"minutes": 3}))
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("chat or voice turn"), "{err}");
        assert!(m.current().await.is_none());
    }

    #[tokio::test]
    async fn timer_set_inside_a_chat_turn_starts_a_timer() {
        let m = manager();
        let tool = TimerSetTool::new(Arc::clone(&m));
        let out = scope_timer_origin(room(), tool.execute(&json!({"minutes": 3, "label": "tea"})))
            .await
            .unwrap();
        assert!(out.contains("'tea'"), "{out}");
        assert_eq!(m.current().await.unwrap().label, "tea");
    }

    #[tokio::test]
    async fn timer_preset_reads_the_file_on_each_call() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("pomodoro.md"), POMODORO).unwrap();
        let m = manager();
        let tool = TimerPresetTool::new(Arc::clone(&m), d.path().to_path_buf());
        let out = scope_timer_origin(room(), tool.execute(&json!({"name": "Pomodoro"})))
            .await
            .unwrap();
        assert!(out.contains("4 cycle(s)"), "{out}");
        assert_eq!(m.current().await.unwrap().label, "Focus");

        std::fs::write(
            d.path().join("pomodoro.md"),
            "---\nsteps:\n  - { label: Plan, minutes: 10 }\n---\n",
        )
        .unwrap();
        scope_timer_origin(
            room(),
            tool.execute(&json!({"name": "pomodoro", "cycles": 2})),
        )
        .await
        .unwrap();
        let snap = m.current().await.unwrap();
        assert_eq!(snap.label, "Plan");
        match snap.kind {
            TimerKind::Preset { total_cycles, .. } => assert_eq!(total_cycles, 2),
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn unknown_preset_lists_known_ones() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("pomodoro.md"), POMODORO).unwrap();
        let tool = TimerPresetTool::new(manager(), d.path().to_path_buf());
        let err = scope_timer_origin(room(), tool.execute(&json!({"name": "sprint"})))
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("sprint") && err.contains("pomodoro"), "{err}");
    }

    #[tokio::test]
    async fn timer_status_and_cancel_report_none_when_idle() {
        let m = manager();
        let status = TimerStatusTool::new(Arc::clone(&m))
            .execute(&json!({}))
            .await
            .unwrap();
        assert!(status.contains("No timer"), "{status}");
        let cancel = TimerCancelTool::new(Arc::clone(&m))
            .execute(&json!({}))
            .await
            .unwrap();
        assert!(cancel.contains("No timer"), "{cancel}");
    }

    #[tokio::test]
    async fn timer_status_then_cancel_a_running_timer() {
        let m = manager();
        scope_timer_origin(
            room(),
            TimerSetTool::new(Arc::clone(&m)).execute(&json!({"minutes": 5, "label": "tea"})),
        )
        .await
        .unwrap();
        let status = TimerStatusTool::new(Arc::clone(&m))
            .execute(&json!({}))
            .await
            .unwrap();
        assert!(status.contains("'tea'"), "{status}");
        let cancel = TimerCancelTool::new(Arc::clone(&m))
            .execute(&json!({}))
            .await
            .unwrap();
        assert!(cancel.contains("'tea'"), "{cancel}");
        assert!(m.current().await.is_none());
    }
}
