//! The `init` subcommand: seed a workspace with the files the agent reads.
//!
//! The read side of a workspace is spread across several modules — [`crate::workspace`]
//! for the root Markdown files, [`crate::periodic_log`] for the memory tree,
//! [`crate::agents`] and [`crate::heartbeat_config`] for the two definition
//! directories, and [`crate::config`] for the `.sapphire-agent/` layer. This module is the one place that writes them, so [`TEMPLATES`] doubles as the
//! inventory of what a workspace is made of.
//!
//! Seeding never overwrites. A workspace that already has a file keeps it,
//! which makes `init` safe to re-run against a workspace that has grown since
//! and lets a new file added to the list reach existing workspaces.

use anyhow::{Context as _, Result};
use std::path::{Path, PathBuf};

/// Workspace-relative destination -> template body.
///
/// Compiled in rather than read from disk so a released binary can seed a
/// workspace with no support files beside it.
const TEMPLATES: &[(&str, &str)] = &[
    (
        "AGENTS.md",
        include_str!("../templates/workspace/AGENTS.md"),
    ),
    ("SOUL.md", include_str!("../templates/workspace/SOUL.md")),
    (
        "IDENTITY.md",
        include_str!("../templates/workspace/IDENTITY.md"),
    ),
    ("USER.md", include_str!("../templates/workspace/USER.md")),
    ("TOOLS.md", include_str!("../templates/workspace/TOOLS.md")),
    (
        "BOOTSTRAP.md",
        include_str!("../templates/workspace/BOOTSTRAP.md"),
    ),
    (
        "CHARACTER.md",
        include_str!("../templates/workspace/CHARACTER.md"),
    ),
    (
        "memory/default/MEMORY.md",
        include_str!("../templates/workspace/MEMORY.md"),
    ),
    (
        ".sapphire-agent/config.toml",
        include_str!("../templates/workspace/config.toml"),
    ),
    (
        "agents/example-reviewer.md",
        include_str!("../templates/workspace/example-reviewer.md"),
    ),
    (
        "heartbeat/example-morning.md",
        include_str!("../templates/workspace/example-morning.md"),
    ),
    (
        "autonomous/example-autonomous.md",
        include_str!("../templates/workspace/example-autonomous.md"),
    ),
    (
        "timer/pomodoro.md",
        include_str!("../templates/workspace/timer-pomodoro.md"),
    ),
    (
        "random/coin.md",
        include_str!("../templates/workspace/random-coin.md"),
    ),
    (
        "random/dice.md",
        include_str!("../templates/workspace/random-dice.md"),
    ),
    (
        "random/tarot.md",
        include_str!("../templates/workspace/random-tarot.md"),
    ),
];

/// Directories created empty. The periodic-log writers fill them at their own
/// cadence, but an operator reading a fresh workspace should be able to see
/// the shape of the memory tree before anything has been written into it.
const EMPTY_DIRS: &[&str] = &[
    "memory/default/daily",
    "memory/default/weekly",
    "memory/default/monthly",
    "memory/default/yearly",
];

/// What one `init` run did. Paths are workspace-relative, `/`-separated.
#[derive(Debug, Default, PartialEq)]
pub struct SeedReport {
    pub created: Vec<String>,
    pub skipped: Vec<String>,
}

/// Create every workspace file that is missing under `root`, leaving every
/// existing one untouched.
///
/// `BOOTSTRAP.md` is the one exception: it is seeded only into a workspace
/// that has no `IDENTITY.md` yet. The first conversation deletes it when it
/// is done, and re-running `init` must not bring it back to introduce the
/// default character to an agent that already knows who it is.
pub fn seed_workspace(root: &Path) -> Result<SeedReport> {
    let mut report = SeedReport::default();
    let has_identity = root.join("IDENTITY.md").exists();

    for (rel, body) in TEMPLATES {
        let path = root.join(rel);
        if path.exists() || (*rel == "BOOTSTRAP.md" && has_identity) {
            report.skipped.push((*rel).to_string());
            continue;
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("failed to create {}", parent.display()))?;
        }
        std::fs::write(&path, body)
            .with_context(|| format!("failed to write {}", path.display()))?;
        report.created.push((*rel).to_string());
    }

    for rel in EMPTY_DIRS {
        let path = root.join(rel);
        std::fs::create_dir_all(&path)
            .with_context(|| format!("failed to create {}", path.display()))?;
    }

    Ok(report)
}

