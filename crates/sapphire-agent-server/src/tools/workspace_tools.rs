use crate::config::NamespaceAccess;
use crate::provider::ToolSpec;
use crate::tools::{Tool, ToolKind};
use anyhow::{Context, Result};
use async_trait::async_trait;
use jiff::Timestamp;
use sapphire_framework::workspace::{FtsQuery, VectorQuery, WorkspaceState};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::Path;
use std::sync::Arc;

// ---------------------------------------------------------------------------
// Shared helper
// ---------------------------------------------------------------------------

fn lock(state: &WorkspaceState) -> &WorkspaceState {
    state
}

// ---------------------------------------------------------------------------
// Active memory namespace
// ---------------------------------------------------------------------------
//
// The memory tool needs to know which namespace to write under
// (`memory/<namespace>/<category>/<slug>.md`). The choice is per chat
// turn — Matrix/Discord rooms and pinned API sessions each map to their
// own namespace via Config — but the Tool trait's `execute(input)` API
// has no per-call context. Bridging that with a `tokio::task_local` lets
// the agent and serve loops scope each tool execution without changing
// the trait, and keeps the default ("default") behaviour for any future
// caller that forgets to scope.

tokio::task_local! {
    static MEMORY_NAMESPACE_TL: Vec<NamespaceAccess>;
}

/// Run `fut` with `MEMORY_NAMESPACE_TL` set to `chain`: the caller's
/// namespace first, then every namespace it reaches through `include`
/// (`Config::resolve_namespace_access`). Used by the agent / API serve
/// loops to scope per-turn tool executions. The memory tools default to
/// the first entry and may be pointed at any other.
pub fn scope_memory_namespace<F: std::future::Future>(
    chain: Vec<NamespaceAccess>,
    fut: F,
) -> impl std::future::Future<Output = F::Output> {
    MEMORY_NAMESPACE_TL.scope(chain, fut)
}

/// The namespaces this turn's memory tools may use, own first, with whether
/// each is writable. Falls back to `[default, writable]` outside a
/// `scope_memory_namespace` (or for an empty scope).
pub(crate) fn current_memory_chain() -> Vec<NamespaceAccess> {
    MEMORY_NAMESPACE_TL
        .try_with(|chain| chain.clone())
        .ok()
        .filter(|chain| !chain.is_empty())
        .unwrap_or_else(|| {
            vec![NamespaceAccess {
                name: crate::config::DEFAULT_NAMESPACE_NAME.to_string(),
                writable: true,
            }]
        })
}

/// The namespace this turn's tool calls should read/write under. Falls
/// back to `"default"` when called outside a `scope_memory_namespace`.
///
/// `pub(crate)` rather than private: `tools::subagent` reads it too, so
/// a subagent's own memory-tool calls land in the same namespace as the
/// conversation that delegated to it, the same way `scope_memory_namespace`
/// already scopes every other tool call in a turn.
pub(crate) fn current_memory_namespace() -> String {
    current_memory_chain().swap_remove(0).name
}

// ---------------------------------------------------------------------------
// memory
// ---------------------------------------------------------------------------

/// Validate a `category` or `slug` segment: non-empty, no path separators,
/// no parent-dir components, no leading dot.
fn validate_segment(kind: &str, value: &str) -> Result<()> {
    if value.is_empty() {
        anyhow::bail!("{kind} must not be empty");
    }
    if value == "." || value == ".." {
        anyhow::bail!("{kind} must not be '.' or '..'");
    }
    if value.starts_with('.') {
        anyhow::bail!("{kind} must not start with '.'");
    }
    if value.contains('/') || value.contains('\\') || value.contains('\0') {
        anyhow::bail!("{kind} must not contain path separators: {value:?}");
    }
    Ok(())
}

const MEMORY_CATEGORY_GUIDE: &str = "Category is mandatory and free-form, but prefer these conventions: \
     'daily' (date-stamped daily logs, slug = YYYY-MM-DD), \
     'dictionary' (short term/definition lookups for names, acronyms, jargon), \
     'knowledge' (longer-form facts, procedures, decisions, learnings — default when unsure). \
     Other categories (e.g. 'recipe', 'project') may be introduced freely.";

/// The optional `namespace` argument: absent or `null` means this
/// conversation's own namespace; anything but a string is an error rather
/// than a silent fall-back to the own namespace.
fn namespace_arg(input: &Value) -> Result<Option<&str>> {
    match input.get("namespace") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(ns)) => Ok(Some(ns)),
        Some(other) => anyhow::bail!("namespace must be a string, got {other}"),
    }
}

/// `memory/<namespace>/<category>/<slug>.md`, relative and absolute.
/// `namespace` absent means this turn's own; present, it must be one of
/// `current_memory_chain()`, and with `write` set it must be writable.
fn memory_entry_path(
    state: &WorkspaceState,
    namespace: Option<&str>,
    category: &str,
    slug: &str,
    write: bool,
) -> Result<(String, std::path::PathBuf)> {
    memory_entry_target(state, namespace, category, slug, write).map(|(rel, abs, _)| (rel, abs))
}

