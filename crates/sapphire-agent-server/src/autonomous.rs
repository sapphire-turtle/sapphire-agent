//! Autonomous sessions: the third loop.
//!
//! `heartbeat.rs` runs two loops, both on a clock. This one is not: it
//! wakes, asks whether anything else is happening, and if not picks the
//! highest-priority due task out of `<workspace>/autonomous/*.md` and
//! runs it as an ordinary session, until that task's `max_turns` is spent
//! or the model says it is done.
//!
//! # Why only the background device writes the status file
//!
//! `state/autonomous.json` is synced newest-wins, so a host other than the
//! one that runs all background work writing into it can overwrite the real
//! status and leave conflict copies behind (#458). That host is the
//! workspace's `placement.background_device`, else the primary — or, on a
//! host with no sync at all, the host itself: [`Placement::role`] answers
//! `Role::Alone` there, which runs every task and writes the file. So every
//! place that touches placement follows one rule: a host that is not that
//! one never writes the file at all, even on an idle cycle, and its skips go
//! to its own log instead (#437). That holds whether or not the host runs
//! the tasks pinned to it by `device:` — such a cycle runs, and its status
//! stays in its log. The rule is stated here once; the code sites refer
//! back to it.
//!
//! It is a *poll*, not a cadence. Every cycle re-reads the task
//! directory, so editing a task file takes effect within `poll_seconds`
//! and without a restart. A cycle that finds nothing costs one directory
//! read and one meta-line scan per store.
//!
//! Reusing `run_llm_turn` is the whole trick: an autonomous turn is a
//! normal turn, so the system prompt, the tools, the persistence and the
//! compression all behave as they do for any other session. The only new
//! thing is which store it lands in and which row of the permission table
//! judges it.
//!
//! Nothing here is persisted except the status file and the run record
//! (below): which session a task is in, when it last ran, and how many
//! turns it has spent are all derived from the session store (design
//! decisions 3 and 5), because a second copy of that state is a second
//! thing to keep true.
//!
//! A task that is only waiting on background tasks replies `WAIT` and is
//! *suspended*: its session stays open and the loop moves on to other
//! tasks. "Suspended" has no state file either — it is an open session of
//! the task whose background registry still holds something
//! (`has_pending_or_inbox`). Once a completion lands in its inbox, the
//! next cycle resumes that same session ahead of any new start, and the
//! completion is delivered by `run_llm_turn` like any other. This revises
//! design decision 13, which had no paused state.
//!
//! A run the process stopped inside — a restart or a crash mid-turn —
//! is why the run record exists: the loop records the run
//! it is in on host-local storage (`RunRecord`) until it closes or
//! suspends. The next cycle that finds a record resumes that session
//! (after suspended runs whose completion arrived, before any new start),
//! telling the model the last turn was cut off, rather than leaving it
//! open and starting the task over once its cooldown passes.

use crate::autonomous_config::{AutonomousTask, load_autonomous_dir};
use crate::background::BackgroundTasks;
use crate::config::{AutonomousOrigin, DEFAULT_PROFILE_NAME};
use crate::provider::{ChatMessage, ContentPart, Role};
use crate::serve::{AutonomousHost, ConsultIdentity, ServeState};
use crate::session::{SessionRow, SessionStore};
use jiff::SignedDuration;
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tracing::{info, warn};

/// The whole instruction for every turn after the first.
///
/// The body is deliberately not repeated — it is already in the session's
/// history, and re-sending it every turn invalidates the provider's
/// prompt cache for nothing.
///
/// The last lines are a protocol rather than politeness: the loop closes
/// the session the moment a turn's final text is exactly `DONE`, so a task
/// that finishes early does not spend its remaining turns announcing it;
/// and it suspends the session on exactly `WAIT` while background tasks
/// are outstanding, so waiting does not spend turns either.
pub const CONTINUE_PROMPT: &str = "Continue the task. When it is finished, reply with exactly:\nDONE\nIf you are only waiting on background tasks, reply with exactly:\nWAIT";

/// Prepended to `CONTINUE_PROMPT` when a run the server stopped inside —
/// a restart, a crash, a killed process — is resumed: the last turn's tool
/// calls may have half-happened, so the model has to look before it
/// repeats or skips anything. Worded for any of those, since which one it
/// was cannot be told.
pub const INTERRUPTED_NOTE: &str = "Your previous turn was cut off before it finished: the server stopped mid-turn. Its last steps may not have finished, or may have finished without being recorded. Check where things stand before you go on.";

/// The first line of every user message this loop sends.
///
/// Not a search key — the session's `room_id` is (design decision 3) —
/// but the model has to be able to tell a system-fired start from the user
/// speaking.
pub fn marker(task: &str) -> String {
    format!("[Autonomous: {task}]")
}

/// `<workspace>/state/autonomous.json`, contents only.
///
/// `status` is `"idle"` or `"running"`, `reason` is the one-line human
/// answer to "why", and `updated_at` is how a human tells a live loop from
/// a stopped one. Nothing machine-reads this file. A host other than the
/// background one never writes it — its skips go to its own log
/// (#437, #458; see "Why only the background device writes the status
/// file").
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AutonomousState {
    pub status: String,
    pub reason: String,
    pub updated_at: Timestamp,
}

/// Write the status file. Best-effort: a cycle that cannot write its own
/// status has still done (or not done) its work, and failing the cycle
/// over a bookkeeping file would be the tail wagging the dog.
fn write_state(workspace_dir: &Path, status: &str, reason: String) {
    let dir = workspace_dir.join("state");
    if let Err(e) = std::fs::create_dir_all(&dir) {
        warn!("autonomous: cannot create {}: {e}", dir.display());
        return;
    }
    let state = AutonomousState {
        status: status.to_string(),
        reason,
        updated_at: Timestamp::now(),
    };
    let path = dir.join("autonomous.json");
    let tmp = dir.join(".autonomous.json.tmp");
    let Ok(raw) = serde_json::to_string_pretty(&state) else {
        return;
    };
    // tmp + rename: a reader that catches the loop mid-write must never
    // see half a JSON document. Not routed through the framework
    // WorkspaceState — this is not a workspace document, and it is not
    // indexed.
    if std::fs::write(&tmp, raw)
        .and_then(|_| std::fs::rename(&tmp, &path))
        .is_err()
    {
        warn!("autonomous: cannot write {}", path.display());
    }
}

/// Idle iff the newest activity in the *other* stores is at least `idle`
/// old. Rows with no messages do not count as activity — an empty session
/// is not somebody talking (design decision 9).
pub fn is_idle(rows: &[SessionRow], now: Timestamp, idle: SignedDuration) -> bool {
    match rows.iter().filter_map(|r| r.last_at).max() {
        Some(last) => now - last >= idle,
        None => true,
    }
}

/// The first enabled, due task. The order is the loader's (`priority`,
/// then `name`); this only filters, so exactly one place decides what
/// "first" means.
pub fn next_task<F>(tasks: &[AutonomousTask], mut due: F) -> Option<&AutonomousTask>
where
    F: FnMut(&AutonomousTask) -> bool,
{
    tasks.iter().find(|t| t.enabled && due(t))
}

/// May `task` start now?
///
/// The anchor is the task's *latest* session activity, closed or not. A
/// closed session is the common case — `max_turns` closes one — and
/// exactly the case a cooldown has to remember, because the file is still
/// there to be found (design decision 5).
///
/// A session whose `room_id` is `task.name` is the only thing counted,
/// which is also why a test run must **not** reuse that name: the
/// `task_test` tool creates its sessions under `test:<kind>:<name>`.
fn is_due(
    task: &AutonomousTask,
    rows: &[SessionRow],
    not_before: &HashMap<String, Timestamp>,
    now: Timestamp,
) -> bool {
    if let Some(at) = not_before.get(&task.name)
        && *at > now
    {
        return false;
    }
    let anchor = rows
        .iter()
        .filter(|r| r.meta.room_id == task.name)
        .map(|r| r.last_at.unwrap_or(r.meta.created_at))
        .max();
    match anchor {
        Some(a) => now - a >= jiff::SignedDuration::from_hours(24 * (task.cooldown_days as i64)),
        None => true,
    }
}

/// The task's suspended session, if it has one: its newest open session
/// that still has background tasks pending or undelivered.
///
/// An open session with nothing outstanding is not suspended — that is a
/// run cut short (a crash mid-turn), which `RunRecord` tells apart.
/// Suspension revises design decision 13 (no paused state).
fn suspended_session(
    task: &AutonomousTask,
    rows: &[SessionRow],
    bg: &BackgroundTasks,
) -> Option<String> {
    rows.iter()
        .filter(|r| r.meta.room_id == task.name && !r.is_closed)
        .filter(|r| bg.has_pending_or_inbox(&r.meta.session_id))
        .max_by_key(|r| r.last_at.unwrap_or(r.meta.created_at))
        .map(|r| r.meta.session_id.clone())
}

/// The run this host's loop is inside, recorded on host-local storage.
///
/// One empty file per session, `<registry>/autonomous-running/<session-id>`,
/// written before a run's first turn and removed when the run closes or
/// suspends. A file still there at the next cycle names a run the process
/// stopped inside: a restart or a crash mid-turn. Inferring that from the
/// session alone ("open, nothing outstanding") is not enough: the sessions
/// sync between hosts and the registry does not, so another host's run, a
/// run an earlier version left open, and a suspended run whose registry
/// was lost all look the same. Beside the background registry because it
/// is the same kind of thing — host-local, per session — and an in-memory
/// registry (tests, or a host with no cache directory) records nothing, so
/// nothing is resumed, as before.
struct RunRecord {
    dir: Option<PathBuf>,
}

impl RunRecord {
    fn of(bg: &BackgroundTasks) -> Self {
        Self {
            dir: bg.dir().map(|d| d.join("autonomous-running")),
        }
    }

    fn mark(&self, session_id: &str) {
        let Some(dir) = &self.dir else { return };
        if let Err(e) =
            std::fs::create_dir_all(dir).and_then(|_| std::fs::write(dir.join(session_id), ""))
        {
            warn!("autonomous: cannot record run {session_id} ({e}); a restart will not resume it");
        }
    }

    /// Remove `session_id`'s record. `false` only when one is there and
    /// could not be removed.
    fn clear(&self, session_id: &str) -> bool {
        let Some(dir) = &self.dir else { return true };
        match std::fs::remove_file(dir.join(session_id)) {
            Ok(()) => true,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => true,
            Err(e) => {
                warn!("autonomous: cannot clear run record {session_id}: {e}");
                false
            }
        }
    }

    /// The recorded session ids. Only names that parse as a session id
    /// (a UUID) count, so a stray file cannot pass for one.
    fn list(&self) -> Vec<String> {
        let Some(dir) = &self.dir else {
            return Vec::new();
        };
        std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|n| uuid::Uuid::parse_str(n).is_ok())
            .collect()
    }

    fn contains(&self, session_id: &str) -> bool {
        self.dir
            .as_ref()
            .is_some_and(|d| d.join(session_id).is_file())
    }

    /// How long ago `session_id` was recorded, if that can be told.
    fn age(&self, session_id: &str) -> Option<std::time::Duration> {
        let modified = std::fs::metadata(self.dir.as_ref()?.join(session_id))
            .and_then(|m| m.modified())
            .ok()?;
        modified.elapsed().ok()
    }
}

/// How long a record naming a session this workspace's store does not
/// have is kept. Such a record may be another workspace's, on the same
/// host, whose server has not run since; past this it is taken to name a
/// session that is gone.
const STALE_RECORD: std::time::Duration = std::time::Duration::from_secs(30 * 86400);

/// What a resumed run that was cut off mid-turn has on record before its
/// next user message, when the cut came after its last user message was
/// saved: a strict chat template refuses two user messages in a row.
const NO_REPLY: &str = "(No reply: the server stopped before this turn finished.)";

/// How `run_task` enters its session.
enum Entry {
    /// A new session, sent the task body.
    Fresh,
    /// A suspended session whose background completion has arrived.
    /// `interrupted`: the run was inside a turn when the process stopped
    /// (its record survived), so it is told so as well.
    Completion { sid: String, interrupted: bool },
    /// A session a restart cut off mid-turn.
    Interrupted(String),
}

