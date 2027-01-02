//! The avatar, drawn by a render worker for whoever watches it.
//!
//! [`AvatarHub::open`] gives a [`View`], whose picture and status are watched
//! and which ends when it is dropped. One task owns the worker: it starts it
//! for the first view, stops it some time after the last, and starts it again
//! when it crashes ([`life`]).

mod changes;
#[cfg(test)]
pub(crate) mod fake;
mod life;
mod worker;

pub(crate) use worker::{Exe, Launch};

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::Duration;

use sapphire_agent_core::AvatarCaps;
use sapphire_agent_core::render::{FrameFormat, FromWorker, Renderer, ToWorker, ViewSpec};
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender, WeakUnboundedSender};
use tokio::sync::watch;
use tokio::time::{Instant, sleep_until};
use tracing::{debug, info, warn};

use life::{Life, Next};
use worker::Heard;

use crate::config::AvatarRenderConfig;

/// How often a worker is asked whether it is still there.
const PING: Duration = Duration::from_secs(3);
/// A worker this long without a word hangs.
const SILENCE: Duration = Duration::from_secs(10);
/// The same until its first word; drivers can take their time.
const SLOW_START: Duration = Duration::from_secs(30);
/// How long a worker waits for another view after the last.
const IDLE: Duration = Duration::from_secs(60);
/// How long a crash is kept from who watches.
const PATIENCE: Duration = Duration::from_secs(3);

/// What there is to see in a view.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Status {
    Loading,
    Loaded {
        renderer: Renderer,
        caps: AvatarCaps,
        /// Why the picture is not of the avatar as it is now: its files
        /// changed, and it did not load again.
        problem: Option<String>,
    },
    Unavailable(String),
}

/// A picture, as the worker encoded it.
#[derive(Debug, PartialEq)]
pub(crate) struct Frame {
    pub size: [u32; 2],
    pub rect: [u32; 4],
    pub format: FrameFormat,
    pub bytes: Vec<u8>,
}

/// What the hub's task and a view's owner share.
struct Shared {
    number: u32,
    status: watch::Sender<Status>,
    frames: watch::Sender<Option<Arc<Frame>>>,
}

enum Command {
    Open(Weak<Shared>, ViewSpec),
    Update(u32, ViewSpec),
    Close(u32),
    Cue(ToWorker),
    /// The avatar's files changed.
    Reload,
}

/// Draws the avatar for its views.
pub(crate) struct AvatarHub {
    /// Or why nothing is ever drawn.
    commands: Result<UnboundedSender<Command>, String>,
    next: AtomicU32,
    views: Mutex<HashMap<String, ViewHandle>>,
}

impl AvatarHub {
    /// The hub that `[avatar_render]` asks for. Nothing is started yet.
    pub fn from_config(config: &AvatarRenderConfig, avatar_dir: PathBuf) -> Arc<Self> {
        if !config.enabled {
            let reason = "drawing the avatar is turned off: `avatar_render.enabled` is false";
            return Self::disabled(reason.into());
        }
        let exe = Exe {
            avatar_dir: avatar_dir.clone(),
            allow_software: config.allow_software,
        };
        Self::new(Arc::new(exe), avatar_dir)
    }

    /// Must be called in a tokio runtime.
    pub fn new(launch: Arc<dyn Launch>, avatar_dir: PathBuf) -> Arc<Self> {
        let (commands, inbox) = mpsc::unbounded_channel();
        let watched = watch::Sender::new(false);
        tokio::spawn(changes::follow(
            avatar_dir,
            watched.subscribe(),
            commands.downgrade(),
        ));
        tokio::spawn(Task::new(launch, watched).run(inbox));
        Self::with(Ok(commands))
    }

    /// A hub whose views are all unavailable.
    pub fn disabled(reason: String) -> Arc<Self> {
        Self::with(Err(reason))
    }

    fn with(commands: Result<UnboundedSender<Command>, String>) -> Arc<Self> {
        Arc::new(Self {
            commands,
            next: AtomicU32::new(1),
            views: Mutex::default(),
        })
    }

