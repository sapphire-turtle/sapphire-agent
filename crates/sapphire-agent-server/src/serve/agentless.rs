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
//! The reason is held by the tunnels that serve the agent's methods
//! ([`Agentless`]), built once when the agentless server starts, and read by
//! every method that needs the agent through [`Agentless::unavailable`]. The
//! same value is the server's own row in `status`, through
//! [`ChatTunnel::status_rows`](crate::serve::chat_ipc::ChatTunnel::status_rows).

use sapphire_framework::ipc::{RpcError, codes};
use sapphire_framework_server_api::StatusRow;

/// The agent's methods, on a server that has no agent.
///
/// Built before the agent, like the tunnels themselves, so the reason arrives
/// with them: [`Agentless::default`] is the "still starting" server, and
/// [`Agentless::without_agent`] the one whose config failed.
#[derive(Clone, Default)]
pub struct Agentless {
    reason: Option<std::sync::Arc<str>>,
}

impl Agentless {
    /// A server that came up without an agent, and why.
    pub fn without_agent(reason: impl Into<std::sync::Arc<str>>) -> Self {
        Self {
            reason: Some(reason.into()),
        }
    }

    /// The reason, when this server has no agent.
    pub fn reason(&self) -> Option<&str> {
        self.reason.as_deref()
    }

    /// The error a method that needs the agent returns: the reason on a
    /// server that has none, and "still starting" on one that is merely
    /// starting.
    pub fn unavailable(&self) -> RpcError {
        let message = match self.reason() {
            Some(why) => format!("the agent is not running: {why}"),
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
    pub fn status_rows(&self) -> Vec<StatusRow> {
        match self.reason() {
            Some(why) => vec![StatusRow {
                name: "agent".into(),
                value: format!("not running: {why}"),
            }],
            None => Vec::new(),
        }
    }
}

/// Why a server came up without its agent, from the config that failed.
///
/// Names the config and the error itself, and points at `verify`. The path is
/// passed separately from the error because `load_config` already wraps its
/// own failures with it, and a message that says the same path twice reads as
/// two different faults.
pub fn config_reason(
    app_name: &str,
    config_path: &std::path::Path,
    error: &anyhow::Error,
) -> String {
    let cause = error
        .chain()
        .map(|e| e.to_string())
        // The path is named once, here; a layer that repeats it in its own
        // wording loses that repetition rather than printing it twice.
        .map(|e| strip_path(e, &config_path.display().to_string()))
        // The last layer that still says something once the path is out. A
        // wrapper left with nothing but its own wording — "Failed to read
        // config file:", once the path is gone — carries no cause, and the
        // layer under it does.
        .filter(|text| !text.trim().is_empty())
        .last()
        .unwrap_or_else(|| error.to_string());
    format!(
        "the server could not use its config ({config_path}: {cause}); `{app_name} acp`, \
         `{app_name} chat` and the desktop have no agent to reach until it is fixed. Run \
         `{app_name} verify` for details",
        app_name = app_name,
        config_path = config_path.display(),
    )
}

/// `text` with every mention of the config path taken out.
///
/// The path is named once, in the wrapper `config_reason` builds, so a layer
/// that repeats it in its own wording loses that repetition rather than
/// printing it twice. The wordings are `Config::load_layered_in`'s and its
/// checks' — "Failed to read/parse config file: <path>", "Failed to load
/// config from <path>", "config at <path> …", "invalid configuration in
/// <path>: …" — but the path is matched on its own, so a wording added later
/// is covered too.
fn strip_path(text: String, path: &str) -> String {
    text.replace(path, "")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_starting_server_says_it_is_starting() {
        let agentless = Agentless::default();
        assert_eq!(agentless.reason(), None);
        assert!(agentless.status_rows().is_empty());
        let err = agentless.unavailable();
        assert_eq!(err.code, codes::INTERNAL_ERROR);
        assert!(err.message.contains("still starting"), "{}", err.message);
    }

    #[test]
    fn an_agentless_server_says_why_in_both_places() {
        let agentless = Agentless::without_agent(
            "the server could not use its config (/nope/config.toml: nope)",
        );
        let err = agentless.unavailable();
        assert_eq!(err.code, codes::INTERNAL_ERROR);
        assert!(
            err.message.starts_with("the agent is not running:"),
            "{}",
            err.message
        );
        assert!(err.message.contains("/nope/config.toml"), "{}", err.message);

        let rows = agentless.status_rows();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].name, "agent");
        assert!(rows[0].value.contains("not running"), "{}", rows[0].value);
        assert!(
            rows[0].value.contains("/nope/config.toml"),
            "{}",
            rows[0].value
        );
    }

    #[test]
    fn a_removed_settings_error_does_not_repeat_the_path_either() {
        let error = anyhow::anyhow!(
            "config at /nope/config.toml uses settings that were removed: \n  - standby_mode"
        );
        let reason = config_reason(
            "sapphire-agent",
            std::path::Path::new("/nope/config.toml"),
            &error,
        );
        assert_eq!(
            reason.matches("/nope/config.toml").count(),
            1,
            "the path is named twice: {reason}"
        );
        assert!(reason.contains("standby_mode"), "{reason}");
        assert!(
            !reason.contains("config at /nope"),
            "the wrapper's wording came back: {reason}"
        );
    }

    #[test]
    fn every_load_layer_loses_its_copy_of_the_path() {
        // Each pair is a real chain: the inner layer, and the wrapper
        // `load_config` puts over it.
        for (cause, wrapper) in [
            (
                "No such file or directory (os error 2)",
                "Failed to read config file: /nope/config.toml",
            ),
            (
                "expected `=`",
                "Failed to parse config file: /nope/config.toml",
            ),
            (
                "config at /nope/config.toml uses settings that were removed: x",
                "the config could not be read",
            ),
            (
                "invalid configuration in /nope/config.toml: bad profile",
                "the config could not be read",
            ),
        ] {
            let error = anyhow::anyhow!(cause).context(wrapper);
            let reason = config_reason(
                "sapphire-agent",
                std::path::Path::new("/nope/config.toml"),
                &error,
            );
            assert_eq!(
                reason.matches("/nope/config.toml").count(),
                1,
                "the path is named more than once for {cause}: {reason}"
            );
            // The cause survives with its wording; only the path is gone.
            assert!(
                reason.contains(
                    cause
                        .replace("/nope/config.toml", "")
                        .split_whitespace()
                        .collect::<Vec<_>>()
                        .join(" ")
                        .trim()
                ),
                "the cause went missing: {reason}"
            );
        }
    }

    #[test]
    fn the_reason_names_the_config_once_and_the_binary_not_the_path() {
        let err = anyhow::anyhow!(
            "Failed to load config from /nope/config.toml: No such file or directory (os error 2)"
        );
        let reason = config_reason(
            "sapphire-agent",
            std::path::Path::new("/nope/config.toml"),
            &err,
        );
        assert!(reason.contains("/nope/config.toml"), "{reason}");
        assert!(reason.contains("No such file or directory"), "{reason}");
        assert!(reason.contains("Run `sapphire-agent verify`"), "{reason}");
        assert_eq!(
            reason.matches("/nope/config.toml").count(),
            1,
            "the path is named twice: {reason}"
        );
    }
}