/// How many turns `session_id` has taken: the user messages this loop
/// sent, told apart by their marker. Counted from the history so a resume
/// (in this process or after a restart) picks up where the run left off.
/// Any text part counts, because delivered completions are placed in
/// front of the marker.
fn turns_spent(store: &SessionStore, session_id: &str, task: &str) -> usize {
    let marker = marker(task);
    // The raw log, not `load_session`: that one is the model's view, which
    // a compaction checkpoint trims, and turns before it still count.
    store
        .load_session_full(session_id)
        .map(|(messages, _)| messages)
        .unwrap_or_default()
        .iter()
        .filter(|m| m.role == Role::User)
        .filter(|m| {
            m.parts
                .iter()
                .any(|p| matches!(p, ContentPart::Text(t) if t.starts_with(&marker)))
        })
        .count()
}

/// See `AutonomousLoop::on_session_created`.
#[cfg(test)]
type SessionCreatedHook = Box<dyn Fn(&str, &str) + Send>;

/// The idle loop.
pub struct AutonomousLoop {
    state: Arc<ServeState>,
    /// `None` when this deployment has no chat channel configured — in
    /// which case there is no channel traffic to be idle *from*. Held here
    /// rather than on `ServeState` because only this loop wants it, and
    /// `ServeState` is built before the channel store exists.
    channel_session_store: Option<Arc<SessionStore>>,
    workspace_dir: PathBuf,
    idle: SignedDuration,
    poll: SignedDuration,
    /// In-process back-off: task name → the instant it may run again.
    ///
    /// The store's anchor is what survives a restart; this is what keeps
    /// `cooldown_days = 0` from meaning "a new session every cycle" within
    /// one run (design decision 12).
    not_before: HashMap<String, Timestamp>,
    /// Session id → turns this process has run in it.
    ///
    /// A floor under `turns_spent`, which counts only turns whose message
    /// reached the store: when the store cannot be written, the count on
    /// disk never advances, and a session the model keeps suspending with
    /// `WAIT` would otherwise be resumed (and spend a turn) every cycle
    /// without limit. Dropped when the session closes.
    turns_run: HashMap<String, usize>,
    /// Sessions whose record this process wrote and has not cleared — in
    /// practice, only those whose clearing failed. Such a record names no
    /// run the server stopped inside, so it is neither resumed as one nor
    /// given `INTERRUPTED_NOTE`.
    marked: HashSet<String>,
    /// Recorded sessions whose task file was missing at the last cycle.
    /// One is closed only when its file is still missing at the next: a
    /// sync rewriting the file can make it vanish for a moment.
    task_file_missing: HashSet<String>,
    /// Which host runs autonomous sessions once the workspace is synced:
    /// the primary device only (`placement`).
    placement: Arc<crate::placement::Placement>,
    /// The skip reason of the last cycle that was skipped for placement,
    /// so an unchanged skip is logged once, not every tick (#437).
    /// `None` while the loop runs background work.
    last_skip_reason: Option<String>,
    /// The role the current cycle was placed with: which tasks are this
    /// host's (`placement::runs_background_task`). `Alone` — every task —
    /// outside `run_placed_cycle`.
    role: crate::placement::Role,
    /// Whether this cycle may write the synced status file: only the
    /// background device does. A host that runs only the tasks pinned to it
    /// by `device:` keeps its status to its own log (#458; module doc:
    /// "Why only the background device writes the status file").
    writes_status: bool,
    /// Tasks whose `device:` names no device of the workspace, already
    /// warned about by the primary, so a typo is reported once.
    unplaced_warned: HashSet<String>,
    /// The workspace's `placement.background_device` for the current cycle: where a
    /// task with no `device:` runs. `None` — the primary — outside
    /// `run_placed_cycle`.
    default_device: Option<String>,
    /// Called with `(task, session_id)` right after a fresh session is
    /// created, so a test can register a background task for a session
    /// whose id it cannot know in advance (the scripted provider calls no
    /// tool that would).
    #[cfg(test)]
    on_session_created: Option<SessionCreatedHook>,
}

impl AutonomousLoop {
    pub fn new(state: Arc<ServeState>, channel_session_store: Option<Arc<SessionStore>>) -> Self {
        let workspace_dir = state.workspace.dir().to_path_buf();
        // Read the two knobs before the `state` move below: `cfg` is a
        // borrow of the same `Arc` that is about to be stored.
        let idle = jiff::SignedDuration::from_mins(state.config.autonomous.idle_minutes as i64);
        let poll =
            jiff::SignedDuration::from_secs(state.config.autonomous.poll_seconds.max(1) as i64);
        Self {
            state,
            channel_session_store,
            workspace_dir,
            idle,
            poll,
            not_before: HashMap::new(),
            turns_run: HashMap::new(),
            marked: HashSet::new(),
            task_file_missing: HashSet::new(),
            placement: crate::placement::Placement::alone(),
            last_skip_reason: None,
            role: crate::placement::Role::Alone,
            writes_status: true,
            unplaced_warned: HashSet::new(),
            default_device: None,
            #[cfg(test)]
            on_session_created: None,
        }
    }

    /// Run only where `placement` says background work runs.
    pub fn with_placement(mut self, placement: Arc<crate::placement::Placement>) -> Self {
        self.placement = placement;
        self
    }

    /// Which row of the permission table this loop's turns are judged by.
    fn origin(&self, task: &AutonomousTask) -> crate::tools::policy::Origin {
        match self.state.config.autonomous.origin {
            AutonomousOrigin::Channel => crate::tools::policy::Origin::Channel {
                session_profile: task.profile.clone().unwrap_or_else(|| "default".into()),
            },
            AutonomousOrigin::Trusted => crate::tools::policy::Origin::Unattended {
                session_profile: task.profile.clone().unwrap_or_else(|| "default".into()),
            },
        }
    }

    /// Every session this loop must treat as "somebody might be talking" —
    /// *except* its own store's. An autonomous session is not activity
    /// that should keep autonomous sessions from starting.
    fn busy_rows(&self) -> Vec<SessionRow> {
        let mut rows = Vec::new();
        if let Some(channel) = &self.channel_session_store {
            rows.extend(channel.session_rows());
        }
        rows.extend(self.state.cross_device_session_store.session_rows());
        rows.extend(self.state.device_default_session_store.session_rows());
        rows.extend(self.state.acp_session_store.session_rows());
        rows
    }

    pub fn spawn(self) {
        tokio::spawn(self.run());
    }

    pub async fn run(mut self) {
        // `interval` panics on a zero period; `new` already floors it at a
        // second, and the first tick is discarded so startup does not
        // immediately start working (same as both heartbeat loops).
        // `poll` is a `jiff::SignedDuration` (the back-off arithmetic wants
        // one); tokio wants a `std::time::Duration`. `new` floors it at a
        // second, so `to_std` cannot fail in practice — the fallback keeps
        // the loop alive rather than panicking in a task if it somehow did.
        let period = self
            .poll
            .try_into()
            .unwrap_or(std::time::Duration::from_secs(1));
        let mut tick = tokio::time::interval(period);
        tick.tick().await;
        loop {
            tick.tick().await;
            // One role query per tick, not two: whether the cycle runs and
            // what to log when it does not are the same answer (#484).
            let role = self.placement.role().await;
            if let Err(e) = self.run_placed_cycle(role).await {
                warn!("autonomous cycle failed: {e:#}");
            }
        }
    }

    /// Record a skip in the log, once per change of reason.
    ///
    /// The reason is logged only when it changed since the last cycle, so a
    /// long non-primary period produces one line instead of one per tick.
    /// The log is the only sink — see [`skip_reason`]. Clearing the record
    /// when a cycle runs is the caller's business, not this function's.
    fn note_skip(&mut self, reason: String) {
        if self.last_skip_reason.as_deref() != Some(reason.as_str()) {
            self.last_skip_reason = Some(reason.clone());
            info!("autonomous loop idle: {reason}");
        }
    }

    /// Why this host skips background work right now, if it does.
    ///
    /// `None` means the cycle runs: an unsynced workspace, the device the
    /// workspace's `placement.background_device` (`default`) names, or — when that
    /// is unset — the primary device of a synced one. Otherwise the reason
    /// names this host and the device that runs background work, when it
    /// can be named — so a host whose loop never fires can tell *why* from
    /// its own log (#437).
    ///
    /// The log is the only sink: a host other than the background one must
    /// not write the shared status file at all (module doc: "Why only the
    /// background device writes the status file").
    fn skip_reason(role: &crate::placement::Role, default: Option<&str>) -> Option<String> {
        if crate::placement::runs_background_task(default, role) {
            return None;
        }
        match role {
            crate::placement::Role::Alone => None,
            crate::placement::Role::Member { me, .. } if default.is_some() => Some(format!(
                "'{}': not the background device (placement.background_device: {})",
                me.as_ref().map_or("unknown", |m| m.name.as_str()),
                default.unwrap_or_default()
            )),
            crate::placement::Role::Member {
                me, primary_device, ..
            } => {
                let me_name = me.as_ref().map(|m| m.name.clone());
                // An election the peer list cannot name is not "no election":
                // say which it was, so the line does not contradict itself
                // when the primary's device row is gone (#484).
                let primary = match primary_device {
                    Some(d) => d.name.clone(),
                    None => "unknown device".to_string(),
                };
                Some(format!(
                    "'{}': not the primary device (primary: {primary})",
                    me_name.unwrap_or_else(|| "unknown".to_string())
                ))
            }
        }
    }

    /// The placed cycle: a device that is not the background one (the
    /// workspace's `placement.background_device`, else the primary) and has no
    /// task pinned to it reports and returns. One that has such a task runs a
    /// cycle over those tasks only. Either way it never touches the shared
    /// status file (module doc: "Why only the background device writes the
    /// status file").
    async fn run_placed_cycle(&mut self, role: crate::placement::Role) -> anyhow::Result<()> {
        let default = self.placement.background_device();
        let skip = Self::skip_reason(&role, default.as_deref());
        if let Some(reason) = skip.as_ref() {
            let pinned_here = load_autonomous_dir(&self.workspace_dir.join("autonomous"))
                .iter()
                .any(|t| {
                    t.enabled
                        && t.device.is_some()
                        && crate::placement::runs_background_task(t.device.as_deref(), &role)
                });
            if !pinned_here {
                self.note_skip(reason.clone());
                return Ok(());
            }
        }
        self.last_skip_reason = None;
        self.writes_status = skip.is_none();
        self.role = role;
        self.default_device = default;
        let result = self.run_cycle().await;
        self.role = crate::placement::Role::Alone;
        self.default_device = None;
        self.writes_status = true;
        result
    }

    /// Write the status file, when this cycle may (`writes_status`).
    fn write_status(&self, status: &str, reason: String) {
        if self.writes_status {
            write_state(&self.workspace_dir, status, reason);
        }
    }

    /// Disable the tasks this host does not run in the placed role: a task
    /// runs on its `device:`, else on the workspace's `placement.background_device`,
    /// else on the primary. A disabled task waits as one switched off
    /// would, its interrupted run included. The primary also warns, once per task, about a `device:`
    /// that names no device of the workspace: no host would run it.
    fn keep_own_tasks(&mut self, tasks: &mut [AutonomousTask]) {
        use crate::placement::{Role, runs_background_task};
        if let Role::Member {
            primary: true,
            peers,
            ..
        } = &self.role
        {
            for t in tasks.iter() {
                let Some(sel) = t.device.as_deref() else {
                    continue;
                };
                if !t.enabled || peers.is_empty() || peers.iter().any(|p| p.is(sel)) {
                    self.unplaced_warned.remove(&t.name);
                } else if self.unplaced_warned.insert(t.name.clone()) {
                    warn!(
                        "autonomous: no host runs task {}: its device '{sel}' is not a device of this workspace",
                        t.name
                    );
                }
            }
        }
        for t in tasks.iter_mut() {
            let device = t.device.as_deref().or(self.default_device.as_deref());
            if !runs_background_task(device, &self.role) {
                t.enabled = false;
            }
        }
    }

