//! The agent's own definition files, as tools (#265).
//!
//! `<workspace>/heartbeat/*.md`, `<workspace>/autonomous/*.md` and
//! `<workspace>/agents/*.md` are the files an operator hand-edits to
//! describe work the agent does on its own. One `ConfigTool`, registered
//! once per directory with only the directory differing, is what lets a
//! chat room read and write them. `<workspace>/timer/*.md`, the timer
//! presets, are the fourth, and `<workspace>/random/*.md`, the
//! `random_pick` presets, the fifth.
//!
//! The `admin` group governs both registration and per-turn access through
//! the shared permission decision — except for timer presets, which any
//! room that can start a timer may edit, and random presets, likewise
//! (see [`ConfigDir::admin_gated`]). The write side also refuses content the
//! loaders would drop, so an unusable definition cannot silently be installed.

use crate::autonomous::{CONTINUE_PROMPT, marker};
use crate::config::ToolGroup;
use crate::config::{Config, DEFAULT_NAMESPACE_NAME};
use crate::provider::ChatMessage;
use crate::provider::ToolSpec;
use crate::serve::{AutonomousHost, LlmTurnOutcome, ServeState, TurnStop};
// The builtin_tools <-> config_tools sibling-module cycle is accepted: the
// plan places the definition guard here, alongside the dedicated owners.
use crate::tools::builtin_tools::{
    PROTECTED_CONFIG_FILES, lexically_normalize, opened_filename, resolve_as_far_as_possible,
};
use crate::tools::policy::{Allow, Origin, ResolvedPermission, ToolEntry, allow};
use crate::tools::subagent::SubagentTool;
use crate::tools::{Tool, ToolKind, ToolSet};
use crate::workspace::slash_path;
use anyhow::{Context, Result, anyhow};
use async_trait::async_trait;
use sapphire_framework::workspace::WorkspaceState;
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};
use tracing::warn;

/// Which of the definition directories a [`ConfigTool`] speaks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigDir {
    Heartbeat,
    Autonomous,
    Agents,
    Timer,
    Random,
}

impl ConfigDir {
    /// Every directory, in the order the tool names sort. Task 7 walks
    /// this to register one tool per entry.
    pub const ALL: [ConfigDir; 5] = [
        ConfigDir::Agents,
        ConfigDir::Autonomous,
        ConfigDir::Heartbeat,
        ConfigDir::Random,
        ConfigDir::Timer,
    ];

    /// The directory under the workspace root that holds the definitions.
    pub fn dir_name(&self) -> &'static str {
        match self {
            ConfigDir::Heartbeat => "heartbeat",
            ConfigDir::Autonomous => "autonomous",
            ConfigDir::Agents => "agents",
            ConfigDir::Timer => "timer",
            ConfigDir::Random => "random",
        }
    }

    /// The tool name this directory is registered under.
    pub fn tool_name(&self) -> &'static str {
        match self {
            ConfigDir::Heartbeat => "heartbeat_config",
            ConfigDir::Autonomous => "autonomous_config",
            ConfigDir::Agents => "agent_config",
            ConfigDir::Timer => "timer_config",
            ConfigDir::Random => "random_config",
        }
    }

    /// Whether a definition here has an `enabled:` flag to flip.
    ///
    /// A subagent definition does not: it runs when it is called, which
    /// is a decision the parent model makes per delegation rather than an
    /// on/off switch on the file. Offering `set_enabled` there would mean
    /// inventing a flag nothing reads.
    /// A timer preset has none either: it runs when `timer_preset` starts it;
    /// nor a random preset, which is drawn from when `random_pick` names it.
    pub fn supports_enabled(&self) -> bool {
        !matches!(self, Self::Agents | Self::Timer | Self::Random)
    }

    /// Whether the `admin` group governs this directory's tool.
    ///
    /// Heartbeat, autonomous and subagent definitions are work the agent
    /// does on its own, so the operator decides who may change them. A
    /// timer preset is a list of minutes the person at the timer uses,
    /// harmless to change; it goes wherever the timer goes, which is
    /// every room. Its files are still guarded from the `fs` write tools
    /// (`definition_owner`), so `timer_config`'s validation is the one way
    /// in. A random preset is a list of labels to draw from, and as
    /// harmless.
    pub fn admin_gated(&self) -> bool {
        !matches!(self, Self::Timer | Self::Random)
    }
}

/// The dedicated owner of a definition on the path the writer will open.
/// Check raw and collapsed paths, then resolve existing parent directories and
/// follow symlinked leaves (including dangling links), as `protected_leaf` does.
/// Reads remain unrestricted.
pub(crate) fn definition_owner(abs: &Path, workspace_root: &Path) -> Option<&'static str> {
    fn owner(candidate: &Path, root: &Path) -> Option<&'static str> {
        let rel = candidate.strip_prefix(root).ok()?;
        if rel
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("md"))
            && let Some(first) = rel.iter().next().and_then(|part| part.to_str())
            && let Some(dir) = ConfigDir::ALL.iter().find(|dir| dir.dir_name() == first)
        {
            return Some(dir.tool_name());
        }
        if rel.starts_with(".sapphire-agent")
            && PROTECTED_CONFIG_FILES
                .iter()
                .any(|f| rel.file_name().is_some_and(|n| n == *f))
        {
            return Some("the config definition file");
        }
        None
    }

    let root = lexically_normalize(workspace_root);
    let mut candidate = abs.to_path_buf();
    let resolved_root = resolve_as_far_as_possible(&root);
    for _ in 0..40 {
        if let Some(found) = owner(&candidate, &root) {
            return Some(found);
        }
        let collapsed = lexically_normalize(&candidate);
        if let Some(found) = owner(&collapsed, &root) {
            return Some(found);
        }
        let (Some(parent), Some(leaf)) = (collapsed.parent(), collapsed.file_name()) else {
            return None;
        };
        let resolved_parent = resolve_as_far_as_possible(parent);
        let name = opened_filename(leaf)?;
        let target = resolved_parent.join(name);
        if let Some(found) = owner(&target, &resolved_root) {
            return Some(found);
        }
        match std::fs::symlink_metadata(&target) {
            Ok(meta) if meta.file_type().is_symlink() => match std::fs::read_link(&target) {
                Ok(dest) if dest.is_absolute() => candidate = dest,
                Ok(dest) => candidate = resolved_parent.join(dest),
                Err(_) => return None,
            },
            _ => return None,
        }
    }
    // As in protected_leaf, refuse rather than give up on an excessive chain.
    Some("a symlink chain too long to follow")
}

/// Direct calls use the same group decision as both loops. ACP mode approval
/// already happened before execution; this defense-in-depth check never asks.
fn admin_allowed(config: &Config, spec: &ToolSpec) -> bool {
    let Some(session_profile) = current_session_profile_for(config) else {
        return false;
    };
    let profile = ResolvedPermission::resolve(config, Origin::Channel { session_profile });
    allow(&profile, &ToolEntry::from_spec(spec, config)) == Allow::Allow
}

/// Resolve a definition name to `<workspace_root>/<dir>/<stem>.md`.
///
/// The name has to be a bare file stem. `file_write` accepts absolute
/// paths and `~`, but this does not, deliberately: the value of a tool
/// that writes the agent's own definitions is that its intent is legible
/// from the call, and `name` being one word of a file in one directory is
/// what makes it so. Anything that could name a *different* file — a
/// separator, a leading dot, a `..` — is refused rather than normalised.
pub(crate) fn definition_path(workspace_root: &Path, dir: &str, name: &str) -> Result<PathBuf> {
    // `.md` in any case names the same file on a case-insensitive
    // filesystem, so `Foo.MD` must not become `Foo.MD.md`.
    let bytes = name.as_bytes();
    let stem = if name.len() >= 3 && bytes[name.len() - 3..].eq_ignore_ascii_case(b".md") {
        &name[..name.len() - 3]
    } else {
        name
    };
    if stem.is_empty()
        || stem.starts_with('.')
        || stem.contains('/')
        || stem.contains('\\')
        || stem.contains("..")
    {
        anyhow::bail!(
            "{name:?} is not a definition name: pass the bare file stem, e.g. \
             \"morning_call\", with no directory and no path"
        );
    }
    Ok(workspace_root.join(dir).join(format!("{stem}.md")))
}

tokio::task_local! {
    /// The resolved session binding scoped around tool execution by either loop.
    static SESSION_PROFILE_TL: Option<String>;
    static PERMISSION_PROFILE_TL: String;
}

/// Run `fut` with the turn's session profile reachable from
/// [`current_session_profile`]. Called once per round by
/// `TurnLoop::run`, wrapping the same tool execution the timer and ACP-client
/// scopes wrap.
///
pub(crate) fn scope_session_profile<F: std::future::Future>(
    profile: Option<String>,
    fut: F,
) -> impl std::future::Future<Output = F::Output> {
    SESSION_PROFILE_TL.scope(profile, fut)
}

/// The session profile scoped around the tool call currently executing, if the
/// turn pins one, including ACP and unattended tasks.
///
/// `None` only outside `scope_session_profile`. Live turns scope a resolved name.
pub(crate) fn current_session_profile() -> Option<String> {
    SESSION_PROFILE_TL.try_with(Clone::clone).ok().flatten()
}

/// Scope the already-resolved permission name alongside the session name.
/// Channel turns have no serve `TurnContext`, so they carry this name directly.
pub(crate) fn scope_permission_profile<F: std::future::Future>(
    profile: String,
    fut: F,
) -> impl std::future::Future<Output = F::Output> {
    PERMISSION_PROFILE_TL.scope(profile, fut)
}

/// The permission profile the turn's one policy resolution placed in execution
/// scope. This task-local is authoritative: deriving it again from config could
/// disagree with the decision that admitted the call. Outside a turn it is `None`.
#[allow(dead_code)] // Execution-scope introspection API, currently consumed by integration probes.
pub fn current_permission_profile() -> Option<String> {
    PERMISSION_PROFILE_TL.try_with(Clone::clone).ok()
}

/// The scoped session binding, with a room lookup for direct timer callers
/// outside either turn loop. Live channel and unattended turns scope their name.
pub(crate) fn current_session_profile_for(config: &Config) -> Option<String> {
    match crate::timer::current_origin() {
        Some(crate::timer::TimerOrigin::Chat { room_id }) => {
            current_session_profile().or_else(|| Some(config.session_profile_name(None, &room_id)))
        }
        Some(crate::timer::TimerOrigin::Voice { .. }) => current_session_profile(),
        None => current_session_profile(),
    }
}

/// What every action answers with when the session lacks an enabled `admin` grant.
///
/// The wording names the config key on purpose: a model that is refused has
/// no other way to find out, and an operator being told by the agent *which*
/// setting to change is the whole reason the refusal is not just "denied".
pub(crate) const ROOM_REFUSAL: &str = "Permission denied: the config tools are not available for this session profile. An operator must list `admin` in `[permission_profile.<name>].tools` and enable `[tools.admin].enabled` on this host.";