/// `memory_entry_path`, plus whether the resolved namespace is writable
/// here (always true when `write` is set, or the call fails).
fn memory_entry_target(
    state: &WorkspaceState,
    namespace: Option<&str>,
    category: &str,
    slug: &str,
    write: bool,
) -> Result<(String, std::path::PathBuf, bool)> {
    validate_segment("category", category)?;
    validate_segment("slug", slug)?;
    let chain = current_memory_chain();
    let (namespace, writable) = match namespace {
        None => (chain[0].name.clone(), chain[0].writable),
        Some(ns) => {
            validate_segment("namespace", ns)?;
            let Some(entry) = chain.iter().find(|c| c.name == ns) else {
                anyhow::bail!(
                    "namespace '{ns}' is not available here; choose one of: {}",
                    chain
                        .iter()
                        .map(|c| c.name.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                );
            };
            (ns.to_string(), entry.writable)
        }
    };
    if write && !writable {
        anyhow::bail!("namespace '{namespace}' is read-only here");
    }
    let rel = format!("memory/{namespace}/{category}/{slug}.md");
    let abs = lock(state).workspace.root.join(&rel);
    Ok((rel, abs, writable))
}

/// YAML frontmatter tracked on each memory entry file.
#[derive(Debug, Default, Serialize, Deserialize)]
struct MemoryMeta {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    created_at: Option<Timestamp>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    updated_at: Option<Timestamp>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_read_at: Option<Timestamp>,
    #[serde(default)]
    read_count: u64,
}

/// Parse a memory file into `(meta, body)`. Files without frontmatter yield
/// a default `MemoryMeta` and the full raw content as body (enables seamless
/// migration of pre-existing files).
fn parse_memory_file(raw: &str) -> (MemoryMeta, String) {
    match crate::frontmatter::split(raw) {
        Some((fm, body)) => {
            let meta: MemoryMeta = serde_norway::from_str(fm).unwrap_or_default();
            let body = body.trim_start_matches(['\n', '\r']).to_string();
            (meta, body)
        }
        None => (MemoryMeta::default(), raw.to_string()),
    }
}

/// Serialize `(meta, body)` back into a Markdown file with YAML frontmatter.
fn serialize_memory_file(meta: &MemoryMeta, body: &str) -> Result<String> {
    let fm = serde_norway::to_string(meta).context("failed to serialize memory frontmatter")?;
    let body_trimmed = body.trim_start_matches(['\n', '\r']);
    Ok(format!("---\n{fm}---\n\n{body_trimmed}"))
}

fn memory_entry_schema(include_content: bool) -> serde_json::Value {
    let mut props = serde_json::Map::new();
    props.insert(
        "category".into(),
        json!({
            "type": "string",
            "description": "Category directory under memory/, e.g. \"knowledge\", \"dictionary\", \"daily\"."
        }),
    );
    props.insert(
        "slug".into(),
        json!({
            "type": "string",
            "description": "File stem (without .md), e.g. \"sapphire-agent-memory-design\" or \"2026-04-10\"."
        }),
    );
    props.insert(
        "namespace".into(),
        json!({
            "type": "string",
            "description": "Memory namespace to use, from the list under # Memory. Omit for this conversation's own namespace. Namespaces marked (read-only) there can be read but not written."
        }),
    );
    let mut required = vec!["category", "slug"];
    if include_content {
        props.insert(
            "content".into(),
            json!({
                "type": "string",
                "description": "Full file content."
            }),
        );
        required.push("content");
    }
    json!({
        "type": "object",
        "properties": props,
        "required": required,
    })
}

// -- memory_add --------------------------------------------------------------

/// Create a new one-file memory entry under `memory/<category>/<slug>.md`.
pub struct MemoryAddTool {
    state: Arc<WorkspaceState>,
    spec: ToolSpec,
}

impl MemoryAddTool {
    pub fn new(state: Arc<WorkspaceState>) -> Self {
        let description = format!(
            "Create a new memory entry at memory/<category>/<slug>.md. \
             Fails if the file already exists (use memory_update to overwrite). \
             Each file holds one self-contained entry retrievable via workspace_search (when file tools are available). {MEMORY_CATEGORY_GUIDE}"
        );
        Self {
            state,
            spec: ToolSpec {
                kind: ToolKind::Edit,
                group: None,
                name: "memory_add".into(),
                description: description.into(),
                input_schema: memory_entry_schema(true),
            },
        }
    }
}

#[async_trait]
impl Tool for MemoryAddTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    async fn execute(&self, input: &serde_json::Value) -> Result<String> {
        let category = input["category"].as_str().context("missing 'category'")?;
        let slug = input["slug"].as_str().context("missing 'slug'")?;
        let content = input["content"].as_str().context("missing 'content'")?;
        let (rel, abs) =
            memory_entry_path(&self.state, namespace_arg(input)?, category, slug, true)?;
        if abs.exists() {
            anyhow::bail!("{rel} already exists; use memory_update to overwrite");
        }
        let now = Timestamp::now();
        let meta = MemoryMeta {
            created_at: Some(now),
            updated_at: Some(now),
            last_read_at: None,
            read_count: 0,
        };
        let serialized = serialize_memory_file(&meta, content)?;
        lock(&self.state)
            .write_file(Path::new(&rel), &serialized)
            .with_context(|| format!("Failed to write {rel}"))?;
        Ok(format!("Created {rel}"))
    }
}

// -- memory_update -----------------------------------------------------------

/// Overwrite an existing memory entry.
pub struct MemoryUpdateTool {
    state: Arc<WorkspaceState>,
    spec: ToolSpec,
}

impl MemoryUpdateTool {
    pub fn new(state: Arc<WorkspaceState>) -> Self {
        Self {
            state,
            spec: ToolSpec {
                kind: ToolKind::Edit,
                group: None,
                name: "memory_update".into(),
                description: "Overwrite an existing memory entry at \
                    memory/<category>/<slug>.md. Fails if the file does not exist \
                    (use memory_add to create it)."
                    .into(),
                input_schema: memory_entry_schema(true),
            },
        }
    }
}

#[async_trait]
impl Tool for MemoryUpdateTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    async fn execute(&self, input: &serde_json::Value) -> Result<String> {
        let category = input["category"].as_str().context("missing 'category'")?;
        let slug = input["slug"].as_str().context("missing 'slug'")?;
        let content = input["content"].as_str().context("missing 'content'")?;
        let (rel, abs) =
            memory_entry_path(&self.state, namespace_arg(input)?, category, slug, true)?;
        if !abs.exists() {
            anyhow::bail!("{rel} does not exist; use memory_add to create it");
        }
        let raw = std::fs::read_to_string(&abs).with_context(|| format!("Failed to read {rel}"))?;
        let (mut meta, _old_body) = parse_memory_file(&raw);
        let now = Timestamp::now();
        meta.updated_at = Some(now);
        if meta.created_at.is_none() {
            meta.created_at = Some(now);
        }
        let serialized = serialize_memory_file(&meta, content)?;
        lock(&self.state)
            .write_file(Path::new(&rel), &serialized)
            .with_context(|| format!("Failed to write {rel}"))?;
        Ok(format!("Updated {rel}"))
    }
}

// -- memory_append -----------------------------------------------------------

/// Append to a memory entry, creating it if missing.
pub struct MemoryAppendTool {
    state: Arc<WorkspaceState>,
    spec: ToolSpec,
}

impl MemoryAppendTool {
    pub fn new(state: Arc<WorkspaceState>) -> Self {
        Self {
            state,
            spec: ToolSpec {
                kind: ToolKind::Edit,
                group: None,
                name: "memory_append".into(),
                description: "Append content to the end of a memory entry at \
                    memory/<category>/<slug>.md, creating the file if it does \
                    not exist. Cheaper than memory_read + memory_update when you \
                    just want to tack a new observation onto an existing note. \
                    A blank line is inserted between the existing body and the \
                    new content; add your own Markdown heading if you want a \
                    section break. Frontmatter counters (updated_at) are \
                    maintained automatically."
                    .into(),
                input_schema: memory_entry_schema(true),
            },
        }
    }
}

#[async_trait]
impl Tool for MemoryAppendTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    async fn execute(&self, input: &serde_json::Value) -> Result<String> {
        let category = input["category"].as_str().context("missing 'category'")?;
        let slug = input["slug"].as_str().context("missing 'slug'")?;
        let content = input["content"].as_str().context("missing 'content'")?;
        let (rel, abs) =
            memory_entry_path(&self.state, namespace_arg(input)?, category, slug, true)?;
        let now = Timestamp::now();

        let (meta, new_body, created) = if abs.exists() {
            let raw =
                std::fs::read_to_string(&abs).with_context(|| format!("Failed to read {rel}"))?;
            let (mut meta, old_body) = parse_memory_file(&raw);
            meta.updated_at = Some(now);
            if meta.created_at.is_none() {
                meta.created_at = Some(now);
            }
            let trimmed = old_body.trim_end_matches(['\n', '\r']);
            let new_body = if trimmed.is_empty() {
                content.to_string()
            } else {
                format!("{trimmed}\n\n{content}")
            };
            (meta, new_body, false)
        } else {
            let meta = MemoryMeta {
                created_at: Some(now),
                updated_at: Some(now),
                last_read_at: None,
                read_count: 0,
            };
            (meta, content.to_string(), true)
        };

        let serialized = serialize_memory_file(&meta, &new_body)?;
        lock(&self.state)
            .write_file(Path::new(&rel), &serialized)
            .with_context(|| format!("Failed to write {rel}"))?;
        Ok(if created {
            format!("Created {rel}")
        } else {
            format!("Appended to {rel}")
        })
    }
}

// -- memory_read -------------------------------------------------------------

/// Read a memory entry and bump its access counters.
pub struct MemoryReadTool {
    state: Arc<WorkspaceState>,
    spec: ToolSpec,
}

