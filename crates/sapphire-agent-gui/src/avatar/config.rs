//! The avatar's config as the agent has it, for the settings page, and the
//! changes the page makes to it ([`AvatarOps`]).

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow};
use bevy::math::UVec2;
use bevy::prelude::{Local, Real, Res, ResMut, Resource, Time};
use sapphire_agent_core::{AvatarConfig, ChatClient};
use tokio::runtime::Handle;
use tokio::sync::mpsc;

use crate::Waker;
use crate::chat::{ChatBridge, SyncRequested};
use crate::companion::panels::header::{HEADER_LEN, image_info};

/// The avatar's config as last fetched from the agent.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Fetched {
    pub config: AvatarConfig,
    /// The image the sprite's others have to match in size, and that size:
    /// the default pose's base. `None` when there is none to read.
    pub canvas: Option<(String, UVec2)>,
}

async fn fetch(source: &dyn AvatarEditor) -> Result<Fetched> {
    let config = source.config().await?;
    let base = config
        .sprite
        .as_ref()
        .and_then(|s| s.poses.get(&s.default_pose))
        .map(|pose| pose.base.clone());
    let canvas = match base {
        Some(path) => {
            let head = source.head(&path, HEADER_LEN).await;
            head.ok()
                .and_then(|head| image_info(&head).ok())
                .map(|(size, _)| (path, size))
        }
        None => None,
    };
    Ok(Fetched { config, canvas })
}

/// The avatar's config, for whoever shows or edits it.
#[derive(Resource, Default)]
pub struct AvatarConfigState {
    /// `None` until the agent has answered once.
    pub config: Option<AvatarConfig>,
    /// See [`Fetched::canvas`].
    pub canvas: Option<(String, UVec2)>,
    /// Why the latest fetch failed; `config` is then still the last one.
    pub error: Option<String>,
    /// Bumps whenever `config` or `canvas` changes.
    pub generation: u64,
    /// Bumps on every finished fetch, whether it changed anything or failed,
    /// so a waiter knows one it asked for has landed.
    pub syncs: u64,
}

impl AvatarConfigState {
    pub fn apply(&mut self, result: Result<Fetched>) {
        self.syncs += 1;
        match result {
            Ok(Fetched { config, canvas }) => {
                self.error = None;
                if self.config.as_ref() != Some(&config) || self.canvas != canvas {
                    self.config = Some(config);
                    self.canvas = canvas;
                    self.generation += 1;
                }
            }
            Err(e) => self.error = Some(format!("{e:#}")),
        }
    }
}

/// How often the agent is asked for the config though nothing says that it
/// changed.
const POLL_INTERVAL: Duration = Duration::from_secs(300);

/// Fetches the config on the GUI's runtime and hands it to [`drain_sync`].
/// One fetch runs at a time.
#[derive(Resource)]
pub struct ConfigSync {
    runtime: Handle,
    waker: Waker,
    in_flight: Arc<AtomicBool>,
    tx: mpsc::UnboundedSender<Result<Fetched>>,
    rx: Mutex<mpsc::UnboundedReceiver<Result<Fetched>>>,
}

impl ConfigSync {
    pub fn new(runtime: Handle, waker: Waker) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        Self {
            runtime,
            waker,
            in_flight: Arc::new(AtomicBool::new(false)),
            tx,
            rx: Mutex::new(rx),
        }
    }

    /// Fetches from `source` unless a fetch is already running. Returns
    /// whether one was started; on `false` the caller keeps its request and
    /// retries.
    pub fn submit(&self, source: Arc<dyn AvatarEditor>) -> bool {
        if self.in_flight.swap(true, Ordering::AcqRel) {
            return false;
        }
        let in_flight = Arc::clone(&self.in_flight);
        let tx = self.tx.clone();
        let waker = Arc::clone(&self.waker);
        self.runtime.spawn(async move {
            let result = fetch(source.as_ref()).await;
            in_flight.store(false, Ordering::Release);
            let _ = tx.send(result);
            waker();
        });
        true
    }

    fn try_recv(&self) -> Option<Result<Fetched>> {
        self.rx.lock().ok()?.try_recv().ok()
    }
}