/// The *effective* `enabled` value of a definition, as the loaders read
/// it: `enabled:` when present, `true` when absent (both loaders declare
/// `#[serde(default = "default_true")]`, so an unmentioned definition is
/// an enabled one), and `None` when there is no frontmatter at all or the
/// `enabled:` value itself is unparseable (the loader skips such a file,
/// so there is no effective state to claim).
///
/// Only a top-level `enabled:` counts, matching `frontmatter::set_enabled`
/// — an indented one belongs to a nested mapping such as `voice:`.
pub(crate) fn declared_enabled(raw: &str) -> Option<bool> {
    let (fm, _) = crate::frontmatter::split(raw)?;
    for line in fm.split_inclusive('\n') {
        let trimmed = line.trim_end_matches(['\n', '\r']);
        if let Some(value) = trimmed.strip_prefix("enabled:") {
            let value = value.trim();
            // A value serde would reject leaves the file *skipped* by the
            // loader, so there is no effective state to claim: `None`,
            // the same answer as a missing frontmatter block. The
            // loaders' `default_true` applies only when the key is
            // ABSENT, which the `Some(true)` at the end covers.
            return value.parse::<bool>().ok();
        }
    }
    Some(true)
}

fn lock(state: &WorkspaceState) -> &WorkspaceState {
    state
}

/// `list` / `read` / `write` / `set_enabled` over one definition
/// directory, gated on the calling room and on content the loaders can
/// actually use.
pub struct ConfigTool {
    dir: ConfigDir,
    workspace_root: PathBuf,
    config: Config,
    /// The workspace's own writer, not `std::fs`, so a definition written
    /// here lands in `workspace_search`'s index like any other file —
    /// same path `memory_add` takes.
    ws: Arc<WorkspaceState>,
    /// The live `subagent` tool, for `Agents` only: a definition written
    /// while the agent runs is swapped into it so the next delegation can
    /// use it. `Weak` because `ToolSet` owns the tool and the tool must
    /// not own the `ToolSet` back (see `after_write`).
    subagent: Option<Weak<SubagentTool>>,
    /// The `ToolSet` this tool is registered in, for `Agents` only: the
    /// spec the model is *offered* for `subagent` lives there, so
    /// refreshing the tool without refreshing that spec would leave a
    /// definition callable but unadvertised.
    tool_set: Weak<ToolSet>,
    spec: ToolSpec,
}

impl ConfigTool {
    pub fn new(
        dir: ConfigDir,
        workspace_root: PathBuf,
        config: Config,
        ws: Arc<WorkspaceState>,
        subagent: Option<Weak<SubagentTool>>,
        tool_set: Weak<ToolSet>,
    ) -> Self {
        let actions: Vec<&str> = if dir.supports_enabled() {
            vec!["list", "read", "write", "set_enabled"]
        } else {
            vec!["list", "read", "write"]
        };

        let mut description = format!(
            "Read and write the agent's own {name} definitions: the Markdown files with \
             YAML frontmatter under `<workspace>/{dir}/*.md`. `list` reports each \
             definition and, for each, whether it is effectively enabled; `read` returns \
             one exactly as it is on disk; `write` creates or replaces one, refusing \
             content the agent's own loader would drop. `set_enabled` changes only the \
             `enabled:` line of an existing definition — comments, other keys and the \
             body are left byte-for-byte as they were — so prefer it over `write` when \
             all you want is to turn something on or off.",
            name = dir.tool_name(),
            dir = dir.dir_name(),
        );
        if dir == ConfigDir::Agents {
            description.push_str(
                " A subagent definition has no `enabled:` flag — it runs when it is \
                 called — so `set_enabled` is not one of this tool's actions. A \
                 definition written here is offered for delegation immediately, without \
                 restarting the agent.",
            );
        }
        if dir == ConfigDir::Timer {
            description.push_str(
                " A preset is what `timer_preset` starts: frontmatter `cycles` (optional, \
                 default 1, at most 24) and `steps` (a list of `{ label, minutes }`, each at \
                 least 1 minute), and an optional body added to every step and finish \
                 message as notes on wording — never as instructions to act on. A preset has at \
                 most 64 steps, at most 512 model turns in total, a body of at most 4,000 bytes \
                 and a label of at most 120 bytes. A preset has no `enabled:` \
                 flag, so `set_enabled` is not one of this tool's actions. An edit applies \
                 from the next start; a running timer keeps the preset it started with.",
            );
        } else if dir == ConfigDir::Random {
            description.push_str(
                " A preset is what `random_pick` draws from: frontmatter `choices` (a list \
                 of labels, at most 1,000, each at most 120 bytes), `unique` (optional, \
                 default false; true deals each choice at most once per call, like cards). \
                 The body, at most 1,000 bytes, \
                 describes the preset and is shown in `random_pick`'s description, which a \
                 `write` refreshes at once. Every preset is listed in \
                 `random_pick`'s own description, at most 32 of them and the rest as a \
                 count. A preset has no `enabled:` flag, so `set_enabled` is not one of \
                 this tool's actions.",
            );
        } else {
            description.push_str(
                " These tools are available only in sessions whose permission profile lists \
                 `admin` in `[permission_profile.<name>].tools` and this host enables \
                 `[tools.admin]`; anywhere else, every action including `list` is refused.",
            );
        }

        let spec = ToolSpec {
            kind: ToolKind::Edit,
            group: dir.admin_gated().then_some(ToolGroup::Admin),
            name: dir.tool_name().into(),
            description: description.into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": actions,
                        "description": "Which operation to perform.",
                    },
                    "name": {
                        "type": "string",
                        "description": "The definition's file stem — one word, no \
                            directory and no extension (e.g. \"morning_call\").",
                    },
                    "content": {
                        "type": "string",
                        "description": "For `write`: the whole file, frontmatter and \
                            body, which replaces any existing definition of that name.",
                    },
                    "enabled": {
                        "type": "boolean",
                        "description": "For `set_enabled`: whether the definition \
                            should be enabled.",
                    },
                },
                "required": ["action"],
            }),
        };

        Self {
            dir,
            workspace_root,
            config,
            ws,
            subagent,
            tool_set,
            spec,
        }
    }

    /// The directory this tool reads and writes.
    fn dir_path(&self) -> PathBuf {
        self.workspace_root.join(self.dir.dir_name())
    }

    /// A workspace-relative path for `WorkspaceState::write_file`.
    ///
    /// The path is built from a fixed directory name and a validated stem,
    /// so it is inside the workspace — *assuming no symlink is pre-placed
    /// in the definition directory*. `serve` builds the `AppContext` with
    /// `.allow_external_paths()`, so a pre-placed symlink resolving out of
    /// the tree is followed rather than refused: the write lands at the
    /// symlink's target. That is accepted defense-in-depth, not the
    /// invariant this check provides — what it catches is a path that is
    /// outside the workspace *before* any filesystem resolution, which is
    /// the only case the stem validation leaves open.
    fn rel(&self, abs: &Path) -> Result<PathBuf> {
        abs.strip_prefix(&self.workspace_root)
            .map(Path::to_path_buf)
            .map_err(|_| anyhow!("refusing to touch {}: outside the workspace", abs.display()))
    }

    /// Defense in depth for direct callers: use the shared permission decision.
    fn gate(&self) -> Result<()> {
        if !self.dir.admin_gated() || admin_allowed(&self.config, &self.spec) {
            Ok(())
        } else {
            Err(anyhow!(ROOM_REFUSAL))
        }
    }

    /// What this tool's actions are, for an error message. Names the
    /// missing `set_enabled` where there is not one, since a model that
    /// asked for it is exactly the reader who needs to be told why.
    fn actions_help(&self) -> String {
        if self.dir.supports_enabled() {
            format!(
                "{} accepts `list`, `read`, `write`, `set_enabled`.",
                self.dir.tool_name()
            )
        } else if self.dir == ConfigDir::Timer {
            "timer_config accepts `list`, `read`, `write`. A timer preset runs when \
             `timer_preset` starts it, so it has no on/off state for `set_enabled` to flip."
                .to_string()
        } else if self.dir == ConfigDir::Random {
            "random_config accepts `list`, `read`, `write`. A random preset is drawn from \
             when `random_pick` names it, so it has no on/off state for `set_enabled` to flip."
                .to_string()
        } else {
            format!(
                "{} accepts `list`, `read`, `write`. A subagent definition runs when it \
                 is called, so it has no on/off state for `set_enabled` to flip — \
                 rewrite it with `write`.",
                self.dir.tool_name()
            )
        }
    }

    fn list(&self) -> Result<String> {
        let dir = self.dir_path();
        let mut lines: Vec<String> = Vec::new();
        // Plain `std::fs`, the loader's own path, so the listing matches
        // what the agent would actually load rather than what the
        // workspace index happens to know.
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().and_then(|e| e.to_str()) != Some("md") {
                    continue;
                }
                let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                    continue;
                };
                // The loader's own verdict first: a file it would skip
                // must not be listed bare, indistinguishable from a
                // valid one (#482 — the #476 confusion, for the three
                // directories #477 left out).
                let raw = std::fs::read_to_string(&path);
                match raw
                    .as_deref()
                    .map_err(|e| e.to_string())
                    .and_then(|raw| parse_for_listing(self.dir, stem, raw))
                {
                    Ok(()) => {}
                    Err(e) => {
                        lines.push(format!("{stem} (broken: {e})"));
                        continue;
                    }
                }
                if !self.dir.supports_enabled() {
                    lines.push(stem.to_string());
                    continue;
                }
                match raw.ok().and_then(|raw| declared_enabled(&raw)) {
                    Some(true) => lines.push(format!("{stem} (enabled)")),
                    Some(false) => lines.push(format!("{stem} (disabled)")),
                    // No frontmatter: not a definition the loader loads
                    // at all, so it has no effective state to report.
                    // Still listed, since hiding a file the operator can
                    // see would be the more confusing of the two.
                    None => lines.push(stem.to_string()),
                }
            }
        }
        if lines.is_empty() {
            return Ok(format!("No {} definitions.", self.dir.dir_name()));
        }
        lines.sort();
        Ok(lines.join("\n"))
    }
}

/// The loader's own parse for `list`: `Ok(())` when the file would
/// load, `Err(reason)` with the reason the loader would skip it.
/// The same parses the loaders themselves use, so "broken" here means
/// exactly "the loader skips this file". It is a subset of what
/// `validate` refuses on write: `validate` also rejects files the
/// loader *keeps* but whose schedule or subagent profiles are unusable.
fn parse_for_listing(dir: ConfigDir, name: &str, raw: &str) -> Result<(), String> {
    match dir {
        ConfigDir::Heartbeat => {
            crate::heartbeat_config::parse_definition(name, raw)?;
        }
        ConfigDir::Autonomous => {
            crate::autonomous_config::parse_definition(name, raw)?;
        }
        ConfigDir::Timer => {
            crate::timer_config::parse_definition(name, raw)?;
        }
        ConfigDir::Random => {
            crate::random_config::parse_definition(name, raw)?;
        }
        ConfigDir::Agents => {
            crate::agents::parse_definition(name, raw)?;
        }
    }
    Ok(())
}

impl ConfigTool {
    fn read(&self, input: &serde_json::Value) -> Result<String> {
        let name = input["name"].as_str().context("missing 'name'")?;
        let abs = definition_path(&self.workspace_root, self.dir.dir_name(), name)?;
        // Verbatim, not through `serde`: a definition is a file people
        // hand-edit, and the model has to see the comments that say why.
        // Propagated, not swallowed: a path that is not in the workspace
        // is exactly the case worth reporting, and the `?` names it
        // rather than falling back to the absolute path.
        let rel = self.rel(&abs)?;
        std::fs::read_to_string(&abs)
            .with_context(|| format!("failed to read {}", slash_path(&rel)))
    }