impl MemoryReadTool {
    pub fn new(state: Arc<WorkspaceState>) -> Self {
        Self {
            state,
            spec: ToolSpec {
                kind: ToolKind::Read,
                group: None,
                name: "memory_read".into(),
                description: "Read a memory entry at memory/<category>/<slug>.md \
                    and return its body. Side effect: updates the file's \
                    frontmatter (last_read_at = now, read_count += 1) so that \
                    recency and frequency can inform future weighting, \
                    except in a namespace that is read-only here. \
                    Use file_read instead for a non-tracking read."
                    .into(),
                input_schema: memory_entry_schema(false),
            },
        }
    }
}

#[async_trait]
impl Tool for MemoryReadTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    async fn execute(&self, input: &serde_json::Value) -> Result<String> {
        let category = input["category"].as_str().context("missing 'category'")?;
        let slug = input["slug"].as_str().context("missing 'slug'")?;
        let (rel, abs, writable) =
            memory_entry_target(&self.state, namespace_arg(input)?, category, slug, false)?;
        if !abs.exists() {
            anyhow::bail!("{rel} does not exist");
        }
        let raw = std::fs::read_to_string(&abs).with_context(|| format!("Failed to read {rel}"))?;
        let (mut meta, body) = parse_memory_file(&raw);
        // A namespace this turn may only read is never rewritten, not even
        // for the read counters.
        if !writable {
            return Ok(body);
        }
        meta.last_read_at = Some(Timestamp::now());
        meta.read_count = meta.read_count.saturating_add(1);
        let serialized = serialize_memory_file(&meta, &body)?;
        if let Err(e) = lock(&self.state).write_file(Path::new(&rel), &serialized) {
            tracing::warn!("memory_read: failed to persist counters for {rel}: {e:#}");
        }
        Ok(body)
    }
}

// -- memory_remove -----------------------------------------------------------

/// Delete a memory entry.
pub struct MemoryRemoveTool {
    state: Arc<WorkspaceState>,
    spec: ToolSpec,
}

impl MemoryRemoveTool {
    pub fn new(state: Arc<WorkspaceState>) -> Self {
        Self {
            state,
            spec: ToolSpec {
                kind: ToolKind::Delete,
                group: None,
                name: "memory_remove".into(),
                description: "Delete a memory entry at memory/<category>/<slug>.md.".into(),
                input_schema: memory_entry_schema(false),
            },
        }
    }
}

#[async_trait]
impl Tool for MemoryRemoveTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    async fn execute(&self, input: &serde_json::Value) -> Result<String> {
        let category = input["category"].as_str().context("missing 'category'")?;
        let slug = input["slug"].as_str().context("missing 'slug'")?;
        let (rel, abs) =
            memory_entry_path(&self.state, namespace_arg(input)?, category, slug, true)?;
        if !abs.exists() {
            anyhow::bail!("{rel} does not exist");
        }
        std::fs::remove_file(&abs).with_context(|| format!("Failed to remove {rel}"))?;
        Ok(format!("Removed {rel}"))
    }
}

// ---------------------------------------------------------------------------
// workspace_search
// ---------------------------------------------------------------------------

