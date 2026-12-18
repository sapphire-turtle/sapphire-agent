//! Timer presets, loaded from `<workspace>/timer/*.md`.
//!
//! The same shape as `<workspace>/heartbeat/*.md` and
//! `<workspace>/autonomous/*.md`: YAML frontmatter for what the timer
//! runs, an optional body for how the agent should talk about it.
//!
//! ```markdown
//! ---
//! cycles: 4            # optional, default 1
//! steps:
//!   - { label: Focus, minutes: 25 }
//!   - { label: Break, minutes: 5 }
//! ---
//! Suggest a stretch when a break starts.
//! ```
//!
//! The file stem is the preset's name, matched ignoring case. The body,
//! when there is one, is added to every step and finish message.

use anyhow::{Result, anyhow};
use serde::Deserialize;
use std::path::Path;
use tracing::warn;

/// The shortest step a preset may have, in minutes. Any room can write a
/// preset and each step's end is one model turn, so steps of seconds
/// would make one start into a flood of turns.
pub const MIN_STEP_MINUTES: f64 = 1.0;

/// The most cycles one run may have, from the file or from the
/// `timer_preset` override.
pub const MAX_CYCLES: u32 = 24;

/// The most steps one preset may run per cycle. A preset is written from
/// any room, and every step's end is one model turn, so an unbounded
/// step list would let one start outlast the turn-rate cap `MAX_CYCLES`
/// was meant to impose (24 cycles of 10,000 one-minute steps is 166 days
/// of firing).
pub const MAX_STEPS: usize = 64;

/// The most characters the preset body may hold. The body is added to
/// every fired step's prompt in the room that started the preset, so an
/// unbounded body inflates that room's token cost on every step.
pub const MAX_BODY_CHARS: usize = 4_000;

