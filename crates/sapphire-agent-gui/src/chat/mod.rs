//! The chat with the agent running on this host: its state
//! ([`ChatState`]) and the async bridge to the agent ([`RpcBridge`]). The
//! companion overlay ([`crate::companion`]) draws it.

mod bridge;
mod state;

use std::sync::Mutex;

use bevy::prelude::*;
use tokio::sync::mpsc::UnboundedReceiver;

use crate::avatar::AvatarViewClient;

pub use bridge::{BridgeEvent, RpcBridge};
pub use state::{ChatEntry, ChatRole, ChatState, Session, TurnState};

/// The bridge as a bevy `Resource`. `bridge` itself imports nothing from
/// bevy, so it stays usable outside it.
#[derive(Resource, Deref)]
pub(crate) struct ChatBridge(pub(crate) RpcBridge);

/// Wraps the bridge receiver in a `Mutex` so it can be a bevy
/// `Resource` (which requires `Send + Sync`). Only one system reads it.
#[derive(Resource)]
pub(crate) struct BridgeEventQueue(Mutex<UnboundedReceiver<BridgeEvent>>);

impl BridgeEventQueue {
    pub(crate) fn new(events: UnboundedReceiver<BridgeEvent>) -> Self {
        Self(Mutex::new(events))
    }
}

/// Set when the avatar's config should be fetched now rather than at the
/// next poll: a session opened, or the avatar changed. Whoever fetches it
/// clears it.
#[derive(Resource, Default)]
pub struct SyncRequested(pub bool);

/// Drains every event the tokio side has produced this frame and folds it
/// into `ChatState`. A new connection is also one for the avatar. Idempotent
/// if the queue is empty.
pub(crate) fn drain_bridge_events(
    mut state: ResMut<ChatState>,
    queue: Res<BridgeEventQueue>,
    view: Res<AvatarViewClient>,
    mut sync: ResMut<SyncRequested>,
) {
    let Ok(mut rx) = queue.0.lock() else {
        return;
    };
    while let Ok(evt) = rx.try_recv() {
        if matches!(evt, BridgeEvent::SessionReady { .. }) {
            sync.0 = true;
            view.retry();
        }
        state.apply(evt);
    }
}
