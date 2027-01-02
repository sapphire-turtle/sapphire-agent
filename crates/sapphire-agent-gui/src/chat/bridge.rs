//! Async bridge between tokio and the bevy main thread.
//!
//! Bevy systems run sync, but the agent client (`sapphire-agent-core`) is
//! all `async`. The bridge spawns its work on the GUI's tokio runtime
//! (`GuiRuntime`, through a `Handle`), and hands a
//! `tokio::sync::mpsc::UnboundedReceiver<BridgeEvent>` to the UI side,
//! which drains it once per frame via `try_recv`. Every event is followed
//! by one call of the [`Waker`], so an idle window draws the frame that
//! shows it.
//!
//! The agent is the one running on this host, reached over its local IPC
//! endpoint like `sapphire-agent chat` — no URL, no token.
//!
//! Pure-ish module: imports nothing from bevy. The bevy `Resource`
//! wrapper lives in `chat/mod.rs` so this stays portable to other GUI
//! frameworks if we ever swap bevy out.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use sapphire_agent_core::{ChatClient, ChatEvent, ClientCaps, Opened, Turn};
use tokio::runtime::Handle;
use tokio::sync::{Notify, mpsc};

use crate::{Waker, retry_in};

/// Events flowing tokio → bevy. The UI converts these into `ChatEntry`
/// updates and `Session` state transitions.
#[derive(Debug, Clone)]
pub enum BridgeEvent {
    /// Connected and a session is open; chat can begin.
    SessionReady {
        display_id: String,
    },
    /// Connecting or opening failed, or the connection was lost. The bridge
    /// goes on trying; the user can have it try now.
    SessionFailed {
        message: String,
    },
    /// A chat turn's reply. Always the last event for a successful turn.
    ChatText {
        text: String,
    },
    /// A tool call in the turn started or ended.
    ToolStart {
        name: String,
    },
    ToolEnd {
        name: String,
    },
    /// The turn failed.
    ChatError {
        message: String,
    },
}

impl BridgeEvent {
    /// The bridge event for a turn's progress event, if it has one.
    fn from_progress(event: ChatEvent) -> Option<Self> {
        Some(match event {
            ChatEvent::Tool(tool) if tool.started => Self::ToolStart { name: tool.name },
            ChatEvent::Tool(tool) => Self::ToolEnd { name: tool.name },
            _ => return None,
        })
    }
}

/// The connection and the session it opened, once there are both.
struct Live<A = ChatClient> {
    client: Arc<A>,
    session_id: String,
}

/// What [`keep_connected`] needs of a connection: [`ChatClient`] in the
/// app, a fake in tests.
#[async_trait::async_trait]
trait Agent: Send + Sync {
    /// Resumes the session with this public id, or opens a new one.
    async fn open(&self, session: Option<&str>) -> anyhow::Result<Opened>;
    /// Waits until the connection is lost.
    async fn closed(&self);
}

#[async_trait::async_trait]
impl Agent for ChatClient {
    async fn open(&self, session: Option<&str>) -> anyhow::Result<Opened> {
        ChatClient::open(self, session).await
    }
    async fn closed(&self) {
        ChatClient::closed(self).await;
    }
}

/// Connects, opens a session, and does both again whenever the connection
/// is lost, for as long as the GUI runs. A new connection resumes the
/// session the last one had; a session the agent no longer knows (it keeps
/// none that nothing was said in) is opened anew. `live` holds the
/// connection while there is one. `retry` has it try at once.
async fn keep_connected<A: Agent>(
    connect: impl AsyncFn() -> anyhow::Result<A>,
    live: Arc<Mutex<Option<Live<A>>>>,
    events: Events,
    retry: Arc<Notify>,
) {
    let mut session: Option<String> = None;
    let mut failures = 0;
    // What was reported last, so that an idle window is not woken to hear
    // the same again.
    let mut told: Option<String> = None;
    loop {
        let opened = async {
            let agent = connect().await?;
            let opened = match &session {
                Some(id) => match agent.open(Some(id)).await {
                    Ok(opened) => opened,
                    Err(e) => {
                        tracing::info!("cannot resume session {id}, opening another: {e:#}");
                        agent.open(None).await?
                    }
                },
                None => agent.open(None).await?,
            };
            anyhow::Ok((Arc::new(agent), opened))
        }
        .await;
        let message = match opened {
            Ok((client, opened)) => {
                session = Some(opened.display_id.clone());
                *live.lock().unwrap() = Some(Live {
                    client: Arc::clone(&client),
                    session_id: opened.session_id,
                });
                events.send(BridgeEvent::SessionReady {
                    display_id: opened.display_id,
                });
                (failures, told) = (0, None);
                client.closed().await;
                *live.lock().unwrap() = None;
                "the connection was lost; trying again".to_owned()
            }
            Err(e) => format!("{e:#}"),
        };
        if told.as_ref() != Some(&message) {
            events.send(BridgeEvent::SessionFailed {
                message: message.clone(),
            });
            told = Some(message);
        }
        tokio::select! {
            () = tokio::time::sleep(retry_in(failures)) => failures += 1,
            () = retry.notified() => {
                // The user asked, and is told again.
                (failures, told) = (0, None);
            }
        }
    }
}

