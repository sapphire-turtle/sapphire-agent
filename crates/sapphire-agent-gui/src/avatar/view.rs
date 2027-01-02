//! The view of the avatar this window shows: the agent draws it, and
//! [`AvatarViewClient`] keeps one open, reads its pictures and opens it
//! again when it is lost.
//!
//! All of it runs on the GUI's runtime, unpacking included; the main thread
//! only says what it wants ([`want`](AvatarViewClient::want),
//! [`look`](AvatarViewClient::look)) and takes the newest picture. Each new
//! picture wakes the GUI once, so a still avatar draws no frames.
//!
//! A lost view keeps its last picture for [`KEEP_PICTURE`]: a server that
//! restarts at once goes unnoticed. Then the picture goes and
//! [`ViewStatus::Lost`] says why.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use anyhow::{Context as _, Result, bail, ensure};
use bevy::prelude::Resource;
use bevy_egui::egui;
use sapphire_agent_core::render::{
    FrameFormat, Look, Renderer, ViewEvent, ViewSpec, ViewUpdate, read_message_async,
};
use sapphire_agent_core::{AvatarView, ChatClient, ClientCaps};
use tokio::io::AsyncRead;
use tokio::runtime::Handle;
use tokio::sync::{Notify, watch};
use tokio::time::sleep;

use crate::{Waker, retry_in};

/// How long the last picture stays once its view is lost.
const KEEP_PICTURE: Duration = Duration::from_secs(3);
/// The least time between two updates of a view.
const UPDATE_EVERY: Duration = Duration::from_millis(100);

/// Where a view's events come from.
pub type ViewStream = Box<dyn AsyncRead + Send + Unpin>;

/// What [`AvatarViewClient`] needs of the agent: [`ChatClient`] in the app,
/// a fake in tests.
#[async_trait::async_trait]
pub trait ViewServer: Send + Sync {
    /// Opens a view; dropping the stream closes it. Returns the view's id.
    async fn open(&self, spec: &ViewSpec) -> Result<(String, ViewStream)>;
    async fn update(&self, update: &ViewUpdate) -> Result<()>;
}

#[async_trait::async_trait]
impl ViewServer for ChatClient {
    async fn open(&self, spec: &ViewSpec) -> Result<(String, ViewStream)> {
        let (id, stream) = self.watch_view(spec).await?;
        Ok((id, Box::new(stream)))
    }
    async fn update(&self, update: &ViewUpdate) -> Result<()> {
        self.view_update(update).await
    }
}

/// Looks up the live agent connection, if there is one.
pub type ServerLookup = Arc<dyn Fn() -> Option<Arc<dyn ViewServer>> + Send + Sync>;

/// How the view stands.
#[derive(Clone, Debug, PartialEq)]
pub enum ViewStatus {
    /// None has been open yet.
    Connecting,
    /// The agent is loading the avatar.
    Loading,
    Loaded {
        renderer: Renderer,
        /// Why the picture is still the old one after the avatar changed.
        problem: Option<String>,
    },
    /// The agent cannot draw the avatar.
    Unavailable { reason: String },
    /// The view is gone and has not come back in [`KEEP_PICTURE`].
    Lost { reason: String },
}

/// One picture of the avatar: the part of it that is not transparent.
#[derive(Clone, Debug)]
pub struct Picture {
    /// The size of the whole view it was drawn for, in pixels.
    pub size: [u32; 2],
    /// Where `image` is in the view: x, y, width and height.
    pub rect: [u32; 4],
    pub image: Arc<egui::ColorImage>,
}

impl Picture {
    /// The picture in a [`ViewEvent::Frame`] and its payload.
    fn unpack(size: [u32; 2], rect: [u32; 4], format: FrameFormat, payload: &[u8]) -> Result<Self> {
        ensure!(format == FrameFormat::RgbaLz4, "a frame in another format");
        ensure!(size[0] > 0 && size[1] > 0, "a frame of no size");
        let [x, y, width, height] = rect;
        let inside = |at: u32, len: u32, of: u32| at.checked_add(len).is_some_and(|end| end <= of);
        ensure!(
            inside(x, width, size[0]) && inside(y, height, size[1]),
            "a frame outside its view"
        );
        let (w, h) = (width as usize, height as usize);
        let bytes = if w * h == 0 {
            Vec::new()
        } else {
            // Checked before unpacking, which makes room for what it says.
            let says = payload
                .first_chunk::<4>()
                .map(|len| u32::from_le_bytes(*len) as usize);
            ensure!(
                says == Some(w * h * 4),
                "a frame of another size than it says"
            );
            lz4_flex::decompress_size_prepended(payload).context("unpacking a frame")?
        };
        ensure!(bytes.len() == w * h * 4, "a frame cut short");
        Ok(Self {
            size,
            rect,
            image: Arc::new(egui::ColorImage::from_rgba_premultiplied([w, h], &bytes)),
        })
    }