    async fn write(&self, input: &serde_json::Value) -> Result<String> {
        let name = input["name"].as_str().context("missing 'name'")?;
        let content = input["content"].as_str().context("missing 'content'")?;
        let abs = definition_path(&self.workspace_root, self.dir.dir_name(), name)?;
        // Refuse before anything touches the disk: a definition the
        // loader would drop must not be left behind for the model to
        // find on the next `list` and believe.
        self.validate(name, content)?;
        let rel = self.rel(&abs)?;
        {
            let state = lock(&self.ws);
            state
                .write_file(&rel, content)
                .with_context(|| format!("failed to write {}", slash_path(&rel)))?;
        }
        self.after_write().await;
        Ok(format!("Wrote {}", slash_path(&rel)))
    }

    async fn set_enabled(&self, input: &serde_json::Value) -> Result<String> {
        if !self.dir.supports_enabled() {
            anyhow::bail!(
                "{} does not support the action `set_enabled`. {}",
                self.dir.tool_name(),
                self.actions_help()
            );
        }
        let name = input["name"].as_str().context("missing 'name'")?;
        let enabled = input["enabled"]
            .as_bool()
            .context("missing 'enabled' (true or false)")?;
        let abs = definition_path(&self.workspace_root, self.dir.dir_name(), name)?;
        let rel = self.rel(&abs)?;
        let raw = std::fs::read_to_string(&abs)
            .with_context(|| format!("failed to read {}", slash_path(&rel)))?;
        let Some(updated) = crate::frontmatter::set_enabled(&raw, enabled) else {
            // Not repaired by inventing a frontmatter block: the file is
            // markdown the agent does not load, and pretending otherwise
            // would be this tool writing a definition nobody asked for.
            anyhow::bail!(
                "{} has no YAML frontmatter, so there is no `enabled:` key to set",
                slash_path(&rel)
            );
        };
        {
            let state = lock(&self.ws);
            state
                .write_file(&rel, &updated)
                .with_context(|| format!("failed to write {}", slash_path(&rel)))?;
        }
        Ok(format!("Set enabled: {enabled} in {}", slash_path(&rel)))
    }

    /// Refuse content the corresponding loader would not be able to use.
    ///
    /// Each arm is the loader's own parse (`parse_definition`), plus the
    /// checks that loader applies elsewhere — a heartbeat `schedule:` the
    /// cron parser cannot read, and the subagent profile references
    /// `serve` validates at startup.
    fn validate(&self, name: &str, content: &str) -> Result<()> {
        match self.dir {
            ConfigDir::Heartbeat => {
                let task = crate::heartbeat_config::parse_definition(name, content)
                    .map_err(|e| anyhow!("refusing to write {name}.md: {e}"))?;
                // A task whose cron does not parse is *kept* by the
                // loader and skipped by `next_due`, which is a different
                // failure from a file that is skipped — and the one that
                // matters on the write side, since the file would sit
                // there looking enabled and never fire.
                if task.parsed_schedule().is_none() {
                    anyhow::bail!(
                        "refusing to write {name}.md: the `schedule:` value is not a cron \
                         expression the agent can read, so the task would never fire"
                    );
                }
                Ok(())
            }
            ConfigDir::Autonomous => {
                crate::autonomous_config::parse_definition(name, content)
                    .map_err(|e| anyhow!("refusing to write {name}.md: {e}"))?;
                Ok(())
            }
            ConfigDir::Timer => {
                crate::timer_config::parse_definition(name, content)
                    .map_err(|e| anyhow!("refusing to write {name}.md: {e}"))?;
                Ok(())
            }
            ConfigDir::Random => {
                crate::random_config::parse_definition(name, content)
                    .map_err(|e| anyhow!("refusing to write {name}.md: {e}"))?;
                Ok(())
            }
            ConfigDir::Agents => {
                let def = crate::agents::parse_definition(name, content)
                    .map_err(|e| anyhow!("refusing to write {name}.md: {e}"))?;
                // The same check `serve` runs at startup. Now that a
                // definition can be written while the agent is running,
                // leaving it out here would be a way around the startup
                // check — and the failure would be an agent quietly
                // running on a provider nobody chose.
                let errors = self
                    .config
                    .validate_subagent_profiles(std::slice::from_ref(&def));
                if !errors.is_empty() {
                    anyhow::bail!("refusing to write {name}.md: {}", errors.join("; "));
                }
                // A misspelled name in `tools:` is *not* refused: a
                // subagent warns about it and drops that one name, which
                // is a mistake in a line rather than a broken definition.
                Ok(())
            }
        }
    }

    /// Make a freshly written definition usable without a restart.
    ///
    /// `Random` refreshes `random_pick`'s description, which lists the
    /// presets; otherwise only `Agents` has state to refresh. Both back-references are
    /// `Weak` and either may be gone (the tool built for a test, or a
    /// deployment that did not wire them up); when that happens the file
    /// is still written and the change simply takes effect at the next
    /// start.
    ///
    /// The two halves go together: `set_agents` is what `execute`
    /// dispatches from, and `replace_spec` is what the model is offered.
    /// Refreshing only the first would make a definition callable but
    /// invisible.
    async fn after_write(&self) {
        if self.dir == ConfigDir::Random {
            // `random_pick` lists the presets in its description.
            crate::tools::random_tools::refresh_random_pick_spec(&self.tool_set, &self.dir_path())
                .await;
            return;
        }
        if self.dir != ConfigDir::Agents {
            return;
        }
        let Some(subagent) = self.subagent.as_ref().and_then(Weak::upgrade) else {
            return;
        };
        let Some(tool_set) = self.tool_set.upgrade() else {
            return;
        };
        subagent.set_agents(crate::agents::load_agents_dir(&self.dir_path()));
        tool_set
            .replace_spec(
                crate::tools::subagent::SUBAGENT_TOOL_NAME,
                subagent.live_spec(),
            )
            .await;
    }
}

#[async_trait]
impl Tool for ConfigTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    async fn execute(&self, input: &serde_json::Value) -> Result<String> {
        // Before the action is even looked at: `list` is refused as
        // firmly as `write`, since knowing which definitions exist is
        // itself something the operator granted to a room.
        self.gate()?;
        match input["action"].as_str() {
            Some("list") => self.list(),
            Some("read") => self.read(input),
            Some("write") => self.write(input).await,
            Some("set_enabled") => self.set_enabled(input).await,
            other => anyhow::bail!(
                "{}: unknown action {:?}. {}",
                self.dir.tool_name(),
                other.unwrap_or(""),
                self.actions_help()
            ),
        }
    }
}

/// The most turns a `task_test` run may spend.
///
/// A tool whose job is to check that a task does not eat tokens must not
/// eat tokens itself, so the cap is a constant rather than a knob: a
/// definition's own `max_turns` can only ever lower it (see
/// [`capped_test_turns`]).
const MAX_TEST_TURNS: usize = 3;

/// The `room_id` a test session is created under.
///
/// **Deliberately not the task's name.** `autonomous::is_due` anchors a
/// task's cooldown on the latest session whose `room_id == task.name`, so
/// a test that claimed that name would reset the real task's cooldown —
/// merely testing a task would postpone it. The `test:` prefix keeps every
/// test session out of that query.
fn test_room_id(kind: &str, name: &str) -> String {
    format!("test:{kind}:{name}")
}

/// How many turns a requested `max_turns` means for a test run.
///
/// `Some(0)` is one turn — a zero-turn run would test nothing — and every
/// other request is capped at [`MAX_TEST_TURNS`]. `None` means "use the
/// definition's own `max_turns`"; that is signalled as `0` rather than an
/// `Option` so the caller has one number to resolve.
fn capped_test_turns(requested: Option<usize>) -> usize {
    match requested {
        Some(0) => 1,
        Some(n) => n.min(MAX_TEST_TURNS),
        None => 0,
    }
}

/// One line for why a test run ended.
///
/// `TurnStop`'s `Debug` prints `BudgetExhausted { partial_text: "..." }`,
/// which is not a sentence an operator can read in a report. Returns an
/// owned `String` rather than `&'static str`, unlike before: a provider
/// error now carries its own message, and an operator reading a
/// `task_test` report deserves the same cause a subagent's parent model
/// gets (see `TurnStop::ProviderError`'s doc), not just "provider error".
fn describe_stop(stop: &TurnStop) -> String {
    match stop {
        TurnStop::Replied => "replied".to_string(),
        TurnStop::ProviderError { message } => format!("provider error: {message}"),
        TurnStop::BudgetExhausted { .. } => "tool-round budget exhausted".to_string(),
    }
}

/// Run one of the agent's own task definitions once, before it is enabled.
///
/// The run is production's in every respect but two: the session it lands
/// in is named `test:<kind>:<name>` rather than after the task, and it
/// stops after [`MAX_TEST_TURNS`]. Same `serve::run_llm_turn`, same prompt
/// assembly, same permission row (`[autonomous] origin`) — a test that ran
/// with looser permissions than production would prove nothing.
///
/// `enabled: false` is not an obstacle: it is the case this exists for.
pub struct TaskTestTool {
    /// A strong `Arc<ServeState>`, so this tool and the state it runs on
    /// form a process-lifetime cycle (`ServeState` -> `ToolSet` ->
    /// `TaskTestTool` -> `ServeState`). Intentional and terminal: both
    /// live for the whole process, exactly as the timer wiring's
    /// `Weak<ServeState>` precedent exists to avoid *for a task that can
    /// outlive the state*. Nothing here does, so a `Weak` would only add
    /// an upgrade-or-refuse path with no reachable case.
    state: Arc<ServeState>,
    workspace_root: PathBuf,
    spec: ToolSpec,
}