/// The outgoing event channel and the waker that follows each send.
#[derive(Clone)]
struct Events {
    tx: mpsc::UnboundedSender<BridgeEvent>,
    waker: Waker,
}

impl Events {
    fn send(&self, event: BridgeEvent) {
        let _ = self.tx.send(event);
        (self.waker)();
    }
}

/// Holds the runtime handle, the live connection and the outgoing event
/// channel.
pub struct RpcBridge {
    runtime: Handle,
    live: Arc<Mutex<Option<Live>>>,
    events: Events,
    client_version: &'static str,
    /// [`Self::submit_connect`] was called.
    started: AtomicBool,
    retry: Arc<Notify>,
}

impl RpcBridge {
    pub fn new(runtime: Handle, waker: Waker) -> (Self, mpsc::UnboundedReceiver<BridgeEvent>) {
        let (tx, rx) = mpsc::unbounded_channel();
        (
            Self {
                runtime,
                live: Arc::new(Mutex::new(None)),
                events: Events { tx, waker },
                client_version: env!("CARGO_PKG_VERSION"),
                started: AtomicBool::new(false),
                retry: Arc::new(Notify::new()),
            },
            rx,
        )
    }

    /// The version the bridge reports to the agent when it connects: the
    /// app's, not this library's. Defaults to this library's.
    pub fn client_version(mut self, version: &'static str) -> Self {
        self.client_version = version;
        self
    }

    /// Connect to the agent running on this host and open a session, and
    /// keep doing so whenever the connection is lost. Called again, it
    /// tries at once. Emits `SessionReady` for each connection, and
    /// `SessionFailed` when there is none.
    pub fn submit_connect(&self) {
        if self.started.swap(true, Ordering::AcqRel) {
            self.retry.notify_one();
            return;
        }
        let version = self.client_version;
        self.runtime.spawn(keep_connected(
            async move || ChatClient::connect("desktop", version).await,
            Arc::clone(&self.live),
            self.events.clone(),
            Arc::clone(&self.retry),
        ));
    }

    /// The live connection, once there is one. Other work on the same
    /// agent (the avatar's) shares it.
    pub fn client(&self) -> Option<Arc<ChatClient>> {
        self.live
            .lock()
            .unwrap()
            .as_ref()
            .map(|l| Arc::clone(&l.client))
    }

    /// [`Self::client`] as a function that can outlive the bridge's borrow,
    /// for the avatar's settings.
    pub fn client_lookup(&self) -> crate::avatar::config::ClientLookup {
        let live = Arc::clone(&self.live);
        Arc::new(move || {
            live.lock()
                .unwrap()
                .as_ref()
                .map(|l| Arc::clone(&l.client) as Arc<dyn crate::avatar::config::AvatarEditor>)
        })
    }

    /// [`Self::client_lookup`], for the avatar's view.
    pub fn view_server_lookup(&self) -> crate::avatar::view::ServerLookup {
        let live = Arc::clone(&self.live);
        Arc::new(move || {
            live.lock()
                .unwrap()
                .as_ref()
                .map(|l| Arc::clone(&l.client) as Arc<dyn crate::avatar::view::ViewServer>)
        })
    }

