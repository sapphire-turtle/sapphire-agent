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

/// Resolve the optional `path` argument into the retrieve layer's
/// workspace-root-absolute prefix. The retrieve layer matches documents by
/// `path.starts_with(prefix)`, where the stored path is absolute, so a
/// relative prefix like `memory/` would silently match nothing.
///
/// TODO(#219): decide whether the prefix should default to this turn's
/// memory namespace (`current_memory_namespace()`) instead of "everything",
/// so one namespace's memory never surfaces in another namespace's room.
/// Left as an explicit argument for now: the namespace only partitions
/// `memory/`, while the index also covers `sessions/` and the rest of the
/// workspace, so an automatic prefix would hide those — a policy call.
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
            // Keep the trailing separator when the caller gave one, and add it
            // when they did not, so the match is always on a path boundary.
            let mut joined = root.join(rel);
            if !joined.to_string_lossy().ends_with('/') {
                joined.push("");
            }
            Ok(Some(joined))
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
    spec: ToolSpec,
}

impl WorkspaceSearchTool {
    pub fn new(state: Arc<WorkspaceState>) -> Self {
        Self {
            state,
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

        if mode == "semantic"
            && let Some(embedder) = state.embedder()
        {
            let mut vq = VectorQuery::new(query, &*embedder).limit(limit);
            if let Some(p) = &prefix {
                vq = vq.path_prefix(p);
            }
            let results = state
                .retrieve_db()
                .search_similar(&vq)
                .context("Vector similarity search failed")?;

            if results.is_empty() {
                return Ok("No results found.".to_string());
            }
            let lines: Vec<String> = results
                .iter()
                .map(|r| render_hit(&r.path, Some(r.score), &r.snippet))
                .collect();
            return Ok(format!("[semantic]\n{}", lines.join("\n")));
        }

        // FTS (default or fallback)
        let mut fq = FtsQuery::new(query).limit(limit);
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
        let lines: Vec<String> = results
            .iter()
            .map(|r| render_hit(&r.path, None, &r.snippet))
            .collect();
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

        let tool = WorkspaceSearchTool::new(Arc::clone(&state));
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

        let tool = WorkspaceSearchTool::new(Arc::clone(&state));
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

    /// Every rejected `path`, each asserted on the message that distinguishes
    /// the branch it lands in — every message here contains the word "path",
    /// so a bare `contains("path")` would pass even if a case fell into the
    /// wrong branch.
    #[tokio::test]
    async fn workspace_search_path_is_validated() {
        let state = test_state();
        let tool = WorkspaceSearchTool::new(Arc::clone(&state));
        for (bad, expected) in [
            (json!({"query": "x", "path": ""}), "must not be empty"),
            (json!({"query": "x", "path": "/"}), "must not be '/'"),
            (
                json!({"query": "x", "path": "notes\0/a.md"}),
                "must not contain NUL",
            ),
            (json!({"query": "x", "path": "./notes"}), "'.' or '..'"),
            (json!({"query": "x", "path": "notes/./a.md"}), "'.' or '..'"),
            (json!({"query": "x", "path": "../etc"}), "'.' or '..'"),
            (json!({"query": "x", "path": "notes/../etc"}), "'.' or '..'"),
            (json!({"query": "x", "path": 7}), "must be a string"),
            (json!({"query": "x", "path": true}), "must be a string"),
        ] {
            let err = tool.execute(&bad).await.unwrap_err().to_string();
            assert!(err.contains(expected), "{bad}: {err}");
        }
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

        let tool = WorkspaceSearchTool::new(Arc::clone(&state));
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