    /// Nothing of the character is in sight.
    pub fn is_empty(&self) -> bool {
        self.image.pixels.is_empty()
    }
}

#[derive(Clone, PartialEq)]
struct Wants {
    /// `None` until the window has a size.
    spec: Option<ViewSpec>,
    look: Look,
}

struct State {
    status: ViewStatus,
    picture: Option<Picture>,
    view_id: Option<String>,
    /// How many pictures came so far.
    pictures: u64,
    /// Why the view is gone, while the last picture still stands in.
    lost: Option<String>,
}

struct Shared {
    wants: watch::Sender<Wants>,
    state: Mutex<State>,
    retry: Notify,
    waker: Waker,
}

impl Shared {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn happened(&self, event: ViewEvent, payload: &[u8]) -> Result<()> {
        let picture = match &event {
            ViewEvent::Frame { size, rect, format } => {
                Some(Picture::unpack(*size, *rect, *format, payload)?)
            }
            _ => None,
        };
        {
            let mut state = self.state();
            state.lost = None;
            match event {
                ViewEvent::Loading => state.status = ViewStatus::Loading,
                ViewEvent::Loaded {
                    renderer, problem, ..
                } => state.status = ViewStatus::Loaded { renderer, problem },
                ViewEvent::Unavailable { reason } => {
                    state.status = ViewStatus::Unavailable { reason };
                    state.picture = None;
                }
                ViewEvent::Frame { .. } => {
                    // Empty while the character loads, again after its
                    // worker restarted: the one from before stays meanwhile.
                    let nothing_yet = state.status == ViewStatus::Loading
                        && picture.as_ref().is_some_and(Picture::is_empty);
                    if !nothing_yet || state.picture.is_none() {
                        state.picture = picture;
                    }
                    state.pictures += 1;
                }
            }
        }
        (self.waker)();
        Ok(())
    }

    /// The view ended, or did not open.
    fn lost(self: &Arc<Self>, reason: String) {
        let mut state = self.state();
        if let ViewStatus::Lost { reason: shown } = &mut state.status {
            if *shown != reason {
                *shown = reason;
                drop(state);
                (self.waker)();
            }
            return;
        }
        if state.lost.replace(reason).is_some() {
            return;
        }
        let (pictures, shared) = (state.pictures, Arc::clone(self));
        tokio::spawn(async move {
            sleep(KEEP_PICTURE).await;
            {
                let mut state = shared.state();
                if state.pictures != pictures {
                    return;
                }
                state.picture = None;
                if let Some(reason) = state.lost.take() {
                    state.status = ViewStatus::Lost { reason };
                }
            }
            (shared.waker)();
        });
    }
}

/// The view this window shows. See the module's documentation.
#[derive(Clone, Resource)]
pub struct AvatarViewClient(Arc<Shared>);

impl AvatarViewClient {
    /// Opens a view over whatever connection `server` finds, once one is
    /// [`want`](Self::want)ed.
    pub fn new(runtime: &Handle, server: ServerLookup, waker: Waker) -> Self {
        let (wants, _) = watch::channel(Wants {
            spec: None,
            look: Look::Ahead,
        });
        let shared = Arc::new(Shared {
            wants,
            state: Mutex::new(State {
                status: ViewStatus::Connecting,
                picture: None,
                view_id: None,
                pictures: 0,
                lost: None,
            }),
            retry: Notify::new(),
            waker,
        });
        runtime.spawn(keep_open(Arc::clone(&shared), server));
        Self(shared)
    }

    /// What the view is to be. Call it as often as you like: only a change
    /// is sent, and at most ten a second.
    pub fn want(&self, spec: ViewSpec) {
        self.0.wants.send_if_modified(|wants| {
            let changes = wants.spec.as_ref() != Some(&spec);
            wants.spec = Some(spec);
            changes
        });
    }

