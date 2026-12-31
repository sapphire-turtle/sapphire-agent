//! Random-pick presets, loaded from `<workspace>/random/*.md`.
//!
//! The same shape as `<workspace>/timer/*.md`: YAML frontmatter for what
//! is drawn, an optional body describing the preset.
//!
//! ```markdown
//! ---
//! unique: true                     # optional, default false
//! choices:
//!   - Rock
//!   - Paper
//!   - Scissors
//! ---
//! Dealt like cards: never the same one twice in a call.
//! ```
//!
//! `unique: false` draws every pick independently (a coin, a die);
//! `unique: true` deals each choice at most once per call (a card deck).
//!
//! The file stem is the preset's name, matched ignoring case. The body is
//! what `random_pick`'s description says about the preset, so it is
//! bounded more tightly than a timer's.

use anyhow::{Result, anyhow};
use rand::Rng;
use serde::{Deserialize, Deserializer};
use std::path::Path;
use tracing::warn;

/// The most choices one preset or call may hold.
pub const MAX_CHOICES: usize = 1_000;

/// The most bytes one choice label may hold.
pub const MAX_LABEL_BYTES: usize = 120;

/// The most bytes a preset body may hold. Every body goes into
/// `random_pick`'s description, which is sent on every turn.
pub const MAX_BODY_BYTES: usize = 1_000;

/// The most picks one call may make.
pub const MAX_COUNT: usize = 100;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RandomPresetMeta {
    #[serde(default)]
    unique: bool,
    #[serde(deserialize_with = "labels")]
    choices: Vec<String>,
}

/// A list of scalar labels. Numbers and booleans are read as their text,
/// so a die can be written `choices: [1, 2, 3, 4, 5, 6]` unquoted.
fn labels<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    let raw: Vec<serde_norway::Value> = Vec::deserialize(d)?;
    raw.into_iter()
        .map(|v| match v {
            serde_norway::Value::String(s) => Ok(s),
            serde_norway::Value::Number(n) => Ok(n.to_string()),
            serde_norway::Value::Bool(b) => Ok(b.to_string()),
            other => Err(serde::de::Error::custom(format!(
                "a label must be a string or a number, not {other:?}"
            ))),
        })
        .collect()
}