    /// Send a chat turn in the open session, declaring what this client
    /// can show for it (`caps`).
    pub fn submit_chat(&self, content: String, caps: ClientCaps) {
        let live = self
            .live
            .lock()
            .unwrap()
            .as_ref()
            .map(|l| (Arc::clone(&l.client), l.session_id.clone()));
        let events = self.events.clone();
        let Some((client, session_id)) = live else {
            events.send(BridgeEvent::ChatError {
                message: "not connected".to_owned(),
            });
            return;
        };
        self.runtime.spawn(async move {
            let progress = events.clone();
            let turn = Turn {
                content: &content,
                attachments: &[],
                client: &caps,
            };
            let reply = client
                .send(&session_id, turn, |event| {
                    if let Some(event) = BridgeEvent::from_progress(event) {
                        progress.send(event);
                    }
                })
                .await;
            events.send(match reply {
                Ok(text) => BridgeEvent::ChatText { text },
                Err(e) => BridgeEvent::ChatError {
                    message: format!("{e:#}"),
                },
            });
        });
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use sapphire_agent_core::ClientCaps;

    use super::*;

    #[test]
    fn progress_tells_a_start_from_an_end() {
        use sapphire_agent_core::ToolEvent;

        let tool = |started| {
            ChatEvent::Tool(ToolEvent {
                started,
                id: "1".into(),
                name: "set_pose".into(),
            })
        };
        assert!(matches!(
            BridgeEvent::from_progress(tool(true)),
            Some(BridgeEvent::ToolStart { name }) if name == "set_pose"
        ));
        assert!(matches!(
            BridgeEvent::from_progress(tool(false)),
            Some(BridgeEvent::ToolEnd { name }) if name == "set_pose"
        ));
    }

    #[test]
    fn submit_chat_without_connection_reports_and_wakes() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let wakes = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&wakes);
        let waker: crate::Waker = Arc::new(move || {
            counter.fetch_add(1, Ordering::SeqCst);
        });
        let (bridge, mut rx) = RpcBridge::new(runtime.handle().clone(), waker);
        bridge.submit_chat("x".to_owned(), ClientCaps::default());
        match rx.try_recv() {
            Ok(BridgeEvent::ChatError { message }) => assert_eq!(message, "not connected"),
            other => panic!("expected ChatError, got {other:?}"),
        }
        assert_eq!(wakes.load(Ordering::SeqCst), 1);
    }

    /// One connection of a fake agent, which knows the sessions in `known`.
    struct FakeAgent {
        known: Arc<Mutex<Vec<String>>>,
        gone: Arc<Notify>,
    }

    #[async_trait::async_trait]
    impl Agent for FakeAgent {
        async fn open(&self, session: Option<&str>) -> anyhow::Result<Opened> {
            let mut known = self.known.lock().unwrap();
            let is_new = session.is_none();
            let id = match session {
                Some(id) => {
                    anyhow::ensure!(known.iter().any(|k| k == id), "Session not found");
                    id.to_owned()
                }
                None => format!("s{}", known.len() + 1),
            };
            if is_new {
                known.push(id.clone());
            }
            Ok(Opened {
                session_id: format!("internal-{id}"),
                display_id: id,
                is_new,
            })
        }
        async fn closed(&self) {
            self.gone.notified().await;
        }
    }

    struct Stage {
        events: mpsc::UnboundedReceiver<BridgeEvent>,
        live: Arc<Mutex<Option<Live<FakeAgent>>>>,
        known: Arc<Mutex<Vec<String>>>,
        gone: Arc<Notify>,
        retry: Arc<Notify>,
        up: Arc<AtomicBool>,
    }

    impl Stage {
        fn new() -> Self {
            let (tx, events) = mpsc::unbounded_channel();
            let stage = Self {
                events,
                live: Arc::default(),
                known: Arc::default(),
                gone: Arc::default(),
                retry: Arc::default(),
                up: Arc::new(AtomicBool::new(true)),
            };
            let (known, gone) = (Arc::clone(&stage.known), Arc::clone(&stage.gone));
            let up = Arc::clone(&stage.up);
            tokio::spawn(keep_connected(
                async move || {
                    anyhow::ensure!(up.load(Ordering::SeqCst), "not running");
                    Ok(FakeAgent {
                        known: Arc::clone(&known),
                        gone: Arc::clone(&gone),
                    })
                },
                Arc::clone(&stage.live),
                Events {
                    tx,
                    waker: Arc::new(|| {}),
                },
                Arc::clone(&stage.retry),
            ));
            stage
        }

        async fn ready(&mut self) -> String {
            match self.events.recv().await.unwrap() {
                BridgeEvent::SessionReady { display_id } => display_id,
                other => panic!("expected SessionReady, got {other:?}"),
            }
        }

        async fn failed(&mut self) -> String {
            match self.events.recv().await.unwrap() {
                BridgeEvent::SessionFailed { message } => message,
                other => panic!("expected SessionFailed, got {other:?}"),
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_lost_connection_comes_back_to_the_same_session() {
        let mut stage = Stage::new();
        assert_eq!(stage.ready().await, "s1");
        stage.up.store(false, Ordering::SeqCst);
        stage.gone.notify_one();
        assert!(stage.failed().await.contains("lost"));
        assert!(stage.live.lock().unwrap().is_none());
        assert_eq!(stage.failed().await, "not running");
        // The same failure over and over is told once.
        tokio::time::sleep(std::time::Duration::from_secs(60)).await;
        assert!(stage.events.try_recv().is_err());

        stage.up.store(true, Ordering::SeqCst);
        assert_eq!(stage.ready().await, "s1", "not a new session");
        let live = stage.live.lock().unwrap();
        assert_eq!(live.as_ref().unwrap().session_id, "internal-s1");
    }

    #[tokio::test(start_paused = true)]
    async fn a_session_the_agent_forgot_is_opened_anew() {
        let mut stage = Stage::new();
        assert_eq!(stage.ready().await, "s1");
        *stage.known.lock().unwrap() = vec!["other".into()];
        stage.gone.notify_one();
        stage.failed().await;
        assert_eq!(stage.ready().await, "s2");
    }

    #[tokio::test(start_paused = true)]
    async fn the_user_can_have_it_try_now() {
        let mut stage = Stage::new();
        stage.ready().await;
        stage.up.store(false, Ordering::SeqCst);
        stage.gone.notify_one();
        stage.failed().await;
        assert_eq!(stage.failed().await, "not running");
        tokio::time::sleep(std::time::Duration::from_secs(20)).await;
        // Asked, it answers, even with what it said before.
        let asked = tokio::time::Instant::now();
        stage.retry.notify_one();
        assert_eq!(stage.failed().await, "not running");
        assert!(asked.elapsed() < std::time::Duration::from_millis(10));
    }
}