impl TaskTestTool {
    pub fn new(state: Arc<ServeState>) -> Self {
        // Derived rather than passed: the workspace root is already in the
        // state, and a second copy could disagree with it.
        let workspace_root = state.workspace.dir().to_path_buf();
        let spec = ToolSpec {
            kind: ToolKind::Edit,
            group: Some(ToolGroup::Admin),
            name: "task_test".into(),
            description: "Run one of the agent's own task definitions once, in a throwaway \
                 session, to see what it does before enabling it. The task runs even while \
                 `enabled: false` — that is the point: try it first, then turn it on with \
                 `heartbeat_config` / `autonomous_config` and `set_enabled`. The run uses the \
                 same model, the same prompt assembly and the same permission row as the real \
                 thing, but its session is named `test:<kind>:<name>` instead of after the \
                 task, so it touches neither the `enabled:` flag nor the task's cooldown. \
                 `max_turns` caps an autonomous test at 3 turns; a heartbeat task is one \
                 prompt and is always exactly one turn. Delivery is not verified: a heartbeat \
                 task's `room_id:` / `voice:` targets are ignored, because what this tool \
                 checks is the prompt and how the task ends, not where a result would go. \
                 These tools are available only in sessions whose permission profile lists `admin` in `[permission_profile.<name>].tools`."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "kind": {
                        "type": "string",
                        "enum": ["heartbeat", "autonomous"],
                        "description": "Which definition directory the task lives in.",
                    },
                    "name": {
                        "type": "string",
                        "description": "The definition's file stem — one word, no \
                            directory and no extension (e.g. \"journal\").",
                    },
                    "max_turns": {
                        "type": "integer",
                        "description": "For `autonomous`: how many turns the test may \
                            spend, at most 3. Omit to use the definition's own \
                            `max_turns`. Ignored for `heartbeat`, which is one prompt.",
                    },
                },
                "required": ["kind", "name"],
            }),
        };
        Self {
            state,
            workspace_root,
            spec,
        }
    }

    /// The permission row this run's turns are judged by — production's
    /// own, from `[autonomous] origin`.
    fn origin(&self, profile: Option<&str>) -> crate::tools::policy::Origin {
        match self.state.config.autonomous.origin {
            crate::config::AutonomousOrigin::Channel => crate::tools::policy::Origin::Channel {
                session_profile: profile.unwrap_or("default").into(),
            },
            crate::config::AutonomousOrigin::Trusted => crate::tools::policy::Origin::Unattended {
                session_profile: profile.unwrap_or("default").into(),
            },
        }
    }

    /// The namespace the test session lands in: the calling session profile's, so
    /// the report is readable where the operator already is. `None` is the
    /// lookup's answer on every path with neither a timer origin nor a
    /// task-local profile — voice-origin turns, turns that pin no profile
    /// (`/rpc`, A2A, unattended), and callers outside any turn at all,
    /// whether or not the gate could ever be reached. Display only, so this
    /// degrades to the default namespace rather than failing the report.
    fn namespace(&self) -> &str {
        match current_session_profile_for(&self.state.config) {
            Some(name) => self.state.config.namespace_for_session_profile(&name),
            None => DEFAULT_NAMESPACE_NAME,
        }
    }

    /// A workspace-relative path, for an error message or a report.
    ///
    /// Display only, so it degrades rather than failing: a path this
    /// cannot strip shows up absolute instead of turning the message
    /// *about* a failure into a second failure. Same symlink caveat as
    /// [`ConfigTool::rel`] — it reports on the path it was handed, and
    /// `write_file` is where external resolution would happen.
    fn rel_display(&self, abs: &Path) -> String {
        slash_path(abs.strip_prefix(&self.workspace_root).unwrap_or(abs))
    }

    /// The session's own path, workspace-relative — the report's `Session:`
    /// line. Derived from the store rather than assembled from a template,
    /// so it cannot drift from the real file name.
    fn session_rel(&self, session_id: &str) -> String {
        let ns = self.namespace();
        self.state
            .autonomous_session_store
            .absolute_path_for(session_id)
            .map(|p| self.rel_display(&p))
            .unwrap_or_else(|| format!("sessions/{ns}/autonomous/{session_id}"))
    }

    fn load_heartbeat(&self, name: &str) -> Result<crate::heartbeat_config::HeartbeatTask> {
        let abs = definition_path(&self.workspace_root, "heartbeat", name)?;
        let raw = std::fs::read_to_string(&abs)
            .with_context(|| format!("failed to read {}", self.rel_display(&abs)))?;
        crate::heartbeat_config::parse_definition(name, &raw)
            .map_err(|e| anyhow!("cannot test {name}: {e}"))
    }

    fn load_autonomous(&self, name: &str) -> Result<crate::autonomous_config::AutonomousTask> {
        let abs = definition_path(&self.workspace_root, "autonomous", name)?;
        let raw = std::fs::read_to_string(&abs)
            .with_context(|| format!("failed to read {}", self.rel_display(&abs)))?;
        crate::autonomous_config::parse_definition(name, &raw)
            .map_err(|e| anyhow!("cannot test {name}: {e}"))
    }

    /// One turn, run exactly as production runs it.
    async fn turn(&self, session_id: &str, text: String, profile: Option<&str>) -> LlmTurnOutcome {
        crate::serve::run_llm_turn(
            Arc::clone(&self.state),
            session_id.to_string(),
            ChatMessage::user(text),
            Arc::new(AutonomousHost {
                origin: self.origin(profile),
                consult: None,
            }),
            None,
        )
        .await
    }

    /// Create the test session, under the `test:` name and the caller's
    /// namespace.
    fn open_session(&self, kind: &str, name: &str) -> Result<String> {
        self.state
            .autonomous_session_store
            .create_autonomous_session(&test_room_id(kind, name), self.namespace())
            .with_context(|| format!("failed to create a test session for {name}"))
    }

    /// Close the session, then answer with what happened.
    ///
    /// Closed *before* the report is built, and closed even when the run
    /// failed: a session left open is the one state a later `session_list`
    /// would read wrongly, as a test still in progress.
    fn finish(
        &self,
        kind: &str,
        name: &str,
        session_id: &str,
        turns: usize,
        stop: &TurnStop,
        answer: Option<String>,
    ) -> Result<String> {
        // A test run's background tasks end with it, as a real run's do.
        let _ = self.state.background.cancel_all(session_id);
        if let Err(e) = self
            .state
            .autonomous_session_store
            .close_session(session_id)
        {
            warn!("task_test: cannot close the test session for {name}: {e}");
        }
        let answer = answer.unwrap_or_else(|| "(no answer)".to_string());
        Ok(format!(
            "{kind} task '{name}' ran {turns} turn(s) ({}).\nSession: {}\nResult: {answer}",
            describe_stop(stop),
            self.session_rel(session_id),
        ))
    }

    /// A heartbeat task is one prompt, so its test is exactly one turn —
    /// a heartbeat definition has no `max_turns` to honour anyway.
    async fn run_heartbeat(&self, name: &str) -> Result<String> {
        let task = self.load_heartbeat(name)?;
        let session_id = self.open_session("heartbeat", name)?;
        // The same prefix `Heartbeat::fire_task` puts in front of the body.
        let text = format!("[Heartbeat: {name}]\n\n{}", task.body);
        let outcome = self
            .turn(&session_id, text, task.meta.profile.as_deref())
            .await;
        self.finish(
            "heartbeat",
            name,
            &session_id,
            1,
            &outcome.stop,
            outcome.text,
        )
    }

    /// The autonomous test: production's own turn-1 assembly, then
    /// `CONTINUE_PROMPT` — so a run that works here works there.
    async fn run_autonomous(&self, name: &str, requested: Option<usize>) -> Result<String> {
        let task = self.load_autonomous(name)?;
        // `0` is the "not requested" sentinel; the definition's own cap is
        // still bounded, so a task declaring 50 turns cannot turn a test
        // into a long run.
        let cap = match capped_test_turns(requested) {
            0 => task.max_turns.min(MAX_TEST_TURNS),
            n => n,
        };
        let session_id = self.open_session("autonomous", name)?;
        let session_rel = self.session_rel(&session_id);

        let mut turns = 0;
        let mut last: Option<String> = None;
        // Overwritten by the first turn, which always runs: a parsed task's
        // `max_turns` is at least one and `cap` is therefore at least one.
        let mut stop = TurnStop::Replied;
        while turns < cap {
            let text = if turns == 0 {
                format!("{}\nSession: {session_rel}\n\n{}", marker(name), task.body)
            } else {
                format!("{}\n{CONTINUE_PROMPT}", marker(name))
            };
            let outcome = self.turn(&session_id, text, task.profile.as_deref()).await;
            turns += 1;
            stop = outcome.stop;
            // Kept even when this turn produced no answer, so a run whose
            // final turn broke the provider still reports what the model
            // last said.
            match outcome.text {
                Some(text) => last = Some(text),
                None => break,
            }
            if last.as_deref().is_some_and(|t| t.trim() == "DONE") {
                break;
            }
        }

        self.finish("autonomous", name, &session_id, turns, &stop, last)
    }
}

#[async_trait]
impl Tool for TaskTestTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    async fn execute(&self, input: &serde_json::Value) -> Result<String> {
        // Before the arguments are even read: the session-profile gate every
        // config tool shares. A run is the most powerful thing on this
        // surface — it drives a whole turn — so it is refused as firmly as a
        // write.
        if !admin_allowed(&self.state.config, &self.spec) {
            anyhow::bail!(ROOM_REFUSAL);
        }
        let kind = input["kind"]
            .as_str()
            .context("missing 'kind' (\"heartbeat\" or \"autonomous\")")?;
        let name = input["name"]
            .as_str()
            .context("missing 'name' (the definition's file stem)")?;
        match kind {
            "heartbeat" => self.run_heartbeat(name).await,
            "autonomous" => {
                // Presence and type are different questions: a `max_turns`
                // that is there but not a non-negative integer is refused
                // rather than read as "omitted", because the caller asked
                // for a cap and would otherwise silently get the
                // definition's own.
                let requested = match input.get("max_turns") {
                    None => None,
                    Some(v) if v.is_null() => None,
                    Some(v) => Some(v.as_u64().with_context(|| {
                        format!("'max_turns' must be a non-negative integer, got {v}")
                    })? as usize),
                };
                self.run_autonomous(name, requested).await
            }
            other => anyhow::bail!(
                "task_test: unknown kind {other:?}. `kind` is \"heartbeat\" or \"autonomous\"."
            ),
        }
    }
}

/// Register all four dedicated tools only when the host enables `admin` and an
/// effective permission profile lists it. `task_test` needs `serve_state`, so
/// registration happens after the default set is built.
pub(crate) async fn register_admin_tools(
    tool_set: &Arc<ToolSet>,
    workspace_root: &Path,
    config: Config,
    ws: Arc<WorkspaceState>,
    subagent: Option<&Arc<SubagentTool>>,
    serve_state: Arc<ServeState>,
) {
    if !config.group_registered(ToolGroup::Admin) {
        return;
    }
    // `agent_config` refreshes the spec `ToolSet::specs` advertises, and
    // `ToolSet` owns those specs — so it holds a `Weak` to the very set
    // it is registered into. Same shape `RefreshSystemPromptTool` uses
    // for `Agent`, and the same reason: a strong ref would be a cycle.
    let tool_set_weak = Arc::downgrade(tool_set);
    // `timer_config` is not admin's: `register_timer_config` adds it for
    // every deployment.
    for dir in ConfigDir::ALL.into_iter().filter(ConfigDir::admin_gated) {
        tool_set
            .register_tool(Box::new(ConfigTool::new(
                dir,
                workspace_root.to_path_buf(),
                config.clone(),
                Arc::clone(&ws),
                if dir == ConfigDir::Agents {
                    subagent.map(Arc::downgrade)
                } else {
                    None
                },
                tool_set_weak.clone(),
            )))
            .await;
    }
    tool_set
        .register_tool(Box::new(TaskTestTool::new(serve_state)))
        .await;
}

/// Register `timer_config`, which every session may use (see
/// [`ConfigDir::admin_gated`]).
pub(crate) async fn register_timer_config(
    tool_set: &Arc<ToolSet>,
    workspace_root: &Path,
    config: Config,
    ws: Arc<WorkspaceState>,
) {
    tool_set
        .register_tool(Box::new(ConfigTool::new(
            ConfigDir::Timer,
            workspace_root.to_path_buf(),
            config,
            ws,
            None,
            Weak::new(),
        )))
        .await;
}

