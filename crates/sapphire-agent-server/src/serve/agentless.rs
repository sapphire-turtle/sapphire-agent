//! Why the agent is not running, on a server that came up without one.
//!
//! [`crate::app_server::serve_without_agent`] starts the app server around a
//! config the agent cannot use, so `acp`, `chat` and the desktop can still
//! reach a server — but there is no agent behind them to talk to. Without a
//! word to the contrary every one of those methods answered the same
//! "the agent is still starting", which is true of a server that is merely
//! starting and false of one that will never have an agent until its config
//! is fixed.
//!
//! The reason is set once, when the agentless server is built, and read by
//! every agent-backed method through [`agent_unavailable`]. It is also the
//! server's own row in `status`, through [`status_rows`].

use std::sync::OnceLock;

use sapphire_framework::ipc::{RpcError, codes};
use sapphire_framework_server_api::StatusRow;

/// Why the agent is not running, once per process. `None` while the agent is
/// simply still starting, `Some` once a server has come up without one.
static REASON: OnceLock<Option<String>> = OnceLock::new();

/// Record why this server has no agent. Called once, by the agentless server
/// before it starts; a second call is ignored, as the first reason is the one
/// that stopped the agent.
pub fn set(reason: impl Into<String>) {
    let _ = REASON.set(Some(reason.into()));
}

/// The recorded reason, when there is one.
pub fn reason() -> Option<&'static str> {
    REASON.get().and_then(|r| r.as_deref())
}

/// The error an agent-backed method returns when there is no agent: the
/// reason itself when the server came up without one, and the generic
/// "still starting" when it has not been built yet.
pub fn agent_unavailable() -> RpcError {
    let message = match reason() {
        Some(why) => why.to_owned(),
        None => "the agent is still starting; try again once `sapphire-agent status` shows it \
             serving"
            .to_owned(),
    };
    RpcError {
        code: codes::INTERNAL_ERROR,
        message,
        data: None,
    }
}

/// The application's rows for `status`: one line saying the agent is not
/// running, and why. Empty when the agent is up — the framework's own
/// `running` line is all there is to say then.
pub fn status_rows() -> Vec<StatusRow> {
    match reason() {
        Some(why) => vec![StatusRow {
            name: "agent".into(),
            value: format!("not running: {why}"),
        }],
        None => Vec::new(),
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    /// The tests share one process, and with it one `REASON`. Each test that
    /// sets or reads it takes this lock, so they cannot observe each other's
    /// reason.
    pub(in crate::serve) async fn lock() -> tokio::sync::MutexGuard<'static, ()> {
        LOCK.lock().await
    }

    /// A test that needs the generic "still starting" wording: it holds the
    /// lock and steps aside when another test has already recorded a reason.
    pub(in crate::serve) async fn no_reason_yet() -> Option<tokio::sync::MutexGuard<'static, ()>> {
        let guard = LOCK.lock().await;
        reason().is_none().then_some(guard)
    }

    static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    #[tokio::test]
    async fn a_reason_survives_being_set_twice_and_reaches_both_readers() {
        let _guard = lock().await;
        set("the server could not use its config (/nope/config.toml: No such file or directory)");
        set("another reason");

        let err = agent_unavailable();
        assert_eq!(err.code, codes::INTERNAL_ERROR);
        assert!(
            err.message.contains("/nope/config.toml"),
            "got {}",
            err.message
        );

        let rows = status_rows();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].name, "agent");
        assert!(rows[0].value.contains("not running"), "{}", rows[0].value);
    }
}