    fn send(&self, command: Command) {
        if let Ok(commands) = &self.commands {
            let _ = commands.send(command);
        }
    }

    pub fn open(self: &Arc<Self>, spec: ViewSpec) -> View {
        let status = match &self.commands {
            Ok(_) => Status::Loading,
            Err(reason) => Status::Unavailable(reason.clone()),
        };
        let shared = Arc::new(Shared {
            number: self.next.fetch_add(1, Ordering::Relaxed),
            status: watch::Sender::new(status),
            frames: watch::Sender::new(None),
        });
        let view = View {
            id: uuid::Uuid::new_v4().to_string(),
            handle: ViewHandle {
                shared: Arc::downgrade(&shared),
                commands: self.commands.as_ref().ok().map(|c| c.downgrade()),
            },
            shared,
            hub: self.clone(),
        };
        self.views().insert(view.id.clone(), view.handle.clone());
        self.send(Command::Open(view.handle.shared.clone(), spec));
        view
    }

    /// An open view.
    pub fn view(&self, id: &str) -> Option<ViewHandle> {
        self.views().get(id).cloned()
    }

    fn views(&self) -> std::sync::MutexGuard<'_, HashMap<String, ViewHandle>> {
        self.views.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// An open view; dropping it closes it.
pub(crate) struct View {
    /// What clients name it by: nobody can guess another's.
    pub id: String,
    handle: ViewHandle,
    shared: Arc<Shared>,
    hub: Arc<AvatarHub>,
}

impl View {
    pub fn handle(&self) -> ViewHandle {
        self.handle.clone()
    }

    pub fn status(&self) -> watch::Receiver<Status> {
        self.shared.status.subscribe()
    }

    /// The newest picture, which outlives a crash and a broken reload.
    pub fn frames(&self) -> watch::Receiver<Option<Arc<Frame>>> {
        self.shared.frames.subscribe()
    }
}

impl Drop for View {
    fn drop(&mut self) {
        self.hub.views().remove(&self.id);
        self.hub.send(Command::Close(self.shared.number));
    }
}

/// A view from afar. It does not keep the view open, and does nothing once
/// that is closed.
#[derive(Clone)]
pub(crate) struct ViewHandle {
    shared: Weak<Shared>,
    /// `None` when nothing is ever drawn.
    commands: Option<WeakUnboundedSender<Command>>,
}

impl ViewHandle {
    fn send(&self, command: impl FnOnce(u32) -> Command) {
        let commands = self.commands.as_ref().and_then(|c| c.upgrade());
        if let (Some(shared), Some(commands)) = (self.shared.upgrade(), commands) {
            let _ = commands.send(command(shared.number));
        }
    }

    pub fn update(&self, spec: ViewSpec) {
        self.send(|view| Command::Update(view, spec));
    }

    /// Give the character a cue; `make` gets the view's number.
    pub fn cue(&self, make: impl FnOnce(u32) -> ToWorker) {
        self.send(|view| Command::Cue(make(view)));
    }