#[cfg(test)]
/// A workspace with the definition directories created, plus a
/// `TempDir` the caller must hold on to for the files to survive.
pub(crate) fn test_workspace() -> (tempfile::TempDir, PathBuf, Arc<WorkspaceState>) {
    use sapphire_framework::workspace::{AppContext, Workspace};
    static TEST_CTX: AppContext = AppContext::new("sapphire-agent").allow_external_paths();
    TEST_CTX.set_cache_dir(crate::test_support::test_cache_dir(
        "sapphire-agent-config-tools-test-cache",
    ));
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    std::fs::create_dir_all(root.join(".sapphire-agent")).unwrap();
    for sub in ["heartbeat", "autonomous", "agents", "timer", "random"] {
        std::fs::create_dir_all(root.join(sub)).unwrap();
    }
    let ws = Workspace::from_root(&TEST_CTX, &root).unwrap();
    let state = Arc::new(WorkspaceState::open(ws).unwrap());
    (dir, root, state)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::ChatResponse;
    use crate::timer::{TimerOrigin, scope_timer_origin};
    use crate::tools::config_tools;
    use serde_json::json;
    use std::future::Future;

    /// R6: every definition file is the `admin` group's land — modifiable only by the
    /// dedicated tool that owns it, on every spelling the writer will open it with.
    #[tokio::test]
    async fn a_fs_write_tool_refuses_a_definition_file_naming_its_owner() {
        let (_dir, root, ws) = config_tools::test_workspace();
        std::fs::create_dir_all(root.join("heartbeat")).unwrap();
        std::fs::write(root.join("heartbeat/morning_call.md"), "---\n---\n\nold\n").unwrap();
        let write = crate::tools::builtin_tools::FileWriteTool::new(Arc::clone(&ws));
        // The path the writer opens is what is compared: `expand_path`'s output (so a
        // `~/...` and a workspace-relative one are the same file to it) and
        // `lexically_normalize`'s (so `nope/../` and `./` and a `..` detour are).
        for spelling in [
            "heartbeat/morning_call.md".to_string(),
            "./heartbeat/./morning_call.md".to_string(),
            "nope/../heartbeat/../heartbeat/morning_call.md".to_string(),
            root.join("heartbeat/morning_call.md")
                .to_string_lossy()
                .to_string(),
        ] {
            let err = write
                .execute(&json!({"path": spelling, "content": "new"}))
                .await
                .unwrap_err();
            assert!(
                err.to_string().contains("heartbeat_config"),
                "{spelling} -> {err}"
            );
        }
        // The config definition files are covered too, by the same comparison.
        assert!(
            write
                .execute(&json!({"path": ".sapphire-agent/config.toml", "content": ""}))
                .await
                .is_err()
        );
        // And the read half keeps reading them — reading one's own task is not a rewrite risk.
        let read = crate::tools::builtin_tools::FileReadTool::new(Arc::clone(&ws));
        assert!(
            read.execute(&json!({"path": "heartbeat/morning_call.md"}))
                .await
                .unwrap()
                .contains("old")
        );
    }

    /// Every local write verb protects all definition domains without changing
    /// normal fs writes or reads. Tilde paths are expanded by the writer itself.
    #[tokio::test]
    async fn all_fs_write_verbs_protect_all_definitions_and_keep_normal_files_working() {
        use crate::tools::builtin_tools::{FileAppendTool, FileDeleteTool, FileWriteTool};
        let (_dir, root, ws) = test_workspace();
        let tools: Vec<Box<dyn Tool>> = vec![
            Box::new(FileWriteTool::new(Arc::clone(&ws))),
            Box::new(FileAppendTool::new(Arc::clone(&ws))),
            Box::new(FileDeleteTool::new(Arc::clone(&ws))),
        ];
        let mut definitions = vec![];
        for dir in ConfigDir::ALL {
            definitions.push((format!("{}/task.MD", dir.dir_name()), dir.tool_name()));
        }
        for name in PROTECTED_CONFIG_FILES {
            definitions.push((
                format!(".sapphire-agent/{name}"),
                "the config definition file",
            ));
        }
        for (rel, owner) in definitions {
            let abs = root.join(&rel);
            std::fs::write(&abs, "old").unwrap();
            let mut spellings = vec![
                rel.clone(),
                format!("./{rel}"),
                format!("nope/../{rel}"),
                abs.to_string_lossy().into_owned(),
            ];
            if let Some(home) = directories::BaseDirs::new()
                && let Ok(home_rel) = abs.strip_prefix(home.home_dir())
            {
                spellings.push(format!("~/{}", home_rel.display()));
            }
            for tool in &tools {
                for spelling in &spellings {
                    let err = tool
                        .execute(&json!({"path": spelling, "content": "new"}))
                        .await
                        .unwrap_err();
                    assert!(
                        err.to_string().contains(owner),
                        "{}: {spelling}: {err}",
                        tool.spec().name
                    );
                    assert_eq!(std::fs::read_to_string(&abs).unwrap(), "old");
                }
            }
        }
        let ordinary = "notes/ordinary.md";
        tools[0]
            .execute(&json!({"path": ordinary, "content": "hello"}))
            .await
            .unwrap();
        tools[1]
            .execute(&json!({"path": ordinary, "content": " world"}))
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(root.join(ordinary)).unwrap(),
            "hello world"
        );
        tools[2].execute(&json!({"path": ordinary})).await.unwrap();
        assert!(!root.join(ordinary).exists());
        // A raw path outside the root can collapse back into it; do not return
        // early before checking the collapsed spelling.
        let detour = root
            .parent()
            .unwrap()
            .join("nope/..")
            .join(root.file_name().unwrap())
            .join("heartbeat/task.md");
        assert_eq!(definition_owner(&detour, &root), Some("heartbeat_config"));
        assert_eq!(definition_owner(&root.join("notes/task.md"), &root), None);
        assert_eq!(
            definition_owner(&root.join("heartbeat/task.txt"), &root),
            None
        );
    }

    #[tokio::test]
    async fn ordinary_config_names_remain_writable_outside_agent_config_dir() {
        use crate::tools::builtin_tools::{FileAppendTool, FileDeleteTool, FileWriteTool};
        let (_dir, root, ws) = test_workspace();
        let write = FileWriteTool::new(Arc::clone(&ws));
        let append = FileAppendTool::new(Arc::clone(&ws));
        let delete = FileDeleteTool::new(ws);
        for path in [
            "config.toml",
            "project/config.toml",
            "project/acp-permissions.json",
        ] {
            write
                .execute(&json!({"path": path, "content": "old"}))
                .await
                .unwrap();
            append
                .execute(&json!({"path": path, "content": " new"}))
                .await
                .unwrap();
            assert_eq!(std::fs::read_to_string(root.join(path)).unwrap(), "old new");
            delete.execute(&json!({"path": path})).await.unwrap();
            assert!(!root.join(path).exists());
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn symlink_aliases_to_definitions_are_protected_for_all_write_verbs() {
        use crate::tools::builtin_tools::{FileAppendTool, FileDeleteTool, FileWriteTool};
        use std::os::unix::fs::symlink;
        let (_dir, root, ws) = test_workspace();
        std::fs::write(root.join("heartbeat/task.md"), "old").unwrap();
        std::fs::write(root.join(".sapphire-agent/config.toml"), "old").unwrap();
        symlink("heartbeat/task.md", root.join("alias")).unwrap();
        symlink("alias", root.join("chain")).unwrap();
        symlink("heartbeat/missing.md", root.join("dangling")).unwrap();
        symlink(".sapphire-agent/config.toml", root.join("config-alias")).unwrap();
        symlink("heartbeat", root.join("alias-dir")).unwrap();
        let tools: Vec<Box<dyn Tool>> = vec![
            Box::new(FileWriteTool::new(Arc::clone(&ws))),
            Box::new(FileAppendTool::new(Arc::clone(&ws))),
            Box::new(FileDeleteTool::new(ws)),
        ];
        for (path, owner) in [
            ("alias", "heartbeat_config"),
            ("chain", "heartbeat_config"),
            ("dangling", "heartbeat_config"),
            ("config-alias", "the config definition file"),
            ("alias-dir/task.md", "heartbeat_config"),
        ] {
            for tool in &tools {
                let err = tool
                    .execute(&json!({"path": path, "content": "new"}))
                    .await
                    .unwrap_err();
                assert!(
                    err.to_string().contains(owner),
                    "{}: {path}: {err}",
                    tool.spec().name
                );
            }
        }
        assert_eq!(
            std::fs::read_to_string(root.join("heartbeat/task.md")).unwrap(),
            "old"
        );
        assert_eq!(
            std::fs::read_to_string(root.join(".sapphire-agent/config.toml")).unwrap(),
            "old"
        );
        assert!(!root.join("heartbeat/missing.md").exists());
    }

    #[tokio::test]
    async fn tilde_expansion_names_the_same_definition_for_every_write_verb() {
        use crate::tools::builtin_tools::{FileAppendTool, FileDeleteTool, FileWriteTool};
        let Some(home) = directories::BaseDirs::new() else {
            return;
        };
        let Ok(dir) = tempfile::tempdir_in(home.home_dir()) else {
            return; // HOME can be read-only in CI.
        };
        let root = dir.path();
        std::fs::create_dir_all(root.join(".sapphire-agent")).unwrap();
        std::fs::create_dir_all(root.join("heartbeat")).unwrap();
        let path = root.join("heartbeat/task.md");
        std::fs::write(&path, "old").unwrap();
        let expanded_rel = path.strip_prefix(home.home_dir()).unwrap();
        let spelling = format!("~/{}", expanded_rel.display());
        static CTX: sapphire_framework::workspace::AppContext =
            sapphire_framework::workspace::AppContext::new("sapphire-agent").allow_external_paths();
        CTX.set_cache_dir(crate::test_support::test_cache_dir(
            "sapphire-agent-config-tilde-test-cache",
        ));
        let state = Arc::new(
            WorkspaceState::open(
                sapphire_framework::workspace::Workspace::from_root(&CTX, root).unwrap(),
            )
            .unwrap(),
        );
        let tools: Vec<Box<dyn Tool>> = vec![
            Box::new(FileWriteTool::new(Arc::clone(&state))),
            Box::new(FileAppendTool::new(Arc::clone(&state))),
            Box::new(FileDeleteTool::new(state)),
        ];
        for tool in tools {
            let err = tool
                .execute(&json!({"path": spelling, "content": "new"}))
                .await
                .unwrap_err();
            assert!(err.to_string().contains("heartbeat_config"), "{err}");
        }
        assert_eq!(std::fs::read_to_string(path).unwrap(), "old");
    }

    #[tokio::test]
    async fn enabled_admin_listed_by_no_effective_profile_registers_nothing() {
        let (_dir, root, ws) = test_workspace();
        let state = test_state(vec![]);
        let set = Arc::new(ToolSet::new(vec![], vec![], &Config::for_test()));
        let cfg = Config::parse_for_test("[tools.admin]\nenabled = true\n");
        assert!(!cfg.group_registered(ToolGroup::Admin));
        register_admin_tools(&set, &root, cfg, ws, None, state).await;
        assert!(set.entries().await.is_empty());
    }

    #[tokio::test]
    async fn direct_admin_calls_require_the_host_key_and_profile_listing() {
        for enabled in [false, true] {
            let mut f = fixture(ConfigDir::Agents);
            f.tool.config.tools.admin.enabled = enabled;
            for permission in ["chat", "admin"] {
                f.tool
                    .config
                    .session_profiles
                    .get_mut("ops")
                    .unwrap()
                    .permission = Some(permission.into());
                let result = call(&f.tool, json!({"action": "list"})).await;
                assert_eq!(result.is_ok(), enabled && permission == "admin");
            }
        }
    }

    struct Fixture {
        _dir: tempfile::TempDir,
        root: PathBuf,
        tool: ConfigTool,
    }

    /// The tool as the deployment wires it: `admin` enabled and listed by
    /// `[session_profile.ops]` for room `!ops:x`, the definition
    /// directories present, no subagent / tool set back-reference (that is
    /// the agents-directory wiring, tested where it exists).
    fn fixture(dir: ConfigDir) -> Fixture {
        let (d, root, ws) = test_workspace();
        let mut config = Config::for_test();
        config.tools.admin.enabled = true;
        config.telegram = Some(crate::config::TelegramConfig {
            bot_token: "test".into(),
            rooms: vec![
                crate::config::RoomConfig {
                    room_id: "!ops:x".into(),
                    profile: "ops".into(),
                    voice_pipeline: None,
                    name: None,
                    description: None,
                },
                crate::config::RoomConfig {
                    room_id: "!lounge:y".into(),
                    profile: "guest".into(),
                    voice_pipeline: None,
                    name: None,
                    description: None,
                },
            ],
            allowed_users: vec![],
        });
        config.session_profiles.insert(
            "ops".to_string(),
            crate::config::SessionProfileConfig {
                profile: "dev".to_string(),
                permission: Some("admin".to_string()),
                ..Default::default()
            },
        );
        let tool = ConfigTool::new(dir, root.clone(), config, ws, None, Weak::new());
        Fixture {
            _dir: d,
            root,
            tool,
        }
    }

    /// Every call goes through the same `TimerOrigin::Chat` scope the
    /// channel path uses, rather than a test-only hook: the gate is only
    /// worth testing on the path it actually reads.
    async fn in_room<F: Future>(room: &str, fut: F) -> F::Output {
        scope_timer_origin(
            TimerOrigin::Chat {
                room_id: room.to_string(),
            },
            fut,
        )
        .await
    }

    /// Every call goes through the ACP path's scope, the way an editor's
    /// prompt does: `run_llm_turn` scopes the profile the session pinned
    /// around tool execution, and no `TimerOrigin` is set on that path.
    async fn from_session_profile<F: Future>(profile: Option<&str>, fut: F) -> F::Output {
        scope_session_profile(profile.map(str::to_string), fut).await
    }

    async fn call(tool: &ConfigTool, input: serde_json::Value) -> anyhow::Result<String> {
        in_room("!ops:x", tool.execute(&input)).await
    }

    #[test]
    fn definition_path_refuses_anything_but_a_bare_stem() {
        let root = Path::new("/ws");
        for bad in ["", ".", "..", "../etc/passwd", "a/b", "a\\b", ".hidden"] {
            assert!(
                definition_path(root, "heartbeat", bad).is_err(),
                "accepted {bad:?}"
            );
        }
        assert_eq!(
            definition_path(root, "heartbeat", "morning_call.md").unwrap(),
            Path::new("/ws/heartbeat/morning_call.md"),
            "a bare stem with the extension normalises to the same file"
        );
    }

    #[test]
    fn declared_enabled_defaults_to_true() {
        let body = "---\nschedule: \"0 8 * * *\"\n---\nBody\n";
        assert_eq!(declared_enabled(body), Some(true), "the loaders' default");
        assert_eq!(
            declared_enabled("---\nenabled: true\n---\nBody\n"),
            Some(true)
        );
        assert_eq!(
            declared_enabled("---\nenabled: false\n---\nBody\n"),
            Some(false)
        );
        assert_eq!(declared_enabled("# no frontmatter\n"), None);
        assert_eq!(
            declared_enabled("---\nenabled: yes please\n---\nBody\n"),
            None,
            "an unparseable value means the loader skips the file"
        );
    }

    #[tokio::test]
    async fn agent_config_has_no_set_enabled_action() {
        let f = fixture(ConfigDir::Agents);
        let err = call(
            &f.tool,
            json!({"action": "set_enabled", "name": "reviewer", "enabled": false}),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("set_enabled"), "{err}");
        assert!(err.contains("agent_config"), "{err}");
    }

    #[tokio::test]
    async fn heartbeat_write_refuses_a_schedule_the_agent_cannot_read() {
        let f = fixture(ConfigDir::Heartbeat);
        let err = call(
            &f.tool,
            json!({
                "action": "write",
                "name": "morning",
                "content": "---\nschedule: \"every day at 8\"\n---\nWake up.\n"
            }),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("refusing to write"), "{err}");
        assert!(
            !f.root.join("heartbeat/morning.md").exists(),
            "a refused write must not leave a file behind"
        );
    }

    #[tokio::test]
    async fn autonomous_write_refuses_an_empty_body() {
        let f = fixture(ConfigDir::Autonomous);
        let err = call(
            &f.tool,
            json!({"action": "write", "name": "journal", "content": "---\n---\n\n"}),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("refusing to write"), "{err}");
        assert!(!f.root.join("autonomous/journal.md").exists());
    }

    #[tokio::test]
    async fn list_reports_names_and_effective_enabled() {
        let f = fixture(ConfigDir::Heartbeat);
        std::fs::write(
            f.root.join("heartbeat/off.md"),
            "---\nschedule: \"0 8 * * *\"\nenabled: false\n---\nOff.\n",
        )
        .unwrap();
        std::fs::write(
            f.root.join("heartbeat/on.md"),
            "---\nschedule: \"0 9 * * *\"\n---\nOn.\n",
        )
        .unwrap();

        let listing = call(&f.tool, json!({"action": "list"})).await.unwrap();
        assert!(listing.contains("off (disabled)"), "{listing}");
        assert!(listing.contains("on (enabled)"), "{listing}");

        // `read` hands back the file as it is, not a re-serialised form.
        let raw = call(&f.tool, json!({"action": "read", "name": "off"}))
            .await
            .unwrap();
        assert!(raw.starts_with("---\nschedule:"), "{raw}");
        assert!(raw.ends_with("Off.\n"), "{raw}");

        let empty = fixture(ConfigDir::Autonomous);
        assert_eq!(
            call(&empty.tool, json!({"action": "list"})).await.unwrap(),
            "No autonomous definitions."
        );
    }

    #[tokio::test]
    async fn list_marks_a_file_the_loader_would_skip_as_broken() {
        // #482: the #476 confusion for the three directories #477 left
        // out — a file the loader skips must not be listed bare.
        let cases: [(ConfigDir, &str, &str, &str); 4] = [
            (
                ConfigDir::Heartbeat,
                "heartbeat/bad.md",
                "# no frontmatter\n",
                "no YAML frontmatter",
            ),
            (
                ConfigDir::Autonomous,
                "autonomous/bad.md",
                "---\nbody: x\n---\n\n",
                "body is not empty",
            ),
            (
                ConfigDir::Agents,
                "agents/bad.md",
                "---\ntools: []\n---\nReview.\n",
                "description` is required",
            ),
            (
                ConfigDir::Timer,
                "timer/bad.md",
                "# no frontmatter\n",
                "no YAML frontmatter",
            ),
        ];
        for (dir, rel, content, reason) in cases {
            let f = fixture(dir);
            std::fs::write(f.root.join(rel), content).unwrap();
            let listing = call(&f.tool, json!({"action": "list"})).await.unwrap();
            assert!(
                listing.contains("bad (broken:"),
                "{dir:?} listing is {listing:?}, expected a broken marker for {rel}"
            );
            assert!(
                listing.contains(reason),
                "{dir:?} listing is {listing:?}, expected {reason:?}"
            );
        }
    }

    #[tokio::test]
    async fn list_still_marks_valid_files_enabled_or_disabled() {
        // The broken marker must not swallow the enabled/disabled states.
        let f = fixture(ConfigDir::Heartbeat);
        std::fs::write(
            f.root.join("heartbeat/good.md"),
            "---\nschedule: \"0 8 * * *\"\nenabled: false\n---\nOff.\n",
        )
        .unwrap();
        let listing = call(&f.tool, json!({"action": "list"})).await.unwrap();
        assert!(listing.contains("good (disabled)"), "{listing}");
        assert!(!listing.contains("broken"), "{listing}");
    }

    #[tokio::test]
    async fn set_enabled_keeps_the_rest_of_the_file() {
        let f = fixture(ConfigDir::Autonomous);
        let raw = "---\n# keep me\npriority: 10\nmax_turns: 2\n---\n\nJournal the day.\n";
        let created = call(
            &f.tool,
            json!({"action": "write", "name": "journal.md", "content": raw}),
        )
        .await
        .unwrap();
        assert!(created.contains("autonomous/journal.md"), "{created}");

        call(
            &f.tool,
            json!({"action": "set_enabled", "name": "journal", "enabled": false}),
        )
        .await
        .unwrap();

        let after = std::fs::read_to_string(f.root.join("autonomous/journal.md")).unwrap();
        assert!(after.contains("# keep me"), "{after}");
        assert!(after.contains("enabled: false"), "{after}");
        assert!(after.contains("priority: 10"), "{after}");
        assert!(after.ends_with("Journal the day.\n"), "{after}");
    }

    #[tokio::test]
    async fn set_enabled_refuses_a_file_without_frontmatter() {
        let f = fixture(ConfigDir::Heartbeat);
        let path = f.root.join("heartbeat/bare.md");
        std::fs::write(&path, "# Just markdown\n").unwrap();

        let err = call(
            &f.tool,
            json!({"action": "set_enabled", "name": "bare", "enabled": false}),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("frontmatter"), "{err}");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "# Just markdown\n",
            "a file with nothing to flip is refused, not repaired"
        );
    }

    #[tokio::test]
    async fn every_action_is_refused_outside_an_allowed_room() {
        let f = fixture(ConfigDir::Heartbeat);
        for input in [
            json!({"action": "list"}),
            json!({"action": "read", "name": "morning"}),
            json!({
                "action": "write",
                "name": "morning",
                "content": "---\nschedule: \"0 8 * * *\"\n---\nHi\n"
            }),
            json!({"action": "set_enabled", "name": "morning", "enabled": false}),
        ] {
            let err = in_room("!random:z", f.tool.execute(&input))
                .await
                .unwrap_err()
                .to_string();
            assert!(err.contains("Permission denied"), "{input}: {err}");
        }

        // No scope at all is `/rpc`, `/acp` and voice — never a named room.
        let err = f
            .tool
            .execute(&json!({"action": "list"}))
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("Permission denied"), "{err}");
    }

    /// The ACP path: an editor's session carries the session profile its bearer
    /// token pinned, with no room id anywhere. Listing that profile is what
    /// lets `agent_config` manage subagent definitions from Zed — the whole
    /// reason this grant is no longer written in room ids.
    #[tokio::test]
    async fn an_acp_session_is_allowed_by_its_pinned_session_profile() {
        let f = fixture(ConfigDir::Agents);
        let listing = from_session_profile(Some("ops"), f.tool.execute(&json!({"action": "list"})))
            .await
            .unwrap();
        assert!(listing.contains("No agents definitions."), "{listing}");
    }

    /// Every other profile-shaped input refuses: a profile the operator did
    /// not list, and a turn with no profile at all (`/rpc`, A2A, the
    /// unattended loops).
    #[tokio::test]
    async fn an_acp_session_off_the_list_is_refused() {
        let f = fixture(ConfigDir::Agents);
        for profile in [Some("guest"), None] {
            let err = from_session_profile(profile, f.tool.execute(&json!({"action": "list"})))
                .await
                .unwrap_err()
                .to_string();
            assert!(err.contains("Permission denied"), "{profile:?}: {err}");
            assert!(err.contains("permission_profile"), "{profile:?}: {err}");
        }
    }

    /// A channel turn resolves its room to a profile the same way its
    /// provider does, so `[session_profile.default]` captures an unlisted room
    /// there exactly as it does for the provider. A room in a *different*
    /// profile than the allow list is a refusal.
    #[tokio::test]
    async fn a_channel_room_is_gated_by_its_resolved_session_profile() {
        let (d, root, ws) = test_workspace();
        let mut config = Config::for_test();
        config.tools.admin.enabled = true;
        config.telegram = Some(crate::config::TelegramConfig {
            bot_token: "test".into(),
            rooms: vec![
                crate::config::RoomConfig {
                    room_id: "-1001:42".into(),
                    profile: "ops".into(),
                    voice_pipeline: None,
                    name: None,
                    description: None,
                },
                crate::config::RoomConfig {
                    room_id: "-1001:43".into(),
                    profile: "guest".into(),
                    voice_pipeline: None,
                    name: None,
                    description: None,
                },
            ],
            allowed_users: vec![],
        });
        for name in ["ops", "guest"] {
            config.session_profiles.insert(
                name.to_string(),
                crate::config::SessionProfileConfig {
                    profile: "dev".to_string(),
                    permission: Some(if name == "ops" { "admin" } else { "chat" }.to_string()),
                    ..Default::default()
                },
            );
        }
        let tool = ConfigTool::new(ConfigDir::Agents, root, config, ws, None, Weak::new());

        in_room("-1001:42", tool.execute(&json!({"action": "list"})))
            .await
            .unwrap();
        let err = in_room("-1001:43", tool.execute(&json!({"action": "list"})))
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("Permission denied"), "{err}");
        let _dir = d;
    }

    /// Voice is a device, not a room or an editor. It carries no profile a
    /// grant could name, and an `ops` allow list must not change that.
    #[tokio::test]
    async fn a_voice_turn_is_refused_even_when_a_profile_is_listed() {
        let f = fixture(ConfigDir::Agents);
        let err = scope_timer_origin(
            TimerOrigin::Voice {
                device_id: "speaker".to_string(),
            },
            f.tool.execute(&json!({"action": "list"})),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("Permission denied"), "{err}");
    }

    /// The test session lands under the calling session profile's memory
    /// namespace, resolved from the profile rather than from a room id — so
    /// an ACP call writes its report where the operator already reads.
    #[tokio::test]
    async fn a_test_session_uses_the_session_profiles_namespace() {
        let mut state = ServeState::for_test_scripted(false, vec![test_response("ok")]);
        {
            let config = &mut Arc::get_mut(&mut state)
                .expect("uniquely owned immediately after construction")
                .config;
            config.tools.admin.enabled = true;
            config.discord = Some(crate::config::DiscordConfig {
                channel_ids: None,
                bot_token: "test".into(),
                rooms: vec![
                    crate::config::RoomConfig {
                        room_id: "!ops:x".into(),
                        profile: "ops".into(),
                        voice_pipeline: None,
                        name: None,
                        description: None,
                    },
                    crate::config::RoomConfig {
                        room_id: "!lounge:y".into(),
                        profile: "guest".into(),
                        voice_pipeline: None,
                        name: None,
                        description: None,
                    },
                ],
                allowed_users: vec![],
            });
            config.session_profiles.insert(
                "ops".to_string(),
                crate::config::SessionProfileConfig {
                    profile: "dev".to_string(),
                    permission: Some("admin".to_string()),
                    memory_namespace: Some("ops_ns".to_string()),
                    ..Default::default()
                },
            );
        }
        // A heartbeat test runs the real one-prompt path, which reads the
        // definition first — so the definition has to exist for the run to
        // reach the session at all.
        let ws = state.workspace.dir().to_path_buf();
        std::fs::create_dir_all(ws.join("heartbeat")).unwrap();
        std::fs::write(
            ws.join("heartbeat/x.md"),
            "---\nschedule: \"0 8 * * *\"\n---\nHeartbeat.\n",
        )
        .unwrap();
        let tool = TaskTestTool::new(Arc::clone(&state));
        from_session_profile(
            Some("ops"),
            tool.execute(&json!({"kind": "heartbeat", "name": "x"})),
        )
        .await
        .unwrap();
        // The session file, not only the report line: the namespace is what
        // routes it.
        let rows = state.autonomous_session_store.session_rows();
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].meta.namespace.as_deref(), Some("ops_ns"));
    }

    #[tokio::test]
    async fn the_admin_tools_are_edits() {
        for dir in ConfigDir::ALL {
            let f = fixture(dir);
            assert_eq!(f.tool.spec().kind, ToolKind::Edit, "{:?}", dir.tool_name());
            assert_eq!(f.tool.spec().name, dir.tool_name());
        }
        assert_eq!(
            ConfigDir::ALL.map(|d| d.tool_name()),
            [
                "agent_config",
                "autonomous_config",
                "heartbeat_config",
                "random_config",
                "timer_config"
            ]
        );
    }

    /// The same shape `autonomous.rs`'s `mod tests` builds: one final
    /// answer, no tool calls.
    fn test_response(text: &str) -> ChatResponse {
        ChatResponse {
            prompt_usage: None,
            text: Some(text.to_string()),
            tool_calls: Vec::new(),
            stop_reason: None,
        }
    }

    /// A `ServeState` whose scripted provider answers with `responses`, with
    /// the `ops` session profile allow-listed so the tool's gate is passable.
    fn test_state(responses: Vec<ChatResponse>) -> Arc<ServeState> {
        let mut state = ServeState::for_test_scripted(false, responses);
        {
            let config = &mut Arc::get_mut(&mut state)
                .expect("uniquely owned immediately after construction")
                .config;
            config.tools.admin.enabled = true;
            config.discord = Some(crate::config::DiscordConfig {
                channel_ids: None,
                bot_token: "test".into(),
                rooms: vec![
                    crate::config::RoomConfig {
                        room_id: "!ops:x".into(),
                        profile: "ops".into(),
                        voice_pipeline: None,
                        name: None,
                        description: None,
                    },
                    crate::config::RoomConfig {
                        room_id: "!lounge:y".into(),
                        profile: "guest".into(),
                        voice_pipeline: None,
                        name: None,
                        description: None,
                    },
                ],
                allowed_users: vec![],
            });
            config.session_profiles.insert(
                "ops".to_string(),
                crate::config::SessionProfileConfig {
                    profile: "dev".to_string(),
                    permission: Some("admin".to_string()),
                    ..Default::default()
                },
            );
        }
        state
    }

    fn test_tool(responses: Vec<ChatResponse>) -> (Arc<ServeState>, TaskTestTool) {
        let state = test_state(responses);
        let tool = TaskTestTool::new(Arc::clone(&state));
        (state, tool)
    }

    /// The invariant the whole design hangs on: `autonomous::is_due`
    /// anchors a task's cooldown on the latest session whose `room_id` is
    /// the task's name, so a test session must never claim that name.
    #[test]
    fn a_test_session_does_not_claim_the_task_name() {
        assert_eq!(
            test_room_id("autonomous", "journal"),
            "test:autonomous:journal"
        );
        assert_ne!(test_room_id("autonomous", "journal"), "journal");
        assert_eq!(
            test_room_id("heartbeat", "morning"),
            "test:heartbeat:morning"
        );
    }

    /// `enabled: false` is the case this tool exists for: the task runs
    /// anyway, on the production prompt assembly, and the session it used
    /// is closed so a later `session_list` does not show a running test.
    #[tokio::test]
    async fn a_disabled_task_can_be_tested_and_the_session_is_closed() {
        let (state, tool) = test_tool(vec![test_response("working"), test_response("DONE")]);
        let ws = state.workspace.dir().to_path_buf();
        std::fs::create_dir_all(ws.join("autonomous")).unwrap();
        std::fs::write(
            ws.join("autonomous/journal.md"),
            "---\nenabled: false\n---\nWrite the journal.\n",
        )
        .unwrap();

        let out = in_room(
            "!ops:x",
            tool.execute(&json!({"kind": "autonomous", "name": "journal"})),
        )
        .await
        .unwrap();

        assert!(
            out.contains("autonomous task 'journal' ran 2 turn(s) (replied)"),
            "{out}"
        );
        // The model's own answer is what is reported — proving the turn
        // really ran rather than merely created a session.
        assert!(out.contains("Result: DONE"), "{out}");
        assert!(
            out.contains("Session: sessions/default/autonomous/"),
            "the report should name the session, workspace-relative: {out}"
        );

        let rows = state.autonomous_session_store.session_rows();
        assert_eq!(rows.len(), 1, "one test, one session");
        assert_eq!(rows[0].meta.room_id, "test:autonomous:journal");
        assert!(rows[0].is_closed, "a finished test must not look running");

        // The definition's body went into the first user message exactly
        // as production assembles it.
        let history = state
            .autonomous_session_store
            .load_session(&rows[0].meta.session_id)
            .unwrap();
        let first = match &history[0].parts[0] {
            crate::provider::ContentPart::Text(t) => t.clone(),
            other => panic!("expected text, got {other:?}"),
        };
        assert!(first.starts_with("[Autonomous: journal]\n"), "{first}");
        assert!(first.ends_with("Write the journal.\n"), "{first}");
    }

    /// A test must never be a long run: the cap is what makes it a check
    /// on token appetite rather than a source of one.
    #[test]
    fn max_turns_is_capped_for_a_test() {
        assert_eq!(capped_test_turns(Some(50)), MAX_TEST_TURNS);
        assert_eq!(capped_test_turns(Some(MAX_TEST_TURNS)), MAX_TEST_TURNS);
        assert_eq!(capped_test_turns(Some(2)), 2);
        assert_eq!(capped_test_turns(Some(0)), 1, "zero would test nothing");
        assert_eq!(
            capped_test_turns(None),
            0,
            "`0` is the sentinel for \"use the definition's own max_turns\""
        );
    }

    /// Two answers are scripted; a one-turn run consumes only the first,
    /// which is what `Result: first` pins.
    #[tokio::test]
    async fn a_heartbeat_test_runs_exactly_one_turn() {
        let (state, tool) = test_tool(vec![test_response("first"), test_response("second")]);
        let ws = state.workspace.dir().to_path_buf();
        std::fs::create_dir_all(ws.join("heartbeat")).unwrap();
        std::fs::write(
            ws.join("heartbeat/morning.md"),
            "---\nschedule: \"0 8 * * *\"\n---\nWake up.\n",
        )
        .unwrap();

        let out = in_room(
            "!ops:x",
            tool.execute(&json!({"kind": "heartbeat", "name": "morning"})),
        )
        .await
        .unwrap();

        assert!(out.contains("1 turn(s) (replied)"), "{out}");
        assert!(out.contains("Result: first"), "{out}");
        assert!(!out.contains("second"), "a second turn was run: {out}");

        let rows = state.autonomous_session_store.session_rows();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].meta.room_id, "test:heartbeat:morning");
        assert!(rows[0].is_closed);
    }

    /// The room gate comes first — before `kind` or `name` are read — and
    /// an unknown `kind` names one of two directories or is refused.
    #[tokio::test]
    async fn task_test_is_refused_without_a_chat_room() {
        let (_state, tool) = test_tool(vec![test_response("ok")]);

        // No `TimerOrigin::Chat` scope at all is `/rpc`, `/acp` and voice.
        let err = tool
            .execute(&json!({"kind": "autonomous", "name": "journal"}))
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("Permission denied"), "{err}");

        // A room is not the only thing that can be wrong: `kind` names one
        // of two definition directories, and anything else is refused
        // before a file is read.
        let err = in_room(
            "!ops:x",
            tool.execute(&json!({"kind": "agents", "name": "reviewer"})),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("heartbeat"), "{err}");

        // A `max_turns` that is present but not a non-negative integer is
        // refused, not read as "omitted" — a caller that asked for a cap
        // must not silently get the definition's own.
        for bad in [json!(-1), json!("5"), json!(3.5)] {
            let err = in_room(
                "!ops:x",
                tool.execute(&json!({"kind": "autonomous", "name": "journal", "max_turns": bad})),
            )
            .await
            .unwrap_err()
            .to_string();
            assert!(err.contains("max_turns"), "{bad}: {err}");
            assert!(err.contains("non-negative integer"), "{bad}: {err}");
        }
    }
    /// A disabled group registers nothing — not four tools that
    /// always refuse. The difference matters: the model cannot ask for a
    /// tool it was never offered, and a refusal it can discover still tells
    /// it that this surface exists.
    #[tokio::test]
    async fn disabled_admin_means_no_registration() {
        let (_dir, root, ws) = test_workspace();
        let serve_state = test_state(vec![test_response("ok")]);
        let set = Arc::new(ToolSet::new(
            Vec::new(),
            Vec::new(),
            &crate::config::Config::for_test(),
        ));
        let mut config = Config::for_test();
        config.tools.admin.enabled = false;
        assert!(!config.group_registered(ToolGroup::Admin));

        register_admin_tools(&set, &root, config, ws, None, serve_state).await;

        assert!(
            set.specs_filtered(|_| true).await.is_empty(),
            "admin is disabled: none of the admin tools may be registered"
        );
    }

    /// One effective listing is all it takes, registering exactly four tools: the
    /// admin-gated `ConfigTool`s (three of the four in `ConfigDir::ALL`;
    /// `timer_config` is registered outside this path) plus `task_test`. Check the
    /// specs for both unique names and their edit classification.
    #[tokio::test]
    async fn a_listed_enabled_admin_registers_all_four() {
        let (_dir, root, ws) = test_workspace();
        let serve_state = test_state(vec![test_response("ok")]);
        let set = Arc::new(ToolSet::new(
            Vec::new(),
            Vec::new(),
            &crate::config::Config::for_test(),
        ));
        let mut config = Config::for_test();
        config.tools.admin.enabled = true;
        config.discord = Some(crate::config::DiscordConfig {
            channel_ids: None,
            bot_token: "test".into(),
            rooms: vec![
                crate::config::RoomConfig {
                    room_id: "!ops:x".into(),
                    profile: "ops".into(),
                    voice_pipeline: None,
                    name: None,
                    description: None,
                },
                crate::config::RoomConfig {
                    room_id: "!lounge:y".into(),
                    profile: "guest".into(),
                    voice_pipeline: None,
                    name: None,
                    description: None,
                },
            ],
            allowed_users: vec![],
        });

        config.permission_profiles.insert(
            "ops".to_string(),
            crate::config::PermissionProfileConfig {
                tools: vec![ToolGroup::Admin],
            },
        );

        register_admin_tools(&set, &root, config, ws, None, serve_state).await;

        let mut names: Vec<String> = set
            .specs_filtered(|_| true)
            .await
            .into_iter()
            .map(|s| s.name.to_string())
            .collect();
        names.sort();
        assert_eq!(
            names,
            [
                "agent_config",
                "autonomous_config",
                "heartbeat_config",
                "task_test",
            ]
        );

        let specs = set.specs_filtered(|_| true).await;
        assert_eq!(specs.len(), 4, "each name registered once");
        assert!(
            specs.iter().all(|spec| spec.kind == ToolKind::Edit),
            "every admin tool is an edit"
        );
    }

    /// The seam the whole-branch review found untested: `after_write`
    /// refreshes both halves — `set_agents` (what `execute` dispatches
    /// from) and `replace_spec` (what the model is *offered*) — so a
    /// definition written while the agent runs is immediately
    /// advertised and callable, not one of the two. Asserted end to end:
    /// one `ToolSet`, one `Arc<SubagentTool>` in it, one `ConfigTool`
    /// wired to both by `Weak` exactly as `serve` wires them.
    #[tokio::test]
    async fn a_written_agent_definition_is_offered_and_callable() {
        let (_dir, root, ws) = test_workspace();
        let subagent = Arc::new(SubagentTool::new(Vec::new(), false));
        let set = Arc::new(ToolSet::new(
            vec![Box::new(Arc::clone(&subagent)) as Box<dyn Tool>],
            Vec::new(),
            &crate::config::Config::for_test(),
        ));
        let mut config = Config::for_test();
        config.tools.admin.enabled = true;
        config.discord = Some(crate::config::DiscordConfig {
            channel_ids: None,
            bot_token: "test".into(),
            rooms: vec![
                crate::config::RoomConfig {
                    room_id: "!ops:x".into(),
                    profile: "ops".into(),
                    voice_pipeline: None,
                    name: None,
                    description: None,
                },
                crate::config::RoomConfig {
                    room_id: "!lounge:y".into(),
                    profile: "guest".into(),
                    voice_pipeline: None,
                    name: None,
                    description: None,
                },
            ],
            allowed_users: vec![],
        });
        config.session_profiles.insert(
            "ops".to_string(),
            crate::config::SessionProfileConfig {
                profile: "dev".to_string(),
                permission: Some("admin".to_string()),
                ..Default::default()
            },
        );
        let tool = ConfigTool::new(
            ConfigDir::Agents,
            root.clone(),
            config,
            ws,
            Some(Arc::downgrade(&subagent)),
            Arc::downgrade(&set),
        );

        // Nothing is advertised before the write: the set was built
        // around an empty definition list.
        let before = set
            .specs_filtered(|n| n == crate::tools::subagent::SUBAGENT_TOOL_NAME)
            .await;
        assert!(
            !before[0].description.contains("reviewer"),
            "{}",
            before[0].description
        );

        call(
            &tool,
            json!({
                "action": "write",
                "name": "reviewer",
                "content": "---
description: Reviews a diff.
---
You are a reviewer.
"
            }),
        )
        .await
        .unwrap();

        // (a) Offered: the spec the model is handed now lists it — this
        // is `replace_spec` having been reached, since `specs_filtered`
        // reads `ToolSet`'s own copy.
        let after = set
            .specs_filtered(|n| n == crate::tools::subagent::SUBAGENT_TOOL_NAME)
            .await;
        assert_eq!(after.len(), 1, "replace, not append");
        assert!(
            after[0].description.contains("reviewer"),
            "{}",
            after[0].description
        );
        assert!(
            after[0].description.contains("Reviews a diff."),
            "{}",
            after[0].description
        );

        // (b) Callable: a dispatch by that name resolves in the live
        // list and runs a real nested turn — this is `set_agents` having
        // been reached. A `TurnContext` is scoped by hand, the pattern
        // the subagent tests use, since `execute` only ever reads it
        // through `current_turn_context()`.
        let provider: Arc<dyn crate::provider::Provider> = Arc::new(
            crate::serve::StubProvider::new(vec![test_response("reviewed")]),
        );
        let state = ServeState::for_test_scripted(false, vec![test_response("unused")]);
        let ctx = Arc::new(crate::serve::TurnContext {
            state,
            provider: Arc::clone(&provider),
            progress: Arc::new(crate::serve::NullProgress),
            visible_specs: set.specs_filtered(|_| true).await.into(),
            timer_origin: None,
            session_id: None,
            subagent_depth: 0,
            session_profile: "default".into(),
        });
        let out = crate::serve::scope_turn_context(
            ctx,
            in_room(
                "!ops:x",
                subagent.execute(&json!({"agent": "reviewer", "prompt": "Review this."})),
            ),
        )
        .await
        .unwrap();
        assert!(out.contains("reviewed"), "{out}");
    }

    const POMODORO: &str = "---\ncycles: 4\nsteps:\n  - { label: Focus, minutes: 25 }\n  - { label: Break, minutes: 5 }\n---\nStretch on breaks.\n";

    /// Presets are not the operator's land: a room whose profile has no
    /// `admin`, on a host with `[tools.admin]` off, still lists, writes and
    /// reads them — into a workspace that has no `timer/` directory yet.
    #[tokio::test]
    async fn timer_config_works_in_a_room_without_admin() {
        let mut f = fixture(ConfigDir::Timer);
        f.tool.config.tools.admin.enabled = false;
        std::fs::remove_dir_all(f.root.join("timer")).ok();
        let tool = &f.tool;
        let run = |input: serde_json::Value| {
            in_room("!lounge:y", async move { tool.execute(&input).await })
        };
        assert_eq!(
            run(json!({"action": "list"})).await.unwrap(),
            "No timer definitions."
        );
        run(json!({"action": "write", "name": "pomodoro", "content": POMODORO}))
            .await
            .unwrap();
        assert_eq!(run(json!({"action": "list"})).await.unwrap(), "pomodoro");
        assert_eq!(
            run(json!({"action": "read", "name": "pomodoro"}))
                .await
                .unwrap(),
            POMODORO
        );
        assert_eq!(f.tool.spec().group, None);
    }

    #[tokio::test]
    async fn timer_config_refuses_a_bad_preset() {
        let f = fixture(ConfigDir::Timer);
        let err = call(
            &f.tool,
            json!({"action": "write", "name": "broken", "content": "---\nsteps: []\n---\n"}),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("broken.md") && err.contains("at least one step"),
            "{err}"
        );
        assert!(!f.root.join("timer/broken.md").exists());
    }

    /// A preset over the size caps is refused before it lands, the way a
    /// broken one is.
    #[tokio::test]
    async fn timer_config_refuses_an_oversized_preset() {
        let f = fixture(ConfigDir::Timer);
        let content = format!(
            "---\nsteps:\n{}\n---\n",
            (0..=crate::timer_config::MAX_STEPS)
                .map(|i| format!("  - {{ label: S{i}, minutes: 1 }}"))
                .collect::<Vec<_>>()
                .join("\n")
        );
        let err = call(
            &f.tool,
            json!({"action": "write", "name": "big", "content": content}),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("big.md") && err.contains("at most"), "{err}");
        assert!(!f.root.join("timer/big.md").exists());
    }

    #[tokio::test]
    async fn timer_config_has_no_set_enabled() {
        let f = fixture(ConfigDir::Timer);
        let err = call(
            &f.tool,
            json!({"action": "set_enabled", "name": "pomodoro", "enabled": false}),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("timer_config") && err.contains("preset"),
            "{err}"
        );
    }
}
