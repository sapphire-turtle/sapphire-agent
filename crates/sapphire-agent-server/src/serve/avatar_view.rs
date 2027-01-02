//! `sapphire-agent.avatar.view_*` over IPC: a client opens a view of the
//! avatar and reads its pictures from a local socket of their own, which are
//! too many for base64 in JSON-RPC. The socket closing closes the view.

use std::collections::HashMap;
use std::io;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Duration;

use sapphire_agent_core::render::{
    Look, ToWorker, VIEW_MAX_SIDE, ViewEvent, ViewOpened, ViewSpec, ViewUpdate, read_message_async,
    write_message_async,
};
use sapphire_agent_core::{AVATAR_VIEW_CLOSE, AVATAR_VIEW_OPEN, AVATAR_VIEW_UPDATE};
use sapphire_framework::ipc::{
    Endpoint, Listener, RawStream, RequestCtx, Router, RpcError, bind_with, carrier, codes,
};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::time::{sleep, timeout};
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use super::agentless::Agentless;
use crate::avatar_hub::{AvatarHub, Status, View};

/// The name of the endpoint the pictures come from.
const ENDPOINT: &str = "sapphire-agent-avatar";
/// How long a view waits for its client to connect.
const UNCLAIMED: Duration = Duration::from_secs(10);
/// How long a connection may take to say its token.
const GREETING: Duration = Duration::from_secs(5);
/// A client that takes nothing for this long is as good as gone.
const STALLED: Duration = Duration::from_secs(30);

type HubCell = Arc<OnceLock<Arc<AvatarHub>>>;

/// Register the three `avatar.view_*` methods; they answer from `hub` once
/// the agent has filled it, and from `agentless` until then.
pub(super) fn register(router: Router, hub: HubCell, agentless: Agentless) -> Router {
    register_at(router, hub, agentless, None)
}

/// The same with the pictures served from `endpoint`, or else the app's own.
fn register_at(
    router: Router,
    hub: HubCell,
    agentless: Agentless,
    endpoint: Option<Endpoint>,
) -> Router {
    let views = Arc::new(Views {
        hub,
        agentless,
        endpoint,
        listening: tokio::sync::Mutex::new(false),
        unclaimed: Mutex::default(),
        open: Mutex::default(),
    });
    let (open, update, close) = (views.clone(), views.clone(), views);
    router
        .method(AVATAR_VIEW_OPEN, move |ctx| {
            let views = open.clone();
            async move { views.open(ctx).await }
        })
        .method(AVATAR_VIEW_UPDATE, move |ctx| {
            let views = update.clone();
            async move { views.update(ctx) }
        })
        .method(AVATAR_VIEW_CLOSE, move |ctx| {
            let views = close.clone();
            async move { views.close(ctx) }
        })
}

type Reply = Result<Value, RpcError>;

fn params<T: DeserializeOwned>(ctx: RequestCtx, method: &str) -> Result<T, RpcError> {
    serde_json::from_value(ctx.params)
        .map_err(|e| RpcError::invalid_params(format!("bad {method} parameters: {e}")))
}

fn check(spec: &ViewSpec) -> Result<(), RpcError> {
    let sides = 1..=VIEW_MAX_SIDE;
    if sides.contains(&spec.width) && sides.contains(&spec.height) {
        return Ok(());
    }
    Err(RpcError::invalid_params(format!(
        "a view is 1 to {VIEW_MAX_SIDE} pixels wide and high, not {}x{}",
        spec.width, spec.height
    )))
}

#[derive(Deserialize)]
struct CloseParams {
    view_id: String,
}

/// A view, and what closes it before its client does.
struct Offer {
    view: View,
    closed: CancellationToken,
}

