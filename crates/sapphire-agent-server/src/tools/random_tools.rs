//! `random_pick`: draw N times from a preset or from choices given in the
//! call — a coin, a die, a card from a deck.
//!
//! Presets are `<workspace>/random/*.md` (see `crate::random_config`),
//! edited with `random_config`. The presets are listed in the tool's own
//! description, so the model needs no call to learn them; `random_config`
//! refreshes that description after every write.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};

use anyhow::{Context, Result};
use async_trait::async_trait;
use sapphire_framework::workspace::WorkspaceState;
use serde_json::json;

use crate::config::Config;
use crate::provider::ToolSpec;
use crate::random_config::{
    MAX_CHOICES, MAX_COUNT, RandomPool, RandomPreset, check_pool, draw, find_preset,
    load_random_dir,
};
use crate::tools::config_tools::{ConfigDir, ConfigTool};
use crate::tools::{Tool, ToolKind, ToolSet};

pub const RANDOM_PICK_TOOL_NAME: &str = "random_pick";

/// The most presets the description lists; the rest are named as a count.
const MAX_LISTED: usize = 32;

/// One line for a preset in the description.
fn describe_preset(p: &RandomPreset) -> String {
    let mut line = format!("- `{}`: {} choice(s)", p.name, p.pool.choices.len());
    line.push_str(if p.pool.unique {
        ", unique (each choice at most once per call)"
    } else {
        ", repeats allowed"
    });
    if !p.body.is_empty() {
        let body = p.body.split_whitespace().collect::<Vec<_>>().join(" ");
        line.push_str(&format!(". {body}"));
    }
    line
}

/// The spec as it should read for the presets now on disk in `dir`.
pub fn random_pick_spec(dir: &Path) -> ToolSpec {
    let presets = load_random_dir(dir);
    let mut listing: Vec<String> = presets
        .iter()
        .take(MAX_LISTED)
        .map(describe_preset)
        .collect();
    if presets.len() > MAX_LISTED {
        listing.push(format!(
            "- … and {} more (`random_config` `list`)",
            presets.len() - MAX_LISTED
        ));
    }
    let listing = if listing.is_empty() {
        "(none yet)".to_string()
    } else {
        listing.join("\n")
    };
    let description = format!(
        "Draw at random, `count` times: from a preset by `preset`, or from your own \
         `choices`. Use this whenever the user asks for a coin flip, a dice roll, a lottery \
         or any random choice — never make the result up yourself. \
         The result is for your eyes only: relay every pick to the user in your reply. \
         Presets are the Markdown files under <workspace>/random/, edited with \
         `random_config`. Presets:\n{listing}"
    );
    ToolSpec {
        kind: ToolKind::Read,
        group: None,
        name: RANDOM_PICK_TOOL_NAME.into(),
        description: description.into(),
        input_schema: json!({
            "type": "object",
            "properties": {
                "preset": {
                    "type": "string",
                    "description": "Preset name (case-insensitive). Give this or `choices`, not both."
                },
                "choices": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": format!(
                        "Your own choices, instead of a preset. At most {MAX_CHOICES}."
                    ),
                    "minItems": 1,
                    "maxItems": MAX_CHOICES
                },
                "unique": {
                    "type": "boolean",
                    "description": "With `choices`: draw each choice at most once per call, \
                        like dealing cards. Default false (repeats allowed, like dice).",
                    "default": false
                },
                "count": {
                    "type": "integer",
                    "description": "How many picks. Default 1. With a unique draw, at most the number of choices.",
                    "minimum": 1,
                    "maximum": MAX_COUNT,
                    "default": 1
                }
            }
        }),
    }
}

fn string_list(input: &serde_json::Value, key: &str) -> Result<Option<Vec<String>>> {
    match &input[key] {
        serde_json::Value::Null => Ok(None),
        serde_json::Value::Array(items) => items
            .iter()
            .map(|v| match v {
                serde_json::Value::String(s) => Ok(s.clone()),
                serde_json::Value::Number(n) => Ok(n.to_string()),
                _ => anyhow::bail!("'{key}' must be a list of strings"),
            })
            .collect::<Result<Vec<_>>>()
            .map(Some),
        _ => anyhow::bail!("'{key}' must be a list of strings"),
    }
}

pub struct RandomPickTool {
    /// `<workspace>/random`, read on every call so edits apply at once.
    dir: PathBuf,
    spec: ToolSpec,
}

impl RandomPickTool {
    pub fn new(dir: PathBuf) -> Self {
        let spec = random_pick_spec(&dir);
        Self { dir, spec }
    }
}

