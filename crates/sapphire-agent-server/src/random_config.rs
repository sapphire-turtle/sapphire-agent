//! Random-pick presets, loaded from `<workspace>/random/*.md`.
//!
//! The same shape as `<workspace>/timer/*.md`: YAML frontmatter for what
//! is drawn, an optional body describing the preset.
//!
//! ```markdown
//! ---
//! unique: true                     # optional, default false
//! variants: [Upright, Reversed]    # optional
//! choices:
//!   - The Fool
//!   - The Magician
//! ---
//! The Major Arcana, each drawn upright or reversed.
//! ```
//!
//! `unique: false` draws every pick independently (a coin, a die);
//! `unique: true` deals each choice at most once per call (a card deck).
//! `variants`, when present, gives every pick one of them independently,
//! so a unique deck never deals the same card twice in two orientations.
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

/// The most variants one preset or call may hold.
pub const MAX_VARIANTS: usize = 16;

/// The most bytes one choice or variant label may hold.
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
    #[serde(default, deserialize_with = "labels")]
    variants: Vec<String>,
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
    /// One of these is given to every pick; empty for none.
    pub variants: Vec<String>,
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
        variants: meta.variants,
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
    if pool.variants.len() > MAX_VARIANTS {
        return Err(format!(
            "{} variants: at most {MAX_VARIANTS}",
            pool.variants.len()
        ));
    }
    for label in pool.choices.iter().chain(&pool.variants) {
        if label.trim().is_empty() {
            return Err("a choice or variant is empty".to_string());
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
pub fn find_preset(dir: &Path, name: &str) -> Result<RandomPreset> {
    let presets = load_random_dir(dir);
    let known: Vec<String> = presets.iter().map(|p| p.name.clone()).collect();
    presets
        .into_iter()
        .find(|p| p.name.eq_ignore_ascii_case(name))
        .ok_or_else(|| anyhow!("unknown random preset '{name}'. Known presets: {known:?}"))
}

/// One pick: an index into `choices`, and one into `variants` when the
/// pool has any.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pick {
    pub choice: usize,
    pub variant: Option<usize>,
}

/// Draw `count` picks from `pool`.
///
/// Refuses a count of zero, one over [`MAX_COUNT`], and, for a unique
/// pool, one larger than the pool itself.
pub fn draw<R: Rng + ?Sized>(rng: &mut R, pool: &RandomPool, count: usize) -> Result<Vec<Pick>> {
    if count == 0 || count > MAX_COUNT {
        anyhow::bail!("count {count} must be between 1 and {MAX_COUNT}");
    }
    let n = pool.choices.len();
    let choices: Vec<usize> = if pool.unique {
        if count > n {
            anyhow::bail!(
                "count {count} is more than the {n} choice(s) a unique draw can deal; \
                 each choice is dealt at most once"
            );
        }
        rand::seq::index::sample(rng, n, count).into_vec()
    } else {
        (0..count).map(|_| rng.random_range(0..n)).collect()
    };
    let v = pool.variants.len();
    Ok(choices
        .into_iter()
        .map(|choice| Pick {
            choice,
            variant: (v > 0).then(|| rng.random_range(0..v)),
        })
        .collect())
}

/// One pick as the model reads it: `The Tower (Reversed)`.
pub fn label(pool: &RandomPool, pick: Pick) -> String {
    let choice = &pool.choices[pick.choice];
    match pick.variant {
        Some(v) => format!("{choice} ({})", pool.variants[v]),
        None => choice.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::SeedableRng;
    use rand::rngs::StdRng;

    const TAROT: &str = "---\nunique: true\nvariants: [Upright, Reversed]\nchoices:\n  - The Fool\n  - The Magician\n  - The High Priestess\n---\nThe Major Arcana.\n";

    fn write(dir: &Path, name: &str, raw: &str) {
        std::fs::write(dir.join(name), raw).unwrap();
    }

    #[test]
    fn parses_unique_variants_choices_and_body() {
        let p = parse_definition("tarot", TAROT).unwrap();
        assert_eq!(p.name, "tarot");
        assert!(p.pool.unique);
        assert_eq!(p.pool.variants, vec!["Upright", "Reversed"]);
        assert_eq!(p.pool.choices.len(), 3);
        assert_eq!(p.body, "The Major Arcana.");
    }

    #[test]
    fn numbers_are_labels_and_defaults_apply() {
        let p = parse_definition("dice", "---\nchoices: [1, 2, 3, 4, 5, 6]\n---\n").unwrap();
        assert!(!p.pool.unique);
        assert!(p.pool.variants.is_empty());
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
            ("nested label", "---\nchoices: [[a]]\n---\n".to_string()),
            ("blank label", "---\nchoices: [\" \"]\n---\n".to_string()),
            (
                "long label",
                format!("---\nchoices: [{}]\n---\n", "L".repeat(MAX_LABEL_BYTES + 1)),
            ),
            (
                "too many variants",
                format!(
                    "---\nvariants: [{}]\nchoices: [a]\n---\n",
                    (0..=MAX_VARIANTS)
                        .map(|i| i.to_string())
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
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
        let pool = parse_definition("tarot", TAROT).unwrap().pool;
        let mut rng = StdRng::seed_from_u64(7);
        for _ in 0..50 {
            let picks = draw(&mut rng, &pool, 3).unwrap();
            let mut seen: Vec<usize> = picks.iter().map(|p| p.choice).collect();
            seen.sort();
            assert_eq!(seen, vec![0, 1, 2]);
            assert!(picks.iter().all(|p| p.variant.is_some_and(|v| v < 2)));
        }
        assert!(draw(&mut rng, &pool, 4).is_err());
    }

    #[test]
    fn an_independent_draw_may_repeat_and_reach_every_choice() {
        let pool = RandomPool {
            unique: false,
            variants: vec![],
            choices: vec!["Heads".into(), "Tails".into()],
        };
        let mut rng = StdRng::seed_from_u64(1);
        let picks = draw(&mut rng, &pool, MAX_COUNT).unwrap();
        assert_eq!(picks.len(), MAX_COUNT);
        assert!(picks.iter().any(|p| p.choice == 0));
        assert!(picks.iter().any(|p| p.choice == 1));
        assert!(picks.iter().all(|p| p.variant.is_none()));
        assert!(draw(&mut rng, &pool, 0).is_err());
        assert!(draw(&mut rng, &pool, MAX_COUNT + 1).is_err());
    }

    #[test]
    fn label_names_the_variant() {
        let pool = parse_definition("tarot", TAROT).unwrap().pool;
        let pick = Pick {
            choice: 2,
            variant: Some(1),
        };
        assert_eq!(label(&pool, pick), "The High Priestess (Reversed)");
    }

    #[test]
    fn the_loader_skips_bad_files_and_sorts() {
        let d = tempfile::tempdir().unwrap();
        write(d.path(), "tarot.md", TAROT);
        write(d.path(), "broken.md", "---\nchoices: []\n---\n");
        write(d.path(), "coin.md", "---\nchoices: [Heads, Tails]\n---\n");
        write(d.path(), "notes.txt", TAROT);
        let names: Vec<String> = load_random_dir(d.path())
            .into_iter()
            .map(|p| p.name)
            .collect();
        assert_eq!(names, vec!["coin", "tarot"]);
    }

    #[test]
    fn find_preset_ignores_case_and_lists_known_names_when_missing() {
        let d = tempfile::tempdir().unwrap();
        write(d.path(), "tarot.md", TAROT);
        assert_eq!(find_preset(d.path(), "Tarot").unwrap().name, "tarot");
        let err = find_preset(d.path(), "runes").unwrap_err().to_string();
        assert!(err.contains("unknown random preset 'runes'"), "{err}");
        assert!(err.contains("tarot"), "{err}");
    }
}