/// Whether a fetch is wanted: one was requested, or [`POLL_INTERVAL`] of
/// real time passed since the last one started. Measured on the wall clock
/// (`Time<Real>`), not frames, because the GUI idles between wakes.
fn wanted(now: Duration, last_started: Duration, requested: bool) -> bool {
    requested || now.saturating_sub(last_started) >= POLL_INTERVAL
}

/// Starts a fetch when one is [`wanted`]; needs the live connection, so it
/// waits for one. A request stays pending until a fetch actually starts, so
/// one made during a running fetch is retried on later frames.
pub(crate) fn poll_sync(
    time: Res<Time<Real>>,
    mut last_started: Local<Duration>,
    mut requested: ResMut<SyncRequested>,
    bridge: Res<ChatBridge>,
    sync: Res<ConfigSync>,
) {
    let now = time.elapsed();
    if !wanted(now, *last_started, requested.0) {
        return;
    }
    if let Some(client) = bridge.client()
        && sync.submit(client)
    {
        requested.0 = false;
        *last_started = now;
    }
}

/// Folds finished fetches into [`AvatarConfigState`].
pub(crate) fn drain_sync(sync: Res<ConfigSync>, mut state: ResMut<AvatarConfigState>) {
    while let Some(result) = sync.try_recv() {
        if let Err(e) = &result {
            tracing::warn!("cannot fetch the avatar's config: {e:#}");
        }
        state.apply(result);
    }
}

/// What [`AvatarOps`] needs of the agent: [`ChatClient`] in the app, a
/// fake in tests.
#[async_trait::async_trait]
pub trait AvatarEditor: Send + Sync {
    /// Stores `bytes` at the avatar-relative `path`.
    async fn upload(&self, path: &str, bytes: &[u8]) -> Result<()>;
    /// The first `len` bytes of the file at `path`, or all of a shorter one.
    async fn head(&self, path: &str, len: usize) -> Result<Vec<u8>>;
    /// The agent's avatar config as it is now.
    async fn config(&self) -> Result<AvatarConfig>;
    /// Replaces the agent's avatar config. The agent refuses one that
    /// references a file it does not have.
    async fn set_config(&self, config: &AvatarConfig) -> Result<()>;
}

#[async_trait::async_trait]
impl AvatarEditor for ChatClient {
    async fn upload(&self, path: &str, bytes: &[u8]) -> Result<()> {
        self.avatar_upload(path, bytes).await
    }
    async fn head(&self, path: &str, len: usize) -> Result<Vec<u8>> {
        self.avatar_head(path, len).await
    }
    async fn config(&self) -> Result<AvatarConfig> {
        Ok(self.avatar_manifest().await?.config)
    }
    async fn set_config(&self, config: &AvatarConfig) -> Result<()> {
        self.avatar_set_config(config).await
    }
}

/// Looks up the live agent connection, if there is one.
pub type ClientLookup = Arc<dyn Fn() -> Option<Arc<dyn AvatarEditor>> + Send + Sync>;

/// Names one [`AvatarOps::apply`], to read its outcome with
/// [`AvatarOps::result`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OpTicket(u64);

/// Whether ops are running, and how each source's last one failed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OpsStatus {
    pub busy: bool,
    /// The error of each source's latest op, if it failed. Kept until
    /// that source starts another op or [`AvatarOps::dismiss`]es it.
    pub errors: BTreeMap<&'static str, String>,
}

/// How many finished tickets are remembered.
const KEPT_RESULTS: usize = 64;

#[derive(Default)]
struct OpsInner {
    running: usize,
    next_ticket: u64,
    errors: BTreeMap<&'static str, String>,
    results: BTreeMap<u64, Result<(), String>>,
}

/// Records an op's end however the task ends: a panicking op still stops
/// being "running" and reports a failure.
struct Finish {
    ops: AvatarOps,
    ticket: OpTicket,
    source: &'static str,
    result: Option<Result<(), String>>,
}

impl Finish {
    /// How the op ended; recorded when `self` drops.
    fn set(&mut self, result: Result<(), String>) {
        self.result = Some(result);
    }
}