struct Views {
    hub: HubCell,
    agentless: Agentless,
    endpoint: Option<Endpoint>,
    /// Whether the endpoint is being served.
    listening: tokio::sync::Mutex<bool>,
    /// The views nobody has connected to yet, by token.
    unclaimed: Mutex<HashMap<String, Offer>>,
    /// What closes each view, by its id.
    open: Mutex<HashMap<String, CancellationToken>>,
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Views {
    fn hub(&self) -> Result<&Arc<AvatarHub>, RpcError> {
        self.hub.get().ok_or_else(|| self.agentless.unavailable())
    }

    async fn open(self: Arc<Self>, ctx: RequestCtx) -> Reply {
        let hub = self.hub()?;
        let spec: ViewSpec = params(ctx, AVATAR_VIEW_OPEN)?;
        check(&spec)?;
        let endpoint = self.listen().await.map_err(|e| RpcError {
            code: codes::INTERNAL_ERROR,
            message: format!("the avatar's pictures cannot be served: {e}"),
            data: None,
        })?;
        let view = hub.open(spec);
        let opened = ViewOpened {
            view_id: view.id.clone(),
            endpoint,
            token: uuid::Uuid::new_v4().to_string(),
        };
        let closed = CancellationToken::new();
        lock(&self.open).insert(view.id.clone(), closed.clone());
        lock(&self.unclaimed).insert(
            opened.token.clone(),
            Offer {
                view,
                closed: closed.clone(),
            },
        );
        let token = opened.token.clone();
        let views = self.clone();
        tokio::spawn(async move {
            tokio::select! {
                () = sleep(UNCLAIMED) => {}
                () = closed.cancelled() => {}
            }
            // Gone already when its client came.
            let offer = lock(&views.unclaimed).remove(&token);
            if let Some(offer) = offer {
                views.forget(&offer.view);
            }
        });
        Ok(json!(opened))
    }

    fn update(&self, ctx: RequestCtx) -> Reply {
        let hub = self.hub()?;
        let update: ViewUpdate = params(ctx, AVATAR_VIEW_UPDATE)?;
        let view = hub.view(&update.view_id).ok_or_else(|| {
            RpcError::invalid_params(format!("no view {:?} is open", update.view_id))
        })?;
        if let Some(spec) = update.spec {
            check(&spec)?;
            view.update(spec);
        }
        if let Some(look) = update.look {
            let at = match look {
                Look::Ahead => None,
                Look::At(at) => Some(at.map(|v| v.clamp(-1.0, 1.0))),
            };
            view.cue(|view| ToWorker::Look { view, at });
        }
        Ok(Value::Null)
    }

    fn close(&self, ctx: RequestCtx) -> Reply {
        let CloseParams { view_id } = params(ctx, AVATAR_VIEW_CLOSE)?;
        if let Some(closed) = lock(&self.open).get(&view_id) {
            closed.cancel();
        }
        Ok(Value::Null)
    }

    fn forget(&self, view: &View) {
        lock(&self.open).remove(&view.id);
    }

    /// Serve the endpoint if it is not yet, and say its name.
    async fn listen(self: &Arc<Self>) -> sapphire_framework::ipc::Result<String> {
        let endpoint = match &self.endpoint {
            Some(endpoint) => endpoint.clone(),
            None => Endpoint::for_app(ENDPOINT)?,
        };
        let mut listening = self.listening.lock().await;
        if !*listening {
            let listener = bind_with(carrier(), &endpoint).await?;
            *listening = true;
            tokio::spawn(accept(listener, Arc::downgrade(self)));
        }
        Ok(endpoint.name)
    }

    /// Send a connection the view its token is for.
    async fn greet(&self, mut stream: RawStream) {
        let token = match timeout(GREETING, read_message_async::<String>(&mut stream)).await {
            Ok(Ok(Some((token, _)))) => token,
            _ => return debug!("a connection for the avatar's pictures said no token"),
        };
        let offer = lock(&self.unclaimed).remove(&token);
        let Some(Offer { view, closed }) = offer else {
            return warn!("a connection for the avatar's pictures has no valid token");
        };
        if let Err(e) = show(&view, stream, closed).await {
            debug!("a view of the avatar ends: {e}");
        }
        self.forget(&view);
    }
}

/// Greet every connection, for as long as the methods are served.
async fn accept(
    #[cfg_attr(unix, allow(unused_mut))] mut listener: Listener,
    views: std::sync::Weak<Views>,
) {
    loop {
        let accepted = listener.accept_raw().await;
        let Some(views) = views.upgrade() else {
            return;
        };
        match accepted {
            Ok(stream) => {
                tokio::spawn(async move { views.greet(stream).await });
            }
            Err(e) => {
                warn!("accepting a connection for the avatar's pictures: {e}");
                sleep(Duration::from_secs(1)).await;
            }
        }
    }
}

/// Send what a view shows until the client goes or the view is closed. What
/// the client is too slow for is left out: only the newest picture waits.
async fn show(view: &View, stream: RawStream, closed: CancellationToken) -> io::Result<()> {
    let (mut from, mut to) = tokio::io::split(stream);
    // The client has nothing more to say, so a read ends when it does.
    let gone = async {
        let mut byte = [0];
        while from.read(&mut byte).await.is_ok_and(|n| n > 0) {}
    };
    let send = async {
        let (mut status, mut frames) = (view.status(), view.frames());
        status.mark_changed();
        if frames.borrow().is_some() {
            frames.mark_changed();
        }
        loop {
            let (event, picture) = tokio::select! {
                biased;
                changed = status.changed() => {
                    if changed.is_err() {
                        return Ok(());
                    }
                    let event = match status.borrow_and_update().clone() {
                        Status::Loading => ViewEvent::Loading,
                        Status::Loaded { renderer, caps, problem } => {
                            ViewEvent::Loaded { renderer, caps, problem }
                        }
                        Status::Unavailable(reason) => ViewEvent::Unavailable { reason },
                    };
                    (event, None)
                }
                changed = frames.changed() => {
                    if changed.is_err() {
                        return Ok(());
                    }
                    let Some(frame) = frames.borrow_and_update().clone() else {
                        continue;
                    };
                    let event = ViewEvent::Frame {
                        size: frame.size,
                        rect: frame.rect,
                        format: frame.format,
                    };
                    (event, Some(frame))
                }
            };
            let payload = picture.as_ref().map_or(&[][..], |frame| &frame.bytes);
            let written = async {
                write_message_async(&mut to, &event, payload).await?;
                to.flush().await
            };
            match timeout(STALLED, written).await {
                Ok(written) => written?,
                Err(_) => return Err(io::ErrorKind::TimedOut.into()),
            }
        }
    };
    tokio::select! {
        () = gone => Ok(()),
        () = closed.cancelled() => Ok(()),
        sent = send => sent,
    }
}

#[cfg(test)]
mod tests {
    use sapphire_agent_core::render::*;
    use sapphire_agent_core::{ChatClient, open_view_stream};