    /// Where the character looks; sent like [`want`](Self::want).
    pub fn look(&self, at: Look) {
        self.0
            .wants
            .send_if_modified(|wants| std::mem::replace(&mut wants.look, at) != at);
    }

    /// Tries to open the view now: there is a new connection to the agent.
    pub fn retry(&self) {
        self.0.retry.notify_one();
    }

    /// The open view's id.
    pub fn view_id(&self) -> Option<String> {
        self.0.state().view_id.clone()
    }

    /// What to declare with a turn: the view its cues go to.
    pub fn caps(&self) -> ClientCaps {
        ClientCaps {
            avatar: self.view_id().map(|view_id| AvatarView { view_id }),
        }
    }

    /// The newest picture; `None` when there is none to show.
    pub fn newest(&self) -> Option<Picture> {
        self.0.state().picture.clone()
    }

    pub fn status(&self) -> ViewStatus {
        self.0.state().status.clone()
    }
}

/// Keeps a view open for as long as the GUI runs.
async fn keep_open(shared: Arc<Shared>, server: ServerLookup) {
    let mut wants = shared.wants.subscribe();
    let mut failures = 0;
    loop {
        let pictures = shared.state().pictures;
        let error = match show(&shared, &server, &mut wants).await {
            Ok(never) => match never {},
            Err(e) => format!("{e:#}"),
        };
        tracing::debug!("the avatar's view ended: {error}");
        if shared.state().pictures != pictures {
            failures = 0;
        }
        shared.lost(error);
        tokio::select! {
            () = sleep(retry_in(failures)) => failures += 1,
            () = shared.retry.notified() => failures = 0,
        }
    }
}

/// Opens a view and follows it until it ends, which is always an error.
async fn show(
    shared: &Arc<Shared>,
    server: &ServerLookup,
    wants: &mut watch::Receiver<Wants>,
) -> Result<std::convert::Infallible> {
    let spec = wants
        .wait_for(|wants| wants.spec.is_some())
        .await?
        .spec
        .clone()
        .context("the window has no size")?;
    let server = server().context("not connected to the agent")?;
    let (view_id, stream) = server.open(&spec).await?;
    shared.state().view_id = Some(view_id.clone());
    // Neither is dropped half way through a message but at the end, when
    // the stream goes too.
    let end = tokio::select! {
        end = read(shared, stream) => end,
        end = send_updates(server.as_ref(), &view_id, spec, wants) => end,
    };
    shared.state().view_id = None;
    end
}

async fn read(shared: &Shared, mut stream: ViewStream) -> Result<std::convert::Infallible> {
    loop {
        match read_message_async(&mut stream).await? {
            Some((event, payload)) => shared.happened(event, &payload)?,
            None => bail!("the agent closed the avatar's view"),
        }
    }
}

