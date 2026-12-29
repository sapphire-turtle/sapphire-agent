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

/// The most bytes the preset body may hold. The body is added to every
/// fired step's prompt in the room that started the preset, so an
/// unbounded body inflates that room's token cost on every step.
pub const MAX_BODY_BYTES: usize = 4_000;

/// The most bytes one step's label may hold. Labels appear in every
/// message the timer sends, so they are bounded like the body.
pub const MAX_LABEL_BYTES: usize = 120;

/// The most model turns one run may cost: `steps * cycles`. Every step's
/// end is a turn, so the cycle cap alone still allowed 1,536 turns from a
/// single start.
pub const MAX_TURNS_PER_RUN: usize = 512;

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
    for step in &meta.steps {
        if !step.minutes.is_finite() || step.minutes < MIN_STEP_MINUTES {
            return Err(format!(
                "step '{}' has invalid minutes {}: must be a number of at least {MIN_STEP_MINUTES}",
                step.label, step.minutes
            ));
        }
    }
    let body = body.trim().to_string();
    check_preset(name, meta.cycles, &meta.steps, &body)?;
    Ok(TimerPreset {
        name: name.to_string(),
        cycles: meta.cycles,
        steps: meta.steps,
        body,
    })
}

/// The size limits a preset must satisfy, whatever produced it.
///
/// `parse_definition` calls this for a file, and `TimerManager::set_preset`
/// calls it for whatever it is handed, so no route to the manager can
/// carry a preset past the bounds.
pub fn check_preset(
    name: &str,
    cycles: u32,
    steps: &[TimerStep],
    body: &str,
) -> Result<(), String> {
    if cycles == 0 || cycles > MAX_CYCLES {
        return Err(format!(
            "preset '{name}': {cycles} cycles must be between 1 and {MAX_CYCLES}"
        ));
    }
    if steps.is_empty() {
        return Err("a preset needs at least one step".to_string());
    }
    if steps.len() > MAX_STEPS {
        return Err(format!(
            "preset '{name}' has {} steps: at most {MAX_STEPS}",
            steps.len()
        ));
    }
    if steps.len() * cycles as usize > MAX_TURNS_PER_RUN {
        return Err(format!(
            "preset '{name}': {} step(s) over {cycles} cycle(s) is {} turns, at most {MAX_TURNS_PER_RUN}",
            steps.len(),
            steps.len() * cycles as usize
        ));
    }
    for step in steps {
        if step.label.len() > MAX_LABEL_BYTES {
            return Err(format!(
                "preset '{name}' step '{}' has a label of {} bytes: at most {MAX_LABEL_BYTES}",
                truncate(&step.label),
                step.label.len()
            ));
        }
    }
    if body.len() > MAX_BODY_BYTES {
        return Err(format!(
            "preset '{name}' has a body of {} bytes: at most {MAX_BODY_BYTES}",
            body.len()
        ));
    }
    Ok(())
}