/// Split a stored path into its workspace-relative form, with `/`
/// separators whatever the host uses. The retrieve layer stores the path a
/// walk produced, so on Windows it carries `\` and a `\\?\` verbatim
/// prefix; a caller-facing prefix like `memory/` has to be compared against
/// that form or it matches nothing there (#522's review).
fn stored_rel(path: &str, root: &std::path::Path) -> Option<String> {
    // Compare on the string, not as a `Path`: a Windows walk stores `\`,
    // and on a POSIX host `Path::strip_prefix` would not read that as a
    // separator, so the same stored path would resolve on one host and not
    // the other. Both separators are accepted; both become `/`.
    //
    // Normalise both sides to the same shape: separators as `/`, no
    // verbatim prefix, and a leading `/` kept on both so a rooted path
    // still matches a rooted root. A Windows temp dir can be handed to the
    // index with the prefix and to the tool without it; dropping it from
    // one side only left `ws/...` against `/ws`, which matched nothing, and
    // the visibility filter then kept every hit (#522, Windows CI).
    let norm = |p: &str| {
        let p = p
            .strip_prefix(r"\\?\")
            .or_else(|| p.strip_prefix(r"\\.\"))
            .unwrap_or(p);
        let p = p.replace(['\\', '/'], "/");
        if p.starts_with('/') {
            p
        } else {
            format!("/{p}")
        }
    };
    let root = norm(&root.to_string_lossy());
    let root = root.trim_end_matches('/');
    let path = norm(path);
    let rest = path
        .strip_prefix(root)
        .filter(|r| r.is_empty() || r.starts_with('/'))
        .map(|r| r.trim_start_matches('/').to_string());
    if rest.is_some() {
        return rest;
    }
    // A segment of the path that merely *starts with* a segment of the root
    // is a different directory (`/home/fum/ws-sessions` against a root of
    // `/home/fum/ws`), not a descendant of it, so the relation fails here
    // rather than reading the sibling as `ws-sessions/...`.
    let parts: Vec<&str> = path.trim_matches('/').split('/').collect();
    let root_parts: Vec<&str> = root.trim_matches('/').split('/').collect();
    if parts.len() > root_parts.len()
        && parts[..root_parts.len()]
            .iter()
            .zip(&root_parts)
            .any(|(p, r)| p.starts_with(r) && p != r)
    {
        return None;
    }
    // A path outside the root is still relatable when it sits under a path
    // that *ends* with the root's segments: the sessions directory may be
    // configured away from `<workspace>/sessions`, and its hits must be
    // filtered like any other. Matching the tail, rather than the whole
    // root, is what lets `/home/fum/ws/data/sessions/...` relate to a root
    // of `/home/fum/ws` as `data/sessions/...`; a path that merely shares a
    // prefix (`/home/fum/ws-annex/...`) is not under it and stays `None`.
    // Segment-wise, and a segment matches only when it *starts with* the
    // root's segment: the sessions directory is often a sibling of the
    // workspace (`/home/fum/ws` against `/home/fum/ws-sessions`), and the
    // root's last segment is the one that carries that relationship. A
    // segment that merely shares a prefix with an earlier one (`/home/fum`
    // against `/home/fumws`) is not the same directory.
    let tail: Vec<&str> = root
        .trim_matches('/')
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();
    if tail.is_empty() {
        return None;
    }
    let parts: Vec<&str> = path
        .trim_matches('/')
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();
    if parts.len() <= tail.len() {
        return None;
    }
    let (head, rest) = parts.split_at(parts.len() - tail.len());
    let matched = head.iter().zip(tail.iter()).all(|(p, t)| p.starts_with(t));
    if !matched {
        return None;
    }
    let out = rest.join("/");
    (!out.is_empty()).then_some(out)
}

/// The tree the index partitions memory by, relative to the workspace root.
/// The sessions tree is not a constant: `Config::sessions_dir` may point it
/// anywhere, so it is passed in (see [`hidden_namespace_tree`]).
const MEMORY_TREE: &str = "memory";

/// The namespace directories this turn may see, one per namespace in its
/// chain: its own, and the ones it includes. The same chain the memory
/// and session tools scope by, so `workspace_search` cannot reach further
/// than the system prompt already lets it (#219).
fn visible_namespaces() -> Vec<String> {
    current_memory_chain().into_iter().map(|a| a.name).collect()
}

/// Whether a workspace-relative path (as `stored_rel` renders it, `/`
/// separated) is inside one of the partitioned trees — `memory/`, and
/// whichever directory holds the sessions — but outside everything this
/// turn may see.
///
/// A path with no namespace segment — `memory/notes.md`, `sessions/x.jsonl`
/// — is not partitioned and stays visible. So is anything outside the two
/// trees, whatever it is called.
fn is_hidden_namespace_path(rel: &str, visible: &[String], sessions_tree: Option<&str>) -> bool {
    // The sessions tree may be more than one segment (`data/sessions`), so
    // the remainder is whatever follows the tree, not just one segment.
    let partitioned = rel == MEMORY_TREE
        || rel.starts_with("memory/")
        || sessions_tree.is_some_and(|t| rel == t || rel.starts_with(&format!("{t}/")));
    if !partitioned {
        return false;
    }
    // The namespace is the segment immediately after the tree, and it is a
    // *directory*: `memory/notes.md` is a file directly under the tree, not
    // a namespace called `notes.md`. Only a segment followed by another `/`
    // is one.
    let after_tree = if let Some(r) = rel.strip_prefix("memory/") {
        r
    } else {
        let t = sessions_tree.expect("checked above");
        &rel[t.len() + 1..]
    };
    let Some((ns, after)) = after_tree.split_once('/') else {
        return false;
    };
    if ns.is_empty() || after.is_empty() {
        return false;
    }
    // A leading dot is not a namespace: `memory/.obsidian/` is a directory
    // inside `memory/`, not a namespace called `.obsidian`.
    if ns.starts_with('.') {
        return false;
    }
    !visible.iter().any(|v| v == ns)
}

/// The workspace-relative tree the sessions directory sits in, when it is
/// one: `Some("sessions")` for the default `<workspace>/sessions`, and for a
/// configured directory inside the workspace. `None` when the sessions live
/// outside the workspace root — there is nothing under the root to filter,
/// and [`stored_rel`] relates such paths by their tail instead.
fn hidden_namespace_tree(root: &Path, sessions_dir: &Path) -> Option<String> {
    let norm = |p: &Path| {
        p.components()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join("/")
    };
    let root = norm(root).trim_matches('/').to_string();
    let dir = norm(sessions_dir).trim_matches('/').to_string();
    let rest = dir.strip_prefix(&root)?.trim_start_matches('/');
    if rest.is_empty() {
        // The sessions directory *is* the workspace root: every hit would be
        // a session, and filtering them all would empty every search.
        return None;
    }
    Some(rest.to_string())
}

/// Resolve the optional `path` argument into the retrieve layer's
/// workspace-root-absolute prefix. The retrieve layer matches documents by
/// `path.starts_with(prefix)`, where the stored path is absolute, so a
/// relative prefix like `memory/` would silently match nothing.
fn search_path_prefix(own: &WorkspaceState, input: &Value) -> Result<Option<std::path::PathBuf>> {
    match input.get("path") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(rel)) => {
            anyhow::ensure!(!rel.is_empty(), "'path' must not be empty");
            anyhow::ensure!(!rel.contains('\0'), "'path' must not contain NUL: {rel:?}");
            let rel = rel.trim_start_matches('/');
            anyhow::ensure!(!rel.is_empty(), "'path' must not be '/'");
            anyhow::ensure!(
                !rel.split('/').any(|seg| seg == "." || seg == ".."),
                "'path' must not contain '.' or '..' components: {rel:?}"
            );
            let root = lock(own).workspace.root.clone();
            // The retrieve layer matches with a raw string `starts_with`, so an
            // unanchored prefix like `memory` would also swallow `memory-annexes/`.
            // Anchor on a separator instead, in whichever form the host's own
            // paths use: `rel` arrives with `/` because that is what a caller
            // types, but on Windows the stored paths carry `\`, so a prefix
            // ending in `/` matches nothing there (#522's review).
            let sep = std::path::MAIN_SEPARATOR_STR;
            let mut joined = root
                .join(rel.replace('/', sep))
                .to_string_lossy()
                .to_string();
            if !joined.ends_with(sep) && !joined.ends_with('/') {
                joined.push_str(sep);
            }
            Ok(Some(std::path::PathBuf::from(joined)))
        }
        Some(other) => anyhow::bail!("path must be a string, got {other}"),
    }
}

/// The tail of an indexed path, relative to the workspace root, in the form a
/// caller would recognise. Windows hands back verbatim paths (`\\?\C:\...`)
/// with backslash separators, so a literal `"notes/a.md"` never appears in the
/// output there; joining with `std::path::MAIN_SEPARATOR` keeps the assertion
/// platform-independent instead of pinning it to POSIX.
#[cfg(test)]
fn rel_tail(rel: &str) -> String {
    let sep = std::path::MAIN_SEPARATOR.to_string();
    rel.split('/').collect::<Vec<&str>>().join(&sep)
}

/// Drop the hits this turn's namespaces hide, and render the rest.
///
/// The retrieve layer has already applied `limit`, so filtering after it
/// can only ever return fewer than `limit` hits. That is the trade the
/// caller asked for — a hidden hit must not be *counted* — so the query
/// is over-fetched by the number of namespaces in play and filtered here.
fn filter_and_render(
    results: &[sapphire_framework::workspace::FileSearchResult],
    root: &std::path::Path,
    visible: &[String],
    sessions_tree: Option<&str>,
    score: bool,
    limit: usize,
) -> Vec<String> {
    results
        .iter()
        .filter(|r| {
            let rel = stored_rel(&r.path, root).unwrap_or_else(|| r.path.clone());
            !is_hidden_namespace_path(&rel, visible, sessions_tree)
        })
        .take(limit)
        .map(|r| {
            render_hit(
                &r.path,
                if score { Some(r.score) } else { None },
                &r.snippet,
            )
        })
        .collect()
}

/// Render one search hit: the path, an optional score, and the matched excerpt.
/// A document with an empty body has an empty snippet, which would otherwise
/// leave a bare indented line under the path.
fn render_hit(path: &str, score: Option<f64>, snippet: &str) -> String {
    let head = match score {
        Some(s) => format!("- {path} [score: {s:.4}]"),
        None => format!("- {path}"),
    };
    if snippet.is_empty() {
        head
    } else {
        format!("{head}\n  {snippet}")
    }
}

/// Full-text and semantic search across workspace files.
pub struct WorkspaceSearchTool {
    state: Arc<WorkspaceState>,
    /// Where this host keeps session JSONL, resolved by
    /// `Config::resolved_sessions_dir`. The namespace filter has to know
    /// it: a configured sessions directory away from `<workspace>/sessions`
    /// would otherwise leave every session hit unfiltered.
    sessions_dir: std::path::PathBuf,
    spec: ToolSpec,
}

impl WorkspaceSearchTool {
    pub fn new(state: Arc<WorkspaceState>, sessions_dir: std::path::PathBuf) -> Self {
        Self {
            state,
            sessions_dir,
            spec: ToolSpec {
                kind: ToolKind::Search,
                group: Some(crate::config::ToolGroup::Fs),
                name: "workspace_search".into(),
                description: "Search across all indexed files in the workspace. \
                    Two modes are available: \
                    'fts' (full-text / BM25, always available) and \
                    'semantic' (vector similarity, requires an embedder to be configured — falls back to fts if unavailable). \
                    Returns matching file paths with a short excerpt of the matched text. \
                    Pass 'path' to restrict the search to a workspace-relative directory \
                    (e.g. 'memory/' or 'sessions/').".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "query": {
                            "type": "string",
                            "description": "Search query."
                        },
                        "mode": {
                            "type": "string",
                            "description": "Search mode: 'fts' (full-text, default) or 'semantic' (vector similarity).",
                            "enum": ["fts", "semantic"],
                            "default": "fts"
                        },
                        "limit": {
                            "type": "integer",
                            "description": "Maximum number of results (default 10).",
                            "default": 10
                        },
                        "path": {
                            "type": "string",
                            "description": "Optional workspace-relative directory to restrict the search to, e.g. 'memory/' or 'sessions/'."
                        }
                    },
                    "required": ["query"]
                }),
            },
        }
    }
}