/// Sends the view, just opened with `spec`, what is wanted of it whenever
/// that differs from what it was last sent.
async fn send_updates(
    server: &dyn ViewServer,
    view_id: &str,
    mut spec: ViewSpec,
    wants: &mut watch::Receiver<Wants>,
) -> Result<std::convert::Infallible> {
    let mut look = Look::Ahead;
    loop {
        let wanted = wants.borrow_and_update().clone();
        let update = ViewUpdate {
            view_id: view_id.to_owned(),
            spec: wanted.spec.filter(|wanted| *wanted != spec),
            look: (wanted.look != look).then_some(wanted.look),
        };
        if update.spec.is_none() && update.look.is_none() {
            wants.changed().await?;
            continue;
        }
        server.update(&update).await?;
        spec = update.spec.unwrap_or(spec);
        look = wanted.look;
        sleep(UPDATE_EVERY).await;
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use sapphire_agent_core::AvatarCaps;
    use sapphire_agent_core::render::{DisplayMode, Framing, write_message_async};
    use tokio::io::{AsyncWriteExt as _, DuplexStream};
    use tokio::sync::mpsc;
    use tokio::time::Instant;

    use super::*;

    /// What a view asked of the fake server, and when.
    #[derive(Debug)]
    enum Asked {
        Open(Instant, DuplexStream),
        Update(Instant, ViewUpdate),
    }

    /// A server that hands each view's socket to the test.
    struct FakeServer {
        asked: mpsc::UnboundedSender<Asked>,
        opened: AtomicUsize,
        refusals: Mutex<VecDeque<&'static str>>,
    }

    #[async_trait::async_trait]
    impl ViewServer for FakeServer {
        async fn open(&self, _: &ViewSpec) -> anyhow::Result<(String, ViewStream)> {
            if let Some(why) = self.refusals.lock().unwrap().pop_front() {
                anyhow::bail!(why);
            }
            let (client, server) = tokio::io::duplex(1 << 20);
            self.asked.send(Asked::Open(Instant::now(), server))?;
            let n = self.opened.fetch_add(1, Ordering::SeqCst) + 1;
            Ok((format!("view-{n}"), Box::new(client)))
        }
        async fn update(&self, update: &ViewUpdate) -> anyhow::Result<()> {
            self.asked
                .send(Asked::Update(Instant::now(), update.clone()))?;
            Ok(())
        }
    }

    struct Stage {
        client: AvatarViewClient,
        server: Arc<FakeServer>,
        asked: mpsc::UnboundedReceiver<Asked>,
        wakes: Arc<AtomicUsize>,
    }

    impl Stage {
        fn new() -> Self {
            let (tx, asked) = mpsc::unbounded_channel();
            let server = Arc::new(FakeServer {
                asked: tx,
                opened: AtomicUsize::new(0),
                refusals: Mutex::default(),
            });
            let wakes = Arc::new(AtomicUsize::new(0));
            let (found, counter) = (Arc::clone(&server), Arc::clone(&wakes));
            let client = AvatarViewClient::new(
                &Handle::current(),
                Arc::new(move || Some(Arc::clone(&found) as Arc<dyn ViewServer>)),
                Arc::new(move || {
                    counter.fetch_add(1, Ordering::SeqCst);
                }),
            );
            Self {
                client,
                server,
                asked,
                wakes,
            }
        }

        async fn opened(&mut self) -> (Instant, DuplexStream) {
            match self.asked.recv().await.unwrap() {
                Asked::Open(at, stream) => (at, stream),
                other => panic!("expected an open, got {other:?}"),
            }
        }

        async fn updated(&mut self) -> (Instant, ViewUpdate) {
            match self.asked.recv().await.unwrap() {
                Asked::Update(at, update) => (at, update),
                other => panic!("expected an update, got {other:?}"),
            }
        }

        /// Lets the client's tasks run until they wait on the clock.
        async fn settle(&self) {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }

    fn spec(width: u32) -> ViewSpec {
        ViewSpec {
            width,
            height: 300,
            framing: Framing::Full,
            mode: DisplayMode::Auto,
            background: None,
            max_fps: 30,
            format: FrameFormat::RgbaLz4,
            revert_secs: 30,
        }
    }

    async fn say(stream: &mut DuplexStream, event: &ViewEvent, payload: &[u8]) {
        write_message_async(stream, event, payload).await.unwrap();
        stream.flush().await.unwrap();
    }

    fn loaded() -> ViewEvent {
        ViewEvent::Loaded {
            renderer: Renderer::Vrm,
            caps: AvatarCaps::default(),
            problem: None,
        }
    }

    /// One pixel of `shade` at `x`, in a picture of 4×2.
    async fn say_frame(stream: &mut DuplexStream, x: u32, shade: u8) {
        let event = ViewEvent::Frame {
            size: [4, 2],
            rect: [x, 1, 1, 1],
            format: FrameFormat::RgbaLz4,
        };
        let payload = lz4_flex::compress_prepend_size(&[shade, shade, shade, 255]);
        say(stream, &event, &payload).await;
    }

    #[tokio::test(start_paused = true)]
    async fn it_opens_a_view_and_shows_the_newest_picture() {
        let mut stage = Stage::new();
        stage.settle().await;
        assert!(stage.asked.try_recv().is_err(), "nothing wanted yet");
        assert_eq!(stage.client.view_id(), None);

        stage.client.want(spec(200));
        let (_, mut stream) = stage.opened().await;
        say(&mut stream, &ViewEvent::Loading, &[]).await;
        say(&mut stream, &loaded(), &[]).await;
        stage.settle().await;
        let before = stage.wakes.load(Ordering::SeqCst);
        say_frame(&mut stream, 1, 10).await;
        say_frame(&mut stream, 2, 20).await;
        stage.settle().await;

        assert_eq!(stage.client.view_id().as_deref(), Some("view-1"));
        assert!(matches!(
            stage.client.status(),
            ViewStatus::Loaded {
                renderer: Renderer::Vrm,
                problem: None
            }
        ));
        let picture = stage.client.newest().unwrap();
        assert_eq!((picture.size, picture.rect), ([4, 2], [2, 1, 1, 1]));
        assert_eq!(picture.image.size, [1, 1]);
        assert_eq!(picture.image.pixels[0].to_array(), [20, 20, 20, 255]);
        assert_eq!(
            stage.wakes.load(Ordering::SeqCst) - before,
            2,
            "one wake a picture"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn it_opens_again_after_the_stream_ends() {
        let mut stage = Stage::new();
        stage.client.want(spec(200));
        let (mut last, stream) = stage.opened().await;
        drop(stream);
        for secs in [1, 2, 5, 5, 5] {
            let (at, stream) = stage.opened().await;
            drop(stream);
            assert_eq!((at - last).as_secs(), secs);
            last = at;
        }
        // A picture starts the count again.
        let (_, mut stream) = stage.opened().await;
        say_frame(&mut stream, 0, 1).await;
        stage.settle().await;
        let ended = Instant::now();
        drop(stream);
        let (at, _stream) = stage.opened().await;
        assert_eq!((at - ended).as_secs(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_new_connection_opens_the_view_at_once() {
        let mut stage = Stage::new();
        stage
            .server
            .refusals
            .lock()
            .unwrap()
            .extend(["down", "down", "down"]);
        stage.client.want(spec(200));
        tokio::time::sleep(Duration::from_millis(3100)).await;
        stage.client.retry();
        let asked = Instant::now();
        let (at, _stream) = stage.opened().await;
        assert!(at - asked < Duration::from_millis(50));
    }

    #[tokio::test(start_paused = true)]
    async fn a_lost_server_says_why() {
        let mut stage = Stage::new();
        stage.client.want(spec(200));
        let (_, mut stream) = stage.opened().await;
        say(&mut stream, &loaded(), &[]).await;
        say_frame(&mut stream, 0, 1).await;
        stage.settle().await;
        stage
            .server
            .refusals
            .lock()
            .unwrap()
            .extend(["it is down"; 20]);
        drop(stream);

        tokio::time::sleep(Duration::from_millis(2900)).await;
        assert!(stage.client.newest().is_some(), "the old picture stays 3 s");
        assert!(matches!(stage.client.status(), ViewStatus::Loaded { .. }));
        assert_eq!(stage.client.view_id(), None, "a turn has no view to act on");
        let before = stage.wakes.load(Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(stage.client.newest().is_none());
        assert_eq!(
            stage.client.status(),
            ViewStatus::Lost {
                reason: "it is down".into()
            }
        );
        assert!(stage.wakes.load(Ordering::SeqCst) > before);
    }

    #[tokio::test(start_paused = true)]
    async fn a_short_loss_keeps_the_picture() {
        let mut stage = Stage::new();
        stage.client.want(spec(200));
        let (_, mut stream) = stage.opened().await;
        say(&mut stream, &loaded(), &[]).await;
        say_frame(&mut stream, 0, 1).await;
        stage.settle().await;
        drop(stream);
        let (_, mut stream) = stage.opened().await;
        say(&mut stream, &loaded(), &[]).await;
        say_frame(&mut stream, 0, 2).await;
        for _ in 0..50 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert!(stage.client.newest().is_some());
            assert!(matches!(stage.client.status(), ViewStatus::Loaded { .. }));
        }
    }

    /// A restarted worker sends its view before the character is in it.
    #[tokio::test(start_paused = true)]
    async fn the_picture_stays_while_the_character_loads_again() {
        let mut stage = Stage::new();
        stage.client.want(spec(200));
        let (_, mut stream) = stage.opened().await;
        let nothing = ViewEvent::Frame {
            size: [4, 2],
            rect: [0; 4],
            format: FrameFormat::RgbaLz4,
        };
        say(&mut stream, &loaded(), &[]).await;
        say_frame(&mut stream, 0, 1).await;
        say(&mut stream, &ViewEvent::Loading, &[]).await;
        say(&mut stream, &nothing, &[]).await;
        stage.settle().await;
        assert!(!stage.client.newest().unwrap().is_empty());
        // Once loaded, nothing to see is what there is to see.
        say(&mut stream, &loaded(), &[]).await;
        say(&mut stream, &nothing, &[]).await;
        stage.settle().await;
        assert!(stage.client.newest().unwrap().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn an_unavailable_avatar_takes_the_picture_down() {
        let mut stage = Stage::new();
        stage.client.want(spec(200));
        let (_, mut stream) = stage.opened().await;
        say_frame(&mut stream, 0, 1).await;
        let reason = "no GPU".to_owned();
        say(&mut stream, &ViewEvent::Unavailable { reason }, &[]).await;
        stage.settle().await;
        assert!(stage.client.newest().is_none());
        assert_eq!(
            stage.client.status(),
            ViewStatus::Unavailable {
                reason: "no GPU".into()
            }
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_frame_that_does_not_add_up_is_refused() {
        let pixel = lz4_flex::compress_prepend_size(&[1, 1, 1, 255]);
        let unpack =
            |size, rect, payload: &[u8]| Picture::unpack(size, rect, FrameFormat::RgbaLz4, payload);
        assert!(unpack([4, 2], [3, 1, 1, 1], &pixel).is_ok());
        assert!(unpack([4, 2], [4, 1, 1, 1], &pixel).is_err(), "outside");
        assert!(unpack([4, 2], [u32::MAX, 1, 1, 1], &pixel).is_err());
        assert!(unpack([4, 2], [0, 0, 2, 1], &pixel).is_err(), "too little");
        assert!(unpack([4, 2], [0, 0, 1, 1], b"\xff\xff\xff\xff").is_err());
        assert!(unpack([0, 2], [0, 0, 0, 0], &[]).is_err());
        // Nothing of the character shows: an empty picture, not an error.
        let empty = unpack([4, 2], [0, 0, 0, 0], &[]).unwrap();
        assert!(empty.is_empty());
        let jpeg = Picture::unpack([4, 2], [0, 0, 1, 1], FrameFormat::Jpeg, &pixel);
        assert!(jpeg.is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn resizing_sends_at_most_10_updates_a_second_and_the_last_one() {
        let mut stage = Stage::new();
        stage.client.want(spec(200));
        let (_, _stream) = stage.opened().await;
        for width in 201..=300 {
            stage.client.want(spec(width));
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
        let mut sent = Vec::new();
        while let Ok(asked) = stage.asked.try_recv() {
            match asked {
                Asked::Update(at, update) => sent.push((at, update.spec.unwrap().width)),
                other => panic!("{other:?}"),
            }
        }
        assert!((5..=11).contains(&sent.len()), "{}", sent.len());
        assert_eq!(sent.last().unwrap().1, 300);
        for pair in sent.windows(2) {
            assert!(pair[1].0 - pair[0].0 >= Duration::from_millis(100));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_still_cursor_sends_nothing() {
        let mut stage = Stage::new();
        stage.client.want(spec(200));
        let (_, stream) = stage.opened().await;
        stage.client.look(Look::At([0.5, 0.0]));
        let (_, update) = stage.updated().await;
        assert_eq!(update.view_id, "view-1");
        assert_eq!(
            (update.spec, update.look),
            (None, Some(Look::At([0.5, 0.0])))
        );
        for _ in 0..20 {
            stage.client.look(Look::At([0.5, 0.0]));
            stage.client.want(spec(200));
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(stage.asked.try_recv().is_err());

        // A new view does not know yet where to look.
        drop(stream);
        let (_, _stream) = stage.opened().await;
        let (_, update) = stage.updated().await;
        assert_eq!(update.view_id, "view-2");
        assert_eq!(update.look, Some(Look::At([0.5, 0.0])));
    }

    #[tokio::test(start_paused = true)]
    async fn a_turn_names_the_view() {
        let mut stage = Stage::new();
        assert_eq!(stage.client.caps().avatar, None);
        stage.client.want(spec(200));
        let (_, _stream) = stage.opened().await;
        stage.settle().await;
        let avatar = stage.client.caps().avatar.unwrap();
        assert_eq!(avatar.view_id, "view-1");
    }
}