/// A label, shortened enough to quote in an error without echoing the
/// whole oversized value back. The head is 40 *characters* while the
/// bound it quotes is 120 *bytes*, so for a non-ASCII label the two
/// units in one message can disagree; that is deliberate — the bound is
/// what is enforced, the quote is only for reading.
fn truncate(s: &str) -> String {
    let head: String = s.chars().take(40).collect();
    if s.len() <= 40 {
        head
    } else {
        format!("{head}…")
    }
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
///
/// Two files whose stems differ only by case are two presets to the
/// loader and one to a caller, so silently taking the first would let
/// `Pomodoro.md` and `pomodoro.md` decide between themselves by sort
/// order. That is reported instead: the matches are collected, and when
/// there is more than one the warning names all of them and which won.
/// The winner is the first in `load_timer_dir`'s name order, the same
/// order the tool's own listing shows, so the warning describes a
/// choice a reader can reproduce.
pub fn find_preset(dir: &Path, name: &str) -> Result<TimerPreset> {
    let presets = load_timer_dir(dir);
    let known: Vec<String> = presets.iter().map(|p| p.name.clone()).collect();
    let matches: Vec<&TimerPreset> = presets
        .iter()
        .filter(|p| p.name.eq_ignore_ascii_case(name))
        .collect();
    if matches.len() > 1 {
        let stems: Vec<&str> = matches.iter().map(|p| p.name.as_str()).collect();
        warn!(
            "timer preset '{name}' matches {} files that differ only by case: {stems:?}; starting '{}'",
            stems.len(),
            stems[0]
        );
    }
    matches
        .into_iter()
        .next()
        .cloned()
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

        // The turn cap bites on its own: 64 steps over 9 cycles is 576
        // turns, at the step cap but over the 512-turn budget.
        let steps = (0..MAX_STEPS)
            .map(|i| format!("  - {{ label: S{i}, minutes: 1 }}"))
            .collect::<Vec<_>>()
            .join("\n");
        let raw = format!("---\ncycles: 9\nsteps:\n{steps}\n---\n");
        let err = parse_definition("x", &raw).unwrap_err();
        assert!(
            err.contains(&format!("at most {MAX_TURNS_PER_RUN}")),
            "{err}"
        );

        // Both caps are inclusive on their own: 64 steps of one cycle.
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
            "L".repeat(MAX_LABEL_BYTES + 1),
            "B".repeat(MAX_BODY_BYTES + 1)
        );
        let err = parse_definition("x", &raw).unwrap_err();
        assert!(err.contains("label"), "{err}");
        // The oversized value is not echoed back in full.
        assert!(err.len() < 200, "{err}");

        let raw = format!(
            "---\nsteps:\n  - {{ label: A, minutes: 1 }}\n---\n{}\n",
            "B".repeat(MAX_BODY_BYTES + 1)
        );
        assert!(parse_definition("x", &raw).unwrap_err().contains("body"));

        let raw = format!(
            "---\nsteps:\n  - {{ label: {}, minutes: 1 }}\n---\n{}\n",
            "L".repeat(MAX_LABEL_BYTES),
            "B".repeat(MAX_BODY_BYTES)
        );
        assert!(parse_definition("x", &raw).is_ok());
    }

    /// `check_preset` is what the manager calls, so it must refuse what
    /// `parse_definition` refuses — including the caps on cycles and on
    /// the total turn count, which only the file path checks today.
    #[test]
    fn check_preset_refuses_what_parse_definition_refuses() {
        let step = |label: &str| TimerStep {
            label: label.into(),
            minutes: 1.0,
        };
        assert!(check_preset("x", 1, &[step("A")], "").is_ok());
        assert!(check_preset("x", MAX_CYCLES + 1, &[step("A")], "").is_err());
        assert!(check_preset("x", 1, &[], "").is_err());
        assert!(
            check_preset(
                "x",
                1,
                &(0..=MAX_STEPS)
                    .map(|i| step(&format!("S{i}")))
                    .collect::<Vec<_>>(),
                ""
            )
            .is_err()
        );
        assert!(
            check_preset(
                "x",
                2,
                &(0..300).map(|i| step(&format!("S{i}"))).collect::<Vec<_>>(),
                ""
            )
            .is_err()
        );
        assert!(check_preset("x", 1, &[step(&"L".repeat(MAX_LABEL_BYTES + 1))], "").is_err());
        assert!(check_preset("x", 1, &[step("A")], &"B".repeat(MAX_BODY_BYTES + 1)).is_err());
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

    /// Two files whose stems differ only by case are two presets to the
    /// loader. The draw must still resolve, and must say so.
    ///
    /// Skipped on macOS and Windows: APFS and NTFS keep both spellings
    /// as one file, so the directory holds one preset and there is
    /// nothing to disambiguate.
    #[cfg(not(any(target_os = "macos", windows)))]
    #[test]
    fn find_preset_warns_when_two_files_differ_only_by_case() {
        let d = tempfile::tempdir().unwrap();
        write(d.path(), "Pomodoro.md", POMODORO);
        write(d.path(), "pomodoro.md", POMODORO);

        let warnings = capture_warnings(|| {
            // Assert the value too, not just the message: both files hold
            // the same body, so a swapped winner would be invisible in the
            // content and only this check would catch it.
            let p = find_preset(d.path(), "Pomodoro").unwrap();
            assert_eq!(p.name, "Pomodoro");
        });

        assert_eq!(warnings.len(), 1, "{warnings:?}");
        let w = &warnings[0];
        // Both stems are named, and which one won is stated.
        assert!(w.contains("differ only by case"), "{w}");
        assert!(w.contains("Pomodoro") && w.contains("pomodoro"), "{w}");
        assert!(w.contains("starting 'Pomodoro'"), "{w}");
    }

    /// The warning is for the collision, not for the lookup: one file
    /// matching is silent, or every start would warn.
    #[cfg(not(any(target_os = "macos", windows)))]
    #[test]
    fn find_preset_is_silent_when_only_one_file_matches() {
        let d = tempfile::tempdir().unwrap();
        write(d.path(), "pomodoro.md", POMODORO);
        let warnings = capture_warnings(|| {
            find_preset(d.path(), "Pomodoro").unwrap();
        });
        assert!(warnings.is_empty(), "{warnings:?}");
    }

    /// Run `f` with a subscriber that records every warning, returning
    /// their messages. `tracing-subscriber` is already a dev-dependency,
    /// so this adds none; the guard is dropped when it returns, which
    /// restores the previous global default for the next test.
    ///
    /// Gated with the tests that use it: on a filesystem that collapses
    /// the two spellings to one file those tests are compiled out, and
    /// an ungated helper would then be dead code.
    #[cfg(not(any(target_os = "macos", windows)))]
    #[derive(Default)]
    struct Capture(std::sync::Arc<std::sync::Mutex<Vec<String>>>);

    #[cfg(not(any(target_os = "macos", windows)))]
    impl std::io::Write for Capture {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            let line = String::from_utf8_lossy(buf);
            self.0.lock().unwrap().push(line.trim_end().to_string());
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[cfg(not(any(target_os = "macos", windows)))]
    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Capture {
        type Writer = Capture;
        fn make_writer(&'a self) -> Capture {
            Capture(std::sync::Arc::clone(&self.0))
        }
    }

    #[cfg(not(any(target_os = "macos", windows)))]
    fn capture_warnings(f: impl FnOnce()) -> Vec<String> {
        use tracing_subscriber::layer::SubscriberExt;
        use tracing_subscriber::util::SubscriberInitExt;

        let buf = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let writer = Capture(std::sync::Arc::clone(&buf));

        let layer = tracing_subscriber::fmt::layer()
            .with_ansi(false)
            .without_time()
            .with_writer(writer);

        let _guard = tracing_subscriber::registry().with(layer).set_default();

        f();

        std::mem::take(&mut *buf.lock().unwrap())
    }
}