#[async_trait]
impl Tool for WorkspaceSearchTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    async fn execute(&self, input: &serde_json::Value) -> Result<String> {
        // `as_str` alone lets `""` and `"   "` through, and the retrieve
        // layer then matches nothing and reports "No results found." —
        // which reads as an empty workspace rather than a bad argument
        // (#523's review). A non-string is an error too, not a silent
        // fall-back, matching how `namespace` and `path` behave.
        let query = match input.get("query") {
            Some(Value::String(q)) if !q.trim().is_empty() => q.as_str(),
            Some(Value::String(_)) => anyhow::bail!("'query' must not be empty"),
            Some(other) => anyhow::bail!("query must be a string, got {other}"),
            None => anyhow::bail!("missing 'query'"),
        };
        // Same reasoning: a `limit` of `0` or a non-number would otherwise
        // silently return nothing.
        let limit = match input.get("limit") {
            None | Some(Value::Null) => 10,
            Some(Value::Number(n)) => {
                let l = n.as_u64().context("'limit' must be a whole number")?;
                anyhow::ensure!(l > 0, "'limit' must be at least 1");
                l as usize
            }
            Some(other) => anyhow::bail!("limit must be a number, got {other}"),
        };
        let mode = input["mode"].as_str().unwrap_or("fts");

        let prefix = search_path_prefix(&self.state, input)?;
        let state = lock(&self.state);
        // The namespaces this turn may see, and the root the stored paths
        // are stripped against. Computed once: both search paths below
        // filter by them.
        let visible = visible_namespaces();
        let root = state.workspace.root.clone();
        let sessions_tree = hidden_namespace_tree(&root, &self.sessions_dir);
        // Over-fetch, so filtering hidden hits out cannot cost the caller a
        // result they were owed. The retrieve layer applies `limit` to
        // files, and hidden files can sort ahead of visible ones, so the
        // margin has to cover a whole page of hidden hits and not merely
        // one per namespace.
        const HIDDEN_MARGIN: usize = 8;
        let fetch = limit.saturating_add(HIDDEN_MARGIN);

        if mode == "semantic"
            && let Some(embedder) = state.embedder()
        {
            let mut vq = VectorQuery::new(query, &*embedder).limit(fetch);
            if let Some(p) = &prefix {
                vq = vq.path_prefix(p);
            }
            let results = state
                .retrieve_db()
                .search_similar(&vq)
                .context("Vector similarity search failed")?;

            let lines = filter_and_render(
                &results,
                &root,
                &visible,
                sessions_tree.as_deref(),
                true,
                limit,
            );
            if lines.is_empty() {
                return Ok("No results found.".to_string());
            }
            return Ok(format!("[semantic]\n{}", lines.join("\n")));
        }

        // FTS (default or fallback)
        let mut fq = FtsQuery::new(query).limit(fetch);
        if let Some(p) = &prefix {
            fq = fq.path_prefix(p);
        }
        let results = state
            .retrieve_db()
            .search_fts(&fq)
            .context("FTS search failed")?;

        if results.is_empty() {
            return Ok("No results found.".to_string());
        }

        let header = if mode == "semantic" {
            "[fts — semantic fallback: no embedder configured]\n"
        } else {
            "[fts]\n"
        };
        let lines = filter_and_render(
            &results,
            &root,
            &visible,
            sessions_tree.as_deref(),
            false,
            limit,
        );
        if lines.is_empty() {
            return Ok("No results found.".to_string());
        }
        Ok(format!("{}{}", header, lines.join("\n")))
    }
}

// ---------------------------------------------------------------------------
// workspace_sync
// ---------------------------------------------------------------------------

/// Re-index the workspace so files edited outside the agent become
/// searchable. There is no git leg — the framework removed auto-sync.
pub struct WorkspaceSyncTool {
    state: Arc<WorkspaceState>,
    spec: ToolSpec,
}

impl WorkspaceSyncTool {
    pub fn new(state: Arc<WorkspaceState>) -> Self {
        Self {
            state,
            spec: ToolSpec {
                kind: ToolKind::Other,
                group: Some(crate::config::ToolGroup::Fs),
                name: "workspace_sync".into(),
                description: "Re-index the workspace so files changed outside \
                    the agent become searchable. Does not touch git."
                    .into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {}
                }),
            },
        }
    }
}

#[async_trait]
impl Tool for WorkspaceSyncTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    async fn execute(&self, _input: &serde_json::Value) -> Result<String> {
        let state = lock(&self.state);

        let (upserted, removed) = state
            .sync_retrieve()
            .context("Failed to re-index workspace")?;
        Ok(format!(
            "Synced: {upserted} files indexed, {removed} removed."
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::test_cache_dir;
    use sapphire_framework::workspace::{AppContext, Workspace};

    static TEST_CTX: AppContext = AppContext::new("sapphire-agent").allow_external_paths();

    fn test_state() -> Arc<WorkspaceState> {
        // Every call site goes through `test_cache_dir`, so the cache dir
        // is per user and per test process. `set_cache_dir` is
        // first-writer-wins (a `OnceCell`), so every test in this module
        // shares the one path.
        TEST_CTX.set_cache_dir(test_cache_dir("sapphire-agent-tools-test-cache"));
        // Each invocation gets its own root, leaked with the state: the
        // state's background workers outlive the test fn, and reusing one
        // root would let a leaked state's index see another test's files.
        let dir = Box::leak(Box::new(tempfile::tempdir().unwrap()));
        std::fs::create_dir_all(dir.path().join(".sapphire-agent")).unwrap();
        let ws = Workspace::from_root(&TEST_CTX, dir.path()).unwrap();
        Arc::new(WorkspaceState::open(ws).unwrap())
    }

    fn chain(names: &[&str]) -> Vec<NamespaceAccess> {
        names
            .iter()
            .map(|s| NamespaceAccess {
                name: s.to_string(),
                writable: true,
            })
            .collect()
    }

    /// `mom` writable, `public` read-only.
    fn read_only_chain() -> Vec<NamespaceAccess> {
        let mut c = chain(&["mom", "public"]);
        c[1].writable = false;
        c
    }

    #[tokio::test]
    async fn non_string_namespace_is_refused() {
        let state = test_state();
        let tool = MemoryAddTool::new(Arc::clone(&state));
        let input = json!({"namespace": 7, "category": "knowledge", "slug": "x", "content": "hi"});
        let err = scope_memory_namespace(chain(&["mom", "family"]), tool.execute(&input))
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("namespace"), "{err}");
        assert!(!root(&state).join("memory/mom/knowledge/x.md").exists());
    }

    #[test]
    fn null_namespace_means_own() {
        assert_eq!(namespace_arg(&json!({"namespace": null})).unwrap(), None);
        assert_eq!(namespace_arg(&json!({})).unwrap(), None);
        assert_eq!(
            namespace_arg(&json!({"namespace": "family"})).unwrap(),
            Some("family")
        );
    }

    fn root(state: &WorkspaceState) -> std::path::PathBuf {
        lock(state).workspace.root.clone()
    }

    #[tokio::test]
    async fn memory_add_defaults_to_own_namespace() {
        let state = test_state();
        let tool = MemoryAddTool::new(Arc::clone(&state));
        let input = json!({"category": "knowledge", "slug": "x", "content": "hi"});
        scope_memory_namespace(chain(&["mom", "family"]), tool.execute(&input))
            .await
            .unwrap();
        assert!(root(&state).join("memory/mom/knowledge/x.md").is_file());
    }

    #[tokio::test]
    async fn memory_add_writes_to_included_namespace() {
        let state = test_state();
        let tool = MemoryAddTool::new(Arc::clone(&state));
        let input =
            json!({"namespace": "family", "category": "knowledge", "slug": "x", "content": "hi"});
        let out = scope_memory_namespace(chain(&["mom", "family"]), tool.execute(&input))
            .await
            .unwrap();
        assert!(out.contains("memory/family/"), "{out}");
        assert!(root(&state).join("memory/family/knowledge/x.md").is_file());
        assert!(!root(&state).join("memory/mom/knowledge/x.md").exists());
    }

    #[tokio::test]
    async fn memory_read_reads_included_namespace() {
        let state = test_state();
        let path = root(&state).join("memory/family/knowledge/x.md");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "shared fact").unwrap();
        let tool = MemoryReadTool::new(Arc::clone(&state));
        let input = json!({"namespace": "family", "category": "knowledge", "slug": "x"});
        let out = scope_memory_namespace(chain(&["mom", "family"]), tool.execute(&input))
            .await
            .unwrap();
        assert!(out.contains("shared fact"), "{out}");
    }