    /// What the avatar can do, once it is loaded.
    pub fn caps(&self) -> Option<AvatarCaps> {
        match &*self.shared.upgrade()?.status.borrow() {
            Status::Loaded { caps, .. } => Some(caps.clone()),
            _ => None,
        }
    }
}

/// A running worker; dropping it kills it.
struct Running {
    number: u64,
    commands: UnboundedSender<ToWorker>,
    kill: Option<Box<dyn FnOnce() + Send>>,
    /// Whether it said anything yet.
    awake: bool,
    heard: Instant,
    ping: Instant,
    pings: u64,
}

impl Running {
    fn silent_at(&self) -> Instant {
        self.heard + if self.awake { SILENCE } else { SLOW_START }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        if let Some(kill) = self.kill.take() {
            kill();
        }
    }
}

enum Worker {
    /// None is wanted, or there is nothing to draw with.
    Off,
    Running(Running),
    /// Crashed; to be started again.
    Waiting {
        until: Instant,
        given_up: bool,
    },
}

/// A view as the task sees it.
struct Seat {
    shared: Weak<Shared>,
    spec: ViewSpec,
    /// The cues that last, for a worker started later.
    look: Option<ToWorker>,
    pose: Option<ToWorker>,
    /// Whether this worker has loaded it.
    live: bool,
    /// When to say that it is missing its worker.
    missing: Option<Instant>,
}

impl Seat {
    fn set(&self, status: Status) {
        if let Some(shared) = self.shared.upgrade() {
            shared.status.send_if_modified(|old| {
                let news = *old != status;
                *old = status;
                news
            });
        }
    }
}

/// What was last logged as the reason that nothing is drawn.
#[derive(Default)]
struct Told(Option<String>);

impl Told {
    fn is_news(&mut self, reason: &str) -> bool {
        let news = self.0.as_deref() != Some(reason);
        self.0 = Some(reason.to_owned());
        news
    }
}

/// Owns the worker and the table of views.
struct Task {
    launch: Arc<dyn Launch>,
    start: Instant,
    worker: Worker,
    started: u64,
    life: Life,
    seats: BTreeMap<u32, Seat>,
    /// Since when nobody watches.
    idle: Instant,
    /// Whether somebody does.
    watched: watch::Sender<bool>,
    told: Told,
    heard: (mpsc::Sender<Heard>, mpsc::Receiver<Heard>),
}

impl Task {
    fn new(launch: Arc<dyn Launch>, watched: watch::Sender<bool>) -> Self {
        let now = Instant::now();
        Self {
            launch,
            start: now,
            worker: Worker::Off,
            started: 0,
            life: Life::default(),
            seats: BTreeMap::new(),
            idle: now,
            watched,
            told: Told::default(),
            heard: mpsc::channel(16),
        }
    }

    async fn run(mut self, mut inbox: UnboundedReceiver<Command>) {
        loop {
            let wake = self.next_wake();
            tokio::select! {
                command = inbox.recv() => match command {
                    Some(command) => self.obey(command),
                    // Nobody is left.
                    None => return,
                },
                Some(heard) = self.heard.1.recv() => self.hear(heard),
                () = sleep_until(wake.unwrap_or_else(Instant::now)), if wake.is_some() => self.tick(),
            }
        }
    }

    /// When [`Self::tick`] next has something to do.
    fn next_wake(&self) -> Option<Instant> {
        let worker = match &self.worker {
            Worker::Off => None,
            Worker::Waiting { until, .. } => Some(*until),
            Worker::Running(running) => {
                let next = running.ping.min(running.silent_at());
                let idle = self.seats.is_empty().then(|| self.idle + IDLE);
                Some(idle.map_or(next, |idle| idle.min(next)))
            }
        };
        let missing = self.seats.values().filter_map(|seat| seat.missing);
        missing.chain(worker).min()
    }

    fn tick(&mut self) {
        let now = Instant::now();
        for seat in self.seats.values_mut() {
            if seat.missing.is_some_and(|at| at <= now) {
                seat.missing = None;
                seat.set(Status::Unavailable(
                    "the render worker stopped and is being started again".into(),
                ));
            }
        }
        match &mut self.worker {
            Worker::Off => {}
            Worker::Waiting { until, .. } => {
                if *until <= now {
                    self.worker = Worker::Off;
                    if !self.seats.is_empty() {
                        self.start();
                    }
                }
            }
            Worker::Running(running) => {
                if self.seats.is_empty() && self.idle + IDLE <= now {
                    debug!("nobody watches the avatar; the render worker is stopped");
                    self.worker = Worker::Off;
                } else if running.silent_at() <= now {
                    self.crashed("does not answer");
                } else if running.ping <= now {
                    running.pings += 1;
                    let _ = running.commands.send(ToWorker::Ping { n: running.pings });
                    running.ping = now + PING;
                }
            }
        }
    }