    use super::*;
    use crate::avatar_hub::fake::{FakeWorker, Stage, caps, spec};
    use crate::serve::chat_ipc::tests::connected_to;

    /// A hub whose worker the test plays, served to a client.
    struct Scene {
        stage: Stage,
        client: ChatClient,
        endpoint: Endpoint,
        _dir: tempfile::TempDir,
    }

    async fn scene() -> Scene {
        let dir = tempfile::tempdir().unwrap();
        let endpoint = Endpoint::in_dir("avatar", dir.path().to_owned());
        let stage = Stage::new();
        let cell = Arc::new(OnceLock::from(stage.hub.clone()));
        let router = register_at(
            Router::new(),
            cell,
            Agentless::default(),
            Some(endpoint.clone()),
        );
        Scene {
            stage,
            client: ChatClient::from_client(connected_to(router).await),
            endpoint,
            _dir: dir,
        }
    }

    impl Scene {
        async fn connect(&self, opened: &ViewOpened) -> RawStream {
            open_view_stream(&self.endpoint, &opened.token)
                .await
                .unwrap()
        }

        /// A view that is loaded, its socket, its worker, and its number.
        async fn loaded(&mut self) -> (ViewOpened, RawStream, FakeWorker, u32) {
            let opened = self.client.view_open(&spec(200)).await.unwrap();
            let mut stream = self.connect(&opened).await;
            let mut worker = self.stage.ready_worker().await;
            let (id, _) = worker.opened().await;
            worker.loaded(id).await;
            until_loaded(&mut stream).await;
            (opened, stream, worker, id)
        }
    }

    async fn until_loaded(stream: &mut RawStream) {
        while !matches!(event(stream).await.unwrap().0, ViewEvent::Loaded { .. }) {}
    }

    /// The next event; `None` once the stream is over.
    async fn event(stream: &mut RawStream) -> Option<(ViewEvent, Vec<u8>)> {
        timeout(Duration::from_secs(10), read_message_async(stream))
            .await
            .expect("no event came")
            .ok()
            .flatten()
    }

    async fn is_closed(worker: &mut FakeWorker, view: u32) {
        assert_eq!(worker.next().await, ToWorker::Close { view });
    }

    #[tokio::test]
    async fn a_client_opens_a_view_and_reads_its_frames() {
        let mut scene = scene().await;
        let opened = scene.client.view_open(&spec(200)).await.unwrap();
        let mut stream = scene.connect(&opened).await;
        assert_eq!(event(&mut stream).await.unwrap().0, ViewEvent::Loading);
        let mut worker = scene.stage.ready_worker().await;
        let (id, got) = worker.opened().await;
        assert_eq!(got, spec(200));
        worker.loaded(id).await;
        worker.frame(id, 9).await;
        let loaded = ViewEvent::Loaded {
            renderer: Renderer::Sprite,
            caps: caps(),
            problem: None,
        };
        assert_eq!(event(&mut stream).await.unwrap().0, loaded);
        let frame = ViewEvent::Frame {
            size: [4, 4],
            rect: [1, 1, 1, 1],
            format: FrameFormat::RgbaLz4,
        };
        assert_eq!(event(&mut stream).await.unwrap(), (frame, vec![9]));
    }