    /// One pass: idle? task? run it. Separated from `run` so a test can
    /// drive a cycle with no clock in the way.
    pub async fn run_cycle(&mut self) -> anyhow::Result<()> {
        let now = Timestamp::now();
        let mut tasks = load_autonomous_dir(&self.workspace_dir.join("autonomous"));
        self.keep_own_tasks(&mut tasks);
        if tasks.iter().all(|t| !t.enabled) {
            // Nothing to run, but records still to tidy: one whose task file
            // was the last and is gone is closed here, or never.
            let store = Arc::clone(&self.state.autonomous_session_store);
            let rows = store.session_rows();
            let _ = self.interrupted_run(&tasks, &rows, &store).await;
            self.write_status("idle", "no tasks".to_string());
            return Ok(());
        }

        if !is_idle(&self.busy_rows(), now, self.idle) {
            self.write_status("idle", "busy: another session is active".to_string());
            return Ok(());
        }

        let store = Arc::clone(&self.state.autonomous_session_store);
        let rows = store.session_rows();
        let bg = Arc::clone(&self.state.background);
        let bg = &*bg;

        // A suspended task whose completion has arrived goes first, in
        // priority order. Its cooldown and back-off do not apply: it is
        // finishing a run, not starting one.
        let resume = tasks.iter().filter(|t| t.enabled).find_map(|t| {
            suspended_session(t, &rows, bg)
                .filter(|sid| bg.has_inbox(sid))
                .map(|sid| (t.clone(), sid))
        });
        if let Some((task, sid)) = resume {
            let interrupted = RunRecord::of(bg).contains(&sid) && !self.marked.contains(&sid);
            return self
                .run_task(&task, &store, Entry::Completion { sid, interrupted })
                .await;
        }

        // Then a run this host was inside when it stopped, also ahead of
        // cooldowns: the cooldown's anchor is that very session, so without
        // this the run would be lost until the cooldown passed.
        if let Some((task, sid)) = self.interrupted_run(&tasks, &rows, &store).await {
            info!(
                "autonomous: {} resuming a run cut off by a restart",
                task.name
            );
            return self.run_task(&task, &store, Entry::Interrupted(sid)).await;
        }

        // Otherwise a new start, skipping tasks that are suspended and
        // still waiting.
        let picked = next_task(&tasks, |t| {
            suspended_session(t, &rows, bg).is_none() && is_due(t, &rows, &self.not_before, now)
        })
        .cloned();
        let Some(task) = picked else {
            self.write_status("idle", "nothing due".to_string());
            return Ok(());
        };

        self.run_task(&task, &store, Entry::Fresh).await
    }

    /// The run this host's record names that is still worth resuming.
    ///
    /// A record whose session is closed names nothing to resume, and is
    /// cleared. One whose session this store does not have may be another
    /// workspace's server on this host, and is cleared only once it is
    /// `STALE_RECORD` old. One this process wrote itself names no stopped
    /// run (`marked`). One whose task file is gone — on two cycles in a
    /// row — is closed and cleared: nothing will run that task again. One
    /// whose task is disabled (or whose file does not parse) waits, as the
    /// task would. One a later run of the same task has superseded — a
    /// newer session, or a suspended one — is closed, with any work it
    /// still has: resuming it would pick up a stale context, or put two
    /// runs of one task side by side. One with work outstanding is left to
    /// the completion that resumes it (`Entry::Completion`). Of what is
    /// left (several only if clearing one failed), the first task in
    /// loader order wins, as in `next_task`; within a task, the newest.
    async fn interrupted_run(
        &mut self,
        tasks: &[AutonomousTask],
        rows: &[SessionRow],
        store: &SessionStore,
    ) -> Option<(AutonomousTask, String)> {
        let bg = Arc::clone(&self.state.background);
        let record = RunRecord::of(&bg);
        let at = |r: &SessionRow| r.last_at.unwrap_or(r.meta.created_at);
        let mut to_close: Vec<(String, String, &str)> = Vec::new();
        let mut found: Option<(usize, &AutonomousTask, &SessionRow)> = None;
        for sid in record.list() {
            let Some(row) = rows.iter().find(|r| r.meta.session_id == sid) else {
                if record.age(&sid).is_some_and(|a| a >= STALE_RECORD) {
                    record.clear(&sid);
                }
                continue;
            };
            if row.is_closed {
                record.clear(&sid);
                continue;
            }
            if self.marked.contains(&sid) {
                continue;
            }
            let name = &row.meta.room_id;
            let Some((idx, task)) = tasks.iter().enumerate().find(|(_, t)| &t.name == name) else {
                let file = self
                    .workspace_dir
                    .join("autonomous")
                    .join(format!("{name}.md"));
                if file.exists() {
                    self.task_file_missing.remove(&sid);
                } else if !self.task_file_missing.insert(sid.clone()) {
                    to_close.push((name.clone(), sid, "its task file is gone"));
                }
                continue;
            };
            self.task_file_missing.remove(&sid);
            if !task.enabled {
                continue;
            }
            let newer = rows
                .iter()
                .any(|r| &r.meta.room_id == name && r.meta.session_id != sid && at(r) > at(row));
            let beside_suspended = suspended_session(task, rows, &bg).is_some_and(|s| s != sid);
            if newer || beside_suspended {
                to_close.push((name.clone(), sid, "a later run superseded it"));
                continue;
            }
            // Its background work is outstanding: a completion resumes it
            // as a suspended run — a pending task becomes one at restart, a
            // question when it is answered — and the record still here
            // tells that resume to add the note (`Entry::Completion`).
            if bg.has_pending_or_inbox(&sid) {
                continue;
            }
            let better = found
                .as_ref()
                .is_none_or(|(i, _, f)| idx < *i || (idx == *i && at(row) > at(f)));
            if better {
                found = Some((idx, task, row));
            }
        }
        for (name, sid, why) in to_close {
            info!("autonomous: {name} closing interrupted run {sid}: {why}");
            self.task_file_missing.remove(&sid);
            let withdrawn = bg.cancel_all(&sid);
            if let Some(consult) = self.state.consult() {
                consult.withdraw(withdrawn).await;
            }
            if let Err(e) = store.close_session(&sid) {
                warn!("autonomous: cannot close {sid}: {e}");
            }
            record.clear(&sid);
        }
        found.map(|(_, t, r)| (t.clone(), r.meta.session_id.clone()))
    }