    #[tokio::test]
    async fn out_of_chain_namespace_is_refused() {
        let state = test_state();
        let tool = MemoryAddTool::new(Arc::clone(&state));
        let input =
            json!({"namespace": "admin", "category": "knowledge", "slug": "x", "content": "hi"});
        let err = scope_memory_namespace(chain(&["mom", "family"]), tool.execute(&input))
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("mom, family"), "{err}");
        assert!(!root(&state).join("memory/admin").exists());
    }

    #[tokio::test]
    async fn invalid_namespace_segment_is_refused() {
        let state = test_state();
        let tool = MemoryAddTool::new(Arc::clone(&state));
        for bad in ["", "../default", "a/b"] {
            let input =
                json!({"namespace": bad, "category": "knowledge", "slug": "x", "content": "hi"});
            let res = scope_memory_namespace(chain(&["mom", "family"]), tool.execute(&input)).await;
            assert!(res.is_err(), "{bad:?}");
        }
        assert!(!root(&state).join("memory").exists());
    }

    #[tokio::test]
    async fn transitive_include_is_reachable() {
        let cfg = crate::config::Config::parse_for_test(
            "[memory_namespace.mom]\ninclude = [\"family\"]\n\
             [memory_namespace.family]\ninclude = [\"household\"]\n\
             [memory_namespace.household]\n",
        );
        let state = test_state();
        let tool = MemoryAddTool::new(Arc::clone(&state));
        let input = json!({"namespace": "household", "category": "knowledge", "slug": "x", "content": "hi"});
        scope_memory_namespace(cfg.resolve_namespace_access("mom"), tool.execute(&input))
            .await
            .unwrap();
        assert!(
            root(&state)
                .join("memory/household/knowledge/x.md")
                .is_file()
        );
    }

    #[tokio::test]
    async fn current_memory_chain_defaults_outside_scope() {
        assert_eq!(current_memory_chain(), chain(&["default"]));
        let inner = scope_memory_namespace(chain(&["mom", "family"]), async {
            (current_memory_namespace(), current_memory_chain())
        })
        .await;
        assert_eq!(inner, ("mom".to_string(), chain(&["mom", "family"])));
    }

    #[tokio::test]
    async fn memory_writes_refuse_read_only_namespace() {
        let state = test_state();
        let path = root(&state).join("memory/public/knowledge/x.md");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "original").unwrap();
        let base =
            json!({"namespace": "public", "category": "knowledge", "slug": "x", "content": "new"});
        let tools: Vec<Box<dyn Tool>> = vec![
            Box::new(MemoryAddTool::new(Arc::clone(&state))),
            Box::new(MemoryUpdateTool::new(Arc::clone(&state))),
            Box::new(MemoryAppendTool::new(Arc::clone(&state))),
            Box::new(MemoryRemoveTool::new(Arc::clone(&state))),
        ];
        for tool in &tools {
            let mut input = base.clone();
            if tool.spec().name == "memory_add" {
                input["slug"] = json!("fresh");
            }
            let err = scope_memory_namespace(read_only_chain(), tool.execute(&input))
                .await
                .unwrap_err()
                .to_string();
            assert!(err.contains("read-only"), "{}: {err}", tool.spec().name);
        }
        assert!(
            !root(&state)
                .join("memory/public/knowledge/fresh.md")
                .exists()
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "original");
    }

    #[tokio::test]
    async fn memory_read_reads_read_only_namespace() {
        let state = test_state();
        let path = root(&state).join("memory/public/knowledge/x.md");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "public fact").unwrap();
        let tool = MemoryReadTool::new(Arc::clone(&state));
        let input = json!({"namespace": "public", "category": "knowledge", "slug": "x"});
        let out = scope_memory_namespace(read_only_chain(), tool.execute(&input))
            .await
            .unwrap();
        assert!(out.contains("public fact"), "{out}");
        // A read-only namespace is not rewritten to bump the read counters.
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "public fact");
    }

    #[tokio::test]
    async fn workspace_search_returns_the_matched_text() {
        let state = test_state();
        let dir = root(&state).join("notes");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.md"), "The zibroflax blooms in spring.\n").unwrap();
        std::fs::write(dir.join("b.md"), "Nothing of interest here.\n").unwrap();
        // Index directly rather than via `sync_retrieve`: the tempdir root is
        // dotted (`.tmpXXXX`), and the indexer's walk prunes dotted directory
        // components at any depth — including the root itself — so a bulk sync
        // of a tempdir workspace indexes nothing.
        let db = state.retrieve_db();
        db.upsert_document(&sapphire_framework::workspace::Document {
            id: 1,
            body: "The zibroflax blooms in spring.".into(),
            path: dir.join("a.md").to_string_lossy().into_owned(),
            kind: Default::default(),
        })
        .unwrap();
        // Indexed too, so the negative assertion below is not vacuous: the query
        // matches a.md only, and b.md must be absent for that reason and not
        // merely because it was never in the index.
        db.upsert_document(&sapphire_framework::workspace::Document {
            id: 2,
            body: "The zibroflax wilted by autumn.".into(),
            path: dir.join("b.md").to_string_lossy().into_owned(),
            kind: Default::default(),
        })
        .unwrap();
        db.rebuild_fts().unwrap();

        let tool = WorkspaceSearchTool::new(Arc::clone(&state), root(&state).join("sessions"));
        // The excerpt is what makes a session hit usable: without it the
        // result is just a path the agent would have to read back.
        let out = tool
            .execute(&json!({"query": "zibroflax blooms"}))
            .await
            .unwrap();
        let a = rel_tail("notes/a.md");
        assert!(out.contains(&a), "{out}");
        assert!(out.contains("zibroflax blooms in spring"), "{out}");
        // b.md is indexed and matches "zibroflax" alone, so its absence here is
        // the phrase filter working, not an empty index.
        assert!(!out.contains(&rel_tail("notes/b.md")), "{out}");
        // ...and it does come back once the phrase is dropped, which is what
        // makes the line above mean something.
        let both = tool.execute(&json!({"query": "zibroflax"})).await.unwrap();
        assert!(both.contains(&rel_tail("notes/b.md")), "{both}");
        assert!(both.contains("zibroflax wilted by autumn"), "{both}");
    }

    #[tokio::test]
    async fn workspace_search_path_scopes_the_search() {
        let state = test_state();
        for (dir, body) in [
            ("memory/default", "shared term: quaple"),
            ("sessions/default", "shared term: quaple"),
        ] {
            let d = root(&state).join(dir);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("hit.md"), body).unwrap();
        }
        // Indexed directly, not via a bulk sync: see the note in
        // `workspace_search_returns_the_matched_text`.
        let db = state.retrieve_db();
        db.upsert_document(&sapphire_framework::workspace::Document {
            id: 1,
            body: "shared term: quaple".into(),
            path: root(&state)
                .join("memory/default/hit.md")
                .to_string_lossy()
                .into_owned(),
            kind: Default::default(),
        })
        .unwrap();
        db.upsert_document(&sapphire_framework::workspace::Document {
            id: 2,
            body: "shared term: quaple".into(),
            path: root(&state)
                .join("sessions/default/hit.md")
                .to_string_lossy()
                .into_owned(),
            kind: Default::default(),
        })
        .unwrap();
        db.rebuild_fts().unwrap();

        let tool = WorkspaceSearchTool::new(Arc::clone(&state), root(&state).join("sessions"));
        let global = tool
            .execute(&json!({"query": "quaple", "limit": 10}))
            .await
            .unwrap();
        let m = rel_tail("memory/default/hit.md");
        let sess = rel_tail("sessions/default/hit.md");
        assert!(global.contains(&m), "{global}");
        assert!(global.contains(&sess), "{global}");

        let scoped = tool
            .execute(&json!({"query": "quaple", "path": "memory/"}))
            .await
            .unwrap();
        assert!(scoped.contains(&m), "{scoped}");
        assert!(!scoped.contains(&sess), "{scoped}");
    }

    /// A hit in a namespace this turn cannot see is dropped, and does not
    /// consume a slot of `limit`: with `limit: 1` and two hidden hits
    /// ahead of a visible one, the visible one still comes back (#219).
    #[tokio::test]
    async fn workspace_search_hides_other_namespaces() {
        let state = test_state();
        let db = state.retrieve_db();
        for (id, rel, body) in [
            (1, "memory/mom/knowledge/secret.md", "quaple in mom"),
            (2, "sessions/mom/s.jsonl", "quaple in mom sessions"),
            (3, "memory/default/knowledge/own.md", "quaple in own"),
            (4, "notes/public.md", "quaple outside both trees"),
            (5, "notes/also-public.md", "quaple outside both trees too"),
        ] {
            db.upsert_document(&sapphire_framework::workspace::Document {
                id,
                body: body.into(),
                path: root(&state).join(rel).to_string_lossy().into_owned(),
                kind: Default::default(),
            })
            .unwrap();
        }
        db.rebuild_fts().unwrap();

        let tool = WorkspaceSearchTool::new(Arc::clone(&state), root(&state).join("sessions"));
        // FTS returns one result per file, and the two hidden files sort
        // ahead of the visible ones, so `limit: 2` asks for exactly the
        // two that must be dropped. If a hidden hit consumed a slot the
        // visible one would be missing, not merely not first.
        let own = scope_memory_namespace(chain(&["default"]), async {
            tool.execute(&json!({"query": "quaple", "limit": 2}))
                .await
                .unwrap()
        })
        .await;
        assert!(
            own.contains(&rel_tail("memory/default/knowledge/own.md")),
            "a hidden hit took the slot: {own}"
        );
        assert!(own.contains(&rel_tail("notes/public.md")), "{own}");
        assert!(!own.contains("secret"), "{own}");
        assert!(!own.contains("mom/s.jsonl"), "{own}");

        // The same search from a namespace that includes `mom` sees it.
        let incl = scope_memory_namespace(chain(&["mom", "default"]), async {
            tool.execute(&json!({"query": "quaple", "limit": 10}))
                .await
                .unwrap()
        })
        .await;
        assert!(incl.contains("secret"), "{incl}");
        assert!(incl.contains("mom/s.jsonl"), "{incl}");
    }

    /// The restriction holds when `path` names another namespace too: the
    /// explicit prefix narrows, it does not widen.
    #[tokio::test]
    async fn workspace_search_path_cannot_widen_past_the_namespace() {
        let state = test_state();
        let db = state.retrieve_db();
        for (id, rel) in [
            (1, "memory/mom/knowledge/secret.md"),
            (2, "memory/default/knowledge/own.md"),
        ] {
            db.upsert_document(&sapphire_framework::workspace::Document {
                id,
                body: "quaple".into(),
                path: root(&state).join(rel).to_string_lossy().into_owned(),
                kind: Default::default(),
            })
            .unwrap();
        }
        db.rebuild_fts().unwrap();
        let tool = WorkspaceSearchTool::new(Arc::clone(&state), root(&state).join("sessions"));
        let out = scope_memory_namespace(chain(&["default"]), async {
            tool.execute(&json!({"query": "quaple", "path": "memory/", "limit": 10}))
                .await
                .unwrap()
        })
        .await;
        assert!(out.contains("own.md"), "{out}");
        assert!(!out.contains("secret"), "{out}");
    }

    /// A stored path with the host's own separators — what a walk actually
    /// produces, `\` on Windows — is still matched by a `memory/` prefix
    /// and still filtered by namespace. The prefix used to end in `/`
    /// unconditionally, so on Windows it matched nothing at all.
    #[test]
    fn a_host_separator_path_is_matched_and_filtered() {
        for root in ["/ws", r"\\?\ws", r"\\.\ws"] {
            let root = std::path::Path::new(root);
            // As a Windows walk would store it, and as a POSIX one would.
            for stored in [
                r"/ws\memory\mom\knowledge\secret.md",
                "/ws/memory/mom/knowledge/secret.md",
                // What a Windows temp dir can be handed to the index as, while
                // the tool is given the plain form. The exact prefix match used
                // to fail here and the filter kept every hit (#522, Windows CI).
                r"\\?\ws\memory\mom\knowledge\secret.md",
                r"\\.\ws\memory\mom\knowledge\secret.md",
            ] {
                let rel = stored_rel(stored, root).unwrap();
                assert_eq!(rel, "memory/mom/knowledge/secret.md", "{stored}");
                assert!(
                    is_hidden_namespace_path(&rel, &["default".to_string()], Some("sessions")),
                    "{rel}"
                );
                assert!(
                    !is_hidden_namespace_path(&rel, &["mom".to_string()], Some("sessions")),
                    "{rel}"
                );
            }
            // The sessions tree is partitioned by the same rule, wherever it
            // sits: a configured directory inside the workspace is named by
            // its own tree, not by a hardcoded `sessions`.
            assert!(is_hidden_namespace_path(
                "data/sessions/mom/s.jsonl",
                &["default".to_string()],
                Some("data/sessions")
            ));
            assert!(!is_hidden_namespace_path(
                "data/sessions/mom/s.jsonl",
                &["mom".to_string()],
                Some("data/sessions")
            ));
            // Never hidden: a file directly under a tree (no namespace
            // segment), a dot-directory, and anything outside both trees.
            for rel in [
                "memory/notes.md",
                "memory/.obsidian/x.md",
                "sessions/x.jsonl",
                "notes/memory/mom.md",
            ] {
                assert!(
                    !is_hidden_namespace_path(rel, &[], Some("sessions")),
                    "{rel}"
                );
            }
            // And a namespace that is visible is never hidden, wherever it sits.
            assert!(!is_hidden_namespace_path(
                "memory/mom/x.md",
                &["mom".to_string()],
                Some("sessions")
            ));
        }
    }

    /// The sessions tree is not a constant: a `sessions_dir` configured
    /// inside the workspace is the tree the filter partitions by, so session
    /// hits in another namespace are dropped there too.
    #[tokio::test]
    async fn workspace_search_filters_a_configured_sessions_dir() {
        let state = test_state();
        let db = state.retrieve_db();
        for (id, rel) in [
            (1, "data/sessions/mom/s.jsonl"),
            (2, "data/sessions/default/s.jsonl"),
        ] {
            db.upsert_document(&sapphire_framework::workspace::Document {
                id,
                body: "quaple".into(),
                path: root(&state).join(rel).to_string_lossy().into_owned(),
                kind: Default::default(),
            })
            .unwrap();
        }
        db.rebuild_fts().unwrap();
        let tool = WorkspaceSearchTool::new(Arc::clone(&state), root(&state).join("data/sessions"));
        let own = scope_memory_namespace(chain(&["default"]), async {
            tool.execute(&json!({"query": "quaple", "limit": 10}))
                .await
                .unwrap()
        })
        .await;
        assert!(
            own.contains(&rel_tail("data/sessions/default/s.jsonl")),
            "{own}"
        );
        assert!(!own.contains("mom"), "{own}");
    }

    /// A sessions directory configured outside the workspace root: its hits
    /// are related by the root's tail, and filtered like any other.
    #[test]
    fn a_sessions_dir_outside_the_root_is_related_by_its_tail() {
        let root = std::path::Path::new("/home/fum/ws");
        // A sibling of the root whose name starts with the root's last
        // segment (`/home/fum/ws-sessions`) is not a descendant of the
        // workspace, so it stays unrelatable rather than being read as
        // `ws-sessions/...`.
        assert_eq!(stored_rel("/home/fum/ws-sessions/mom/s.jsonl", root), None);
        // A directory that merely shares a prefix with an earlier segment is
        // not the root's parent, and stays unrelatable.
        assert_eq!(stored_rel("/home/fumws/sessions/x.jsonl", root), None);
        // The root itself relates to the empty path, not to `None`.
        assert_eq!(stored_rel("/home/fum/ws", root).as_deref(), Some(""));
        // The root's own tail is not a namespace path: `ws/...` is the root
        // itself, not a directory inside it.
        assert_eq!(
            stored_rel("/home/fum/ws/note.md", root).as_deref(),
            Some("note.md")
        );
        assert_eq!(stored_rel("/elsewhere/note.md", root), None);
        // And the tree the filter uses is `None` for an outside directory.
        assert_eq!(
            hidden_namespace_tree(root, &std::path::PathBuf::from("/data/sessions")),
            None
        );
        assert_eq!(
            hidden_namespace_tree(root, &root.join("sessions")).as_deref(),
            Some("sessions")
        );
        assert_eq!(hidden_namespace_tree(root, root).as_deref(), None);
    }

    #[tokio::test]
    async fn workspace_search_path_is_validated() {
        let state = test_state();
        let tool = WorkspaceSearchTool::new(Arc::clone(&state), root(&state).join("sessions"));
        for bad in [
            json!({"query": "x", "path": ""}),
            json!({"query": "x", "path": "../etc"}),
            json!({"query": "x", "path": 7}),
        ] {
            let err = tool.execute(&bad).await.unwrap_err().to_string();
            assert!(err.contains("path"), "{bad}: {err}");
        }
    }

    #[tokio::test]
    async fn memory_read_bumps_counters_in_writable_namespace() {
        let state = test_state();
        let path = root(&state).join("memory/mom/knowledge/x.md");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "own fact").unwrap();
        let tool = MemoryReadTool::new(Arc::clone(&state));
        let input = json!({"category": "knowledge", "slug": "x"});
        let out = scope_memory_namespace(read_only_chain(), tool.execute(&input))
            .await
            .unwrap();
        assert!(out.contains("own fact"), "{out}");
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.contains("read_count: 1"), "{raw}");
        assert!(raw.contains("last_read_at:"), "{raw}");
    }

    // #523: the validation and rendering branches #522 did not cover.
    // ---------------------------------------------------------------------

    /// Index one document and rebuild the FTS index. Direct `upsert_document`
    /// rather than a bulk sync, because the tempdir root is dotted and the
    /// indexer's walk prunes dotted components at any depth, the root included
    /// (see `workspace_search_returns_the_matched_text`).
    fn index_doc(state: &Arc<WorkspaceState>, id: i64, rel: &str, body: &str) {
        let path = root(state).join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        state
            .retrieve_db()
            .upsert_document(&sapphire_framework::workspace::Document {
                id,
                body: body.into(),
                path: path.to_string_lossy().into_owned(),
                kind: Default::default(),
            })
            .unwrap();
        state.retrieve_db().rebuild_fts().unwrap();
    }

    /// The prefix must anchor on a path boundary. `memory` without a trailing
    /// slash takes the "add a separator" branch of `search_path_prefix`; if
    /// that branch ever regressed, the raw prefix would also swallow the
    /// sibling `memory-annexes/`, which is the bug this pins.
    #[tokio::test]
    async fn workspace_search_path_scope_ends_on_a_boundary() {
        let state = test_state();
        index_doc(&state, 1, "memory/hit.md", "shared term: kelpie");
        index_doc(
            &state,
            2,
            "memory-annexes/outside.md",
            "shared term: kelpie",
        );

        let tool = WorkspaceSearchTool::new(Arc::clone(&state), root(&state).join("sessions"));
        // No trailing slash: the boundary separator has to be added for us.
        let scoped = tool
            .execute(&json!({"query": "kelpie", "path": "memory"}))
            .await
            .unwrap();
        assert!(scoped.contains(&rel_tail("memory/hit.md")), "{scoped}");
        assert!(
            !scoped.contains(&rel_tail("memory-annexes/outside.md")),
            "{scoped}"
        );
        // And the same scope spelled with the slash the caller would type
        // lands on the same pair of files.
        let with_slash = tool
            .execute(&json!({"query": "kelpie", "path": "memory/"}))
            .await
            .unwrap();
        assert_eq!(with_slash, scoped, "{with_slash} != {scoped}");
        // The negative assertion above is not vacuous: unscoped, both come back.
        let global = tool
            .execute(&json!({"query": "kelpie", "limit": 10}))
            .await
            .unwrap();
        assert!(
            global.contains(&rel_tail("memory-annexes/outside.md")),
            "{global}"
        );
    }

    /// A hit whose snippet is empty renders the path alone, with no bare
    /// indented line under it. Asserted on `render_hit` rather than through
    /// `execute`: the retrieve layer yields an empty snippet for an image
    /// document, and `DocKind` is not re-exported by the workspace facade, so
    /// a test in this crate cannot build one.
    #[test]
    fn workspace_search_renders_an_empty_snippet_as_the_bare_path() {
        let path = "/ws/img/logo.png";
        let out = render_hit(path, None, "");
        assert_eq!(out, format!("- {path}"), "{out:?}");
        // A hit that does have text keeps the indented excerpt.
        let with_text = render_hit(path, Some(0.5), "logo art");
        assert_eq!(with_text, format!("- {path} [score: 0.5000]\n  logo art"));
    }
}
