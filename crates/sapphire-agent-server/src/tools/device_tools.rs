//! The tools a desk device's conversation offers: `end_conversation`.
//!
//! A device that holds a conversation (`voice/subscribe` with
//! `converse: true`) wakes on its name and then hears everything nearby,
//! so the agent needs a way to say "that was not for me" or "we're done"
//! without waiting out the idle timeout. Only a conversation turn on such
//! a device has a [`DeviceTurn`]: `run_llm_turn` offers the tool only when
//! `TurnHost::device_turn` answers, and the turn is carried to the tool in
//! a `tokio::task_local`, the same way `avatar_tools` carries its turn.

use std::future::Future;
use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Result, bail};
use async_trait::async_trait;
use serde_json::{Value, json};

use crate::provider::ToolSpec;
use crate::tools::{Tool, ToolKind};

pub(crate) const END_CONVERSATION: &str = "end_conversation";

/// Whether `name` is one of this module's tools — the ones only a device
/// conversation turn may see.
pub(crate) fn is_device_tool(name: &str) -> bool {
    name == END_CONVERSATION
}

/// One device conversation turn: what the agent asked of the conversation.
#[derive(Default)]
pub(crate) struct DeviceTurn {
    end_requested: AtomicBool,
}

impl DeviceTurn {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Whether the agent called `end_conversation` during this turn.
    pub(crate) fn end_requested(&self) -> bool {
        self.end_requested.load(Ordering::SeqCst)
    }
}

tokio::task_local! {
    static DEVICE_TURN_TL: Option<Arc<DeviceTurn>>;
}

/// Run `fut` with `turn` reachable from [`current_device_turn`].
pub(crate) fn scope_device_turn<F: Future>(
    turn: Option<Arc<DeviceTurn>>,
    fut: F,
) -> impl Future<Output = F::Output> {
    DEVICE_TURN_TL.scope(turn, fut)
}

/// The device conversation turn currently executing, if there is one.
pub(crate) fn current_device_turn() -> Option<Arc<DeviceTurn>> {
    DEVICE_TURN_TL.try_with(Clone::clone).ok().flatten()
}

/// Drop this module's tools from a turn that is not a device conversation.
pub(crate) fn specialize_specs(specs: &mut Vec<ToolSpec>, has_device_turn: bool) {
    if !has_device_turn {
        specs.retain(|s| !is_device_tool(s.name.as_ref()));
    }
}

// -- end_conversation --------------------------------------------------------

static END_CONVERSATION_SPEC: LazyLock<ToolSpec> = LazyLock::new(|| ToolSpec {
    // `Think`, as for the avatar tools: it changes nothing but whether
    // the device keeps listening, and a device turn has nobody to ask.
    kind: ToolKind::Think,
    group: None,
    name: END_CONVERSATION.into(),
    description: "End the conversation on this device: it stops listening for you \
                  until someone says your name again. Call it when the conversation \
                  is over, or when what you heard was not meant for you."
        .into(),
    input_schema: json!({ "type": "object", "properties": {} }),
});

pub(crate) struct EndConversationTool;

#[async_trait]
impl Tool for EndConversationTool {
    fn spec(&self) -> &ToolSpec {
        &END_CONVERSATION_SPEC
    }

    async fn execute(&self, _input: &Value) -> Result<String> {
        let Some(turn) = current_device_turn() else {
            bail!("there is no device conversation on this turn");
        };
        turn.end_requested.store(true, Ordering::SeqCst);
        Ok("ok".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn end_conversation_marks_the_turn() {
        let turn = DeviceTurn::new();
        let out = scope_device_turn(
            Some(Arc::clone(&turn)),
            EndConversationTool.execute(&json!({})),
        )
        .await
        .unwrap();
        assert_eq!(out, "ok");
        assert!(turn.end_requested());
    }

    #[tokio::test]
    async fn without_a_device_turn_end_conversation_refuses() {
        assert!(EndConversationTool.execute(&json!({})).await.is_err());
        assert!(
            scope_device_turn(None, EndConversationTool.execute(&json!({})))
                .await
                .is_err()
        );
    }

    #[test]
    fn specs_follow_the_device_turn() {
        let other = ToolSpec {
            kind: ToolKind::Read,
            group: None,
            name: "file_read".into(),
            description: "".into(),
            input_schema: json!({"type":"object"}),
        };
        let all = || vec![other.clone(), EndConversationTool.spec().clone()];
        let mut without = all();
        specialize_specs(&mut without, false);
        assert_eq!(without.len(), 1);
        assert_eq!(without[0].name.as_ref(), "file_read");
        let mut with = all();
        specialize_specs(&mut with, true);
        assert_eq!(with.len(), 2);
    }
}