    /// The session-level unit of work: create a fresh session for the
    /// task (or re-enter the one `entry` names), then turn until done,
    /// capped, or suspended on `WAIT`.
    async fn run_task(
        &mut self,
        task: &AutonomousTask,
        store: &Arc<SessionStore>,
        entry: Entry,
    ) -> anyhow::Result<()> {
        let profile_name = task.profile.as_deref().unwrap_or(DEFAULT_PROFILE_NAME);
        let namespace = self
            .state
            .config
            .namespace_for_session_profile(profile_name);
        let fresh = matches!(entry, Entry::Fresh);
        // Cut off mid-turn with nothing outstanding (not a completion).
        let cut_off = matches!(entry, Entry::Interrupted(_));
        let (session_id, mut turns, interrupted) = match entry {
            Entry::Completion { sid, interrupted } => {
                let run = self.turns_run.get(&sid).copied().unwrap_or(0);
                let spent = turns_spent(store, &sid, &task.name).max(run);
                (sid, spent, interrupted)
            }
            Entry::Interrupted(sid) => {
                let run = self.turns_run.get(&sid).copied().unwrap_or(0);
                let spent = turns_spent(store, &sid, &task.name).max(run);
                (sid, spent, true)
            }
            Entry::Fresh => {
                let sid = store.create_autonomous_session(&task.name, namespace)?;
                #[cfg(test)]
                if let Some(hook) = &self.on_session_created {
                    hook(&task.name, &sid);
                }
                (sid, 0, false)
            }
        };
        // A fresh session gets the body; so does a run cut off before its
        // first message was saved, which has nothing else. Any other
        // resume already has it, and a cut-off one is told so instead.
        let mut send_body = fresh || (cut_off && turns == 0);
        let mut send_note = interrupted && !send_body;

        // The session's own path, workspace-relative: the second line of
        // the first message, so a task that keeps a journal can name the
        // file it is writing (design decision 11). Derived from the store,
        // never from a template, so it cannot drift from the real name.
        let session_rel = store
            .absolute_path_for(&session_id)
            .and_then(|p| {
                p.strip_prefix(&self.workspace_dir)
                    .ok()
                    .map(Path::to_path_buf)
            })
            .map(|p| crate::workspace::slash_path(&p))
            .unwrap_or_else(|| format!("sessions/{namespace}/autonomous/{session_id}"));

        // Recorded until it closes or suspends, so a restart in between
        // finds it (`interrupted_run`).
        RunRecord::of(&self.state.background).mark(&session_id);
        self.marked.insert(session_id.clone());

        if interrupted {
            let last = store
                .load_session(&session_id)
                .and_then(|h| h.last().cloned());
            // It had said `DONE` and was cut off before the session closed.
            // Its whole text, as the live loop reads a turn's final text.
            if let Some(m) = &last
                && m.role == Role::Assistant
                && m.parts
                    .iter()
                    .filter_map(|p| match p {
                        ContentPart::Text(t) => Some(t.as_str()),
                        _ => None,
                    })
                    .collect::<String>()
                    .trim()
                    == "DONE"
            {
                self.finish(task, store, &session_id, turns, true, false)
                    .await;
                return Ok(());
            }
            // A run cut off on its last turn has nothing left to spend. Only
            // that one: a completion still gets its turn, so what it carries
            // reaches the model even if `max_turns` was lowered meanwhile.
            if cut_off && turns >= task.max_turns {
                self.finish(task, store, &session_id, turns, false, true)
                    .await;
                return Ok(());
            }
            // Cut off after its user message was saved, before any reply.
            if let Some(m) = &last
                && m.role == Role::User
                && !m
                    .parts
                    .iter()
                    .any(|p| matches!(p, ContentPart::ToolResult { .. }))
                && let Err(e) = store.append(&session_id, &ChatMessage::assistant(NO_REPLY))
            {
                warn!(
                    "autonomous: cannot record the cut-off turn of {}: {e}",
                    task.name
                );
            }
        }

        loop {
            let text = if std::mem::take(&mut send_body) {
                format!(
                    "{}\nSession: {session_rel}\n\n{}",
                    marker(&task.name),
                    task.body
                )
            } else if std::mem::take(&mut send_note) {
                format!(
                    "{}\n{INTERRUPTED_NOTE}\n{CONTINUE_PROMPT}",
                    marker(&task.name)
                )
            } else {
                format!("{}\n{CONTINUE_PROMPT}", marker(&task.name))
            };
            self.write_status(
                "running",
                format!("task: {}, turn {}/{}", task.name, turns + 1, task.max_turns),
            );

            let outcome = crate::serve::run_llm_turn(
                Arc::clone(&self.state),
                session_id.clone(),
                ChatMessage::user(text),
                Arc::new(AutonomousHost {
                    origin: self.origin(task),
                    consult: Some(ConsultIdentity {
                        task: task.name.clone(),
                        owner_session: session_id.clone(),
                        asked_by: None,
                    }),
                }),
                None,
            )
            .await;

            turns += 1;
            self.turns_run.insert(session_id.clone(), turns);
            let said_done = outcome.text.as_deref().is_some_and(|t| t.trim() == "DONE");
            let said_wait = outcome.text.as_deref().is_some_and(|t| t.trim() == "WAIT");
            // `text == None` means the provider failed or the tool-round
            // budget ran out. Either way the turn produced no answer, so
            // the session is spent; closing it makes the next cycle start
            // clean instead of appending to a conversation that already
            // went wrong.
            let spent = outcome.text.is_none();
            let capped = turns >= task.max_turns;

            // Done, spent or capped closes the session, and stops whatever
            // it still had running in the background: nothing is left to
            // deliver those results to.
            if said_done || spent || capped {
                self.finish(task, store, &session_id, turns, said_done, capped)
                    .await;
                return Ok(());
            }

            // Suspend: leave the session open and set no back-off, so the
            // first cycle after a completion arrives resumes it. A `WAIT`
            // with nothing to wait on is an ordinary continue.
            if said_wait && self.state.background.has_pending_or_inbox(&session_id) {
                if RunRecord::of(&self.state.background).clear(&session_id) {
                    self.marked.remove(&session_id);
                }
                info!(
                    "autonomous: {} suspended after {turns} turn(s), waiting on background tasks",
                    task.name
                );
                self.write_status(
                    "idle",
                    format!("task: {} waiting on background tasks", task.name),
                );
                return Ok(());
            }
        }
    }
}
impl AutonomousLoop {
    /// Close `session_id` as the end of `task`'s run, stopping whatever it
    /// still had running in the background: nothing is left to deliver
    /// those results to.
    async fn finish(
        &mut self,
        task: &AutonomousTask,
        store: &SessionStore,
        session_id: &str,
        turns: usize,
        said_done: bool,
        capped: bool,
    ) {
        self.turns_run.remove(session_id);
        if RunRecord::of(&self.state.background).clear(session_id) {
            self.marked.remove(session_id);
        }
        let withdrawn = self.state.background.cancel_all(session_id);
        if let Some(consult) = self.state.consult() {
            consult.withdraw(withdrawn).await;
        }
        if let Err(e) = store.close_session(session_id) {
            warn!("autonomous: cannot close {}: {e}", task.name);
        }
        // Hold the task off even at `cooldown_days = 0`: the store
        // anchor clears instantly when the cooldown is zero, and
        // "as soon as the previous session ended" must not mean
        // "again in this same cycle".
        let backoff =
            jiff::SignedDuration::from_hours(24 * (task.cooldown_days as i64)).max(self.poll);
        self.not_before
            .insert(task.name.clone(), Timestamp::now() + backoff);
        info!(
            "autonomous: {} finished after {turns} turn(s) (done={said_done}, capped={capped})",
            task.name
        );
        self.write_status(
            "idle",
            format!("task: {} finished after {turns} turn(s)", task.name),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::ChatResponse;
    use grain_id::GrainId;

    fn response(text: &str) -> ChatResponse {
        ChatResponse {
            prompt_usage: None,
            text: Some(text.to_string()),
            tool_calls: Vec::new(),
            stop_reason: None,
        }
    }

    fn row(room_id: &str, last_at: Option<Timestamp>, is_closed: bool) -> SessionRow {
        SessionRow {
            meta: crate::session::SessionMeta {
                session_id: "01920f00-0000-7000-8000-000000000000".to_string(),
                room_id: room_id.to_string(),
                thread_id: None,
                channel: "server".to_string(),
                created_at: Timestamp::now() - jiff::SignedDuration::from_hours(5),
                public_id: None,
                namespace: Some("default".to_string()),
                device_id: None,
                room_profile: None,
                title: None,
            },
            message_count: 2,
            last_at,
            is_closed,
        }
    }

    fn task(name: &str) -> AutonomousTask {
        AutonomousTask {
            name: name.to_string(),
            profile: None,
            enabled: true,
            priority: 100,
            cooldown_days: 0,
            max_turns: 1,
            device: None,
            body: "Do the thing.\n".to_string(),
        }
    }

    #[tokio::test]
    async fn session_namespace_comes_from_the_resolved_task_profile() {
        let mut state = crate::serve::ServeState::for_test_scripted(
            false,
            vec![response("ok"), response("ok")],
        );
        let cfg = &mut Arc::get_mut(&mut state).unwrap().config;
        cfg.session_profiles.insert(
            "default".into(),
            crate::config::SessionProfileConfig {
                profile: "default".into(),
                memory_namespace: Some("implicit_ns".into()),
                ..Default::default()
            },
        );
        cfg.session_profiles.insert(
            "ops".into(),
            crate::config::SessionProfileConfig {
                profile: "default".into(),
                memory_namespace: Some("ops_ns".into()),
                ..Default::default()
            },
        );
        let store = Arc::clone(&state.autonomous_session_store);
        let mut lp = AutonomousLoop::new(Arc::clone(&state), None);
        lp.run_task(&task("implicit"), &store, Entry::Fresh)
            .await
            .unwrap();
        let mut explicit = task("explicit");
        explicit.profile = Some("ops".into());
        lp.run_task(&explicit, &store, Entry::Fresh).await.unwrap();
        let rows = store.session_rows();
        assert_eq!(
            rows.iter()
                .find(|r| r.meta.room_id == "implicit")
                .unwrap()
                .meta
                .namespace
                .as_deref(),
            Some("implicit_ns")
        );
        assert_eq!(
            rows.iter()
                .find(|r| r.meta.room_id == "explicit")
                .unwrap()
                .meta
                .namespace
                .as_deref(),
            Some("ops_ns")
        );
    }

    /// The whole idle rule: the newest activity in any *other* store.
    #[test]
    fn idle_is_true_only_when_nothing_else_moved_recently() {
        let now = Timestamp::now();
        let idle = jiff::SignedDuration::from_mins(30);

        assert!(is_idle(&[], now, idle), "no sessions at all is idle");
        assert!(
            is_idle(
                &[row(
                    "chat",
                    Some(now - jiff::SignedDuration::from_mins(31)),
                    false
                )],
                now,
                idle
            ),
            "older than idle_minutes is idle"
        );
        assert!(
            !is_idle(
                &[row(
                    "chat",
                    Some(now - jiff::SignedDuration::from_mins(29)),
                    false
                )],
                now,
                idle
            ),
            "inside idle_minutes is busy"
        );
        assert!(
            !is_idle(
                &[
                    row("old", Some(now - jiff::SignedDuration::from_hours(4)), true),
                    row("new", Some(now - jiff::SignedDuration::from_secs(5)), false),
                ],
                now,
                idle
            ),
            "the max over every row decides, not the first one"
        );
        assert!(
            is_idle(&[row("never-written", None, false)], now, idle),
            "a session with no messages yet does not count as activity"
        );
    }

    #[test]
    fn only_the_first_due_enabled_task_is_picked() {
        let mut off = task("off");
        off.enabled = false;
        let mut later = task("later");
        later.cooldown_days = 7;
        // The loader's order is the priority order; `next_task` must not
        // reorder, only filter.
        let tasks = vec![off, later, task("due")];

        let picked = next_task(&tasks, |t| t.name == "due").expect("the due task");
        assert_eq!(picked.name, "due");

        assert!(next_task(&tasks, |_| false).is_none());
    }

    /// A task that just ran is not due; the same task with
    /// `cooldown_days = 0` is. Read through the real store, so the anchor
    /// rule (closed sessions included) is what is exercised.
    #[test]
    fn the_store_anchor_is_what_makes_a_task_due() {
        let state = crate::serve::ServeState::for_test(false);
        let store = &state.autonomous_session_store;
        let sid = store
            .create_autonomous_session("refactor", "default")
            .unwrap();
        store.append(&sid, &ChatMessage::user("hello")).unwrap();

        let rows = store.session_rows();
        let now = Timestamp::now();

        let mut fresh = task("refactor");
        fresh.cooldown_days = 0;
        assert!(is_due(&fresh, &rows, &HashMap::new(), now));

        let mut cooled = task("refactor");
        cooled.cooldown_days = 7;
        assert!(!is_due(&cooled, &rows, &HashMap::new(), now));

        // And the in-process back-off wins over the store even at
        // `cooldown_days = 0`.
        let mut backoff = HashMap::new();
        backoff.insert(
            "refactor".to_string(),
            now + jiff::SignedDuration::from_mins(10),
        );
        assert!(!is_due(&fresh, &rows, &backoff, now));
    }

    /// The end-to-end shape of one cycle: a session is created in the
    /// autonomous store, the task's body is the first user message with
    /// the marker and the session path in front of it, and `max_turns`
    /// closes it.
    #[tokio::test]
    async fn one_cycle_runs_the_task_and_closes_the_session() {
        let state = crate::serve::ServeState::for_test_scripted(false, vec![response("ok")]);
        let ws = state.workspace.dir().to_path_buf();
        std::fs::create_dir_all(ws.join("autonomous")).unwrap();
        std::fs::write(
            ws.join("autonomous/journal.md"),
            "---\nmax_turns: 1\n---\nSummarise the day.\n",
        )
        .unwrap();

        let mut lp = AutonomousLoop::new(Arc::clone(&state), None);
        lp.run_cycle().await.unwrap();

        let rows = state.autonomous_session_store.session_rows();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].meta.room_id, "journal");
        assert_eq!(rows[0].meta.channel, "server");
        assert!(rows[0].is_closed, "max_turns = 1 must close the session");

        let sid = rows[0].meta.session_id.clone();
        let history = state.autonomous_session_store.load_session(&sid).unwrap();
        let first = match &history[0].parts[0] {
            crate::provider::ContentPart::Text(t) => t.clone(),
            other => panic!("expected text, got {other:?}"),
        };
        assert!(first.starts_with("[Autonomous: journal]\n"));
        // The second line is the session's own path, workspace-relative and
        // dated — derived from the store, so this asserts exactly what
        // `absolute_path_for` resolves to, prefix and file name together.
        let path_line = store_path(&state, &sid);
        assert!(
            first.contains(&format!("Session: {path_line}")),
            "first: {first:?}"
        );
        assert!(
            path_line.starts_with("sessions/default/autonomous/")
                && path_line.ends_with(&format!("-{sid}")),
            "path should be dated and workspace-relative: {path_line}"
        );
        assert!(first.ends_with("Summarise the day.\n"));

        // The status file says what happened, and names the task.
        let raw = std::fs::read_to_string(ws.join("state/autonomous.json")).unwrap();
        let st: AutonomousState = serde_json::from_str(&raw).unwrap();
        assert!(st.reason.contains("journal"), "reason was {:?}", st.reason);
        assert!(st.status == "idle" || st.status == "running");
    }

    /// The workspace-relative path the loop should name in its first
    /// message — computed from the store, not from a format template.
    fn store_path(state: &crate::serve::ServeState, sid: &str) -> String {
        state
            .autonomous_session_store
            .absolute_path_for(sid)
            .and_then(|p| {
                p.strip_prefix(state.workspace.dir())
                    .ok()
                    .map(std::path::PathBuf::from)
            })
            .map(|p| crate::workspace::slash_path(&p))
            .unwrap()
    }

    /// The protocol the loop exists for, pinned: the second message of a
    /// task that is not finished is the marker plus `CONTINUE_PROMPT`, and
    /// a turn that replies exactly `DONE` closes the session *before* its
    /// `max_turns` cap is reached.
    #[tokio::test]
    async fn a_done_reply_closes_early_and_the_second_turn_continues() {
        let state = crate::serve::ServeState::for_test_scripted(
            false,
            vec![response("working"), response("DONE")],
        );
        let ws = state.workspace.dir().to_path_buf();
        std::fs::create_dir_all(ws.join("autonomous")).unwrap();
        std::fs::write(
            ws.join("autonomous/journal.md"),
            "---\nmax_turns: 3\n---\nKeep going.\n",
        )
        .unwrap();

        let mut lp = AutonomousLoop::new(Arc::clone(&state), None);
        lp.run_cycle().await.unwrap();

        let rows = state.autonomous_session_store.session_rows();
        assert_eq!(rows.len(), 1);
        assert!(
            rows[0].is_closed,
            "a DONE reply must close the session before the cap"
        );
        let sid = rows[0].meta.session_id.clone();
        let history = state.autonomous_session_store.load_session(&sid).unwrap();
        assert_eq!(history.len(), 4, "two turns: user + assistant each");
        let second = match &history[2].parts[0] {
            crate::provider::ContentPart::Text(t) => t.clone(),
            other => panic!("expected text, got {other:?}"),
        };
        assert_eq!(second, format!("[Autonomous: journal]\n{CONTINUE_PROMPT}"));
    }

    /// A cycle for a task inside its cooldown: nothing is created, and the
    /// status file says why nothing happened.
    #[tokio::test]
    async fn a_cooled_down_task_starts_nothing() {
        let state = crate::serve::ServeState::for_test(false);
        let ws = state.workspace.dir().to_path_buf();
        std::fs::create_dir_all(ws.join("autonomous")).unwrap();
        std::fs::write(
            ws.join("autonomous/refactor.md"),
            "---\ncooldown_days: 7\n---\nRefactor something.\n",
        )
        .unwrap();
        let sid = state
            .autonomous_session_store
            .create_autonomous_session("refactor", "default")
            .unwrap();
        state
            .autonomous_session_store
            .append(&sid, &ChatMessage::user("earlier run"))
            .unwrap();
        // Left open, and unrecorded (`for_test`'s registry is in memory, so
        // `RunRecord` holds nothing): not resumed, and its activity still
        // anchors the cooldown.

        let mut lp = AutonomousLoop::new(Arc::clone(&state), None);
        lp.run_cycle().await.unwrap();

        assert_eq!(state.autonomous_session_store.session_rows().len(), 1);
        let raw = std::fs::read_to_string(ws.join("state/autonomous.json")).unwrap();
        let st: AutonomousState = serde_json::from_str(&raw).unwrap();
        assert_eq!(st.status, "idle");
        assert!(
            st.reason.contains("nothing due"),
            "reason was {:?}",
            st.reason
        );
    }