    fn start(&mut self) {
        let link = match self.launch.launch() {
            Ok(link) => link,
            Err(e) => return self.crashed(&format!("could not be started: {e}")),
        };
        self.started += 1;
        let (commands, queue) = mpsc::unbounded_channel();
        tokio::spawn(worker::write_commands(link.input, queue));
        tokio::spawn(worker::read_messages(
            self.started,
            link.output,
            self.heard.0.clone(),
        ));
        for (view, seat) in &mut self.seats {
            seat.live = false;
            let (view, spec) = (*view, seat.spec.clone());
            let _ = commands.send(ToWorker::Open { view, spec });
            for cue in [&seat.pose, &seat.look].into_iter().flatten() {
                let _ = commands.send(cue.clone());
            }
        }
        let now = Instant::now();
        self.worker = Worker::Running(Running {
            number: self.started,
            commands,
            kill: Some(link.kill),
            awake: false,
            heard: now,
            ping: now + PING,
            pings: 0,
        });
    }

    /// The worker is gone, or as good as.
    fn crashed(&mut self, how: &str) {
        let now = Instant::now();
        self.worker = Worker::Off;
        for seat in self.seats.values_mut() {
            seat.live = false;
            // The last picture stays for a while.
            seat.missing.get_or_insert(now + PATIENCE);
        }
        match self.life.crashed(now - self.start) {
            Next::After(delay) => {
                warn!("the render worker {how}; starting it again in {delay:?}");
                self.worker = Worker::Waiting {
                    until: now + delay,
                    given_up: false,
                };
            }
            Next::GiveUp => {
                warn!("the render worker {how}, again; giving up for a while");
                self.rest();
            }
        }
    }

    /// Wait out having given up.
    fn rest(&mut self) {
        let until = self.life.rests_until().unwrap_or_default();
        self.worker = Worker::Waiting {
            until: self.start + until,
            given_up: true,
        };
        self.unavailable("the render worker keeps crashing; see the agent's log");
    }

    fn unavailable(&mut self, reason: &str) {
        for seat in self.seats.values_mut() {
            (seat.live, seat.missing) = (false, None);
            seat.set(Status::Unavailable(reason.to_owned()));
        }
    }

    fn to_worker(&self, message: ToWorker) {
        if let Worker::Running(running) = &self.worker {
            let _ = running.commands.send(message);
        }
    }

    fn obey(&mut self, command: Command) {
        match command {
            Command::Open(shared, spec) => {
                let Some(view) = shared.upgrade().map(|s| s.number) else {
                    return;
                };
                let open = ToWorker::Open {
                    view,
                    spec: spec.clone(),
                };
                let seat = Seat {
                    shared,
                    spec,
                    look: None,
                    pose: None,
                    live: false,
                    missing: None,
                };
                self.seats.insert(view, seat);
                self.watched.send_replace(true);
                match &self.worker {
                    Worker::Running(_) => self.to_worker(open),
                    Worker::Off => {
                        for seat in self.seats.values() {
                            seat.set(Status::Loading);
                        }
                        self.start();
                    }
                    Worker::Waiting { given_up: true, .. } => self.rest(),
                    Worker::Waiting { .. } => {
                        if let Some(seat) = self.seats.get_mut(&view) {
                            seat.missing = Some(Instant::now() + PATIENCE);
                        }
                    }
                }
            }
            Command::Update(view, spec) => {
                if let Some(seat) = self.seats.get_mut(&view)
                    && seat.spec != spec
                {
                    seat.spec = spec.clone();
                    self.to_worker(ToWorker::Update { view, spec });
                }
            }
            Command::Close(view) => {
                if self.seats.remove(&view).is_some() {
                    self.to_worker(ToWorker::Close { view });
                    self.idle = Instant::now();
                    self.watched.send_replace(!self.seats.is_empty());
                }
            }
            Command::Cue(cue) => {
                let (ToWorker::Look { view, .. } | ToWorker::Pose { view, .. }) = &cue else {
                    return self.to_worker(cue);
                };
                if let Some(seat) = self.seats.get_mut(view) {
                    match cue {
                        ToWorker::Look { .. } => seat.look = Some(cue.clone()),
                        _ => seat.pose = Some(cue.clone()),
                    }
                    self.to_worker(cue);
                }
            }
            Command::Reload => {
                self.life.changed();
                self.to_worker(ToWorker::Reload);
                if let Worker::Waiting { given_up: true, .. } = self.worker {
                    self.worker = Worker::Off;
                    if !self.seats.is_empty() {
                        self.start();
                    }
                }
            }
        }
    }

