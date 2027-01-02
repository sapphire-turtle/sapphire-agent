//! A render worker that tests play the part of.

use std::io;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use sapphire_agent_core::AvatarCaps;
use sapphire_agent_core::render::{
    DisplayMode, FrameFormat, Framing, FromWorker, Renderer, ToWorker, ViewSpec,
    read_message_async, write_message_async,
};
use tokio::io::DuplexStream;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

use super::worker::Link;
use super::{AvatarHub, Launch};

/// Starts [`FakeWorker`]s and hands them to the test.
pub(crate) struct FakeLaunch {
    started: UnboundedSender<FakeWorker>,
    pub count: Arc<AtomicUsize>,
}

pub(crate) struct FakeWorker {
    /// What the hub sent, pings aside.
    commands: UnboundedReceiver<ToWorker>,
    output: DuplexStream,
    pongs: UnboundedReceiver<u64>,
    /// Whether pings are answered.
    pub answers: bool,
    pub killed: Arc<AtomicBool>,
}

impl Launch for FakeLaunch {
    fn launch(&self) -> io::Result<Link> {
        self.count.fetch_add(1, Ordering::SeqCst);
        let (input, mut commands) = tokio::io::duplex(1 << 16);
        let (output, out) = tokio::io::duplex(1 << 16);
        let (heard, hears) = unbounded_channel();
        let (pinged, pongs) = unbounded_channel();
        tokio::spawn(async move {
            while let Ok(Some((message, _))) = read_message_async(&mut commands).await {
                let _ = match message {
                    ToWorker::Ping { n } => pinged.send(n).is_ok(),
                    other => heard.send(other).is_ok(),
                };
            }
        });
        let killed = Arc::new(AtomicBool::new(false));
        let _ = self.started.send(FakeWorker {
            commands: hears,
            output,
            pongs,
            answers: true,
            killed: killed.clone(),
        });
        Ok(Link {
            input: Box::new(input),
            output: Box::new(out),
            kill: Box::new(move || killed.store(true, Ordering::SeqCst)),
        })
    }
}

/// A hub, and the workers it starts.
pub(crate) struct Stage {
    pub hub: Arc<AvatarHub>,
    started: UnboundedReceiver<FakeWorker>,
    pub count: Arc<AtomicUsize>,
}

impl Stage {
    /// A stage for an avatar that has no files.
    pub fn new() -> Self {
        Self::of("no such folder".as_ref())
    }

    pub fn of(avatar_dir: &Path) -> Self {
        let (launch, started, count) = launcher();
        Self {
            hub: AvatarHub::new(launch, avatar_dir.to_owned()),
            started,
            count,
        }
    }

    pub fn launched(&self) -> usize {
        self.count.load(Ordering::SeqCst)
    }

    /// The next worker started, which has not said anything yet.
    pub async fn worker(&mut self) -> FakeWorker {
        tokio::time::timeout(Duration::from_secs(60), self.started.recv())
            .await
            .expect("no worker was started")
            .unwrap()
    }

    /// The next worker started, once it is ready.
    pub async fn ready_worker(&mut self) -> FakeWorker {
        let mut worker = self.worker().await;
        worker.ready().await;
        worker
    }
}

pub(crate) fn launcher() -> (
    Arc<FakeLaunch>,
    UnboundedReceiver<FakeWorker>,
    Arc<AtomicUsize>,
) {
    let (started, workers) = unbounded_channel();
    let count = Arc::new(AtomicUsize::new(0));
    let launch = FakeLaunch {
        started,
        count: count.clone(),
    };
    (Arc::new(launch), workers, count)
}

impl FakeWorker {
    /// The hub's next command, pings aside.
    pub async fn next(&mut self) -> ToWorker {
        let end = tokio::time::Instant::now() + Duration::from_secs(60);
        loop {
            tokio::select! {
                biased;
                command = self.commands.recv() => return command.expect("the hub hung up"),
                Some(n) = self.pongs.recv() => if self.answers {
                    self.say(FromWorker::Pong { n }).await;
                },
                () = tokio::time::sleep_until(end) => panic!("no command came"),
            }
        }
    }

    /// The view the hub opens next, and its spec.
    pub async fn opened(&mut self) -> (u32, ViewSpec) {
        match self.next().await {
            ToWorker::Open { view, spec } => (view, spec),
            other => panic!("{other:?}"),
        }
    }

    /// Answer pings for this long, and take no command.
    pub async fn idle(&mut self, time: Duration) {
        let end = tokio::time::Instant::now() + time;
        loop {
            tokio::select! {
                Some(n) = self.pongs.recv() => if self.answers {
                    // The hub may be gone.
                    let _ = self.try_say(FromWorker::Pong { n }, &[]).await;
                },
                () = tokio::time::sleep_until(end) => return,
            }
        }
    }

    async fn try_say(&mut self, message: FromWorker, payload: &[u8]) -> io::Result<()> {
        write_message_async(&mut self.output, &message, payload).await
    }

    pub async fn say(&mut self, message: FromWorker) {
        self.try_say(message, &[]).await.unwrap();
    }

    pub async fn ready(&mut self) {
        let adapter = "fake".into();
        self.say(FromWorker::Ready { adapter }).await;
    }

    pub async fn loaded(&mut self, view: u32) {
        self.say(FromWorker::Loaded {
            view,
            renderer: Renderer::Sprite,
            caps: caps(),
        })
        .await;
    }

    /// Send a picture of one byte.
    pub async fn frame(&mut self, view: u32, n: u8) {
        self.big_frame(view, n, 1).await;
    }

    /// Send a picture of this many bytes, all alike.
    pub async fn big_frame(&mut self, view: u32, n: u8, len: usize) {
        let frame = FromWorker::Frame {
            view,
            tag: None,
            size: [4, 4],
            rect: [1, 1, 1, 1],
            format: FrameFormat::RgbaLz4,
        };
        self.try_say(frame, &vec![n; len]).await.unwrap();
    }

    pub fn is_killed(&self) -> bool {
        self.killed.load(Ordering::SeqCst)
    }
}

pub(crate) fn caps() -> AvatarCaps {
    AvatarCaps {
        expressions: vec!["neutral".into(), "happy".into()],
        actions: vec!["wave".into()],
        poses: vec!["normal".into(), "arms".into()],
    }
}

pub(crate) fn spec(width: u32) -> ViewSpec {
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