    /// A busy store means the cycle does not start a thing — and says so.
    #[tokio::test]
    async fn a_busy_agent_starts_nothing() {
        let state = crate::serve::ServeState::for_test(false);
        let ws = state.workspace.dir().to_path_buf();
        std::fs::create_dir_all(ws.join("autonomous")).unwrap();
        std::fs::write(ws.join("autonomous/journal.md"), "---\n---\nWork.\n").unwrap();

        // A freshly-touched cross-device session, i.e. somebody is talking.
        let chat = state
            .cross_device_session_store
            .create_session(&("room".to_string(), None), "rpc", "default")
            .unwrap();
        state
            .cross_device_session_store
            .append(&chat, &ChatMessage::user("hello"))
            .unwrap();

        let mut lp = AutonomousLoop::new(Arc::clone(&state), None);
        lp.run_cycle().await.unwrap();

        assert!(state.autonomous_session_store.session_rows().is_empty());
        let raw = std::fs::read_to_string(ws.join("state/autonomous.json")).unwrap();
        let st: AutonomousState = serde_json::from_str(&raw).unwrap();
        assert_eq!(st.status, "idle");
        assert!(st.reason.contains("busy"), "reason was {:?}", st.reason);
    }

    // ---- Suspend on `WAIT`, resume on a completion ----