/// The most characters one step's label may hold. Labels appear in every
/// message the timer sends, so they are bounded like the body.
pub const MAX_LABEL_CHARS: usize = 120;

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TimerStep {
    /// Short label surfaced in the messages (e.g. "Focus", "Break").
    pub label: String,
    /// Step duration in minutes. Fractional minutes are allowed.
    pub minutes: f64,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TimerPresetMeta {
    #[serde(default = "default_cycles")]
    cycles: u32,
    steps: Vec<TimerStep>,
}

fn default_cycles() -> u32 {
    1
}

#[derive(Debug, Clone, PartialEq)]
pub struct TimerPreset {
    /// The file stem.
    pub name: String,
    /// How many times `steps` repeat. At least 1.
    pub cycles: u32,
    /// Run in order, once per cycle. Never empty.
    pub steps: Vec<TimerStep>,
    /// The Markdown body, trimmed; empty when the file has none.
    pub body: String,
}

/// Parse one preset, handing back why it cannot be used.
///
/// `load_timer_dir` skips a broken file with a warning so one typo does
/// not hide the other presets; `timer_config`'s `write` calls this to
/// refuse the same file before it lands.
pub fn parse_definition(name: &str, raw: &str) -> Result<TimerPreset, String> {
    let (fm, body) = crate::frontmatter::split(raw)
        .ok_or_else(|| "no YAML frontmatter: the file must start with a `---` line".to_string())?;
    let meta: TimerPresetMeta =
        serde_norway::from_str(fm).map_err(|e| format!("invalid frontmatter: {e}"))?;
    if meta.cycles == 0 || meta.cycles > MAX_CYCLES {
        return Err(format!("`cycles` must be between 1 and {MAX_CYCLES}"));
    }
    if meta.steps.is_empty() {
        return Err("`steps` is empty: a preset needs at least one step".to_string());
    }
    if meta.steps.len() > MAX_STEPS {
        return Err(format!(
            "`steps` has {} entries: a preset may have at most {MAX_STEPS}",
            meta.steps.len()
        ));
    }
    for step in &meta.steps {
        if step.label.len() > MAX_LABEL_CHARS {
            return Err(format!(
                "step '{}' has a label of {} characters: at most {MAX_LABEL_CHARS}",
                step.label,
                step.label.len()
            ));
        }
        if !step.minutes.is_finite() || step.minutes < MIN_STEP_MINUTES {
            return Err(format!(
                "step '{}' has invalid minutes {}: must be a number of at least {MIN_STEP_MINUTES}",
                step.label, step.minutes
            ));
        }
    }
    let body = body.trim().to_string();
    if body.len() > MAX_BODY_CHARS {
        return Err(format!(
            "the body is {} characters: at most {MAX_BODY_CHARS}",
            body.len()
        ));
    }
    Ok(TimerPreset {
        name: name.to_string(),
        cycles: meta.cycles,
        steps: meta.steps,
        body,
    })
}

/// Bound a preset that did not come from `parse_definition` — the
/// `timer_preset` override path hands one straight to the manager — to
/// the same limits, so the two paths cannot disagree about what a preset
/// may hold.
pub fn enforce_bounds(preset: TimerPreset) -> Result<TimerPreset, String> {
    if preset.steps.len() > MAX_STEPS {
        return Err(format!(
            "preset '{}' has {} steps: a preset may have at most {MAX_STEPS}",
            preset.name,
            preset.steps.len()
        ));
    }
    for step in &preset.steps {
        if step.label.len() > MAX_LABEL_CHARS {
            return Err(format!(
                "preset '{}' step '{}' has a label of {} characters: at most {MAX_LABEL_CHARS}",
                preset.name,
                step.label,
                step.label.len()
            ));
        }
    }
    if preset.body.len() > MAX_BODY_CHARS {
        return Err(format!(
            "preset '{}' has a body of {} characters: at most {MAX_BODY_CHARS}",
            preset.name,
            preset.body.len()
        ));
    }
    Ok(preset)
}

/// Every preset under `dir`, sorted by name. Files that cannot be read
/// or parsed are skipped with a warning; a missing directory is none.
pub fn load_timer_dir(dir: &Path) -> Vec<TimerPreset> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("md") {
            continue;
        }
        let Some(name) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        let raw = match std::fs::read_to_string(&path) {
            Ok(r) => r,
            Err(e) => {
                warn!("failed to read timer preset {}: {e}", path.display());
                continue;
            }
        };
        match parse_definition(name, &raw) {
            Ok(p) => out.push(p),
            Err(e) => warn!("timer preset {} skipped: {e}", path.display()),
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// The preset named `name` (ignoring case), read from disk now, so an
/// edit takes effect on the next start.
pub fn find_preset(dir: &Path, name: &str) -> Result<TimerPreset> {
    let presets = load_timer_dir(dir);
    let known: Vec<String> = presets.iter().map(|p| p.name.clone()).collect();
    presets
        .into_iter()
        .find(|p| p.name.eq_ignore_ascii_case(name))
        .ok_or_else(|| anyhow!("unknown timer preset '{name}'. Known presets: {known:?}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const POMODORO: &str = "---\ncycles: 4\nsteps:\n  - { label: Focus, minutes: 25 }\n  - { label: Break, minutes: 5 }\n---\nSuggest a stretch when a break starts.\n";

    fn write(dir: &Path, name: &str, raw: &str) {
        std::fs::write(dir.join(name), raw).unwrap();
    }

    #[test]
    fn parses_steps_cycles_and_body() {
        let p = parse_definition("pomodoro", POMODORO).unwrap();
        assert_eq!(p.name, "pomodoro");
        assert_eq!(p.cycles, 4);
        assert_eq!(
            p.steps,
            vec![
                TimerStep {
                    label: "Focus".into(),
                    minutes: 25.0
                },
                TimerStep {
                    label: "Break".into(),
                    minutes: 5.0
                },
            ]
        );
        assert_eq!(p.body, "Suggest a stretch when a break starts.");
    }

    #[test]
    fn cycles_defaults_to_one_and_body_is_optional() {
        let p = parse_definition(
            "tea",
            "---\nsteps:\n  - { label: Steep, minutes: 3 }\n---\n",
        )
        .unwrap();
        assert_eq!(p.cycles, 1);
        assert_eq!(p.body, "");
    }

    #[test]
    fn parse_definition_refuses_what_the_loader_would_skip() {
        let bad = [
            ("no frontmatter", "# just text\n"),
            ("empty steps", "---\nsteps: []\n---\n"),
            (
                "zero minutes",
                "---\nsteps:\n  - { label: A, minutes: 0 }\n---\n",
            ),
            (
                "negative minutes",
                "---\nsteps:\n  - { label: A, minutes: -1 }\n---\n",
            ),
            (
                "nan minutes",
                "---\nsteps:\n  - { label: A, minutes: .nan }\n---\n",
            ),
            (
                "zero cycles",
                "---\ncycles: 0\nsteps:\n  - { label: A, minutes: 1 }\n---\n",
            ),
            (
                "unknown key",
                "---\ncycle: 2\nsteps:\n  - { label: A, minutes: 1 }\n---\n",
            ),
            (
                "step under a minute",
                "---\nsteps:\n  - { label: A, minutes: 0.5 }\n---\n",
            ),
            (
                "too many cycles",
                "---\ncycles: 25\nsteps:\n  - { label: A, minutes: 1 }\n---\n",
            ),
        ];
        for (what, raw) in bad {
            assert!(parse_definition("x", raw).is_err(), "{what} was accepted");
        }
    }

    #[test]
    fn a_preset_too_long_to_fire_is_refused() {
        let steps = (0..=MAX_STEPS)
            .map(|i| format!("  - {{ label: S{i}, minutes: 1 }}"))
            .collect::<Vec<_>>()
            .join("\n");
        let raw = format!("---\nsteps:\n{steps}\n---\n");
        let err = parse_definition("x", &raw).unwrap_err();
        assert!(err.contains(&format!("at most {MAX_STEPS}")), "{err}");

        let ok = format!(
            "---\nsteps:\n{}\n---\n",
            (0..MAX_STEPS)
                .map(|i| format!("  - {{ label: S{i}, minutes: 1 }}"))
                .collect::<Vec<_>>()
                .join("\n")
        );
        assert!(parse_definition("x", &ok).is_ok());
    }

    #[test]
    fn a_long_body_or_label_is_refused() {
        let raw = format!(
            "---\nsteps:\n  - {{ label: {}, minutes: 1 }}\n---\n{}\n",
            "L".repeat(MAX_LABEL_CHARS + 1),
            "B".repeat(MAX_BODY_CHARS + 1)
        );
        let err = parse_definition("x", &raw).unwrap_err();
        assert!(err.contains("label"), "{err}");

        let raw = format!(
            "---\nsteps:\n  - {{ label: A, minutes: 1 }}\n---\n{}\n",
            "B".repeat(MAX_BODY_CHARS + 1)
        );
        assert!(parse_definition("x", &raw).unwrap_err().contains("body"));

        let raw = format!(
            "---\nsteps:\n  - {{ label: {}, minutes: 1 }}\n---\n{}\n",
            "L".repeat(MAX_LABEL_CHARS),
            "B".repeat(MAX_BODY_CHARS)
        );
        assert!(parse_definition("x", &raw).is_ok());
    }

    /// The override path checks the same bounds, so a preset built in
    /// memory cannot be longer than one read from disk.
    #[test]
    fn enforce_bounds_refuses_what_parse_definition_would() {
        let long_label = TimerStep {
            label: "L".repeat(MAX_LABEL_CHARS + 1),
            minutes: 1.0,
        };
        let err = enforce_bounds(TimerPreset {
            name: "x".into(),
            cycles: 1,
            steps: vec![long_label],
            body: String::new(),
        })
        .unwrap_err();
        assert!(err.contains("label"), "{err}");

        let many: Vec<TimerStep> = (0..=MAX_STEPS)
            .map(|i| TimerStep {
                label: format!("S{i}"),
                minutes: 1.0,
            })
            .collect();
        assert!(
            enforce_bounds(TimerPreset {
                name: "x".into(),
                cycles: 1,
                steps: many,
                body: String::new(),
            })
            .is_err()
        );

        let ok = TimerPreset {
            name: "x".into(),
            cycles: 1,
            steps: vec![TimerStep {
                label: "Focus".into(),
                minutes: 25.0,
            }],
            body: "Stretch.".into(),
        };
        assert!(enforce_bounds(ok).is_ok());
    }

    /// The bounds are inclusive: a one-minute step and 24 cycles are fine.
    #[test]
    fn the_bounds_themselves_are_accepted() {
        let raw = format!(
            "---\ncycles: {MAX_CYCLES}\nsteps:\n  - {{ label: A, minutes: {MIN_STEP_MINUTES} }}\n---\n"
        );
        assert!(parse_definition("x", &raw).is_ok());
    }

    #[test]
    fn the_loader_skips_bad_files_and_sorts() {
        let d = tempfile::tempdir().unwrap();
        write(d.path(), "pomodoro.md", POMODORO);
        write(d.path(), "broken.md", "---\nsteps: []\n---\n");
        write(
            d.path(),
            "deep.md",
            "---\nsteps:\n  - { label: Focus, minutes: 50 }\n---\n",
        );
        write(d.path(), "notes.txt", POMODORO);
        let names: Vec<String> = load_timer_dir(d.path())
            .into_iter()
            .map(|p| p.name)
            .collect();
        assert_eq!(names, vec!["deep", "pomodoro"]);
    }

    #[test]
    fn a_missing_directory_is_no_presets() {
        let d = tempfile::tempdir().unwrap();
        assert!(load_timer_dir(&d.path().join("nope")).is_empty());
    }

    #[test]
    fn find_preset_ignores_case_and_lists_known_names_when_missing() {
        let d = tempfile::tempdir().unwrap();
        write(d.path(), "pomodoro.md", POMODORO);
        assert_eq!(find_preset(d.path(), "Pomodoro").unwrap().name, "pomodoro");
        let err = find_preset(d.path(), "sprint").unwrap_err().to_string();
        assert!(err.contains("unknown timer preset 'sprint'"), "{err}");
        assert!(err.contains("pomodoro"), "{err}");
    }
}