/// The host-local TOML `init` prints for the operator to paste. This command
/// deliberately writes no file outside the workspace — credentials and machine
/// paths are the host's to place — so the snippet is the whole handover.
pub fn host_config_snippet(workspace_dir: &Path) -> String {
    // Through `toml::Value` rather than `format!("{:?}")` so a Windows path's
    // backslashes are escaped the way TOML wants them, not the way Rust's
    // debug formatter happens to.
    let dir = toml::Value::String(workspace_dir.display().to_string());
    format!(
        "# Host-local configuration for sapphire-agent.\n\
         #\n\
         # What the workspace may not carry: API keys and other credentials,\n\
         # and where the workspace itself is. Everything else can live in the\n\
         # workspace's .sapphire-agent/config.toml (see config.example.toml).\n\
         \n\
         workspace_dir = {dir}\n\
         \n\
         [anthropic]\n\
         api_key = \"sk-ant-...\"\n"
    )
}

/// Seed the workspace at `path` (default: the current directory), then tell the
/// operator what happened and what is still theirs to write.
pub fn run(path: Option<PathBuf>) -> Result<()> {
    let target = path.unwrap_or_else(|| PathBuf::from("."));
    if !target.exists() {
        std::fs::create_dir_all(&target)
            .with_context(|| format!("failed to create {}", target.display()))?;
    }
    // `absolute` rather than `canonicalize`: the path is going into a config
    // file a human will read and edit, and canonicalize hands back Windows'
    // `\?\C:\...` verbatim form.
    let root = std::path::absolute(&target)
        .with_context(|| format!("failed to resolve {}", target.display()))?;

    let report = seed_workspace(&root)?;

    println!("Workspace: {}", root.display());
    for rel in &report.created {
        println!("  created  {rel}");
    }
    for rel in &report.skipped {
        println!("  kept     {rel}");
    }
    if report.created.is_empty() {
        println!("  (everything was already there)");
    }

    if report.created.iter().any(|r| r == "BOOTSTRAP.md") {
        println!();
        println!("BOOTSTRAP.md drives the first conversation: the default character");
        println!("introduces herself and asks whether to keep her or make a new one,");
        println!("writes the answer into IDENTITY.md and SOUL.md, then deletes the file.");
        println!("The other templates are yours to fill in.");
    }

    println!();
    println!("`init` does not write the host-local config — it holds credentials");
    println!("and machine paths. Put this at");
    println!("{}", crate::config::Config::default_path().display());
    println!("(or pass --config), then run `sapphire-agent verify`:");
    println!();
    print!("{}", host_config_snippet(&root));

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every file the agent's readers look for, plus the two example
    /// definitions. If a reader learns a new filename, this list is where
    /// the scaffolder finds out about it.
    const EXPECTED_FILES: &[&str] = &[
        "AGENTS.md",
        "SOUL.md",
        "IDENTITY.md",
        "USER.md",
        "TOOLS.md",
        "BOOTSTRAP.md",
        "CHARACTER.md",
        "memory/default/MEMORY.md",
        ".sapphire-agent/config.toml",
        "agents/example-reviewer.md",
        "heartbeat/example-morning.md",
        "autonomous/example-autonomous.md",
        "timer/pomodoro.md",
        "random/coin.md",
        "random/dice.md",
        "random/tarot.md",
    ];

    /// The shipped preset is one the timer can start.
    #[test]
    fn the_pomodoro_preset_parses() {
        let body = TEMPLATES
            .iter()
            .find(|(rel, _)| *rel == "timer/pomodoro.md")
            .map(|(_, body)| *body)
            .expect("timer/pomodoro.md is shipped");
        let preset = crate::timer_config::parse_definition("pomodoro", body).unwrap();
        assert_eq!(preset.cycles, 4);
        assert_eq!(preset.steps.len(), 2);
    }

    /// The shipped random presets are ones `random_pick` can draw from,
    /// tarot as 22 cards in two orientations, dealt without repeats.
    #[test]
    fn the_random_presets_parse() {
        let parse = |name: &str| {
            let rel = format!("random/{name}.md");
            let body = TEMPLATES
                .iter()
                .find(|(r, _)| *r == rel)
                .map(|(_, body)| *body)
                .unwrap_or_else(|| panic!("{rel} is shipped"));
            crate::random_config::parse_definition(name, body).unwrap()
        };
        let coin = parse("coin");
        assert_eq!(coin.pool.choices.len(), 2);
        assert!(!coin.pool.unique);
        let dice = parse("dice");
        assert_eq!(dice.pool.choices, vec!["1", "2", "3", "4", "5", "6"]);
        assert!(!dice.pool.unique);
        let tarot = parse("tarot");
        assert_eq!(tarot.pool.choices.len(), 22);
        assert_eq!(tarot.pool.variants, vec!["Upright", "Reversed"]);
        assert!(tarot.pool.unique);
    }

    #[test]
    fn a_fresh_directory_gets_every_workspace_file() {
        let d = tempfile::tempdir().unwrap();

        let report = seed_workspace(d.path()).unwrap();

        for rel in EXPECTED_FILES {
            assert!(
                d.path().join(rel).is_file(),
                "{rel} was not created; created = {:?}",
                report.created
            );
        }
        assert!(report.skipped.is_empty());
    }

    /// The first conversation's steps live only in BOOTSTRAP.md's prose; a
    /// rewrite that drops one would go unnoticed. Cheap check that each file
    /// the ritual reads or writes is still named, and the fallback too.
    #[test]
    fn the_bootstrap_names_every_file_its_ritual_touches() {
        let body = TEMPLATES
            .iter()
            .find(|(rel, _)| *rel == "BOOTSTRAP.md")
            .map(|(_, body)| *body)
            .unwrap();
        for name in ["CHARACTER.md", "IDENTITY.md", "SOUL.md", "USER.md"] {
            assert!(body.contains(name), "BOOTSTRAP.md never mentions {name}");
        }
        assert!(
            body.contains("no `CHARACTER.md`"),
            "BOOTSTRAP.md must say what to do without CHARACTER.md"
        );
        assert!(
            body.contains("Drop her voice"),
            "a new character must not be named in the suggested one's voice"
        );
        assert!(
            body.contains("when you start a conversation"),
            "the language directive must not override the language the user writes in"
        );
    }

    #[test]
    fn a_workspace_with_an_identity_gets_no_bootstrap() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("IDENTITY.md"), "- **Name:** Kit\n").unwrap();

        let report = seed_workspace(d.path()).unwrap();

        assert!(!d.path().join("BOOTSTRAP.md").exists());
        assert!(report.skipped.iter().any(|r| r == "BOOTSTRAP.md"));
        assert!(!report.created.iter().any(|r| r == "BOOTSTRAP.md"));
    }

    #[test]
    fn a_finished_bootstrap_does_not_come_back() {
        let d = tempfile::tempdir().unwrap();
        seed_workspace(d.path()).unwrap();
        std::fs::remove_file(d.path().join("BOOTSTRAP.md")).unwrap();

        seed_workspace(d.path()).unwrap();

        assert!(!d.path().join("BOOTSTRAP.md").exists());
    }

    /// Seeding is how a *new* file reaches an *old* workspace, so `init` has
    /// to be safe to re-run. Anything the user has since made their own must
    /// survive it untouched.
    #[test]
    fn a_second_run_keeps_what_the_user_wrote_and_reports_it_as_skipped() {
        let d = tempfile::tempdir().unwrap();
        seed_workspace(d.path()).unwrap();
        let soul = d.path().join("SOUL.md");
        std::fs::write(&soul, "# SOUL.md\n\nMine now.\n").unwrap();

        let report = seed_workspace(d.path()).unwrap();

        assert!(report.created.is_empty(), "created = {:?}", report.created);
        assert_eq!(report.skipped.len(), EXPECTED_FILES.len());
        assert_eq!(
            std::fs::read_to_string(&soul).unwrap(),
            "# SOUL.md\n\nMine now.\n"
        );
    }

    /// True of a `# key = value` or `# [table]` line — a setting the template
    /// documents by commenting out — and false of the prose around them.
    fn is_setting_line(s: &str) -> bool {
        if s.starts_with('[') && s.ends_with(']') {
            return true;
        }
        match s.split_once(" = ") {
            Some((key, _)) => {
                !key.is_empty()
                    && key
                        .chars()
                        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
            }
            None => false,
        }
    }

    fn uncomment_settings(raw: &str) -> String {
        raw.lines()
            .map(|line| match line.trim_start().strip_prefix("# ") {
                Some(rest) if is_setting_line(rest) => rest.to_string(),
                _ => line.to_string(),
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// The template tells the operator which settings this layer may set, and
    /// the credential filter decides. A key documented here but refused there
    /// would be silently dropped with a startup warning — so the template is
    /// checked against the filter rather than against a copy of it.
    #[test]
    fn every_setting_the_workspace_config_documents_is_one_that_layer_may_set() {
        let d = tempfile::tempdir().unwrap();
        seed_workspace(d.path()).unwrap();
        let raw = std::fs::read_to_string(d.path().join(".sapphire-agent/config.toml")).unwrap();

        let doc: toml::Value = toml::from_str(&uncomment_settings(&raw))
            .expect("the template's documented settings should parse as TOML");
        let (_, rejected) = crate::config_layer::filter_allowed(doc);

        assert!(
            rejected.is_empty(),
            "the workspace layer may not set: {rejected:?}"
        );
    }

    /// The two example definitions are the only documentation of their file
    /// format that a fresh workspace carries. If the loaders stop accepting
    /// them, the examples teach a shape that no longer works.
    #[test]
    fn the_example_definitions_load_through_the_parsers_that_read_them() {
        let d = tempfile::tempdir().unwrap();
        seed_workspace(d.path()).unwrap();

        let agents = crate::agents::load_agents_dir(&d.path().join("agents"));
        assert_eq!(agents.len(), 1, "the example subagent should load");
        assert!(!agents[0].description.is_empty());

        let tasks = crate::heartbeat_config::load_heartbeat_dir(&d.path().join("heartbeat"));
        assert_eq!(tasks.len(), 1, "the example heartbeat task should load");
        assert!(
            tasks[0].parsed_schedule().is_some(),
            "its cron should parse"
        );
        assert!(
            !tasks[0].meta.enabled,
            "a seeded example must not fire on its own"
        );
    }

    /// Seeding a file the prompt builder does not read would be busywork, and
    /// a heading it reads from a file we do not seed is a gap. This asserts
    /// the two lists agree. `CHARACTER.md` is the one seeded file the prompt
    /// does not read: it is a suggestion, which the first conversation reads
    /// with `file_read`.
    #[tokio::test]
    async fn every_seeded_file_reaches_the_system_prompt() {
        let d = tempfile::tempdir().unwrap();
        seed_workspace(d.path()).unwrap();
        let digest = toml::from_str("").unwrap();

        let ws = crate::workspace::Workspace::new(d.path().to_path_buf(), digest);
        let prompt = ws
            .build_system_prompt(
                None,
                4,
                &[crate::config::NamespaceInfo::new("default")],
                None,
                None,
                None,
                false,
            )
            .await;

        for heading in [
            "# Agent Instructions",
            "# Soul",
            "# Identity",
            "# User",
            "# Tools",
            "# Bootstrap",
            "# Memory",
        ] {
            assert!(prompt.contains(heading), "prompt is missing {heading}");
        }
    }

    /// The snippet is the one thing `init` hands over for a file it refuses to
    /// write itself. If it does not parse, or does not point at the workspace
    /// just created, it is worse than printing nothing.
    #[test]
    fn the_host_config_snippet_parses_and_points_at_the_new_workspace() {
        let d = tempfile::tempdir().unwrap();

        let snippet = host_config_snippet(d.path());

        let doc: toml::Value = toml::from_str(&snippet).expect("the snippet should parse as TOML");
        let dir = doc
            .get("workspace_dir")
            .and_then(|v| v.as_str())
            .expect("the snippet should set workspace_dir");
        assert_eq!(std::path::Path::new(dir), d.path());
        assert!(
            doc.get("anthropic")
                .and_then(|a| a.get("api_key"))
                .is_some(),
            "the snippet should carry the api_key the workspace layer may not set"
        );
    }
}