    fn hear(&mut self, heard: Heard) {
        let Worker::Running(running) = &mut self.worker else {
            return;
        };
        if running.number != heard.worker {
            return;
        }
        let Some((message, payload)) = heard.message else {
            return self.crashed("crashed");
        };
        running.awake = true;
        running.heard = Instant::now();
        match message {
            FromWorker::Ready { adapter } => {
                info!("the avatar is drawn by {adapter}");
                self.told = Told::default();
            }
            FromWorker::Unavailable { reason } => {
                if self.told.is_news(&reason) {
                    warn!("the avatar cannot be drawn: {reason}");
                }
                // It ends by itself, which is no crash. The next view to
                // open asks again.
                self.worker = Worker::Off;
                self.unavailable(&reason);
            }
            FromWorker::Loaded {
                view,
                renderer,
                caps,
            } => {
                if let Some(seat) = self.seats.get_mut(&view) {
                    (seat.live, seat.missing) = (true, None);
                    seat.set(Status::Loaded {
                        renderer,
                        caps,
                        problem: None,
                    });
                }
            }
            FromWorker::ViewError { view, reason } => {
                let Some(seat) = self.seats.get_mut(&view) else {
                    return;
                };
                seat.missing = None;
                // The worker logs the reason, and its log is in ours.
                let old = seat.shared.upgrade().map(|s| s.status.borrow().clone());
                match old {
                    Some(Status::Loaded { renderer, caps, .. }) if seat.live => {
                        seat.set(Status::Loaded {
                            renderer,
                            caps,
                            problem: Some(reason),
                        });
                    }
                    _ => seat.set(Status::Unavailable(reason)),
                }
            }
            FromWorker::Frame {
                view,
                tag: _,
                size,
                rect,
                format,
            } => {
                // Before the avatar is loaded the picture is empty.
                if let Some(seat) = self.seats.get(&view)
                    && seat.live
                    && let Some(shared) = seat.shared.upgrade()
                {
                    shared.frames.send_replace(Some(Arc::new(Frame {
                        size,
                        rect,
                        format,
                        bytes: payload,
                    })));
                }
            }
            FromWorker::Pong { .. } => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fake::*;
    use super::*;
    use tokio::time::sleep;

    const fn s(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    /// Let everything that can happen now happen.
    async fn settle() {
        sleep(Duration::from_millis(1)).await;
    }

    async fn status(view: &View, want: impl Fn(&Status) -> bool) -> Status {
        let mut status = view.status();
        let found = tokio::time::timeout(s(120), status.wait_for(|s| want(s))).await;
        found.expect("the status never came").unwrap().clone()
    }

    fn is_loaded(status: &Status) -> bool {
        matches!(status, Status::Loaded { .. })
    }

    fn is_unavailable(status: &Status) -> bool {
        matches!(status, Status::Unavailable(_))
    }

    /// The number in the picture a view last got.
    fn shown(view: &View) -> Option<u8> {
        view.frames().borrow().as_ref().map(|f| f.bytes[0])
    }

    /// A view that is loaded, and its worker.
    async fn loaded(stage: &mut Stage) -> (View, FakeWorker, u32) {
        let view = stage.hub.open(spec(200));
        let mut worker = stage.ready_worker().await;
        let (id, _) = worker.opened().await;
        worker.loaded(id).await;
        status(&view, is_loaded).await;
        (view, worker, id)
    }

    #[tokio::test(start_paused = true)]
    async fn no_worker_before_the_first_view() {
        let mut stage = Stage::new();
        sleep(s(100)).await;
        assert_eq!(stage.launched(), 0);
        let view = stage.hub.open(spec(200));
        assert_eq!(*view.status().borrow(), Status::Loading);
        let mut worker = stage.ready_worker().await;
        let (id, opened) = worker.opened().await;
        assert_eq!(opened, spec(200));
        worker.loaded(id).await;
        let want = Status::Loaded {
            renderer: Renderer::Sprite,
            caps: caps(),
            problem: None,
        };
        assert_eq!(status(&view, is_loaded).await, want);
        assert_eq!(view.handle().caps(), Some(caps()));
    }

    #[tokio::test(start_paused = true)]
    async fn two_views_share_one_worker() {
        let mut stage = Stage::new();
        let a = stage.hub.open(spec(200));
        let b = stage.hub.open(spec(300));
        assert_ne!(a.id, b.id);
        let mut worker = stage.ready_worker().await;
        let (first, second) = (worker.opened().await.0, worker.opened().await.0);
        assert_ne!(first, second);
        for id in [first, second] {
            worker.loaded(id).await;
            worker.frame(id, id as u8).await;
        }
        settle().await;
        assert_eq!(shown(&a), Some(first as u8));
        assert_eq!(shown(&b), Some(second as u8));
        assert_eq!(stage.launched(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn the_worker_stops_60_s_after_the_last_view() {
        let mut stage = Stage::new();
        let (view, mut worker, id) = loaded(&mut stage).await;
        drop(view);
        assert_eq!(worker.next().await, ToWorker::Close { view: id });
        worker.idle(s(59)).await;
        assert!(!worker.is_killed());
        worker.idle(s(2)).await;
        assert!(worker.is_killed());
        // Stopped is not crashed.
        sleep(s(100)).await;
        assert_eq!(stage.launched(), 1);
        let _view = stage.hub.open(spec(200));
        stage.ready_worker().await.opened().await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_view_opened_meanwhile_keeps_it() {
        let mut stage = Stage::new();
        let (view, mut worker, _) = loaded(&mut stage).await;
        drop(view);
        worker.idle(s(50)).await;
        let _view = stage.hub.open(spec(300));
        worker.idle(s(100)).await;
        assert!(!worker.is_killed());
        assert_eq!(stage.launched(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn unavailable_reaches_every_view_and_is_logged_once() {
        let mut stage = Stage::new();
        let (a, b) = (stage.hub.open(spec(200)), stage.hub.open(spec(300)));
        let mut worker = stage.worker().await;
        let reason = || "no GPU".to_owned();
        worker
            .say(FromWorker::Unavailable { reason: reason() })
            .await;
        drop(worker);
        for view in [&a, &b] {
            let got = status(view, is_unavailable).await;
            assert_eq!(got, Status::Unavailable(reason()));
        }
        // Not a crash.
        sleep(s(100)).await;
        assert_eq!(stage.launched(), 1);
        // Asked again, it may have one now.
        let c = stage.hub.open(spec(300));
        let mut worker = stage.ready_worker().await;
        for _ in 0..3 {
            let (id, _) = worker.opened().await;
            worker.loaded(id).await;
        }
        for view in [&a, &b, &c] {
            status(view, is_loaded).await;
        }

        let mut told = Told::default();
        assert!(told.is_news("no GPU"));
        assert!(!told.is_news("no GPU"));
        assert!(told.is_news("another"));
    }

    #[tokio::test(start_paused = true)]
    async fn a_crash_brings_the_views_back() {
        let mut stage = Stage::new();
        let (view, mut worker, id) = loaded(&mut stage).await;
        let handle = view.handle();
        handle.update(spec(250));
        assert!(matches!(worker.next().await, ToWorker::Update { .. }));
        handle.cue(|view| ToWorker::Look {
            view,
            at: Some([0.5, 0.5]),
        });
        worker.next().await;
        worker.frame(id, 7).await;
        settle().await;

        drop(worker);
        let mut worker = stage.ready_worker().await;
        let (id, opened) = worker.opened().await;
        assert_eq!(opened, spec(250));
        // The cursor is where it was, and the client will not say so again.
        let at = Some([0.5, 0.5]);
        assert_eq!(worker.next().await, ToWorker::Look { view: id, at });
        // What it draws before the avatar is there is not shown.
        worker.frame(id, 0).await;
        settle().await;
        assert!(is_loaded(&view.status().borrow()));
        assert_eq!(shown(&view), Some(7));
        worker.loaded(id).await;
        worker.frame(id, 8).await;
        settle().await;
        assert_eq!(shown(&view), Some(8));
        worker.idle(s(10)).await;
        assert!(is_loaded(&view.status().borrow()));
    }

    #[tokio::test(start_paused = true)]
    async fn unavailable_when_not_back_in_3_s() {
        let mut stage = Stage::new();
        let (view, worker, _) = loaded(&mut stage).await;
        drop(worker);
        // Started again, but never done.
        let mut worker = stage.ready_worker().await;
        let (id, _) = worker.opened().await;
        worker.idle(Duration::from_millis(1900)).await;
        assert!(is_loaded(&view.status().borrow()));
        worker.idle(Duration::from_millis(200)).await;
        assert!(is_unavailable(&view.status().borrow()));
        assert_eq!(view.handle().caps(), None);
        worker.loaded(id).await;
        status(&view, is_loaded).await;
    }

    #[tokio::test(start_paused = true)]
    async fn giving_up_says_so_and_tries_again_after_10_minutes() {
        let mut stage = Stage::new();
        let view = stage.hub.open(spec(200));
        for _ in 0..3 {
            drop(stage.worker().await);
        }
        sleep(s(10)).await;
        let got = status(&view, is_unavailable).await;
        assert!(format!("{got:?}").contains("crash"), "{got:?}");
        // Someone else asks: too early.
        let other = stage.hub.open(spec(200));
        assert!(is_unavailable(&status(&other, is_unavailable).await));
        sleep(s(580)).await;
        assert_eq!(stage.launched(), 3);
        sleep(s(20)).await;
        assert_eq!(stage.launched(), 4);
    }

    #[tokio::test(start_paused = true)]
    async fn a_silent_worker_is_killed_after_10_s() {
        let mut stage = Stage::new();
        let (_view, mut worker, _) = loaded(&mut stage).await;
        worker.answers = false;
        worker.idle(s(9)).await;
        assert!(!worker.is_killed());
        worker.idle(s(2)).await;
        assert!(worker.is_killed());
        stage.ready_worker().await.opened().await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_worker_that_answers_pings_is_left_alone() {
        let mut stage = Stage::new();
        let (_view, mut worker, _) = loaded(&mut stage).await;
        worker.idle(s(300)).await;
        assert!(!worker.is_killed());
        assert_eq!(stage.launched(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_slow_start_gets_30_s() {
        let mut stage = Stage::new();
        let _view = stage.hub.open(spec(200));
        let mut worker = stage.worker().await;
        worker.answers = false;
        worker.idle(s(29)).await;
        assert!(!worker.is_killed());
        worker.idle(s(2)).await;
        assert!(worker.is_killed());
    }

    #[tokio::test(start_paused = true)]
    async fn a_view_nobody_reads_keeps_one_frame() {
        let mut stage = Stage::new();
        let (ignored, watched) = (stage.hub.open(spec(200)), stage.hub.open(spec(300)));
        let mut unread = ignored.frames();
        let mut frames = watched.frames();
        let mut worker = stage.ready_worker().await;
        let (a, b) = (worker.opened().await.0, worker.opened().await.0);
        worker.loaded(a).await;
        worker.loaded(b).await;
        for n in 0..1000u32 {
            worker.frame(a, n as u8).await;
            worker.frame(b, n as u8).await;
            frames.changed().await.unwrap();
            let got = frames.borrow_and_update().as_ref().unwrap().bytes[0];
            assert_eq!(got, n as u8);
        }
        assert!(unread.has_changed().unwrap());
        let last = unread.borrow_and_update().as_ref().unwrap().bytes[0];
        assert_eq!(last, 999u32 as u8);
        assert!(!unread.has_changed().unwrap());
    }

    #[tokio::test(start_paused = true)]
    async fn a_view_error_is_that_view_only() {
        let mut stage = Stage::new();
        let (a, mut worker, id) = loaded(&mut stage).await;
        worker.frame(id, 1).await;
        let b = stage.hub.open(spec(300));
        let (other, _) = worker.opened().await;
        let error = |view, reason: &str| FromWorker::ViewError {
            view,
            reason: reason.into(),
        };
        worker.say(error(other, "broken")).await;
        assert_eq!(
            status(&b, is_unavailable).await,
            Status::Unavailable("broken".into())
        );
        settle().await;
        let problem = |view: &View| match &*view.status().borrow() {
            Status::Loaded { problem, .. } => problem.clone(),
            other => panic!("{other:?}"),
        };
        assert_eq!(problem(&a), None);

        // A broken reload: the old picture stays, and the view says why.
        worker.say(error(id, "half a file")).await;
        settle().await;
        assert_eq!(problem(&a).as_deref(), Some("half a file"));
        assert_eq!(shown(&a), Some(1));
        assert_eq!(a.handle().caps(), Some(caps()));
        worker.loaded(id).await;
        settle().await;
        assert_eq!(problem(&a), None);
    }

    #[tokio::test(start_paused = true)]
    async fn a_handle_of_a_closed_view_does_nothing() {
        let mut stage = Stage::new();
        let (view, mut worker, id) = loaded(&mut stage).await;
        let other = stage.hub.open(spec(300));
        worker.opened().await;
        let handle = view.handle();
        let name = view.id.clone();
        assert!(stage.hub.view(&name).is_some());
        drop(view);
        assert!(stage.hub.view(&name).is_none());
        assert_eq!(handle.caps(), None);
        handle.update(spec(100));
        handle.cue(|view| ToWorker::Neutral { view });
        assert_eq!(worker.next().await, ToWorker::Close { view: id });
        // Nothing of it comes before this.
        other.handle().update(spec(400));
        assert!(matches!(worker.next().await, ToWorker::Update { .. }));
    }

    #[tokio::test(start_paused = true)]
    async fn the_worker_goes_with_the_hub() {
        let mut stage = Stage::new();
        let (view, mut worker, _) = loaded(&mut stage).await;
        drop(view);
        drop(stage.hub);
        worker.idle(s(1)).await;
        assert!(worker.is_killed());
    }

    #[tokio::test(start_paused = true)]
    async fn changed_files_reload_an_open_view() {
        let dir = tempfile::tempdir().unwrap();
        let mut stage = Stage::of(dir.path());
        let (view, mut worker, _) = loaded(&mut stage).await;
        worker.idle(s(3)).await;
        std::fs::write(dir.path().join("avatar.toml"), "prefer = \"vrm\"").unwrap();
        assert_eq!(worker.next().await, ToWorker::Reload);
        // Changed while nobody watched.
        drop(view);
        assert!(matches!(worker.next().await, ToWorker::Close { .. }));
        worker.idle(s(3)).await;
        std::fs::write(dir.path().join("avatar.toml"), "").unwrap();
        worker.idle(s(3)).await;
        let _view = stage.hub.open(spec(200));
        assert!(matches!(worker.next().await, ToWorker::Open { .. }));
        assert_eq!(worker.next().await, ToWorker::Reload);
    }

    #[tokio::test(start_paused = true)]
    async fn a_change_ends_giving_up() {
        let dir = tempfile::tempdir().unwrap();
        let mut stage = Stage::of(dir.path());
        let view = stage.hub.open(spec(200));
        for _ in 0..3 {
            drop(stage.worker().await);
        }
        status(&view, is_unavailable).await;
        sleep(s(20)).await;
        assert_eq!(stage.launched(), 3);
        std::fs::write(dir.path().join("avatar.toml"), "").unwrap();
        let mut worker = stage.ready_worker().await;
        let (id, _) = worker.opened().await;
        worker.loaded(id).await;
        status(&view, is_loaded).await;
    }

    #[tokio::test]
    async fn a_disabled_hub_says_so() {
        let config = crate::config::AvatarRenderConfig {
            enabled: false,
            ..Default::default()
        };
        let hub = AvatarHub::from_config(&config, "avatar".into());
        let view = hub.open(spec(200));
        let Status::Unavailable(reason) = view.status().borrow().clone() else {
            panic!("a disabled hub draws");
        };
        assert!(reason.contains("avatar_render.enabled"), "{reason}");
        view.handle().cue(|view| ToWorker::Neutral { view });
    }
}