    /// Write `autonomous/<name>.md` with the given front matter lines.
    fn write_task(state: &crate::serve::ServeState, name: &str, front: &str) {
        let dir = state.workspace.dir().join("autonomous");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join(format!("{name}.md")),
            format!("---\n{front}\n---\nWork.\n"),
        )
        .unwrap();
    }

    /// `(session_id, task_id)` of the task `loop_registering` registered.
    type Seen = Arc<std::sync::Mutex<Option<(String, String)>>>;

    /// A loop whose new sessions for `task` get one pending background
    /// task registered before their first turn — standing in for a tool
    /// that would register it during the turn. The returned cell holds
    /// `(session_id, task_id)` once it fired.
    fn loop_registering(
        state: &Arc<crate::serve::ServeState>,
        task: &'static str,
    ) -> (AutonomousLoop, Seen) {
        let seen = Arc::new(std::sync::Mutex::new(None));
        let mut lp = AutonomousLoop::new(Arc::clone(state), None);
        let bg = Arc::clone(&state.background);
        let cell = Arc::clone(&seen);
        lp.on_session_created = Some(Box::new(move |name, sid| {
            if name != task {
                return;
            }
            let id = bg
                .register(
                    sid,
                    crate::background::TaskKind::Subagent {
                        agent: "worker".to_string(),
                        handle: "h".to_string(),
                    },
                    "worker".to_string(),
                )
                .unwrap();
            *cell.lock().unwrap() = Some((sid.to_string(), id));
        }));
        (lp, seen)
    }

    fn rows_for(state: &crate::serve::ServeState, name: &str) -> Vec<SessionRow> {
        state
            .autonomous_session_store
            .session_rows()
            .into_iter()
            .filter(|r| r.meta.room_id == name)
            .collect()
    }

    fn texts(msg: &ChatMessage) -> Vec<String> {
        msg.parts
            .iter()
            .filter_map(|p| match p {
                crate::provider::ContentPart::Text(t) => Some(t.clone()),
                _ => None,
            })
            .collect()
    }

    fn finished() -> crate::background::Outcome {
        crate::background::Outcome::Finished {
            text: "all done".to_string(),
            refused: Vec::new(),
        }
    }

    #[tokio::test]
    async fn wait_with_a_pending_task_suspends_without_closing() {
        let state = crate::serve::ServeState::for_test_scripted(false, vec![response("WAIT")]);
        write_task(&state, "a", "max_turns: 3");
        let (mut lp, seen) = loop_registering(&state, "a");
        lp.run_cycle().await.unwrap();

        let rows = rows_for(&state, "a");
        assert_eq!(rows.len(), 1);
        assert!(
            !rows[0].is_closed,
            "WAIT with a pending task must not close"
        );
        let (sid, _) = seen.lock().unwrap().clone().unwrap();
        assert_eq!(rows[0].meta.session_id, sid);
        assert_eq!(
            state
                .autonomous_session_store
                .load_session(&sid)
                .unwrap()
                .len(),
            2,
            "one turn, then suspended"
        );
        assert!(state.background.has_pending_or_inbox(&sid));
        let raw =
            std::fs::read_to_string(state.workspace.dir().join("state/autonomous.json")).unwrap();
        let st: AutonomousState = serde_json::from_str(&raw).unwrap();
        assert_eq!(st.status, "idle");
        assert!(st.reason.contains("waiting"), "reason was {:?}", st.reason);
    }

    #[tokio::test]
    async fn a_suspended_task_is_skipped_while_its_inbox_is_empty_and_another_runs() {
        let state = crate::serve::ServeState::for_test_scripted(
            false,
            vec![response("WAIT"), response("ok")],
        );
        write_task(&state, "a", "priority: 1\nmax_turns: 3");
        write_task(&state, "b", "priority: 2\nmax_turns: 1");
        let (mut lp, _) = loop_registering(&state, "a");
        lp.run_cycle().await.unwrap();
        assert!(rows_for(&state, "b").is_empty(), "a outranks b");

        lp.run_cycle().await.unwrap();
        let a = rows_for(&state, "a");
        assert_eq!(a.len(), 1, "no second session for the suspended task");
        assert!(!a[0].is_closed);
        assert_eq!(
            state
                .autonomous_session_store
                .load_session(&a[0].meta.session_id)
                .unwrap()
                .len(),
            2,
            "a suspended task with an empty inbox takes no turn"
        );
        let b = rows_for(&state, "b");
        assert_eq!(b.len(), 1, "the other task runs while a waits");
        assert!(b[0].is_closed);
    }

    #[tokio::test]
    async fn a_completion_resumes_the_same_session() {
        let state = crate::serve::ServeState::for_test_scripted(
            false,
            vec![response("WAIT"), response("DONE")],
        );
        write_task(&state, "a", "max_turns: 5");
        let (mut lp, seen) = loop_registering(&state, "a");
        lp.run_cycle().await.unwrap();
        let (sid, id) = seen.lock().unwrap().clone().unwrap();
        assert!(state.background.complete(&sid, &id, finished()));

        lp.run_cycle().await.unwrap();
        let rows = rows_for(&state, "a");
        assert_eq!(rows.len(), 1, "resumed, not started afresh");
        assert!(rows[0].is_closed, "the resumed turn said DONE");
        let history = state.autonomous_session_store.load_session(&sid).unwrap();
        assert_eq!(history.len(), 4);
        let resumed = texts(&history[2]);
        assert!(
            resumed
                .iter()
                .any(|t| t.starts_with(&format!("[Background task {id} finished"))),
            "the completion is delivered: {resumed:?}"
        );
        assert!(
            resumed.contains(&format!("[Autonomous: a]\n{CONTINUE_PROMPT}")),
            "a resume continues, it does not resend the body: {resumed:?}"
        );
    }

    /// `shell { background: true }` from an autonomous turn: the turn
    /// replies `WAIT`, and the command's exit resumes the same session
    /// with its output.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_background_command_resumes_the_session() {
        let shell_call = ChatResponse {
            prompt_usage: None,
            text: None,
            tool_calls: vec![crate::provider::ToolCall {
                id: "call-1".to_string(),
                name: "shell".to_string(),
                input: serde_json::json!({
                    "command": "sleep 1; echo done-marker",
                    "background": true
                }),
            }],
            stop_reason: None,
        };
        let state = crate::serve::ServeState::for_test_scripted_host_access(vec![
            shell_call,
            response("WAIT"),
            response("DONE"),
        ]);
        state
            .tools
            .register_tool(Box::new(crate::tools::builtin_tools::ShellTool::new(
                std::env::temp_dir(),
            )))
            .await;
        state
            .tools
            .replace_spec("shell", crate::tools::builtin_tools::shell_spec(true))
            .await;
        write_task(&state, "a", "max_turns: 5");
        let mut lp = AutonomousLoop::new(Arc::clone(&state), None);
        lp.run_cycle().await.unwrap();
        assert!(!rows_for(&state, "a")[0].is_closed, "suspended on WAIT");

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        loop {
            lp.run_cycle().await.unwrap();
            if rows_for(&state, "a")[0].is_closed {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the session never resumed"
            );
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        let rows = rows_for(&state, "a");
        assert_eq!(rows.len(), 1, "resumed, not started afresh");
        let history = state
            .autonomous_session_store
            .load_session(&rows[0].meta.session_id)
            .unwrap();
        let resumed: Vec<String> = history.iter().flat_map(texts).collect();
        assert!(
            resumed.iter().any(|t| t.contains("[Command ")),
            "the exit is delivered: {resumed:?}"
        );
        assert!(
            resumed.iter().any(|t| t.contains("done-marker")),
            "the output is delivered: {resumed:?}"
        );
    }

    fn ask_call(question: &str) -> ChatResponse {
        ChatResponse {
            prompt_usage: None,
            text: None,
            tool_calls: vec![crate::provider::ToolCall {
                id: "call-1".to_string(),
                name: "ask_human".to_string(),
                input: serde_json::json!({ "question": question }),
            }],
            stop_reason: None,
        }
    }

    /// A state with `ask_human` registered and a consult room over a fake
    /// channel, sharing the state's background tasks.
    async fn state_with_consult(
        responses: Vec<ChatResponse>,
    ) -> (
        Arc<crate::serve::ServeState>,
        crate::consult::test_support::Fixture,
    ) {
        let state = crate::serve::ServeState::for_test_scripted(false, responses);
        state
            .tools
            .register_tool(Box::new(crate::tools::ask_human::AskHumanTool::new()))
            .await;
        let fixture = crate::consult::test_support::Fixture::over(
            Arc::clone(&state.background),
            std::time::Duration::from_secs(3600),
        );
        state.set_consult(Arc::clone(&fixture.consult));
        (state, fixture)
    }

    #[tokio::test]
    async fn a_question_answer_resumes_the_session() {
        use crate::consult::test_support::incoming as room_message;
        let (state, fx) = state_with_consult(vec![
            ask_call("Which port?"),
            response("WAIT"),
            response("DONE"),
        ])
        .await;
        write_task(&state, "a", "max_turns: 5");
        let mut lp = AutonomousLoop::new(Arc::clone(&state), None);
        lp.run_cycle().await.unwrap();

        let posts = fx.channel.posts();
        assert_eq!(posts.len(), 1, "the question was posted");
        assert!(!rows_for(&state, "a")[0].is_closed, "suspended on WAIT");
        fx.consult
            .handle_incoming(&room_message("r1", "8080", Some("m1")))
            .await;

        lp.run_cycle().await.unwrap();
        let rows = rows_for(&state, "a");
        assert_eq!(rows.len(), 1, "resumed, not started afresh");
        assert!(rows[0].is_closed);
        let history = state
            .autonomous_session_store
            .load_session(&rows[0].meta.session_id)
            .unwrap();
        let resumed: Vec<String> = history.iter().flat_map(texts).collect();
        assert!(
            resumed
                .iter()
                .any(|t| t.starts_with("[Question ") && t.contains("answered by @alice")),
            "the answer is delivered: {resumed:?}"
        );
    }

    #[tokio::test]
    async fn done_withdraws_open_questions() {
        use crate::consult::test_support::incoming as room_message;
        let (state, fx) = state_with_consult(vec![ask_call("Which port?"), response("DONE")]).await;
        write_task(&state, "a", "max_turns: 5");
        let mut lp = AutonomousLoop::new(Arc::clone(&state), None);
        lp.run_cycle().await.unwrap();

        assert!(rows_for(&state, "a")[0].is_closed);
        let posts = fx.channel.posts();
        assert_eq!(posts.len(), 2, "the question, then the withdrawal");
        assert_eq!(posts[1].content, "This question was withdrawn.");
        fx.consult
            .handle_incoming(&room_message("r1", "8080", Some("m1")))
            .await;
        let posts = fx.channel.posts();
        assert_eq!(
            posts[2].content,
            "That question has ended (withdrawn, or its session finished)."
        );
    }

    #[tokio::test]
    async fn suspension_does_not_spend_max_turns() {
        let (state, log) = crate::serve::ServeState::for_test_scripted_with_log(
            false,
            vec![response("WAIT"), response("working"), response("DONE")],
        );
        write_task(&state, "a", "max_turns: 2");
        let (mut lp, seen) = loop_registering(&state, "a");
        lp.run_cycle().await.unwrap();
        assert_eq!(log.calls().len(), 1, "suspended after the WAIT turn");
        assert!(!rows_for(&state, "a")[0].is_closed);
        let (sid, id) = seen.lock().unwrap().clone().unwrap();
        state.background.complete(&sid, &id, finished());

        lp.run_cycle().await.unwrap();
        let rows = rows_for(&state, "a");
        assert_eq!(rows.len(), 1);
        assert!(rows[0].is_closed, "the WAIT turn counts: turn 2 caps");
        assert_eq!(log.calls().len(), 2, "no third turn");
    }

    /// Turns before a compaction checkpoint still count: the model's view
    /// of the history loses them, the log does not.
    #[tokio::test]
    async fn turns_before_a_compaction_still_count_on_resume() {
        let (state, log) = crate::serve::ServeState::for_test_scripted_with_log(
            false,
            vec![response("WAIT"), response("working"), response("working")],
        );
        write_task(&state, "a", "max_turns: 2");
        let (mut lp, seen) = loop_registering(&state, "a");
        lp.run_cycle().await.unwrap();
        let (sid, id) = seen.lock().unwrap().clone().unwrap();
        state
            .autonomous_session_store
            .append_summary(&sid, "the WAIT turn", 0)
            .unwrap();
        state.background.complete(&sid, &id, finished());

        lp.run_cycle().await.unwrap();
        assert!(rows_for(&state, "a")[0].is_closed, "turn 2 caps");
        assert_eq!(log.calls().len(), 2, "the compacted turn was counted");
    }

    #[tokio::test]
    async fn done_cancels_pending_tasks() {
        let state = crate::serve::ServeState::for_test_scripted(false, vec![response("DONE")]);
        write_task(&state, "a", "max_turns: 3");
        let (mut lp, seen) = loop_registering(&state, "a");
        lp.run_cycle().await.unwrap();
        let (sid, id) = seen.lock().unwrap().clone().unwrap();

        assert!(rows_for(&state, "a")[0].is_closed);
        assert!(
            !state.background.has_pending_or_inbox(&sid),
            "closing the session tears down its background tasks"
        );
        assert!(
            !state.background.complete(&sid, &id, finished()),
            "the task was cancelled, so a late completion is dropped"
        );
    }

    #[tokio::test]
    async fn wait_with_nothing_pending_continues() {
        let state = crate::serve::ServeState::for_test_scripted(
            false,
            vec![response("WAIT"), response("working")],
        );
        write_task(&state, "a", "max_turns: 2");
        let mut lp = AutonomousLoop::new(Arc::clone(&state), None);
        lp.run_cycle().await.unwrap();

        let rows = rows_for(&state, "a");
        assert_eq!(rows.len(), 1);
        assert!(rows[0].is_closed, "max_turns closes it");
        let history = state
            .autonomous_session_store
            .load_session(&rows[0].meta.session_id)
            .unwrap();
        assert_eq!(history.len(), 4, "WAIT with nothing to wait on continues");
        assert_eq!(
            texts(&history[2]),
            vec![format!("[Autonomous: a]\n{CONTINUE_PROMPT}")]
        );
    }

    // ---- Resume a run a restart cut off mid-turn ----

    /// A scripted state whose background registry, and so its run record,
    /// is on disk: the host-local storage a restart keeps.
    fn with_registry(
        responses: Vec<ChatResponse>,
    ) -> (Arc<crate::serve::ServeState>, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let mut state = crate::serve::ServeState::for_test_scripted(false, responses);
        Arc::get_mut(&mut state).unwrap().background =
            crate::background::BackgroundTasks::open(Some(dir.path().to_path_buf()), 4);
        (state, dir)
    }

    /// An open session of `task` holding `turns` of this loop's user
    /// messages and no reply to the last: what a process killed mid-turn
    /// leaves behind. `recorded`: this host's run record names it, as it
    /// would had this host been running it.
    fn interrupted(
        state: &crate::serve::ServeState,
        task: &str,
        turns: usize,
        recorded: bool,
    ) -> String {
        let store = &state.autonomous_session_store;
        let sid = store.create_autonomous_session(task, "default").unwrap();
        for i in 0..turns {
            if i > 0 {
                store
                    .append(&sid, &ChatMessage::assistant("partial"))
                    .unwrap();
            }
            store
                .append(&sid, &ChatMessage::user(format!("{}\nWork.", marker(task))))
                .unwrap();
        }
        if recorded {
            RunRecord::of(&state.background).mark(&sid);
        }
        sid
    }

    fn last_user_texts(state: &crate::serve::ServeState, sid: &str) -> Vec<String> {
        let history = state.autonomous_session_store.load_session(sid).unwrap();
        history
            .iter()
            .rev()
            .find(|m| m.role == Role::User)
            .map(texts)
            .unwrap()
    }

    #[tokio::test]
    async fn a_recorded_run_resumes_ahead_of_its_cooldown() {
        let (state, _dir) = with_registry(vec![response("DONE")]);
        write_task(&state, "a", "max_turns: 3\ncooldown_days: 7");
        let sid = interrupted(&state, "a", 1, true);

        let mut lp = AutonomousLoop::new(Arc::clone(&state), None);
        lp.run_cycle().await.unwrap();

        let rows = rows_for(&state, "a");
        assert_eq!(rows.len(), 1, "resumed, not started afresh");
        assert!(rows[0].is_closed, "the resumed turn said DONE");
        let last_user = last_user_texts(&state, &sid);
        assert!(
            last_user
                .iter()
                .any(|t| t.contains(INTERRUPTED_NOTE) && t.contains(CONTINUE_PROMPT)),
            "the model is told the run was cut off: {last_user:?}"
        );
        assert!(
            !last_user.iter().any(|t| t.contains("Work.")),
            "a resume does not resend the body: {last_user:?}"
        );
        assert!(
            RunRecord::of(&state.background).list().is_empty(),
            "a finished run leaves no record"
        );
    }

    #[tokio::test]
    async fn a_recorded_run_at_max_turns_closes_without_a_turn() {
        let (state, _dir) = with_registry(vec![response("DONE")]);
        write_task(&state, "a", "max_turns: 2\ncooldown_days: 7");
        let sid = interrupted(&state, "a", 2, true);
        let before = state
            .autonomous_session_store
            .load_session(&sid)
            .unwrap()
            .len();

        let mut lp = AutonomousLoop::new(Arc::clone(&state), None);
        lp.run_cycle().await.unwrap();

        let rows = rows_for(&state, "a");
        assert_eq!(rows.len(), 1, "no fresh start inside the cooldown");
        assert!(rows[0].is_closed);
        let after = state
            .autonomous_session_store
            .load_session(&sid)
            .unwrap()
            .len();
        assert_eq!(before, after, "no turn was spent past max_turns");
    }

    /// An open session this host has no record of — another host's run,
    /// one an earlier version left behind, or a suspended run whose
    /// registry this host lost — is not this host's to resume.
    #[tokio::test]
    async fn an_open_session_without_a_record_is_left_alone() {
        let (state, _dir) = with_registry(vec![response("DONE")]);
        write_task(&state, "a", "max_turns: 3\ncooldown_days: 7");
        let sid = interrupted(&state, "a", 1, false);
        let before = state
            .autonomous_session_store
            .load_session(&sid)
            .unwrap()
            .len();

        let mut lp = AutonomousLoop::new(Arc::clone(&state), None);
        lp.run_cycle().await.unwrap();

        let rows = rows_for(&state, "a");
        assert_eq!(rows.len(), 1);
        assert!(!rows[0].is_closed, "left as it was");
        let after = state
            .autonomous_session_store
            .load_session(&sid)
            .unwrap()
            .len();
        assert_eq!(before, after, "no turn was taken in it");
    }

    /// A recorded run that a newer run of the same task has superseded is
    /// closed, not resumed into a stale context.
    #[tokio::test]
    async fn a_superseded_record_is_closed_not_resumed() {
        let (state, _dir) = with_registry(vec![response("DONE")]);
        write_task(&state, "a", "max_turns: 3\ncooldown_days: 7");
        let old = interrupted(&state, "a", 1, true);
        std::thread::sleep(std::time::Duration::from_millis(20));
        let newer = interrupted(&state, "a", 1, false);
        state
            .autonomous_session_store
            .close_session(&newer)
            .unwrap();
        let before = state
            .autonomous_session_store
            .load_session(&old)
            .unwrap()
            .len();

        let mut lp = AutonomousLoop::new(Arc::clone(&state), None);
        lp.run_cycle().await.unwrap();

        assert!(rows_for(&state, "a").iter().all(|r| r.is_closed));
        let after = state
            .autonomous_session_store
            .load_session(&old)
            .unwrap()
            .len();
        assert_eq!(before, after, "no turn was taken in the stale run");
        assert!(RunRecord::of(&state.background).list().is_empty());
    }

    /// A recorded run of a task that is suspended in another session is
    /// closed: resuming it would put two runs of one task side by side.
    #[tokio::test]
    async fn a_record_beside_a_suspended_run_is_closed_not_resumed() {
        let (state, _dir) = with_registry(vec![response("WAIT"), response("DONE")]);
        write_task(&state, "a", "max_turns: 3");
        let (mut lp, seen) = loop_registering(&state, "a");
        lp.run_cycle().await.unwrap();
        let (suspended, _) = seen.lock().unwrap().clone().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        let stray = interrupted(&state, "a", 1, true);
        let before = state
            .autonomous_session_store
            .load_session(&stray)
            .unwrap()
            .len();

        lp.run_cycle().await.unwrap();

        let rows = rows_for(&state, "a");
        let row = |sid: &str| rows.iter().find(|r| r.meta.session_id == sid).unwrap();
        assert!(row(&stray).is_closed, "the stray run is closed");
        assert!(!row(&suspended).is_closed, "the suspended run is untouched");
        let after = state
            .autonomous_session_store
            .load_session(&stray)
            .unwrap()
            .len();
        assert_eq!(before, after, "no turn was taken in the stray run");
    }

    /// A suspended run whose `max_turns` was lowered while it waited still
    /// gets the completion it was waiting for, in one more turn.
    #[tokio::test]
    async fn a_completion_is_delivered_past_a_lowered_max_turns() {
        let state = crate::serve::ServeState::for_test_scripted(
            false,
            vec![response("WAIT"), response("DONE")],
        );
        write_task(&state, "a", "max_turns: 5");
        let (mut lp, seen) = loop_registering(&state, "a");
        lp.run_cycle().await.unwrap();
        let (sid, id) = seen.lock().unwrap().clone().unwrap();
        write_task(&state, "a", "max_turns: 1");
        assert!(state.background.complete(&sid, &id, finished()));

        lp.run_cycle().await.unwrap();

        assert!(rows_for(&state, "a")[0].is_closed);
        let history = state.autonomous_session_store.load_session(&sid).unwrap();
        let all: Vec<String> = history.iter().flat_map(texts).collect();
        assert!(
            all.iter()
                .any(|t| t.starts_with(&format!("[Background task {id} finished"))),
            "the completion is delivered: {all:?}"
        );
    }

    /// The record lasts exactly as long as a run is inside a turn: a
    /// suspended run is not interrupted, and leaves none behind.
    #[tokio::test]
    async fn a_suspended_run_leaves_no_record() {
        let (state, _dir) = with_registry(vec![response("WAIT")]);
        write_task(&state, "a", "max_turns: 3");
        let (mut lp, _seen) = loop_registering(&state, "a");
        lp.run_cycle().await.unwrap();
        assert!(RunRecord::of(&state.background).list().is_empty());
    }

    /// Cut off before its first message was saved: the session has a
    /// record and nothing else, so the resume must carry the task body.
    #[tokio::test]
    async fn a_run_cut_off_before_its_first_message_gets_the_body() {
        let (state, _dir) = with_registry(vec![response("DONE")]);
        write_task(&state, "a", "max_turns: 3\ncooldown_days: 7");
        let sid = interrupted(&state, "a", 0, true);

        let mut lp = AutonomousLoop::new(Arc::clone(&state), None);
        lp.run_cycle().await.unwrap();

        assert_eq!(
            rows_for(&state, "a").len(),
            1,
            "resumed, not started afresh"
        );
        let last_user = last_user_texts(&state, &sid);
        assert!(
            last_user.iter().any(|t| t.contains("Work.")),
            "the body is sent: {last_user:?}"
        );
    }

    /// A recorded run with background work outstanding resumes through its
    /// completion — and is still told its last turn was cut off.
    #[tokio::test]
    async fn a_recorded_run_resumed_by_a_completion_gets_the_note() {
        let (state, _dir) = with_registry(vec![response("DONE")]);
        write_task(&state, "a", "max_turns: 3\ncooldown_days: 7");
        let sid = interrupted(&state, "a", 1, true);
        let id = state
            .background
            .register(
                &sid,
                crate::background::TaskKind::Subagent {
                    agent: "worker".to_string(),
                    handle: "h".to_string(),
                },
                "worker".to_string(),
            )
            .unwrap();
        assert!(state.background.complete(&sid, &id, finished()));

        let mut lp = AutonomousLoop::new(Arc::clone(&state), None);
        lp.run_cycle().await.unwrap();

        let history = state.autonomous_session_store.load_session(&sid).unwrap();
        let all: Vec<String> = history.iter().flat_map(texts).collect();
        assert!(
            all.iter().any(|t| t.contains(INTERRUPTED_NOTE)),
            "the note is sent: {all:?}"
        );
        assert!(RunRecord::of(&state.background).list().is_empty());
    }

    /// A record whose task file is gone is closed and cleared, not kept
    /// (and scanned) forever — once the file has been missing on two
    /// cycles in a row.
    #[tokio::test]
    async fn a_record_of_a_removed_task_is_closed_and_cleared() {
        let (state, _dir) = with_registry(vec![response("DONE")]);
        write_task(&state, "a", "max_turns: 1");
        interrupted(&state, "gone", 1, true);

        let mut lp = AutonomousLoop::new(Arc::clone(&state), None);
        lp.run_cycle().await.unwrap();
        assert!(
            !rows_for(&state, "gone")[0].is_closed,
            "one miss is not gone"
        );
        lp.run_cycle().await.unwrap();

        assert!(rows_for(&state, "gone")[0].is_closed);
        assert!(RunRecord::of(&state.background).list().is_empty());
    }

    /// The same when the removed task was the last one: no enabled task
    /// left must not mean the record is never looked at again.
    #[tokio::test]
    async fn a_record_of_the_last_task_is_closed_when_its_file_is_gone() {
        let (state, _dir) = with_registry(vec![]);
        interrupted(&state, "gone", 1, true);

        let mut lp = AutonomousLoop::new(Arc::clone(&state), None);
        lp.run_cycle().await.unwrap();
        lp.run_cycle().await.unwrap();

        assert!(rows_for(&state, "gone")[0].is_closed);
        assert!(RunRecord::of(&state.background).list().is_empty());
    }

    /// A task file missing on one cycle — a sync rewriting it — and back
    /// on the next does not lose the run: it is resumed, not closed.
    #[tokio::test]
    async fn a_task_file_missing_for_one_cycle_keeps_its_run() {
        let (state, _dir) = with_registry(vec![response("DONE"), response("DONE")]);
        write_task(&state, "other", "max_turns: 1\npriority: 200");
        let sid = interrupted(&state, "a", 1, true);

        let mut lp = AutonomousLoop::new(Arc::clone(&state), None);
        lp.run_cycle().await.unwrap();
        assert!(!rows_for(&state, "a")[0].is_closed, "one miss is not gone");
        write_task(&state, "a", "max_turns: 3");
        lp.run_cycle().await.unwrap();

        let history = state.autonomous_session_store.load_session(&sid).unwrap();
        let all: Vec<String> = history.iter().flat_map(texts).collect();
        assert!(
            all.iter().any(|t| t.contains(INTERRUPTED_NOTE)),
            "resumed, not closed as gone: {all:?}"
        );
    }

    /// `DONE` on resume means what it means live: the whole final text,
    /// not one of several text parts.
    #[tokio::test]
    async fn done_among_other_text_is_not_a_finished_run() {
        let (state, _dir) = with_registry(vec![response("DONE")]);
        write_task(&state, "a", "max_turns: 3");
        let sid = interrupted(&state, "a", 1, true);
        state
            .autonomous_session_store
            .append(
                &sid,
                &ChatMessage {
                    parts: vec![
                        ContentPart::Text("Step 3 of 5 complete.".to_string()),
                        ContentPart::Text("DONE".to_string()),
                    ],
                    ..ChatMessage::assistant("")
                },
            )
            .unwrap();
        let before = state
            .autonomous_session_store
            .load_session(&sid)
            .unwrap()
            .len();

        let mut lp = AutonomousLoop::new(Arc::clone(&state), None);
        lp.run_cycle().await.unwrap();

        let after = state
            .autonomous_session_store
            .load_session(&sid)
            .unwrap()
            .len();
        assert!(after > before, "a turn was taken");
    }

    /// A record this very process wrote and could not clear is no
    /// restart: the completion that resumes the run adds no note.
    #[tokio::test]
    async fn a_record_this_process_left_adds_no_note() {
        let (state, _dir) = with_registry(vec![response("WAIT"), response("DONE")]);
        write_task(&state, "a", "max_turns: 3");
        let (mut lp, seen) = loop_registering(&state, "a");
        lp.run_cycle().await.unwrap();
        let (sid, id) = seen.lock().unwrap().clone().unwrap();
        // As if clearing it on suspend had failed: the record stays, and so
        // does this process's note that it wrote it.
        RunRecord::of(&state.background).mark(&sid);
        lp.marked.insert(sid.clone());
        assert!(state.background.complete(&sid, &id, finished()));

        lp.run_cycle().await.unwrap();

        let history = state.autonomous_session_store.load_session(&sid).unwrap();
        let all: Vec<String> = history.iter().flat_map(texts).collect();
        assert!(
            !all.iter().any(|t| t.contains(INTERRUPTED_NOTE)),
            "no note without a restart: {all:?}"
        );
    }

    /// A recorded run with work outstanding, beside a newer suspended run
    /// of its task, is never the one a completion resumes: it is closed,
    /// and its work cancelled, rather than left open forever.
    #[tokio::test]
    async fn a_recorded_run_with_work_beside_a_suspended_one_is_closed() {
        let (state, _dir) = with_registry(vec![]);
        write_task(&state, "a", "max_turns: 3");
        let kind = || crate::background::TaskKind::Subagent {
            agent: "worker".to_string(),
            handle: "h".to_string(),
        };
        let old = interrupted(&state, "a", 1, true);
        let id = state
            .background
            .register(&old, kind(), "worker".to_string())
            .unwrap();
        assert!(state.background.complete(&old, &id, finished()));
        std::thread::sleep(std::time::Duration::from_millis(20));
        let newer = interrupted(&state, "a", 1, false);
        state
            .background
            .register(&newer, kind(), "worker".to_string())
            .unwrap();

        let mut lp = AutonomousLoop::new(Arc::clone(&state), None);
        lp.run_cycle().await.unwrap();

        let rows = rows_for(&state, "a");
        let row = |sid: &str| rows.iter().find(|r| r.meta.session_id == sid).unwrap();
        assert!(row(&old).is_closed, "the stray run is closed");
        assert!(
            !state.background.has_pending_or_inbox(&old),
            "its work is dropped"
        );
        assert!(!row(&newer).is_closed, "the suspended run is untouched");
        assert!(RunRecord::of(&state.background).list().is_empty());
    }

    /// A disabled task's record waits, as the task does.
    #[tokio::test]
    async fn a_record_of_a_disabled_task_waits() {
        let (state, _dir) = with_registry(vec![response("DONE")]);
        write_task(&state, "a", "max_turns: 1");
        write_task(&state, "off", "enabled: false");
        let sid = interrupted(&state, "off", 1, true);

        let mut lp = AutonomousLoop::new(Arc::clone(&state), None);
        lp.run_cycle().await.unwrap();

        assert!(!rows_for(&state, "off")[0].is_closed);
        assert_eq!(RunRecord::of(&state.background).list(), vec![sid]);
    }

    /// A record naming no session this store has — another workspace's
    /// server on this host, or a session deleted since — is cleared once
    /// it is old, and kept while it is recent.
    #[tokio::test]
    async fn a_stale_record_of_an_unknown_session_is_cleared() {
        let (state, _dir) = with_registry(vec![response("DONE")]);
        write_task(&state, "a", "max_turns: 1");
        let record = RunRecord::of(&state.background);
        let old = uuid::Uuid::now_v7().to_string();
        let recent = uuid::Uuid::now_v7().to_string();
        record.mark(&old);
        record.mark(&recent);
        let path = state
            .background
            .dir()
            .unwrap()
            .join("autonomous-running")
            .join(&old);
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(60 * 86400))
            .unwrap();

        let mut lp = AutonomousLoop::new(Arc::clone(&state), None);
        lp.run_cycle().await.unwrap();

        assert_eq!(record.list(), vec![recent]);
    }

    /// Cut off after its user message was saved: the resume does not put
    /// a second user message straight after it — strict chat templates
    /// refuse two in a row.
    #[tokio::test]
    async fn a_resume_never_sends_two_user_messages_in_a_row() {
        let (state, _dir) = with_registry(vec![response("DONE")]);
        write_task(&state, "a", "max_turns: 3");
        let sid = interrupted(&state, "a", 1, true);

        let mut lp = AutonomousLoop::new(Arc::clone(&state), None);
        lp.run_cycle().await.unwrap();

        let history = state.autonomous_session_store.load_session(&sid).unwrap();
        for pair in history.windows(2) {
            assert!(
                !(pair[0].role == Role::User && pair[1].role == Role::User),
                "two user messages in a row: {:?}",
                history.iter().map(texts).collect::<Vec<_>>()
            );
        }
    }

    /// The run had already said `DONE` when it was cut off: it is closed,
    /// not asked to continue.
    #[tokio::test]
    async fn a_run_cut_off_after_done_closes_without_a_turn() {
        let (state, _dir) = with_registry(vec![response("DONE")]);
        write_task(&state, "a", "max_turns: 3\ncooldown_days: 7");
        let sid = interrupted(&state, "a", 1, true);
        state
            .autonomous_session_store
            .append(&sid, &ChatMessage::assistant("DONE"))
            .unwrap();
        let before = state
            .autonomous_session_store
            .load_session(&sid)
            .unwrap()
            .len();

        let mut lp = AutonomousLoop::new(Arc::clone(&state), None);
        lp.run_cycle().await.unwrap();

        assert!(rows_for(&state, "a")[0].is_closed);
        let after = state
            .autonomous_session_store
            .load_session(&sid)
            .unwrap()
            .len();
        assert_eq!(before, after, "no turn was taken");
        assert!(RunRecord::of(&state.background).list().is_empty());
    }

    /// Several records (clearing one failed): the higher-priority task's
    /// run resumes first, however new the other one is.
    #[tokio::test]
    async fn records_resume_in_task_priority_order() {
        let (state, _dir) = with_registry(vec![response("DONE")]);
        write_task(&state, "hi", "priority: 1\nmax_turns: 3");
        write_task(&state, "lo", "priority: 200\nmax_turns: 3");
        interrupted(&state, "hi", 1, true);
        std::thread::sleep(std::time::Duration::from_millis(20));
        let lo = interrupted(&state, "lo", 1, true);
        let lo_before = state
            .autonomous_session_store
            .load_session(&lo)
            .unwrap()
            .len();

        let mut lp = AutonomousLoop::new(Arc::clone(&state), None);
        lp.run_cycle().await.unwrap();

        assert!(
            rows_for(&state, "hi")[0].is_closed,
            "hi resumed and said DONE"
        );
        let lo_after = state
            .autonomous_session_store
            .load_session(&lo)
            .unwrap()
            .len();
        assert_eq!(lo_before, lo_after, "lo waits its turn");
    }

    #[tokio::test]
    async fn a_suspended_task_resumes_after_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let mut first = crate::serve::ServeState::for_test_scripted(false, vec![response("WAIT")]);
        Arc::get_mut(&mut first).unwrap().background =
            crate::background::BackgroundTasks::open(Some(dir.path().to_path_buf()), 4);
        write_task(&first, "a", "max_turns: 5");
        let (mut lp, seen) = loop_registering(&first, "a");
        lp.run_cycle().await.unwrap();
        drop(lp);
        let (sid, id) = seen.lock().unwrap().clone().unwrap();
        assert!(!rows_for(&first, "a")[0].is_closed);

        // The restarted process: same workspace and session store, a
        // registry reopened from the same directory.
        let mut second = crate::serve::ServeState::for_test_scripted(false, vec![response("DONE")]);
        {
            let s = Arc::get_mut(&mut second).unwrap();
            s.background =
                crate::background::BackgroundTasks::open(Some(dir.path().to_path_buf()), 4);
            s.workspace = Arc::clone(&first.workspace);
            s.autonomous_session_store = Arc::clone(&first.autonomous_session_store);
        }
        let mut lp = AutonomousLoop::new(Arc::clone(&second), None);
        lp.run_cycle().await.unwrap();

        let rows = rows_for(&second, "a");
        assert_eq!(rows.len(), 1, "resumed, not started afresh");
        assert!(rows[0].is_closed);
        let history = second.autonomous_session_store.load_session(&sid).unwrap();
        assert_eq!(history.len(), 4);
        let resumed = texts(&history[2]);
        assert!(
            resumed
                .iter()
                .any(|t| t.contains(&format!("{id} was interrupted by a restart"))),
            "the interrupted task is delivered: {resumed:?}"
        );
    }

    /// A session whose store cannot be written does not record its turns,
    /// so `turns_spent` never advances and the undelivered completion
    /// stays in the inbox. A model that keeps replying `WAIT` would then be
    /// resumed, and spend a provider call, on every cycle. The turns this
    /// process ran still count: the session is capped at `max_turns`.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_unwritable_session_is_still_capped_at_max_turns() {
        use std::os::unix::fs::PermissionsExt;
        let (state, log) = crate::serve::ServeState::for_test_scripted_with_log(
            false,
            (0..8).map(|_| response("WAIT")).collect(),
        );
        write_task(&state, "a", "max_turns: 3");
        let (mut lp, seen) = loop_registering(&state, "a");
        lp.run_cycle().await.unwrap();
        assert_eq!(log.calls().len(), 1, "suspended after the first WAIT");
        let (sid, id) = seen.lock().unwrap().clone().unwrap();

        let dir = state
            .autonomous_session_store
            .absolute_path_for(&sid)
            .unwrap();
        assert!(dir.is_dir(), "a session is a directory of entries");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        // Root writes through the mode bits; the scenario cannot be built.
        if std::fs::write(dir.join("probe"), "").is_ok() {
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
            return;
        }
        assert!(state.background.complete(&sid, &id, finished()));

        for _ in 0..6 {
            lp.run_cycle().await.unwrap();
        }
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();

        assert_eq!(
            log.calls().len(),
            3,
            "max_turns provider calls, not one per cycle"
        );
        assert!(
            !state.background.has_pending_or_inbox(&sid),
            "the capped session's registry is torn down"
        );
    }

    /// A task pinned by `device:` runs on that device even when it is not
    /// the primary — without the secondary writing the synced status file
    /// (#458) — while the primary leaves it alone, and a secondary with no
    /// task of its own still skips.
    #[tokio::test]
    async fn a_task_pinned_to_a_secondary_runs_there_only() {
        let desk = crate::placement::Device {
            id: GrainId::random(),
            name: "desk".to_string(),
        };
        let laptop = crate::placement::Device {
            id: GrainId::random(),
            name: "laptop".to_string(),
        };
        let peers = vec![desk.clone(), laptop.clone()];
        let secondary = crate::placement::Role::Member {
            me: Some(desk.clone()),
            primary: false,
            primary_device: Some(laptop.clone()),
            peers: peers.clone(),
        };
        let primary = crate::placement::Role::Member {
            me: Some(laptop.clone()),
            primary: true,
            primary_device: Some(laptop),
            peers,
        };

        // The primary does not run a task pinned to another device.
        let state = crate::serve::ServeState::for_test_scripted(false, vec![response("DONE")]);
        write_task(&state, "journal", "max_turns: 1\ndevice: desk");
        let ws = state.workspace.dir();
        let mut lp = AutonomousLoop::new(Arc::clone(&state), None);
        lp.run_placed_cycle(primary).await.unwrap();
        assert!(state.autonomous_session_store.session_rows().is_empty());
        let st: AutonomousState = serde_json::from_str(
            &std::fs::read_to_string(ws.join("state/autonomous.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(st.reason, "no tasks", "{st:?}");

        // The device it names runs it, though it is not the primary, and
        // leaves the synced status file alone.
        let _ = std::fs::remove_file(ws.join("state/autonomous.json"));
        lp.run_placed_cycle(secondary.clone()).await.unwrap();
        assert_eq!(state.autonomous_session_store.session_rows().len(), 1);
        assert!(lp.last_skip_reason.is_none());
        assert!(
            !ws.join("state/autonomous.json").exists(),
            "a secondary must not write the synced status file"
        );

        // A secondary with no task pinned to it skips as before.
        write_task(&state, "journal", "max_turns: 1\ndevice: laptop");
        lp.run_placed_cycle(secondary).await.unwrap();
        assert_eq!(state.autonomous_session_store.session_rows().len(), 1);
        assert!(
            lp.last_skip_reason.is_some(),
            "a secondary with no task skips"
        );
    }

    /// With `placement.background_device` set, a task with no `device:`
    /// runs on that device, not on the primary — and that device, not the
    /// primary, keeps the status file.
    #[tokio::test]
    async fn an_unpinned_task_runs_on_the_background_device() {
        let desk = crate::placement::Device {
            id: GrainId::random(),
            name: "desk".to_string(),
        };
        let laptop = crate::placement::Device {
            id: GrainId::random(),
            name: "laptop".to_string(),
        };
        let peers = vec![desk.clone(), laptop.clone()];
        let primary = crate::placement::Role::Member {
            me: Some(laptop.clone()),
            primary: true,
            primary_device: Some(laptop.clone()),
            peers: peers.clone(),
        };
        let secondary = crate::placement::Role::Member {
            me: Some(desk),
            primary: false,
            primary_device: Some(laptop),
            peers,
        };
        assert_eq!(
            AutonomousLoop::skip_reason(&primary, Some("desk")).as_deref(),
            Some("'laptop': not the background device (placement.background_device: desk)")
        );
        assert!(AutonomousLoop::skip_reason(&secondary, Some("desk")).is_none());

        let state = crate::serve::ServeState::for_test_scripted(false, vec![response("DONE")]);
        write_task(&state, "journal", "max_turns: 1");
        let ws = state.workspace.dir();

        // The primary skips it and leaves the status file alone.
        let mut lp = AutonomousLoop::new(Arc::clone(&state), None).with_placement(
            crate::placement::Placement::for_test_background(primary.clone(), "desk"),
        );
        lp.run_placed_cycle(primary).await.unwrap();
        assert!(state.autonomous_session_store.session_rows().is_empty());
        assert!(lp.last_skip_reason.is_some());
        assert!(!ws.join("state/autonomous.json").exists());

        // The background device runs it and writes the status file.
        let mut lp = lp.with_placement(crate::placement::Placement::for_test_background(
            secondary.clone(),
            "desk",
        ));
        lp.run_placed_cycle(secondary).await.unwrap();
        assert_eq!(state.autonomous_session_store.session_rows().len(), 1);
        assert!(ws.join("state/autonomous.json").exists());
    }

    /// A loop whose placement says it runs background work writes no skip
    /// state: an unsynced workspace (or the primary) never records a skip
    /// reason, even when a task file exists.
    #[tokio::test]
    async fn a_running_loop_writes_no_skip_state() {
        let state = crate::serve::ServeState::for_test_scripted(false, vec![response("ok")]);
        write_task(&state, "journal", "max_turns: 1");
        let mut lp = AutonomousLoop::new(Arc::clone(&state), None);
        let role = lp.placement.role().await;
        assert!(
            AutonomousLoop::skip_reason(&role, None).is_none(),
            "alone runs background"
        );
        lp.run_placed_cycle(role).await.unwrap();
        let raw = std::fs::read_to_string(state.workspace.dir().join("state/autonomous.json"));
        assert!(raw.is_ok(), "a running cycle still writes its state");
        let st: AutonomousState = serde_json::from_str(&raw.unwrap()).unwrap();
        assert!(!st.reason.contains("not the primary"), "{st:?}");
    }

    /// The skip branch of `run`, driven through the production seam: an
    /// unsynced workspace never skips; a skipped cycle says why in its own
    /// log, once per change of reason; an unchanged reason is not repeated;
    /// a cycle that runs again clears the record, so the next skip of the
    /// same reason is logged afresh. And — the part #458 settled — the
    /// synced status file is never touched by a skip.
    ///
    /// The reason is the one `skip_reason` builds for a real secondary,
    /// taken from a placement that answers `Role::Member` rather than
    /// written out here, so a change to that format fails this test.
    #[tokio::test]
    async fn a_skipped_loop_logs_its_reason_once_and_never_writes_state() {
        use tracing::instrument::WithSubscriber as _;

        let log = tempfile::NamedTempFile::new().unwrap();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(log.reopen().unwrap())
            .with_max_level(tracing::Level::DEBUG)
            .finish();
        let skips = || {
            std::fs::read_to_string(log.path())
                .unwrap()
                .matches("autonomous loop idle:")
                .count()
        };

        async {
            let state = crate::serve::ServeState::for_test_scripted(false, vec![response("ok")]);
            write_task(&state, "journal", "max_turns: 1");
            let ws = state.workspace.dir();
            let me = crate::placement::Device {
                id: GrainId::random(),
                name: "laptop".to_string(),
            };
            let desk = crate::placement::Device {
                id: GrainId::random(),
                name: "desk".to_string(),
            };

            // An unsynced workspace runs: no skip reason, no log line.
            let mut lp = AutonomousLoop::new(Arc::clone(&state), None);
            let alone = lp.placement.role().await;
            assert!(
                AutonomousLoop::skip_reason(&alone, None).is_none(),
                "a lone host runs"
            );
            lp.run_placed_cycle(alone).await.unwrap();
            assert_eq!(skips(), 0, "running is not a skip");

            // The same loop, now on a secondary host: the reason comes
            // from the placement seam, in the production format.
            let secondary = crate::placement::Role::Member {
                me: Some(me.clone()),
                primary: false,
                primary_device: Some(desk),
                peers: vec![],
            };
            let mut lp = lp.with_placement(crate::placement::Placement::for_test_role(
                secondary.clone(),
            ));
            let reason = AutonomousLoop::skip_reason(&secondary, None).expect("a secondary skips");
            assert_eq!(
                reason, "'laptop': not the primary device (primary: desk)",
                "the reason names this host and the primary device"
            );

            // An election the peer list cannot name is not reported as
            // "no election" (#484).
            let unnamed = crate::placement::Role::Member {
                me: Some(me.clone()),
                primary: false,
                primary_device: None,
                peers: vec![],
            };
            assert_eq!(
                AutonomousLoop::skip_reason(&unnamed, None).as_deref(),
                Some("'laptop': not the primary device (primary: unknown device)"),
                "a missing device row names itself, not 'none elected'"
            );

            // The placed cycle is the wiring the loop actually runs: a
            // secondary takes the skip branch and writes no state file.
            // The file the cycle above wrote is removed first, so "not
            // there" can only mean the skip left it alone (#484).
            let _ = std::fs::remove_file(ws.join("state/autonomous.json"));
            lp.run_placed_cycle(secondary.clone()).await.unwrap();
            assert_eq!(skips(), 1, "the placed cycle says why");
            assert!(
                !ws.join("state/autonomous.json").exists(),
                "a skipped cycle must not write the synced status file"
            );

            // Second identical skip: not repeated.
            lp.run_placed_cycle(secondary.clone()).await.unwrap();
            assert_eq!(skips(), 1, "an unchanged reason is not logged twice");

            // A cycle that runs clears the record … — driven through the
            // primary role, so the running branch really runs a cycle and
            // the skip line is not merely absent because the cycle was
            // idle (#484).
            let primary = crate::placement::Role::Member {
                me: Some(me),
                primary: true,
                primary_device: None,
                peers: vec![],
            };
            lp.run_placed_cycle(primary).await.unwrap();
            assert!(lp.last_skip_reason.is_none());
            assert!(
                ws.join("state/autonomous.json").exists(),
                "the running branch really ran a cycle"
            );
            // … so the next skip of the same reason is logged afresh.
            lp.run_placed_cycle(secondary).await.unwrap();
            assert_eq!(skips(), 2, "the reset makes it log again");
        }
        .with_subscriber(subscriber)
        .await;
    }
}