impl Drop for Finish {
    fn drop(&mut self) {
        let result = self
            .result
            .take()
            .unwrap_or_else(|| Err("the operation stopped unexpectedly".to_owned()));
        {
            let mut inner = self.ops.lock();
            inner.running = inner.running.saturating_sub(1);
            match &result {
                Ok(()) => self.ops.sync_request.store(true, Ordering::Release),
                Err(e) => {
                    inner.errors.insert(self.source, e.clone());
                }
            }
            inner.results.insert(self.ticket.0, result);
            while inner.results.len() > KEPT_RESULTS {
                inner.results.pop_first();
            }
        }
        self.ops.wake();
    }
}

/// Changes to the agent's avatar made from the GUI. Renderer panels make
/// theirs with [`apply`](Self::apply): it runs on the GUI's runtime
/// through the live client, reports per source, and on success asks for a
/// sync so the config is fetched again.
#[derive(Clone, Resource)]
pub struct AvatarOps {
    runtime: Handle,
    client: ClientLookup,
    sync_request: Arc<AtomicBool>,
    waker: Option<Waker>,
    inner: Arc<Mutex<OpsInner>>,
    /// Held for a whole op, so ops never interleave.
    serial: Arc<tokio::sync::Mutex<()>>,
}

impl AvatarOps {
    /// Ops on `runtime` using whatever connection `client` finds. On
    /// success `sync_request` is set; the GUI turns that into a
    /// [`crate::chat::SyncRequested`].
    pub fn new(runtime: Handle, client: ClientLookup, sync_request: Arc<AtomicBool>) -> Self {
        Self {
            runtime,
            client,
            sync_request,
            waker: None,
            inner: Arc::default(),
            serial: Arc::default(),
        }
    }

    /// Wakes the GUI when an op finishes, so an idle window repaints its
    /// status.
    pub fn with_waker(mut self, waker: Waker) -> Self {
        self.waker = Some(waker);
        self
    }

    pub fn status(&self) -> OpsStatus {
        let inner = self.lock();
        OpsStatus {
            busy: inner.running > 0,
            errors: inner.errors.clone(),
        }
    }

    /// How the op `ticket` names ended: `None` while it runs (or once
    /// forgotten, long after it ended).
    pub fn result(&self, ticket: &OpTicket) -> Option<Result<(), String>> {
        self.lock().results.get(&ticket.0).cloned()
    }

    /// Forgets `source`'s error.
    pub fn dismiss(&self, source: &'static str) {
        self.lock().errors.remove(source);
    }

    /// Whether an op asked for a sync since this was last called.
    pub fn take_sync_request(&self) -> bool {
        self.sync_request.swap(false, Ordering::AcqRel)
    }

    /// The way for a panel to change the avatar. In one task, one op at a
    /// time (a second `apply` waits for the first), it:
    ///
    /// 1. uploads each of `uploads` (avatar path, bytes), in order;
    /// 2. fetches the agent's config as it is now, so a panel's stale view
    ///    of it cannot undo another panel's edit;
    /// 3. runs `edit` on that config;
    /// 4. checks the result and sets it on the agent.
    ///
    /// It stops at the first error. The uploads come first because the
    /// agent refuses a config that references a file it lacks. `edit`
    /// refuses with `Err(why)` when the change no longer fits the config it
    /// is given (another device renamed or removed what it edits): nothing
    /// is set, and `why` is the op's error. `source` names the caller (a
    /// panel's title) for [`OpsStatus::errors`]; its previous error is
    /// cleared now. A sync follows success.
    pub fn apply(
        &self,
        source: &'static str,
        uploads: Vec<(String, Vec<u8>)>,
        edit: impl FnOnce(&mut AvatarConfig) -> Result<(), String> + Send + 'static,
    ) -> OpTicket {
        let ticket = {
            let mut inner = self.lock();
            let ticket = OpTicket(inner.next_ticket);
            inner.next_ticket += 1;
            inner.running += 1;
            inner.errors.remove(source);
            ticket
        };
        let mut finish = Finish {
            ops: self.clone(),
            ticket,
            source,
            result: None,
        };
        let Some(client) = (self.client)() else {
            finish.set(Err("not connected to the agent".to_owned()));
            return ticket;
        };
        let serial = Arc::clone(&self.serial);
        self.runtime.spawn(async move {
            let _one_at_a_time = serial.lock().await;
            let run = async {
                for (path, bytes) in &uploads {
                    client
                        .upload(path, bytes)
                        .await
                        .with_context(|| format!("cannot upload {path}"))?;
                }
                let mut config = client.config().await?;
                edit(&mut config).map_err(|e| anyhow!(e))?;
                config.check().map_err(|e| anyhow!(e))?;
                client.set_config(&config).await
            };
            finish.set(run.await.map_err(|e| format!("{e:#}")));
        });
        ticket
    }