#[async_trait]
impl Tool for RandomPickTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    async fn execute(&self, input: &serde_json::Value) -> Result<String> {
        let count = match &input["count"] {
            serde_json::Value::Null => 1,
            v => {
                let n = v.as_u64().context("'count' must be a positive integer")?;
                u64::try_into(n).map_err(|_| anyhow::anyhow!("'count' is too large"))?
            }
        };
        let choices = string_list(input, "choices")?;
        let unique = match &input["unique"] {
            serde_json::Value::Null => None,
            v => Some(v.as_bool().context("'unique' must be true or false")?),
        };
        let (source, pool) = match (input["preset"].as_str(), choices) {
            (Some(_), Some(_)) => anyhow::bail!("give `preset` or `choices`, not both"),
            (None, None) => anyhow::bail!("give a `preset` name or your own `choices`"),
            (Some(name), None) => {
                if unique.is_some() {
                    anyhow::bail!(
                        "`unique` goes with your own `choices`; a preset sets its own \
                         (edit it with `random_config` to change it)"
                    );
                }
                let preset = find_preset(&self.dir, name)?;
                (format!("preset '{}'", preset.name), preset.pool)
            }
            (None, Some(choices)) => {
                let pool = RandomPool {
                    unique: unique.unwrap_or(false),
                    choices,
                };
                check_pool(&pool).map_err(anyhow::Error::msg)?;
                (format!("{} given choice(s)", pool.choices.len()), pool)
            }
        };
        // Drawn in one sync step: the thread-local RNG is not `Send`.
        let picks = draw(&mut rand::rng(), &pool, count)?;
        let labels: Vec<&str> = picks.iter().map(|&i| pool.choices[i].as_str()).collect();
        let mut out = format!(
            "Drew {count} from {source}{}:\n",
            if pool.unique { ", without repeats" } else { "" }
        );
        for (i, l) in labels.iter().enumerate() {
            out.push_str(&format!("{}. {l}\n", i + 1));
        }
        // Dice: when every pick is a plain number, the total saves the
        // model doing arithmetic it might get wrong. The sum is taken in
        // i128: 100 picks of a 19-digit label would overflow an i64, and
        // a panic in a tool call is not worth a total.
        if count > 1 {
            let numbers: Option<Vec<i128>> = labels.iter().map(|l| l.trim().parse().ok()).collect();
            if let Some(numbers) = numbers {
                out.push_str(&format!("Total: {}\n", numbers.iter().sum::<i128>()));
            }
        }
        Ok(out.trim_end().to_string())
    }
}

/// Register `random_pick` and `random_config`. Ungrouped, like the timer:
/// every session may use them.
pub async fn register_random_tools(
    tool_set: &Arc<ToolSet>,
    workspace_root: &Path,
    config: Config,
    ws: Arc<WorkspaceState>,
) {
    tool_set
        .register_tool(Box::new(RandomPickTool::new(
            workspace_root.join(ConfigDir::Random.dir_name()),
        )))
        .await;
    tool_set
        .register_tool(Box::new(ConfigTool::new(
            ConfigDir::Random,
            workspace_root.to_path_buf(),
            config,
            ws,
            None,
            Arc::downgrade(tool_set),
        )))
        .await;
}