/// What one draw picks from: a preset's, or a call's own.
#[derive(Debug, Clone, PartialEq)]
pub struct RandomPool {
    /// Each choice at most once per call when true.
    pub unique: bool,
    /// Never empty.
    pub choices: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RandomPreset {
    /// The file stem.
    pub name: String,
    pub pool: RandomPool,
    /// The Markdown body, trimmed; empty when the file has none.
    pub body: String,
}

/// Parse one preset, handing back why it cannot be used.
///
/// `load_random_dir` skips a broken file with a warning so one typo does
/// not hide the other presets; `random_config`'s `write` calls this to
/// refuse the same file before it lands.
pub fn parse_definition(name: &str, raw: &str) -> Result<RandomPreset, String> {
    let (fm, body) = crate::frontmatter::split(raw)
        .ok_or_else(|| "no YAML frontmatter: the file must start with a `---` line".to_string())?;
    let meta: RandomPresetMeta =
        serde_norway::from_str(fm).map_err(|e| format!("invalid frontmatter: {e}"))?;
    let pool = RandomPool {
        unique: meta.unique,
        choices: meta.choices,
    };
    check_pool(&pool)?;
    let body = body.trim().to_string();
    if body.len() > MAX_BODY_BYTES {
        return Err(format!(
            "the body is {} bytes: at most {MAX_BODY_BYTES}",
            body.len()
        ));
    }
    Ok(RandomPreset {
        name: name.to_string(),
        pool,
        body,
    })
}

/// The bounds a pool must satisfy, from a file or from a call.
pub fn check_pool(pool: &RandomPool) -> Result<(), String> {
    if pool.choices.is_empty() {
        return Err("at least one choice is needed".to_string());
    }
    if pool.choices.len() > MAX_CHOICES {
        return Err(format!(
            "{} choices: at most {MAX_CHOICES}",
            pool.choices.len()
        ));
    }
    for label in &pool.choices {
        if label.trim().is_empty() {
            return Err("a choice is empty".to_string());
        }
        if label.len() > MAX_LABEL_BYTES {
            return Err(format!(
                "the label '{}' is {} bytes: at most {MAX_LABEL_BYTES}",
                truncate(label),
                label.len()
            ));
        }
    }
    Ok(())
}

fn truncate(s: &str) -> String {
    let head: String = s.chars().take(40).collect();
    if s.chars().count() <= 40 {
        head
    } else {
        format!("{head}…")
    }
}

/// Every preset under `dir`, sorted by name. Files that cannot be read
/// or parsed are skipped with a warning; a missing directory is none.
pub fn load_random_dir(dir: &Path) -> Vec<RandomPreset> {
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
                warn!("failed to read random preset {}: {e}", path.display());
                continue;
            }
        };
        match parse_definition(name, &raw) {
            Ok(p) => out.push(p),
            Err(e) => warn!("random preset {} skipped: {e}", path.display()),
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// The preset named `name` (ignoring case), read from disk now, so an
/// edit takes effect on the next pick.
///
/// Two files whose stems differ only by case are both loaded and both
/// listed in the tool's description, while a draw silently resolves to
/// whichever sorts first. That is warned about here, at the moment the
/// ambiguity is resolved, so the log says which name won.
pub fn find_preset(dir: &Path, name: &str) -> Result<RandomPreset> {
    let presets = load_random_dir(dir);
    let known: Vec<String> = presets.iter().map(|p| p.name.clone()).collect();
    let matches: Vec<&RandomPreset> = presets
        .iter()
        .filter(|p| p.name.eq_ignore_ascii_case(name))
        .collect();
    if matches.len() > 1 {
        let stems: Vec<&str> = matches.iter().map(|p| p.name.as_str()).collect();
        warn!(
            "random preset '{name}' matches {} files that differ only by case: {stems:?}; drawing from '{}'",
            stems.len(),
            stems[0]
        );
    }
    matches
        .into_iter()
        .next()
        .cloned()
        .ok_or_else(|| anyhow!("unknown random preset '{name}'. Known presets: {known:?}"))
}

/// Draw `count` picks from `pool`, as indices into its `choices`.
///
/// Refuses a count of zero, one over [`MAX_COUNT`], and, for a unique
/// pool, one larger than the pool itself.
pub fn draw<R: Rng + ?Sized>(rng: &mut R, pool: &RandomPool, count: usize) -> Result<Vec<usize>> {
    if count == 0 || count > MAX_COUNT {
        anyhow::bail!("count {count} must be between 1 and {MAX_COUNT}");
    }
    let n = pool.choices.len();
    if !pool.unique {
        return Ok((0..count).map(|_| rng.random_range(0..n)).collect());
    }
    if count > n {
        anyhow::bail!(
            "count {count} is more than the {n} choice(s) a unique draw can deal; \
             each choice is dealt at most once"
        );
    }
    Ok(rand::seq::index::sample(rng, n, count).into_vec())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::SeedableRng;
    use rand::rngs::StdRng;

    const HAND: &str =
        "---\nunique: true\nchoices:\n  - Rock\n  - Paper\n  - Scissors\n---\nDealt like cards.\n";

    fn write(dir: &Path, name: &str, raw: &str) {
        std::fs::write(dir.join(name), raw).unwrap();
    }

    #[test]
    fn parses_unique_choices_and_body() {
        let p = parse_definition("hand", HAND).unwrap();
        assert_eq!(p.name, "hand");
        assert!(p.pool.unique);
        assert_eq!(p.pool.choices, vec!["Rock", "Paper", "Scissors"]);
        assert_eq!(p.body, "Dealt like cards.");
    }

    #[test]
    fn numbers_are_labels_and_defaults_apply() {
        let p = parse_definition("dice", "---\nchoices: [1, 2, 3, 4, 5, 6]\n---\n").unwrap();
        assert!(!p.pool.unique);
        assert_eq!(p.pool.choices, vec!["1", "2", "3", "4", "5", "6"]);
        assert_eq!(p.body, "");
    }

    #[test]
    fn parse_definition_refuses_what_the_loader_would_skip() {
        let bad = [
            ("no frontmatter", "# just text\n".to_string()),
            ("empty choices", "---\nchoices: []\n---\n".to_string()),
            ("no choices", "---\nunique: true\n---\n".to_string()),
            ("unknown key", "---\nchoice: [a]\n---\n".to_string()),
            (
                "a variants key",
                "---\nvariants: [Up, Down]\nchoices: [a]\n---\n".to_string(),
            ),
            ("nested label", "---\nchoices: [[a]]\n---\n".to_string()),
            ("blank label", "---\nchoices: [\" \"]\n---\n".to_string()),
            (
                "long label",
                format!("---\nchoices: [{}]\n---\n", "L".repeat(MAX_LABEL_BYTES + 1)),
            ),
            (
                "long body",
                format!(
                    "---\nchoices: [a]\n---\n{}\n",
                    "B".repeat(MAX_BODY_BYTES + 1)
                ),
            ),
        ];
        for (what, raw) in bad {
            assert!(parse_definition("x", &raw).is_err(), "{what} was accepted");
        }
    }

    #[test]
    fn a_unique_draw_deals_each_choice_at_most_once() {
        let pool = parse_definition("hand", HAND).unwrap().pool;
        let mut rng = StdRng::seed_from_u64(7);
        for _ in 0..50 {
            let mut seen = draw(&mut rng, &pool, 3).unwrap();
            seen.sort();
            assert_eq!(seen, vec![0, 1, 2]);
        }
        assert!(draw(&mut rng, &pool, 4).is_err());
    }

    #[test]
    fn an_independent_draw_may_repeat_and_reach_every_choice() {
        let pool = RandomPool {
            unique: false,
            choices: vec!["Heads".into(), "Tails".into()],
        };
        let mut rng = StdRng::seed_from_u64(1);
        let picks = draw(&mut rng, &pool, MAX_COUNT).unwrap();
        assert_eq!(picks.len(), MAX_COUNT);
        assert!(picks.contains(&0));
        assert!(picks.contains(&1));
        assert!(draw(&mut rng, &pool, 0).is_err());
        assert!(draw(&mut rng, &pool, MAX_COUNT + 1).is_err());
    }

    /// The bound no other test reaches: a pool larger than `MAX_CHOICES` is
    /// refused, and the refusal names both numbers. Without this the branch
    /// in `check_pool` is dead as far as the tests are concerned, and a
    /// future change to the bound would land silently.
    #[test]
    fn a_pool_over_max_choices_is_refused() {
        let pool = RandomPool {
            unique: false,
            choices: (0..=MAX_CHOICES).map(|i| format!("n{i}")).collect(),
        };
        // The bound itself, so the test still bites when the constant moves.
        assert_eq!(pool.choices.len(), MAX_CHOICES + 1);
        let err = check_pool(&pool).unwrap_err();
        assert!(
            err.contains(&format!(
                "{} choices: at most {MAX_CHOICES}",
                MAX_CHOICES + 1
            )),
            "{err}"
        );

        // The count in the message is the pool's own, not the bound's: an
        // over-large pool that is also mislabelled must still report the
        // count, or the message stops being a diagnosis.
        let over = RandomPool {
            unique: false,
            choices: std::iter::once("".to_string())
                .chain((0..MAX_CHOICES).map(|i| format!("n{i}")))
                .collect(),
        };
        let err = check_pool(&over).unwrap_err();
        assert!(
            err.contains(&format!("{} choices:", over.choices.len())),
            "{err}"
        );

        // One under the bound is accepted, so the refusal is the bound and
        // not something else about the pool.
        let at_bound = RandomPool {
            unique: false,
            choices: (0..MAX_CHOICES).map(|i| format!("n{i}")).collect(),
        };
        check_pool(&at_bound).unwrap();

        // A preset file is held to the same bound, not just a call's own
        // choices: `parse_definition` runs `check_pool` before it returns.
        let raw = format!(
            "---\nchoices: [{}]\n---\n",
            (0..=MAX_CHOICES)
                .map(|i| format!("n{i}"))
                .collect::<Vec<_>>()
                .join(", ")
        );
        let err = parse_definition("huge", &raw).unwrap_err();
        assert!(err.contains(&format!("at most {MAX_CHOICES}")), "{err}");
    }

    #[test]
    fn the_loader_skips_bad_files_and_sorts() {
        let d = tempfile::tempdir().unwrap();
        write(d.path(), "hand.md", HAND);
        write(d.path(), "broken.md", "---\nchoices: []\n---\n");
        write(d.path(), "coin.md", "---\nchoices: [Heads, Tails]\n---\n");
        write(d.path(), "notes.txt", HAND);
        let names: Vec<String> = load_random_dir(d.path())
            .into_iter()
            .map(|p| p.name)
            .collect();
        assert_eq!(names, vec!["coin", "hand"]);
    }

    /// `coin.md` and `Coin.md` are two presets to the loader and one to a
    /// draw. The draw keeps resolving to the first by sort order; the warning
    /// is what makes that visible instead of silent.
    ///
    /// Skipped on macOS and Windows, where the two names are the same file:
    /// the second `write` would overwrite the first and the loader would see
    /// one preset, so the collision cannot exist there to warn about.
    #[test]
    fn two_presets_differing_only_by_case_are_warned_about() {
        if cfg!(any(target_os = "macos", windows)) {
            return;
        }
        let d = tempfile::tempdir().unwrap();
        write(d.path(), "coin.md", "---\nchoices: [Heads, Tails]\n---\n");
        write(d.path(), "Coin.md", "---\nchoices: [Yes, No]\n---\n");
        let names: Vec<String> = load_random_dir(d.path())
            .into_iter()
            .map(|p| p.name)
            .collect();
        assert_eq!(names, vec!["Coin", "coin"]);

        let warnings = crate::test_support::capture_warnings(|| {
            find_preset(d.path(), "COIN").unwrap();
        });
        // The count is what the test is for: exactly one warning for the
        // collision, naming both files, and not one per file.
        let matching: Vec<&String> = warnings
            .iter()
            .filter(|l| l.contains("differ only by case"))
            .collect();
        assert_eq!(matching.len(), 1, "{warnings:?}");
        let line = matching[0];
        assert!(line.contains("Coin") && line.contains("coin"), "{line:?}");
        // The winner is the first by sort order, which is what the old
        // `.find()` resolved to as well.
        assert_eq!(find_preset(d.path(), "COIN").unwrap().name, "Coin");
    }

    #[test]
    fn find_preset_ignores_case_and_lists_known_names_when_missing() {
        let d = tempfile::tempdir().unwrap();
        write(d.path(), "hand.md", HAND);
        assert_eq!(find_preset(d.path(), "Hand").unwrap().name, "hand");
        let err = find_preset(d.path(), "runes").unwrap_err().to_string();
        assert!(err.contains("unknown random preset 'runes'"), "{err}");
        assert!(err.contains("hand"), "{err}");
    }
}