    fn wake(&self) {
        if let Some(waker) = &self.waker {
            waker();
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, OpsInner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use sapphire_agent_core::{SpriteConfig, SpritePose};

    use super::*;
    use crate::companion::panels::header::png_header;

    fn config_of(paths: &[&str]) -> AvatarConfig {
        let mut pose = SpritePose {
            base: paths[0].to_owned(),
            ..Default::default()
        };
        for (i, p) in paths.iter().enumerate().skip(1) {
            pose.expressions.insert(format!("e{i}"), (*p).to_owned());
        }
        let mut sprite = SpriteConfig {
            default_pose: "p".to_owned(),
            ..Default::default()
        };
        sprite.poses.insert("p".to_owned(), pose);
        AvatarConfig {
            vrm: None,
            sprite: Some(sprite),
            ..Default::default()
        }
    }

    /// An agent whose avatar is a config and a set of file names, which
    /// refuses a config naming a file it lacks, like the real one.
    struct FakeEditor {
        state: Mutex<(AvatarConfig, Vec<String>)>,
        log: Mutex<Vec<String>>,
        fail_upload: Option<&'static str>,
    }

    impl FakeEditor {
        fn new(config: AvatarConfig) -> Arc<Self> {
            Arc::new(Self {
                state: Mutex::new({
                    let files = config.paths().into_iter().map(str::to_owned).collect();
                    (config, files)
                }),
                log: Mutex::default(),
                fail_upload: None,
            })
        }
    }

    #[async_trait::async_trait]
    impl AvatarEditor for FakeEditor {
        async fn upload(&self, path: &str, _: &[u8]) -> anyhow::Result<()> {
            self.log.lock().unwrap().push(format!("upload {path}"));
            if self.fail_upload == Some(path) {
                anyhow::bail!("disk full");
            }
            self.state.lock().unwrap().1.push(path.to_owned());
            Ok(())
        }
        async fn head(&self, path: &str, len: usize) -> anyhow::Result<Vec<u8>> {
            let state = self.state.lock().unwrap();
            anyhow::ensure!(state.1.iter().any(|f| f == path), "no such file {path}");
            let mut head = png_header(3, 5);
            head.truncate(len);
            Ok(head)
        }
        async fn config(&self) -> anyhow::Result<AvatarConfig> {
            self.log.lock().unwrap().push("config".to_owned());
            Ok(self.state.lock().unwrap().0.clone())
        }
        async fn set_config(&self, config: &AvatarConfig) -> anyhow::Result<()> {
            self.log.lock().unwrap().push("set_config".to_owned());
            let mut state = self.state.lock().unwrap();
            if let Some(missing) = config
                .paths()
                .into_iter()
                .find(|p| !state.1.iter().any(|f| f == p))
            {
                anyhow::bail!("the agent lacks {missing}");
            }
            state.0 = config.clone();
            Ok(())
        }
    }

    fn ops_over(runtime: &tokio::runtime::Runtime, editor: Arc<FakeEditor>) -> AvatarOps {
        AvatarOps::new(
            runtime.handle().clone(),
            Arc::new(move || Some(Arc::clone(&editor) as Arc<dyn AvatarEditor>)),
            Arc::new(AtomicBool::new(false)),
        )
    }

    fn wait_for(ops: &AvatarOps, ticket: &OpTicket) -> Result<(), String> {
        for _ in 0..500 {
            if let Some(result) = ops.result(ticket) {
                return result;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("the op did not finish");
    }

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .build()
            .unwrap()
    }

    #[test]
    fn apply_uploads_before_set_config_and_edits_the_freshest_config() {
        let runtime = runtime();
        // The agent's config is "other panel's" by the time apply fetches.
        let editor = FakeEditor::new(config_of(&["old.png"]));
        let ops = ops_over(&runtime, Arc::clone(&editor));

        let ticket = ops.apply(
            "sprite",
            vec![("new.png".to_owned(), b"N".to_vec())],
            |config| {
                let sprite = config.sprite.as_mut().unwrap();
                sprite
                    .poses
                    .get_mut("p")
                    .unwrap()
                    .expressions
                    .insert("happy".into(), "new.png".into());
                Ok(())
            },
        );
        assert_eq!(wait_for(&ops, &ticket), Ok(()));

        assert_eq!(
            *editor.log.lock().unwrap(),
            ["upload new.png", "config", "set_config"]
        );
        let state = editor.state.lock().unwrap();
        let pose = &state.0.sprite.as_ref().unwrap().poses["p"];
        assert_eq!(
            pose.base, "old.png",
            "the fetched config was edited, not rebuilt"
        );
        assert_eq!(pose.expressions["happy"], "new.png");
        assert!(ops.take_sync_request());
        assert!(!ops.status().busy);
    }

    #[test]
    fn a_structural_error_is_reported_without_set_config() {
        let runtime = runtime();
        let editor = FakeEditor::new(config_of(&["a.png"]));
        let ops = ops_over(&runtime, Arc::clone(&editor));

        let ticket = ops.apply("sprite", vec![], |config| {
            config.sprite.as_mut().unwrap().default_pose = "missing-pose".to_owned();
            Ok(())
        });
        let error = wait_for(&ops, &ticket).unwrap_err();
        assert!(error.contains("missing-pose"), "{error}");
        assert!(
            !editor
                .log
                .lock()
                .unwrap()
                .contains(&"set_config".to_owned())
        );
        assert!(ops.status().errors["sprite"].contains("missing-pose"));
        assert!(!ops.take_sync_request());
    }

    #[test]
    fn a_refused_edit_is_reported_without_set_config() {
        let runtime = runtime();
        let editor = FakeEditor::new(config_of(&["a.png"]));
        let ops = ops_over(&runtime, Arc::clone(&editor));

        // The pose the panel saw is gone from the agent's newer config.
        let ticket = ops.apply("sprite", vec![], |_| {
            Err("pose gone was removed elsewhere".to_owned())
        });
        let error = wait_for(&ops, &ticket).unwrap_err();
        assert!(error.contains("pose gone"), "{error}");
        assert_eq!(*editor.log.lock().unwrap(), ["config"]);
        assert!(ops.status().errors["sprite"].contains("pose gone"));
        assert!(!ops.take_sync_request());
    }

    #[test]
    fn an_upload_error_stops_the_op_before_the_config() {
        let runtime = runtime();
        let mut editor = FakeEditor::new(config_of(&["a.png"]));
        Arc::get_mut(&mut editor).unwrap().fail_upload = Some("b.png");
        let ops = ops_over(&runtime, Arc::clone(&editor));
        let ticket = ops.apply(
            "sprite",
            vec![("b.png".to_owned(), vec![]), ("c.png".to_owned(), vec![])],
            |_| Ok(()),
        );
        let error = wait_for(&ops, &ticket).unwrap_err();
        assert!(
            error.contains("b.png") && error.contains("disk full"),
            "{error}"
        );
        assert_eq!(*editor.log.lock().unwrap(), ["upload b.png"]);
    }

    #[test]
    fn one_sources_error_survives_another_sources_op() {
        let runtime = runtime();
        let editor = FakeEditor::new(config_of(&["a.png"]));
        let ops = ops_over(&runtime, editor);

        let bad = ops.apply("vrm", vec![("x.vrm".to_owned(), vec![])], |config| {
            config.vrm = Some(Default::default()); // empty model: check() fails
            Ok(())
        });
        assert!(wait_for(&ops, &bad).is_err());
        let good = ops.apply("sprite", vec![], |_| Ok(()));
        assert_eq!(wait_for(&ops, &good), Ok(()));
        assert!(ops.status().errors.contains_key("vrm"), "kept");
        assert!(!ops.status().errors.contains_key("sprite"));

        // Its own next op clears it; so does dismissing.
        let again = ops.apply("vrm", vec![], |_| Ok(()));
        let _ = wait_for(&ops, &again);
        assert!(!ops.status().errors.contains_key("vrm"));
        let bad = ops.apply("vrm", vec![], |c| {
            c.vrm = Some(Default::default());
            Ok(())
        });
        assert!(wait_for(&ops, &bad).is_err());
        ops.dismiss("vrm");
        assert!(ops.status().errors.is_empty());
    }

    #[test]
    fn a_panicking_edit_does_not_leave_the_status_busy() {
        let runtime = runtime();
        let editor = FakeEditor::new(config_of(&["a.png"]));
        let ops = ops_over(&runtime, editor);
        let ticket = ops.apply("sprite", vec![], |_| -> Result<(), String> {
            panic!("boom")
        });
        assert!(wait_for(&ops, &ticket).is_err());
        assert!(!ops.status().busy);
        assert!(ops.status().errors.contains_key("sprite"));
    }

    #[test]
    fn without_a_connection_the_op_fails_at_once() {
        let runtime = runtime();
        let ops = AvatarOps::new(
            runtime.handle().clone(),
            Arc::new(|| None),
            Arc::new(AtomicBool::new(false)),
        );
        let ticket = ops.apply("sprite", vec![], |_| Ok(()));
        assert_eq!(
            ops.result(&ticket),
            Some(Err("not connected to the agent".into()))
        );
    }

    #[tokio::test]
    async fn the_canvas_is_the_default_poses_base() {
        let editor = FakeEditor::new(config_of(&["a.png", "b.png"]));
        let fetched = fetch(editor.as_ref()).await.unwrap();
        assert_eq!(fetched.canvas, Some(("a.png".into(), UVec2::new(3, 5))));

        // A base that is not there leaves the config readable.
        editor.state.lock().unwrap().1.clear();
        let fetched = fetch(editor.as_ref()).await.unwrap();
        assert_eq!(fetched.canvas, None);
        assert_eq!(fetched.config, config_of(&["a.png", "b.png"]));
    }

    #[test]
    fn a_failed_fetch_keeps_the_config_and_says_why() {
        let mut state = AvatarConfigState::default();
        state.apply(Ok(Fetched::default()));
        assert_eq!((state.generation, state.syncs), (1, 1));
        state.apply(Ok(Fetched::default()));
        assert_eq!((state.generation, state.syncs), (1, 2), "nothing changed");
        state.apply(Err(anyhow!("offline")));
        assert_eq!(state.config, Some(AvatarConfig::default()));
        assert_eq!(state.error.as_deref(), Some("offline"));
        assert_eq!((state.generation, state.syncs), (1, 3));
        state.apply(Ok(Fetched::default()));
        assert_eq!(state.error, None);
    }

    #[test]
    fn the_poll_is_due_after_300_seconds_of_real_time() {
        let s = Duration::from_secs;
        assert!(!wanted(s(299), s(0), false));
        assert!(wanted(s(300), s(0), false));
        // Measured from the last start, however few frames ran between.
        assert!(!wanted(s(500), s(300), false));
        assert!(wanted(s(600), s(300), false));
        assert!(wanted(s(1), s(0), true));
    }

    #[test]
    fn a_request_made_during_a_fetch_survives_and_runs_after_it() {
        // Not driven: the spawned fetch stays in flight until the runtime runs.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let sync = ConfigSync::new(runtime.handle().clone(), Arc::new(|| {}));
        let source: Arc<dyn AvatarEditor> = FakeEditor::new(AvatarConfig::default());
        assert!(sync.submit(Arc::clone(&source)));
        // `poll_sync` leaves `SyncRequested` set and asks again.
        assert!(!sync.submit(Arc::clone(&source)));
        runtime.block_on(async {
            while sync.in_flight.load(Ordering::Acquire) {
                tokio::task::yield_now().await;
            }
        });
        assert!(sync.submit(source), "runs once the first one is done");
    }
}