/// Refresh the description the model is offered for `random_pick` after
/// a preset changed. A gone `ToolSet` is a no-op.
pub(crate) async fn refresh_random_pick_spec(tool_set: &Weak<ToolSet>, dir: &Path) {
    if let Some(tool_set) = tool_set.upgrade() {
        tool_set
            .replace_spec(RANDOM_PICK_TOOL_NAME, random_pick_spec(dir))
            .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HAND: &str =
        "---\nunique: true\nchoices: [Rock, Paper, Scissors]\n---\nDealt like cards.\n";

    fn tool_with(files: &[(&str, &str)]) -> (tempfile::TempDir, RandomPickTool) {
        let d = tempfile::tempdir().unwrap();
        for (name, raw) in files {
            std::fs::write(d.path().join(name), raw).unwrap();
        }
        let tool = RandomPickTool::new(d.path().to_path_buf());
        (d, tool)
    }

    #[test]
    fn the_description_lists_presets_with_their_bodies() {
        let (_d, tool) = tool_with(&[
            ("hand.md", HAND),
            ("coin.md", "---\nchoices: [Heads, Tails]\n---\n"),
        ]);
        let desc = &tool.spec().description;
        assert!(
            desc.contains("- `coin`: 2 choice(s), repeats allowed"),
            "{desc}"
        );
        assert!(desc.contains("- `hand`: 3 choice(s), unique"), "{desc}");
        assert!(desc.contains("Dealt like cards."), "{desc}");
        let (_d, empty) = tool_with(&[]);
        assert!(empty.spec().description.contains("(none yet)"));
    }

    #[tokio::test]
    async fn a_unique_preset_deals_distinct_choices() {
        let (_d, tool) = tool_with(&[("hand.md", HAND)]);
        let out = tool
            .execute(&json!({"preset": "Hand", "count": 3}))
            .await
            .unwrap();
        assert!(
            out.starts_with("Drew 3 from preset 'hand', without repeats:"),
            "{out}"
        );
        for card in ["Rock", "Paper", "Scissors"] {
            assert_eq!(out.matches(card).count(), 1, "{out}");
        }
        let err = tool
            .execute(&json!({"preset": "hand", "count": 4}))
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("at most once"), "{err}");
    }

    #[tokio::test]
    async fn custom_choices_and_dice_totals() {
        let (_d, tool) = tool_with(&[]);
        let out = tool
            .execute(&json!({"choices": ["3", "3"], "count": 4}))
            .await
            .unwrap();
        assert!(out.ends_with("Total: 12"), "{out}");
        let out = tool
            .execute(&json!({"choices": ["ramen", "curry"], "unique": true, "count": 2}))
            .await
            .unwrap();
        assert!(out.contains("ramen") && out.contains("curry"), "{out}");
        assert!(!out.contains("Total"), "{out}");
    }

    /// A hundred 19-digit picks would overflow an `i64` total; the sum is
    /// taken wide enough that it cannot.
    #[tokio::test]
    async fn a_huge_numeric_total_does_not_overflow() {
        let (_d, tool) = tool_with(&[]);
        let big = i64::MAX.to_string();
        let out = tool
            .execute(&json!({"choices": [big, big], "count": 2}))
            .await
            .unwrap();
        let expected = (i64::MAX as i128) * 2;
        assert!(out.ends_with(&format!("Total: {expected}")), "{out}");
    }

    /// A preset written with `random_config` is in the description the
    /// model is offered on the very next turn, and a broken one is refused.
    #[tokio::test]
    async fn a_written_preset_is_listed_at_once() {
        let (_d, root, ws) = crate::tools::config_tools::test_workspace();
        let config = Config::for_test();
        let set = Arc::new(ToolSet::new(Vec::new(), Vec::new(), &config));
        set.register_tool(Box::new(RandomPickTool::new(root.join("random"))))
            .await;
        let edit = ConfigTool::new(
            ConfigDir::Random,
            root.clone(),
            config,
            ws,
            None,
            Arc::downgrade(&set),
        );
        let offered = || async {
            set.specs_filtered(|_| true)
                .await
                .into_iter()
                .find(|s| s.name == RANDOM_PICK_TOOL_NAME)
                .unwrap()
                .description
                .to_string()
        };
        assert!(offered().await.contains("(none yet)"));
        edit.execute(&json!({"action": "write", "name": "hand", "content": HAND}))
            .await
            .unwrap();
        assert!(offered().await.contains("- `hand`: 3 choice(s)"));
        assert!(
            edit.execute(
                &json!({"action": "write", "name": "bad", "content": "---\nchoices: []\n---\n"})
            )
            .await
            .is_err()
        );
        assert!(!root.join("random/bad.md").exists());
        assert!(
            edit.execute(&json!({"action": "set_enabled", "name": "hand", "enabled": false}))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn bad_calls_are_refused() {
        let (_d, tool) = tool_with(&[("hand.md", HAND)]);
        for input in [
            json!({}),
            json!({"preset": "hand", "choices": ["a"]}),
            json!({"preset": "hand", "unique": false}),
            json!({"preset": "runes"}),
            json!({"choices": []}),
            json!({"choices": ["a"], "count": 0}),
            json!({"choices": ["a"], "count": MAX_COUNT + 1}),
            json!({"choices": "a"}),
        ] {
            assert!(tool.execute(&input).await.is_err(), "{input} was accepted");
        }
    }

    /// Past `MAX_LISTED` the description keeps the first 32 and names the rest
    /// as a count, so a growing workspace cannot bloat every turn's spec.
    #[test]
    fn the_listing_truncates_past_the_cap() {
        let files: Vec<(String, String)> = (0..(MAX_LISTED + 3))
            .map(|i| (format!("p{i:02}.md"), HAND.to_string()))
            .collect();
        let refs: Vec<(&str, &str)> = files
            .iter()
            .map(|(n, c)| (n.as_str(), c.as_str()))
            .collect();
        let (_d, tool) = tool_with(&refs);
        let desc = tool.spec().description.to_string();
        assert!(desc.contains("- `p00`:"), "{desc}");
        assert!(
            desc.contains(&format!("- `p{:02}`:", MAX_LISTED - 1)),
            "{desc}"
        );
        assert!(
            !desc.contains(&format!("- `p{:02}`:", MAX_LISTED)),
            "preset {MAX_LISTED} should not be listed: {desc}"
        );
        assert!(
            desc.contains("... and 3 more") || desc.contains("\u{2026} and 3 more"),
            "{desc}"
        );
    }
}