    #[tokio::test]
    async fn a_token_works_once() {
        let mut scene = scene().await;
        let (opened, _stream, ..) = scene.loaded().await;
        let mut second = scene.connect(&opened).await;
        assert_eq!(event(&mut second).await, None);
    }

    #[tokio::test]
    async fn a_wrong_token_is_disconnected() {
        let mut scene = scene().await;
        let (_, mut stream, mut worker, id) = scene.loaded().await;
        let mut wrong = open_view_stream(&scene.endpoint, "guess").await.unwrap();
        assert_eq!(event(&mut wrong).await, None);
        worker.frame(id, 1).await;
        assert!(event(&mut stream).await.is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn a_view_nobody_connects_to_closes_after_10_s() {
        let mut scene = scene().await;
        let opened = scene.client.view_open(&spec(200)).await.unwrap();
        sleep(Duration::from_secs(9)).await;
        assert!(scene.stage.hub.view(&opened.view_id).is_some());
        sleep(Duration::from_secs(2)).await;
        assert!(scene.stage.hub.view(&opened.view_id).is_none());
        let mut worker = scene.stage.worker().await;
        let (id, _) = worker.opened().await;
        is_closed(&mut worker, id).await;
    }

    #[tokio::test]
    async fn closing_the_socket_closes_the_view() {
        let mut scene = scene().await;
        let (opened, stream, mut worker, id) = scene.loaded().await;
        drop(stream);
        is_closed(&mut worker, id).await;
        assert!(scene.stage.hub.view(&opened.view_id).is_none());
    }

    #[tokio::test]
    async fn view_close_ends_the_stream() {
        let mut scene = scene().await;
        let (opened, mut stream, mut worker, id) = scene.loaded().await;
        scene.client.view_close(&opened.view_id).await.unwrap();
        is_closed(&mut worker, id).await;
        assert_eq!(event(&mut stream).await, None);
        // Before anybody connected, too.
        let opened = scene.client.view_open(&spec(200)).await.unwrap();
        let (id, _) = worker.opened().await;
        scene.client.view_close(&opened.view_id).await.unwrap();
        is_closed(&mut worker, id).await;
    }

    #[tokio::test]
    async fn a_client_that_stops_reading_gets_the_newest_frame_later() {
        let mut scene = scene().await;
        let (_, mut slow, mut worker, a) = scene.loaded().await;
        let opened = scene.client.view_open(&spec(300)).await.unwrap();
        let mut quick = scene.connect(&opened).await;
        let (b, _) = worker.opened().await;
        worker.loaded(b).await;
        until_loaded(&mut quick).await;
        // Far more than any pipe holds.
        for n in 0..100 {
            worker.big_frame(a, n, 300_000).await;
            worker.frame(b, n).await;
            let (_, picture) = event(&mut quick).await.unwrap();
            assert_eq!(picture, [n]);
        }
        let mut got = Vec::new();
        while got.last() != Some(&99) {
            got.push(event(&mut slow).await.unwrap().1[0]);
        }
        assert!(got.len() < 10, "{got:?}");
    }

    #[tokio::test]
    async fn an_update_changes_the_size_and_the_gaze() {
        let mut scene = scene().await;
        let (opened, _stream, mut worker, view) = scene.loaded().await;
        let update = |spec, look| ViewUpdate {
            view_id: opened.view_id.clone(),
            spec,
            look,
        };
        let client = &scene.client;
        let bigger = Some(spec(400));
        client.view_update(&update(bigger, None)).await.unwrap();
        let spec = spec(400);
        assert_eq!(worker.next().await, ToWorker::Update { view, spec });
        let at = Some(Look::At([0.5, -7.0]));
        client.view_update(&update(None, at)).await.unwrap();
        let at = Some([0.5, -1.0]);
        assert_eq!(worker.next().await, ToWorker::Look { view, at });
        let ahead = Some(Look::Ahead);
        client.view_update(&update(None, ahead)).await.unwrap();
        assert_eq!(worker.next().await, ToWorker::Look { view, at: None });
    }

    #[tokio::test]
    async fn a_silly_size_is_refused() {
        let mut scene = scene().await;
        for width in [0, VIEW_MAX_SIDE + 1] {
            let error = scene.client.view_open(&spec(width)).await.unwrap_err();
            assert!(format!("{error:#}").contains("2048"), "{error:#}");
        }
        let (opened, ..) = scene.loaded().await;
        let update = ViewUpdate {
            view_id: opened.view_id,
            spec: Some(spec(0)),
            look: None,
        };
        assert!(scene.client.view_update(&update).await.is_err());
    }

    #[tokio::test]
    async fn an_unknown_view_is_invalid_params() {
        let scene = scene().await;
        let update = ViewUpdate {
            view_id: "nobody's".into(),
            spec: None,
            look: Some(Look::Ahead),
        };
        let error = scene.client.view_update(&update).await.unwrap_err();
        let error = error.downcast::<sapphire_framework::ipc::Error>().unwrap();
        let sapphire_framework::ipc::Error::Rpc(error) = error else {
            panic!("{error:?}");
        };
        assert_eq!(error.code, codes::INVALID_PARAMS);
        // Closing what is closed is no mistake.
        scene.client.view_close("nobody's").await.unwrap();
    }

    #[tokio::test]
    async fn an_agentless_server_says_why_for_views_too() {
        let router = register(
            Router::new(),
            Arc::default(),
            Agentless::without_agent("no config"),
        );
        assert!(router.has(AVATAR_VIEW_OPEN));
        let client = ChatClient::from_client(connected_to(router).await);
        let error = client.view_open(&spec(200)).await.unwrap_err();
        assert!(format!("{error:#}").contains("no config"), "{error:#}");
    }

    /// Starts the built `sapphire-agent` as worker: this crate cannot link
    /// one.
    struct Built {
        agent: std::path::PathBuf,
        exe: crate::avatar_hub::Exe,
    }

    impl crate::avatar_hub::Launch for Built {
        fn launch(&self) -> std::io::Result<crate::avatar_hub::Link> {
            self.exe.launch_from(&self.agent)
        }
    }

    /// Whether a process still runs `agent`, a copy only this test has.
    fn runs(agent: &std::path::Path) -> bool {
        if cfg!(windows) {
            // A running program cannot be deleted.
            return agent.exists() && std::fs::remove_file(agent).is_err();
        }
        std::process::Command::new("pgrep")
            .arg("-f")
            .arg(agent)
            .status()
            .unwrap()
            .success()
    }

    /// `SAPPHIRE_TEST_AGENT` names a `sapphire-agent` built with the
    /// `render` feature.
    #[tokio::test]
    #[ignore = "needs a GPU and SAPPHIRE_TEST_AGENT"]
    async fn a_view_shows_the_avatar_through_the_real_worker() {
        let dir = tempfile::tempdir().unwrap();
        let avatar_dir = dir.path().join("avatar");
        std::fs::create_dir(&avatar_dir).unwrap();
        image::RgbaImage::from_pixel(40, 80, image::Rgba([200, 40, 40, 255]))
            .save(avatar_dir.join("base.png"))
            .unwrap();
        std::fs::write(
            avatar_dir.join("avatar.toml"),
            "[sprite]\ndefault_pose = \"n\"\n[sprite.poses.n]\nbase = \"base.png\"\n",
        )
        .unwrap();
        let built = std::env::var_os("SAPPHIRE_TEST_AGENT").expect("SAPPHIRE_TEST_AGENT");
        let agent = dir
            .path()
            .join(format!("agent{}", std::env::consts::EXE_SUFFIX));
        std::fs::copy(built, &agent).unwrap();

        let hub = AvatarHub::new(
            Arc::new(Built {
                agent: agent.clone(),
                exe: crate::avatar_hub::Exe {
                    avatar_dir: avatar_dir.clone(),
                    allow_software: false,
                },
            }),
            avatar_dir,
        );
        let endpoint = Endpoint::in_dir("avatar", dir.path().to_owned());
        let router = register_at(
            Router::new(),
            Arc::new(OnceLock::from(hub)),
            Agentless::default(),
            Some(endpoint.clone()),
        );
        let client = ChatClient::from_client(connected_to(router).await);
        let opened = client.view_open(&spec(200)).await.unwrap();
        let mut stream = open_view_stream(&endpoint, &opened.token).await.unwrap();
        let (rect, bytes) = timeout(Duration::from_secs(20), async {
            loop {
                match event(&mut stream).await.expect("the view ended") {
                    // Empty until the character is loaded.
                    (ViewEvent::Frame { rect, .. }, bytes) if rect[2] > 0 => break (rect, bytes),
                    (ViewEvent::Unavailable { reason }, _) => panic!("{reason}"),
                    _ => {}
                }
            }
        })
        .await
        .expect("no frame came");
        assert!(rect[3] > 0, "{rect:?}");
        assert!(!bytes.is_empty());
        assert!(runs(&agent));

        drop((client, stream));
        let gone = async {
            while runs(&agent) {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        };
        timeout(Duration::from_secs(10), gone)
            .await
            .expect("the worker is still there");
    }
}
