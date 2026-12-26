//! Which host runs what, once several hosts serve one synced workspace.
//!
//! Every host runs the agent's server, so work that must happen once has to
//! be placed on exactly one of them (design §5,
//! `docs/superpowers/specs/2026-10-13-app-server-sync-acp-stdio-design.md`):
//!
//! - **Chat channels** run where their credentials are. Those are host-local
//!   settings that never sync, and one bot on two hosts would answer every
//!   message twice. Each host publishes what it serves — accounts and rooms,
//!   never a credential — as a claim file in the synced workspace
//!   (`.sapphire-agent/hosts/<device-id>.toml`), so every host can tell which
//!   one serves a room.
//! - **Heartbeats** run on the one host that can deliver them:
//!   [`heartbeat_runner`].
//! - **Background work with no delivery target** — the daily, weekly and
//!   monthly logs, memory compaction, autonomous sessions — runs on the
//!   workspace's primary device, which the framework elects for exactly this
//!   (#182): [`Placement::runs_background`]. The workspace config's
//!   `[placement] background_device` moves it to that device, primary or not, and an
//!   autonomous task that names a `device:` runs there instead:
//!   [`runs_background_task`], [`background_device`].
//!
//! A host whose workspace is not synced is the only writer there is, and
//! runs everything, as before.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use grain_id::GrainId;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tracing::warn;

use sapphire_framework::server::SyncRuntime;

/// The directory of claim files, relative to the workspace root.
pub const CLAIMS_DIR: &str = ".sapphire-agent/hosts";

/// A device of the workspace.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Device {
    pub id: GrainId,
    pub name: String,
}

impl Device {
    /// Whether `selector` — a device's name or id, as a heartbeat's
    /// `device:` writes it — names this device. The name wins, as in the
    /// framework's own selector rule.
    pub fn is(&self, selector: &str) -> bool {
        self.name == selector || selector.parse::<GrainId>().is_ok_and(|id| id == self.id)
    }
}

/// What this host is, for placing work.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Role {
    /// The workspace is not synced: this host is its only writer.
    Alone,
    /// The workspace is synced with other hosts.
    Member {
        /// This host, once its node takes part in the workspace's ledger.
        me: Option<Device>,
        /// Whether this host is the workspace's primary device.
        primary: bool,
        /// The workspace's primary device, when the ledger named one and
        /// that device is still in `peers`. `None` covers three states the
        /// enum cannot tell apart — no primary elected yet, the ledger read
        /// failed, or the elected primary's row is gone — so a caller that
        /// reports it must not claim which one it was (#484).
        primary_device: Option<Device>,
        /// The workspace's live devices, this host included.
        peers: Vec<Device>,
    },
}

/// Asks the framework where this host stands.
pub struct Placement {
    synced: Option<Synced>,
    /// What [`Placement::role`] answers without asking anything, for the
    /// test seam of [`Placement::for_test_role`]. `None` on every host
    /// built by `alone` or `synced`, whose role the runtime decides.
    fixed: Option<Role>,
    /// The `placement.background_device` [`Placement::background_device`] answers
    /// for a placement built by `for_test_role`, which has no workspace.
    fixed_device: Option<String>,
    /// The `placement.background_device` the primary last warned names no device, so
    /// a typo is reported once, not every tick.
    warned_device: std::sync::Mutex<Option<String>>,
}

struct Synced {
    runtime: Arc<SyncRuntime>,
    root: PathBuf,
    /// The workspace sync id failure [`Placement::role`] last logged, so an
    /// unresolvable id is reported once per distinct cause, not on every tick.
    warned_sync_id: std::sync::Mutex<Option<String>>,
    /// The device-ledger read failure [`Placement::role`] last logged, for the
    /// same reason: a corrupt or unreadable ledger must not repeat a line on
    /// every tick.
    warned_ledger: std::sync::Mutex<Option<String>>,
}

impl Placement {
    /// A host with no sync: it runs everything.
    pub fn alone() -> Arc<Placement> {
        Arc::new(Placement {
            synced: None,
            fixed: None,
            fixed_device: None,
            warned_device: Default::default(),
        })
    }

    /// A host whose workspace `root` may be synced through `runtime`.
    pub fn synced(runtime: Arc<SyncRuntime>, root: PathBuf) -> Arc<Placement> {
        Arc::new(Placement {
            synced: Some(Synced {
                runtime,
                root,
                warned_sync_id: Default::default(),
                warned_ledger: Default::default(),
            }),
            fixed: None,
            fixed_device: None,
            warned_device: Default::default(),
        })
    }

    /// A host whose role is always `fixed`, with no sync runtime behind it.
    ///
    /// Tests only: a test that wants a secondary host would otherwise have
    /// to stand up a real `SyncRuntime`, a device ledger and an election to
    /// get one, which says nothing more about the code under test than the
    /// role it hands back. The production path is untouched — `role` still
    /// asks the runtime for every host built by [`Placement::alone`] or
    /// [`Placement::synced`].
    #[cfg(test)]
    pub(crate) fn for_test_role(fixed: Role) -> Arc<Placement> {
        Arc::new(Placement {
            synced: None,
            fixed: Some(fixed),
            fixed_device: None,
            warned_device: Default::default(),
        })
    }

    /// [`Placement::for_test_role`] with `placement.background_device` set to `device`.
    #[cfg(test)]
    pub(crate) fn for_test_background(fixed: Role, device: &str) -> Arc<Placement> {
        Arc::new(Placement {
            synced: None,
            fixed: Some(fixed),
            fixed_device: Some(device.to_owned()),
            warned_device: Default::default(),
        })
    }

    /// The workspace config's `placement.background_device`, read now.
    ///
    /// Read from the synced file on every call rather than from the config
    /// loaded at startup: a change that syncs in from another host takes
    /// effect at once, so hosts do not act on different values until each
    /// is restarted. A host-local config cannot set it
    /// (`config_layer::WORKSPACE_ONLY_PATHS`).
    pub fn background_device(&self) -> Option<String> {
        if self.fixed.is_some() {
            return self.fixed_device.clone();
        }
        background_device(&self.synced.as_ref()?.root)
    }

    /// This host's role now. Asks the sync runtime each time: sync can be turned
    /// on or off, and the primary re-elected, while the agent runs.
    pub async fn role(&self) -> Role {
        if let Some(fixed) = &self.fixed {
            return fixed.clone();
        }
        let Some(s) = &self.synced else {
            return Role::Alone;
        };
        // A lookup, not `status`: that one also reads the device ledger,
        // locks the replica and asks the live-peer table, and this runs
        // on every tick. The ledger is read once, below.
        //
        // The identity is the file the runtime writes when sync is enabled, so
        // this takes no lock and reads no ledger. A missing id file is not an
        // error — `sync_id` mints and writes one — so on a host with the
        // marker dir but no id file this writes that file once and then reads
        // it; the minted id is not in the membership table, so the host is
        // still alone. A missing or unreadable id means this workspace is not
        // synced here, which is the answer `status` gave for a workspace that
        // was never enabled. The case where the two differ is an id file that
        // cannot be read while sync is still enabled — corrupt, or unreadable
        // for any other reason: `status` took the id from its in-memory map
        // and kept the host a Member, whereas this mints a fresh id that is
        // not in the membership table and so runs the background work alone,
        // until sync is enabled again.
        let workspace_id =
            match sapphire_framework::server::sync::sync_id(crate::APP_CTX.app_name, &s.root) {
                Ok(id) => id,
                // Not synced here, or the id file is unreadable. Either way this
                // host is alone, which is what it acts on. Logged once per
                // distinct cause: `role` runs on every tick, and a corrupt id
                // file would otherwise demote this host to Alone forever with
                // either no trace or the same line every 30 seconds.
                Err(e) => {
                    Self::warn_sync_id_failure(s, &format!("{e:#}"));
                    return Role::Alone;
                }
            };
        // The runtime's membership table knows whether this host was admitted
        // at all; a workspace enabled and then disabled keeps its id file, so
        // that table is what says "alone" here.
        if s.runtime.node().me(workspace_id).is_none() {
            return Role::Alone;
        }
        // The workspace's ledger, as this server's node knows it. One
        // call answers both who this host is and who the primary is; a
        // failed read falls back to the runtime's in-memory elected
        // roles, so a corrupt ledger demotes nobody silently (#437 I2).
        let ledger = s.runtime.peers(workspace_id);
        let (peers, primary_id) = match &ledger {
            Ok(p) => (
                p.peers
                    .iter()
                    .map(|d| Device {
                        id: d.device_id,
                        name: d.name.clone(),
                    })
                    .collect::<Vec<_>>(),
                p.roles_for(workspace_id).and_then(|r| r.primary),
            ),
            Err(e) => {
                Self::warn_ledger_failure(s, &format!("{e:#}"));
                // No retry: an empty peer list cannot name a primary
                // anyway, and the in-memory fallback below is the
                // recovery the comment promises.
                (Vec::new(), None)
            }
        };
        let me = s
            .runtime
            .this_device(workspace_id)
            .and_then(|id| peers.iter().find(|d| d.id == id).cloned());
        let primary = match primary_id {
            Some(id) => me.as_ref().is_some_and(|m| m.id == id),
            // The ledger read failed: fall back to the runtime's
            // in-memory election, which is what runs_background used.
            None if ledger.is_err() => s.runtime.is_primary(workspace_id),
            None => false,
        };
        let primary_device = primary_id.and_then(|id| peers.iter().find(|d| d.id == id).cloned());
        Role::Member {
            me,
            primary,
            primary_device,
            peers,
        }
    }

    /// Whether this host runs the work that must happen once and has no
    /// delivery target: alone, the workspace's `placement.background_device`, or —
    /// when that is unset — the primary device.
    pub async fn runs_background(&self) -> bool {
        let role = self.role().await;
        let device = self.background_device();
        self.warn_unplaced(device.as_deref(), &role);
        runs_background_task(device.as_deref(), &role)
    }

    /// Log an unresolvable workspace sync id once per distinct cause.
    ///
    /// [`Placement::role`] runs on every autonomous tick, every heartbeat check
    /// and every claim-keeper pass, so an unlogged failure would be silent and
    /// an unguarded one would repeat the same line forever.
    ///
    /// The guard is never re-armed by a later success: it remembers the last
    /// cause logged, so a cause that returns after a working tick is not
    /// logged again, and an A-B-A cycle logs twice, not three times. That is
    /// deliberate — the point is to stop a *standing* failure repeating, not to
    /// count occurrences.
    fn warn_sync_id_failure(s: &Synced, cause: &str) {
        let Ok(mut warned) = s.warned_sync_id.lock() else {
            return;
        };
        if warned.as_deref() != Some(cause) {
            warn!("placement: cannot resolve the workspace sync id: {cause}");
            *warned = Some(cause.to_owned());
        }
    }

    /// Log a device-ledger read failure once per distinct cause.
    ///
    /// The same reasoning as [`Placement::warn_sync_id_failure`], including its
    /// no-re-arm semantics: `role` runs on every autonomous tick, every
    /// heartbeat check and every claim-keeper pass, so a corrupt or unreadable
    /// ledger would otherwise repeat this line forever. The fallback below it —
    /// an empty peer list, then the runtime's in-memory election — is the
    /// recovery, so nothing is lost by staying quiet between distinct causes.
    fn warn_ledger_failure(s: &Synced, cause: &str) {
        let Ok(mut warned) = s.warned_ledger.lock() else {
            return;
        };
        if warned.as_deref() != Some(cause) {
            warn!("placement: cannot read the device ledger: {cause}");
            *warned = Some(cause.to_owned());
        }
    }

    /// On the primary, warn once per value when `placement.background_device` names
    /// no device of the workspace: no host runs the background work then.
    pub fn warn_unplaced(&self, device: Option<&str>, role: &Role) {
        let Role::Member {
            primary: true,
            peers,
            ..
        } = role
        else {
            return;
        };
        let Ok(mut warned) = self.warned_device.lock() else {
            return;
        };
        match device {
            Some(sel) if !peers.is_empty() && !peers.iter().any(|p| p.is(sel)) => {
                if warned.as_deref() != Some(sel) {
                    warn!(
                        "placement: placement.background_device '{sel}' is not a device of this workspace; \
                         no host runs the background work"
                    );
                    *warned = Some(sel.to_owned());
                }
            }
            _ => *warned = None,
        }
    }
}

/// `placement.background_device` from the workspace config under `root`, if set.
///
/// A missing or malformed file is no device: the startup load already
/// warns about a malformed one, and every host falls back to the primary
/// alike.
pub fn background_device(root: &Path) -> Option<String> {
    let text = std::fs::read_to_string(crate::config::workspace_config_path(root)).ok()?;
    let doc: toml::Value = toml::from_str(&text).ok()?;
    let device = doc
        .get("placement")?
        .get("background_device")?
        .as_str()?
        .trim();
    (!device.is_empty()).then(|| device.to_owned())
}

/// Whether this host runs background work placed on `device` — an
/// autonomous task's `device:`, else the workspace's `placement.background_device` —
/// given its `role`.
///
/// Work placed on a device runs on that device, primary or not: the tools
/// and channels it needs may be set up on that host only. While that
/// device is down, nobody runs it. Work placed nowhere runs on the
/// primary. A host whose own device is not known yet runs no placed
/// work, since it cannot tell whether the work is its own.
pub fn runs_background_task(device: Option<&str>, role: &Role) -> bool {
    match (role, device) {
        (Role::Alone, _) => true,
        (Role::Member { primary, .. }, None) => *primary,
        (Role::Member { me, .. }, Some(selector)) => me.as_ref().is_some_and(|m| m.is(selector)),
    }
}

// ---------------------------------------------------------------------------
// Heartbeats
// ---------------------------------------------------------------------------

/// Where a heartbeat says it goes.
#[derive(Clone, Debug, Default)]
pub struct HeartbeatTarget {
    /// `device:` — the device that runs it, by name or id.
    pub device: Option<String>,
    /// `room_id:` — the chat room it is delivered to.
    pub room_id: Option<String>,
    /// `voice.device_id:` — the satellite it is spoken on.
    pub voice: Option<String>,
}

/// What this host knows when a heartbeat fires.
pub struct HostView<'a> {
    pub role: &'a Role,
    /// The rooms this host's channels serve (`seed_routing_from_config`).
    pub local_rooms: &'a HashMap<String, String>,
    /// Whether one of this host's channels has an empty `rooms` map and
    /// listens everywhere it can see.
    pub local_catch_all: bool,
    /// The room a heartbeat with no target goes to on this host.
    pub default_room: Option<&'a str>,
    /// Every claim file, this host's own included.
    pub claims: &'a [Claim],
    /// Whether the heartbeat's voice satellite is subscribed to this host.
    pub voice_here: bool,
    /// The workspace's `placement.background_device`: where a heartbeat with no
    /// target runs, in place of the primary.
    pub background_device: Option<&'a str>,
}

/// Who runs a heartbeat.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Runner {
    /// This host.
    Here,
    /// Another host does; nothing to do here.
    Elsewhere,
    /// No host can. Reported by the primary only, so it is said once.
    Nobody(String),
}

/// The one host that runs `target` (design §5.2).
///
/// | target | runner |
/// |---|---|
/// | `device:` | that device |
/// | `room_id:` | the host that serves the room |
/// | `voice:` only | the host the satellite is subscribed to |
/// | none | the workspace's `placement.background_device`, else the primary, delivering to its default room |
///
/// With both `room_id` and `voice`, the room's host runs it, and its voice
/// fallback stays inside that host: whether the satellite is subscribed to
/// another host is not visible from here, and falling back across hosts
/// could deliver twice.
pub fn heartbeat_runner(target: &HeartbeatTarget, view: &HostView<'_>) -> Runner {
    let Role::Member {
        me, primary, peers, ..
    } = view.role
    else {
        return Runner::Here;
    };
    let primary = *primary;
    if let Some(selector) = &target.device {
        return match me {
            Some(me) if me.is(selector) => Runner::Here,
            Some(_) => Runner::Elsewhere,
            // Who this host is is not known yet; the primary says so.
            None => quiet_unless(primary, "this host's device is not known yet"),
        };
    }
    if let Some(room) = &target.room_id {
        if view.local_rooms.contains_key(room) {
            return Runner::Here;
        }
        let served_elsewhere = view.claims.iter().any(|c| {
            me.as_ref().is_none_or(|m| m.id != c.device_id)
                && peers.iter().any(|p| p.id == c.device_id)
                && c.serves(room)
        });
        return if served_elsewhere {
            Runner::Elsewhere
        } else if view.local_catch_all {
            // No host lists the room, and this one listens everywhere.
            Runner::Here
        } else {
            quiet_unless(primary, &format!("no host serves room {room}"))
        };
    }
    if target.voice.is_some() {
        return if view.voice_here {
            Runner::Here
        } else {
            Runner::Elsewhere
        };
    }
    // No target: the background device runs it, else the primary. Who
    // reports that it cannot is the same host — it is the one that knows.
    let (here, which) = match view.background_device {
        Some(selector) => match me {
            Some(me) => (me.is(selector), "the background device"),
            None => return quiet_unless(primary, "this host's device is not known yet"),
        },
        None => (primary, "the primary device"),
    };
    if !here {
        return Runner::Elsewhere;
    }
    match view.default_room {
        Some(_) => Runner::Here,
        None => Runner::Nobody(format!(
            "it names no target, and {which} has no chat channel; give it a \
             `room_id:` or a `device:`"
        )),
    }
}

fn quiet_unless(primary: bool, why: &str) -> Runner {
    if primary {
        Runner::Nobody(why.to_owned())
    } else {
        Runner::Elsewhere
    }
}

// ---------------------------------------------------------------------------
// Claim files
// ---------------------------------------------------------------------------

/// One host's claim: the chat channels it serves. No credentials.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Claim {
    pub device_id: GrainId,
    pub device_name: String,
    #[serde(default, rename = "channel")]
    pub channels: Vec<ClaimedChannel>,
}

impl Claim {
    pub fn serves(&self, room: &str) -> bool {
        self.channels
            .iter()
            .any(|c| c.rooms.iter().any(|r| r == room))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaimedChannel {
    /// `matrix`, `discord`, or `telegram`.
    pub kind: String,
    /// Which account: the Matrix user id, or a fingerprint of the Discord
    /// or Telegram bot token (the token itself never leaves this host's config).
    pub account: String,
    pub rooms: Vec<String>,
}

/// The channels this host's config serves.
pub fn local_channels(config: &crate::config::Config) -> Vec<ClaimedChannel> {
    let mut out = Vec::new();
    if let Some(m) = &config.matrix {
        out.push(ClaimedChannel {
            kind: "matrix".to_owned(),
            account: m.user_id.clone(),
            rooms: m.rooms.iter().map(|r| r.room_id.clone()).collect(),
        });
    }
    if let Some(d) = &config.discord {
        out.push(ClaimedChannel {
            kind: "discord".to_owned(),
            account: token_fingerprint(&d.bot_token),
            rooms: d.rooms.iter().map(|r| r.room_id.clone()).collect(),
        });
    }
    if let Some(t) = &config.telegram {
        out.push(ClaimedChannel {
            kind: "telegram".to_owned(),
            account: token_fingerprint(&t.bot_token),
            rooms: t.rooms.iter().map(|r| r.room_id.clone()).collect(),
        });
    }
    out
}

/// A short, one-way name for a bot token: enough to notice the same bot on
/// two hosts, useless for anything else.
fn token_fingerprint(token: &str) -> String {
    let digest = Sha256::digest(token.as_bytes());
    let hex: String = digest.iter().take(8).map(|b| format!("{b:02x}")).collect();
    format!("bot-sha256:{hex}")
}

const CLAIM_HEADER: &str = "\
# Written by sapphire-agent: the chat channels this host serves, so the other
# hosts of the workspace know where a heartbeat for one of these rooms runs.
# Holds no credentials. Rewritten whenever this host's channels change.
";

fn claim_path(root: &Path, device: GrainId) -> PathBuf {
    root.join(CLAIMS_DIR).join(format!("{device}.toml"))
}

/// Every readable claim file under `root`.
pub fn read_claims(root: &Path) -> Vec<Claim> {
    let Ok(rd) = std::fs::read_dir(root.join(CLAIMS_DIR)) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in rd.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("toml") {
            continue;
        }
        match std::fs::read_to_string(&path)
            .map_err(anyhow::Error::from)
            .and_then(|t| toml::from_str::<Claim>(&t).map_err(anyhow::Error::from))
        {
            Ok(claim) => out.push(claim),
            Err(e) => warn!("Skipping unreadable host claim {}: {e:#}", path.display()),
        }
    }
    out
}

/// Write (or remove, when it serves nothing) this host's claim. Returns
/// whether the file changed, so a caller rewriting on a timer touches the
/// synced workspace only when something did.
pub fn publish_claim(
    root: &Path,
    me: &Device,
    channels: &[ClaimedChannel],
) -> anyhow::Result<bool> {
    let path = claim_path(root, me.id);
    if channels.is_empty() {
        return match std::fs::remove_file(&path) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e.into()),
        };
    }
    let claim = Claim {
        device_id: me.id,
        device_name: me.name.clone(),
        channels: channels.to_vec(),
    };
    let body = format!("{CLAIM_HEADER}{}", toml::to_string_pretty(&claim)?);
    if std::fs::read_to_string(&path).ok().as_deref() == Some(body.as_str()) {
        return Ok(false);
    }
    std::fs::create_dir_all(path.parent().expect("a claim has a directory"))?;
    let tmp = path.with_extension("toml.tmp");
    std::fs::write(&tmp, &body)?;
    std::fs::rename(&tmp, &path)?;
    Ok(true)
}

/// Accounts this host serves that another live host claims too: the same
/// bot on two hosts, which answers every message twice.
pub fn shared_accounts<'a>(
    me: &Device,
    mine: &'a [ClaimedChannel],
    claims: &'a [Claim],
    peers: &[Device],
) -> Vec<(&'a ClaimedChannel, &'a Claim)> {
    let mut out = Vec::new();
    for channel in mine {
        for claim in claims {
            if claim.device_id == me.id || !peers.iter().any(|p| p.id == claim.device_id) {
                continue;
            }
            if claim
                .channels
                .iter()
                .any(|c| c.kind == channel.kind && c.account == channel.account)
            {
                out.push((channel, claim));
            }
        }
    }
    out
}

/// Keep this host's claim current, and warn once about a shared account.
///
/// Runs every 30 seconds: the role is only known once the node has joined,
/// and sync can be enabled after the agent starts.
pub fn spawn_claim_keeper(
    placement: Arc<Placement>,
    root: PathBuf,
    channels: Vec<ClaimedChannel>,
    shutdown: tokio_util::sync::CancellationToken,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut warned = false;
        loop {
            if let Role::Member {
                me: Some(me),
                peers,
                ..
            } = placement.role().await
            {
                if let Err(e) = publish_claim(&root, &me, &channels) {
                    warn!("could not write this host's channel claim: {e:#}");
                }
                let claims = read_claims(&root);
                let shared = shared_accounts(&me, &channels, &claims, &peers);
                if !shared.is_empty() && !warned {
                    for (channel, other) in shared {
                        warn!(
                            "the {} account {} is also configured on the device '{}': both \
                             hosts will answer every message. Keep the credentials on one host.",
                            channel.kind, channel.account, other.device_name
                        );
                    }
                    warned = true;
                }
            }
            tokio::select! {
                () = shutdown.cancelled() => return,
                () = tokio::time::sleep(std::time::Duration::from_secs(30)) => {}
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dev(name: &str) -> Device {
        Device {
            id: GrainId::random(),
            name: name.to_owned(),
        }
    }

    /// A task pinned by `device:` runs on that device whether or not it
    /// is the primary, and nowhere else; an unpinned one on the primary.
    #[test]
    fn a_pinned_background_task_runs_on_its_device_only() {
        let desk = dev("desk");
        let laptop = dev("laptop");
        let member = |me: Option<&Device>, primary: bool| Role::Member {
            me: me.cloned(),
            primary,
            primary_device: None,
            peers: vec![desk.clone(), laptop.clone()],
        };
        let secondary = member(Some(&desk), false);
        let primary = member(Some(&laptop), true);
        let id = desk.id.to_string();

        assert!(runs_background_task(Some("desk"), &secondary));
        assert!(runs_background_task(Some(&id), &secondary), "by id too");
        assert!(!runs_background_task(None, &secondary));
        assert!(!runs_background_task(Some("desk"), &primary));
        assert!(runs_background_task(None, &primary));
        assert!(!runs_background_task(Some("desk"), &member(None, true)));
        assert!(runs_background_task(Some("desk"), &Role::Alone));
        assert!(runs_background_task(None, &Role::Alone));
    }

    fn claim(d: &Device, rooms: &[&str]) -> Claim {
        Claim {
            device_id: d.id,
            device_name: d.name.clone(),
            channels: vec![ClaimedChannel {
                kind: "matrix".into(),
                account: format!("@{}:example.org", d.name),
                rooms: rooms.iter().map(|r| (*r).to_owned()).collect(),
            }],
        }
    }

    /// Two hosts: `desk` (primary, serves `!desk`) and `laptop` (serves
    /// `!lap`, and is where the satellite is subscribed). Every target must
    /// be run by exactly one of them.
    struct World {
        desk: Device,
        laptop: Device,
        claims: Vec<Claim>,
    }

    impl World {
        fn new() -> World {
            let desk = dev("desk");
            let laptop = dev("laptop");
            let claims = vec![claim(&desk, &["!desk"]), claim(&laptop, &["!lap"])];
            World {
                desk,
                laptop,
                claims,
            }
        }

        fn runners(&self, target: &HeartbeatTarget) -> Vec<(String, Runner)> {
            self.runners_with(target, None)
        }

        fn runners_with(
            &self,
            target: &HeartbeatTarget,
            background_device: Option<&str>,
        ) -> Vec<(String, Runner)> {
            let peers = vec![self.desk.clone(), self.laptop.clone()];
            [
                (&self.desk, true, "!desk", false),
                (&self.laptop, false, "!lap", true),
            ]
            .into_iter()
            .map(|(me, primary, room, voice_here)| {
                let role = Role::Member {
                    me: Some(me.clone()),
                    primary,
                    primary_device: None,
                    peers: peers.clone(),
                };
                let local: HashMap<String, String> =
                    [(room.to_owned(), "matrix".to_owned())].into();
                let view = HostView {
                    role: &role,
                    local_rooms: &local,
                    local_catch_all: false,
                    default_room: Some(room),
                    claims: &self.claims,
                    voice_here,
                    background_device,
                };
                (me.name.clone(), heartbeat_runner(target, &view))
            })
            .collect()
        }

        fn the_one_runner(&self, target: &HeartbeatTarget) -> String {
            let here: Vec<String> = self
                .runners(target)
                .into_iter()
                .filter(|(_, r)| *r == Runner::Here)
                .map(|(n, _)| n)
                .collect();
            assert_eq!(here.len(), 1, "exactly one host runs {target:?}: {here:?}");
            here.into_iter().next().unwrap()
        }
    }

    #[test]
    fn a_named_device_runs_it() {
        let w = World::new();
        let t = HeartbeatTarget {
            device: Some("laptop".into()),
            room_id: Some("!desk".into()),
            ..Default::default()
        };
        assert_eq!(w.the_one_runner(&t), "laptop", "device wins over room");
        let by_id = HeartbeatTarget {
            device: Some(w.desk.id.to_string()),
            ..Default::default()
        };
        assert_eq!(w.the_one_runner(&by_id), "desk");
    }

    #[test]
    fn the_rooms_host_runs_it() {
        let w = World::new();
        for (room, host) in [("!desk", "desk"), ("!lap", "laptop")] {
            let t = HeartbeatTarget {
                room_id: Some(room.into()),
                ..Default::default()
            };
            assert_eq!(w.the_one_runner(&t), host);
        }
    }

    #[test]
    fn with_a_room_and_a_voice_the_rooms_host_runs_it() {
        // The satellite is subscribed to the laptop, but the room is the
        // desk's: the desk runs it and falls back inside itself.
        let w = World::new();
        let t = HeartbeatTarget {
            room_id: Some("!desk".into()),
            voice: Some("sat".into()),
            ..Default::default()
        };
        assert_eq!(w.the_one_runner(&t), "desk");
    }

    #[test]
    fn a_voice_only_heartbeat_runs_where_the_satellite_is() {
        let w = World::new();
        let t = HeartbeatTarget {
            voice: Some("sat".into()),
            ..Default::default()
        };
        assert_eq!(w.the_one_runner(&t), "laptop");
    }

    #[test]
    fn a_heartbeat_with_no_target_runs_on_the_primary() {
        let w = World::new();
        assert_eq!(w.the_one_runner(&HeartbeatTarget::default()), "desk");
    }

    /// With `placement.background_device` set, a heartbeat with no target
    /// runs there instead of on the primary; a target still wins.
    #[test]
    fn a_heartbeat_with_no_target_runs_on_the_background_device() {
        let w = World::new();
        let here = |t: &HeartbeatTarget| -> Vec<String> {
            w.runners_with(t, Some("laptop"))
                .into_iter()
                .filter(|(_, r)| *r == Runner::Here)
                .map(|(n, _)| n)
                .collect()
        };
        assert_eq!(here(&HeartbeatTarget::default()), vec!["laptop"]);
        let room = HeartbeatTarget {
            room_id: Some("!desk".into()),
            ..Default::default()
        };
        assert_eq!(here(&room), vec!["desk"], "a target still wins");
        // A device that is no host runs it nowhere; nobody else steps in.
        assert!(
            w.runners_with(&HeartbeatTarget::default(), Some("gone"))
                .iter()
                .all(|(_, r)| *r == Runner::Elsewhere)
        );
    }

    /// `placement.background_device` comes from the workspace config file.
    #[test]
    fn the_background_device_is_read_from_the_workspace_config() {
        let d = tempfile::tempdir().unwrap();
        assert_eq!(background_device(d.path()), None, "no file");
        let path = crate::config::workspace_config_path(d.path());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "[placement]\nbackground_device = \"spph12\"\n").unwrap();
        assert_eq!(background_device(d.path()).as_deref(), Some("spph12"));
        std::fs::write(&path, "[placement]\nbackground_device = \"  \"\n").unwrap();
        assert_eq!(background_device(d.path()), None, "blank is unset");
        std::fs::write(&path, "[placement\n").unwrap();
        assert_eq!(background_device(d.path()), None, "malformed is unset");
    }

    /// The background device runs background work though it is not the
    /// primary, and the primary then does not.
    #[tokio::test]
    async fn runs_background_follows_the_background_device() {
        let desk = dev("desk");
        let laptop = dev("laptop");
        let role = |me: &Device, primary: bool| Role::Member {
            me: Some(me.clone()),
            primary,
            primary_device: None,
            peers: vec![desk.clone(), laptop.clone()],
        };
        let on = |r: Role| Placement::for_test_background(r, "laptop");
        assert!(on(role(&laptop, false)).runs_background().await);
        assert!(!on(role(&desk, true)).runs_background().await);
        assert!(
            Placement::for_test_role(role(&desk, true))
                .runs_background()
                .await
        );
    }

    #[test]
    fn a_room_nobody_serves_is_reported_once_by_the_primary() {
        let w = World::new();
        let t = HeartbeatTarget {
            room_id: Some("!gone".into()),
            ..Default::default()
        };
        let runners = w.runners(&t);
        assert!(matches!(runners[0].1, Runner::Nobody(_)), "{runners:?}");
        assert_eq!(runners[1].1, Runner::Elsewhere);
    }

    #[test]
    fn a_retired_hosts_claim_does_not_count() {
        let mut w = World::new();
        let gone = dev("gone");
        w.claims.push(claim(&gone, &["!old"]));
        let t = HeartbeatTarget {
            room_id: Some("!old".into()),
            ..Default::default()
        };
        // `gone` is not among the live peers, so nobody serves `!old`.
        assert!(matches!(w.runners(&t)[0].1, Runner::Nobody(_)));
    }

    #[test]
    fn a_catch_all_channel_takes_rooms_no_host_lists() {
        let w = World::new();
        let peers = vec![w.desk.clone(), w.laptop.clone()];
        let role = Role::Member {
            me: Some(w.laptop.clone()),
            primary: false,
            primary_device: None,
            peers,
        };
        let local = HashMap::new();
        let view = HostView {
            role: &role,
            local_rooms: &local,
            local_catch_all: true,
            default_room: None,
            claims: &w.claims,
            voice_here: false,
            background_device: None,
        };
        let unlisted = HeartbeatTarget {
            room_id: Some("98765".into()),
            ..Default::default()
        };
        assert_eq!(heartbeat_runner(&unlisted, &view), Runner::Here);
        let desks = HeartbeatTarget {
            room_id: Some("!desk".into()),
            ..Default::default()
        };
        assert_eq!(
            heartbeat_runner(&desks, &view),
            Runner::Elsewhere,
            "an explicit claim wins"
        );
    }

    #[test]
    fn alone_runs_everything() {
        let local = HashMap::new();
        let view = HostView {
            role: &Role::Alone,
            local_rooms: &local,
            local_catch_all: false,
            default_room: None,
            claims: &[],
            voice_here: false,
            background_device: None,
        };
        for t in [
            HeartbeatTarget::default(),
            HeartbeatTarget {
                room_id: Some("!x".into()),
                ..Default::default()
            },
            HeartbeatTarget {
                device: Some("elsewhere".into()),
                ..Default::default()
            },
        ] {
            assert_eq!(heartbeat_runner(&t, &view), Runner::Here);
        }
    }

    #[test]
    fn a_claim_round_trips_and_holds_no_token() {
        let tmp = tempfile::tempdir().unwrap();
        let me = dev("desk");
        let config = crate::config::Config::parse_for_test(
            "[discord]\nbot_token = \"SECRET-DISCORD-TOKEN\"\n[[discord.rooms]]\nroom_id = \"123\"\n\
             [telegram]\nbot_token = \"SECRET-TELEGRAM-TOKEN\"\n[[telegram.rooms]]\nroom_id = \"-1001:42\"\n\
             [matrix]\nhomeserver = \"h\"\naccess_token = \"SECRET-MATRIX-TOKEN\"\n\
             user_id = \"@b:x\"\ndevice_id = \"d\"\n[[matrix.rooms]]\nroom_id = \"!a:x\"\n",
        );
        let channels = local_channels(&config);

        assert!(publish_claim(tmp.path(), &me, &channels).unwrap());
        assert!(
            !publish_claim(tmp.path(), &me, &channels).unwrap(),
            "unchanged"
        );

        let raw = std::fs::read_to_string(claim_path(tmp.path(), me.id)).unwrap();
        assert!(!raw.contains("SECRET-"), "{raw}");
        let claims = read_claims(tmp.path());
        assert_eq!(claims.len(), 1);
        assert!(claims[0].serves("123"));
        assert!(claims[0].serves("-1001:42"));
        assert!(claims[0].serves("!a:x"));
        assert!(!claims[0].serves("-1001:43"));

        assert!(publish_claim(tmp.path(), &me, &[]).unwrap(), "removed");
        assert!(read_claims(tmp.path()).is_empty());
    }

    /// The test seam answers with the role it was built with, and does not
    /// need a sync runtime to do it.
    #[tokio::test]
    async fn for_test_role_answers_with_the_role_it_was_given() {
        let me = dev("laptop");
        let desk = dev("desk");
        let p = Placement::for_test_role(Role::Member {
            me: Some(me.clone()),
            primary: false,
            primary_device: Some(desk.clone()),
            peers: vec![me.clone(), desk.clone()],
        });
        assert_eq!(
            p.role().await,
            Role::Member {
                me: Some(me.clone()),
                primary: false,
                primary_device: Some(desk.clone()),
                peers: vec![me, desk],
            },
            "the role comes back as given"
        );
        assert!(!p.runs_background().await, "a secondary runs no background");
        assert!(
            Placement::for_test_role(Role::Alone)
                .runs_background()
                .await,
            "an unsynced host runs everything"
        );
    }

    #[test]
    fn the_same_account_on_two_live_hosts_is_found() {
        let me = dev("desk");
        let other = dev("laptop");
        let mine = claim(&me, &["!a"]).channels;
        let mut theirs = claim(&other, &["!b"]);
        theirs.channels[0].account = mine[0].account.clone();
        let claims = vec![claim(&me, &["!a"]), theirs];

        let peers = vec![me.clone(), other.clone()];
        assert_eq!(shared_accounts(&me, &mine, &claims, &peers).len(), 1);
        // A retired host's leftover claim is not a conflict.
        assert!(shared_accounts(&me, &mine, &claims, std::slice::from_ref(&me)).is_empty());
    }

    // ── role() against a real SyncRuntime (#479) ────────────────────────────
    //
    // `role()` used to make two ledger reads per call: `status()` reads the
    // device ledger inside, and then `peers()` read it again. It now reads it
    // once, and [`a_ledger_is_read_once_per_role_call`] counts it. The other
    // tests here pin the *answers* that single read gives — the role of an
    // unsynced host, the role of a synced host that is its own only device,
    // and the peers list such a host sees.

    /// A [`std::io::Write`] that records what was written into `sink`.
    struct LogSink(
        std::io::Cursor<Vec<u8>>,
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    );

    impl std::io::Write for LogSink {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.write(buf)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            self.0.flush()
        }
    }

    impl Drop for LogSink {
        fn drop(&mut self) {
            self.1
                .lock()
                .unwrap()
                .push(String::from_utf8_lossy(self.0.get_ref()).into_owned());
        }
    }

    /// Run `f` with a subscriber that records every event's message, and hand
    /// back the messages it saw. The dedup tests below are about *how often*
    /// a line is logged, which only a subscriber can say.
    async fn collect_warns<F>(f: F) -> Vec<String>
    where
        F: std::future::Future<Output = ()>,
    {
        let sink = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let make_writer = {
            let sink = std::sync::Arc::clone(&sink);
            move || {
                LogSink(
                    std::io::Cursor::new(Vec::new()),
                    std::sync::Arc::clone(&sink),
                )
            }
        };
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::WARN)
            .with_ansi(false)
            .with_writer(make_writer)
            .finish();
        // The guard has to outlive `f`: a writer is dropped when the event
        // ends, and that drop is what moves the line into `sink`.
        let _guard = tracing::subscriber::set_default(subscriber);
        f.await;
        let logs = std::mem::take(&mut *sink.lock().unwrap());
        std::mem::drop(_guard);
        logs
    }

    /// How many captured warnings contain `needle`.
    fn warn_count(warnings: &[String], needle: &str) -> usize {
        warnings.iter().filter(|l| l.contains(needle)).count()
    }

    /// A scratch tree with the context's directories pointed into it, and a
    /// workspace root in it.
    ///
    /// Each world gets its own leaked `AppContext`: `set_cache_dir` and
    /// friends are first-writer-wins (`OnceLock`), so a shared static context
    /// would hand every test after the first a directory it never chose, and
    /// the tests run in parallel. Leaking is the framework's own test idiom
    /// and costs one context per test.
    struct SyncWorld {
        _tmp: tempfile::TempDir,
        root: PathBuf,
        runtime: Arc<SyncRuntime>,
        /// The fixture's own context: the app name the ledger's directory is
        /// derived from, so a test never spells that directory out by hand.
        ctx: &'static sapphire_framework::workspace::AppContext,
    }

    impl SyncWorld {
        /// The workspace's device ledger, `{root}/.{app}/devices/` — the path
        /// `Node::peers` opens, derived from the fixture's context rather than
        /// from a literal app name.
        fn devices_dir(&self) -> PathBuf {
            sapphire_framework::server::sync::node::devices_dir(self.ctx, &self.root)
        }
    }

    fn sync_world() -> SyncWorld {
        let ctx: &'static sapphire_framework::workspace::AppContext = Box::leak(Box::new(
            sapphire_framework::workspace::AppContext::new("sapphire-agent-placement-test"),
        ));
        let tmp = tempfile::tempdir().unwrap();
        ctx.set_cache_dir(tmp.path().join("cache"));
        ctx.set_data_dir(tmp.path().join("data"));
        ctx.set_config_dir(tmp.path().join("config"));
        ctx.init(sapphire_framework::workspace::AppKind::Server);
        let root = tmp.path().join("ws");
        // The runtime mints the sync id under its own context's app name, and
        // `Placement::role` looks it up under the agent's, so the fixture makes
        // both marker dirs and gives the agent's the same identity.
        std::fs::create_dir_all(root.join(format!(".{}", ctx.app_name))).unwrap();
        let agent_marker = root.join(format!(".{}", crate::APP_CTX.app_name));
        std::fs::create_dir_all(&agent_marker).unwrap();
        let id = sapphire_framework::server::sync::sync_id(ctx.app_name, &root).unwrap();
        std::fs::write(agent_marker.join("sync-id"), format!("{id}\n")).unwrap();
        let root = root.canonicalize().unwrap();
        let net = sapphire_framework_net::peer::LoopbackNetwork::new();
        // The node gets a data dir of its own, outside the context's: it
        // writes its invites and availability files there and owns them.
        let node = sapphire_framework::server::Node::new(
            ctx,
            Arc::new(net.transport("role-test")),
            &tmp.path().join("node"),
        );
        let runtime = Arc::new(SyncRuntime::new(ctx, Arc::new(node)));
        SyncWorld {
            _tmp: tmp,
            root,
            runtime,
            ctx,
        }
    }

    #[tokio::test]
    async fn an_unsynced_host_is_alone() {
        let w = sync_world();
        let placement = Placement::synced(Arc::clone(&w.runtime), w.root.clone());
        assert_eq!(placement.role().await, Role::Alone);
        assert!(placement.runs_background().await);
    }

    #[tokio::test]
    async fn a_synced_host_is_a_member_of_its_own_workspace() {
        let w = sync_world();
        let workspace_id = w.runtime.enable(&w.root).await.unwrap();
        let placement = Placement::synced(Arc::clone(&w.runtime), w.root.clone());
        match placement.role().await {
            Role::Member { me, peers, .. } => {
                // The only device in the ledger is this one, and `me` is that
                // device found inside the peers list — not merely a lookup
                // that happened to succeed.
                assert_eq!(peers.len(), 1);
                let mine = w
                    .runtime
                    .this_device(workspace_id)
                    .expect("a record of its own");
                assert_eq!(me.map(|d| d.id), Some(mine));
                assert_eq!(peers.iter().filter(|d| d.id == mine).count(), 1);
            }
            other => panic!("expected Member, got {other:?}"),
        }
    }

    /// A corrupt id file leaves this host alone.
    ///
    /// This pins the *new* path only: the old `status`-based gate answered
    /// `Member` here, taking the id from its in-memory map. It is the one
    /// documented divergence, not a behaviour-preservation test.
    #[tokio::test]
    async fn a_corrupt_sync_id_file_makes_the_host_alone() {
        let w = sync_world();
        let path = w
            .root
            .join(format!(".{}", crate::APP_CTX.app_name))
            .join("sync-id");
        std::fs::write(&path, "not-a-grain-id\n").unwrap();
        let placement = Placement::synced(Arc::clone(&w.runtime), w.root.clone());
        assert_eq!(placement.role().await, Role::Alone);
    }

    /// A missing id file is minted, and the host is still alone.
    ///
    /// Pins the new path only — the old gate answered `Member` without ever
    /// looking at the file — and the `path.exists()` half is new-path-only too.
    #[tokio::test]
    async fn a_missing_sync_id_file_mints_one_and_stays_alone() {
        let w = sync_world();
        let path = w
            .root
            .join(format!(".{}", crate::APP_CTX.app_name))
            .join("sync-id");
        std::fs::remove_file(&path).unwrap();
        let placement = Placement::synced(Arc::clone(&w.runtime), w.root.clone());
        // The minted id is not in the membership table, so the host is alone —
        // and the file now exists for the next tick to read.
        assert_eq!(placement.role().await, Role::Alone);
        assert!(path.exists());
    }

    #[tokio::test]
    async fn disabling_sync_makes_the_host_alone_again() {
        let w = sync_world();
        w.runtime.enable(&w.root).await.unwrap();
        w.runtime.disable(&w.root).await.unwrap();
        let placement = Placement::synced(Arc::clone(&w.runtime), w.root.clone());
        assert_eq!(placement.role().await, Role::Alone);
    }

    /// `role()` reads the ledger on every call, and reads it once (#501, #479).
    ///
    /// The old implementation asked `status()` — which reads the ledger inside —
    /// and then `peers()`, so every autonomous tick, heartbeat check and
    /// claim-keeper pass paid for the same directory twice.
    ///
    /// The instrument is this host's own ledger record, and every call reads
    /// the ledger twice — once with the record gone, once with it put back.
    /// `role()` builds `me` from the directory it reads, so the first read
    /// answers `None` and the second answers `Some`: a cached answer would give
    /// the same one twice, and a single read would give `None` twice, since the
    /// record is only restored between the two. The host stays a `Member`
    /// either way — membership comes from the runtime's table, not the ledger.
    ///
    /// The path comes from the fixture's own context, which is the one whose
    /// ledger `role()` opens through `SyncRuntime`.
    #[tokio::test]
    async fn a_ledger_is_read_once_per_role_call() {
        let w = sync_world();
        let workspace_id = w.runtime.enable(&w.root).await.unwrap();
        let placement = Placement::synced(Arc::clone(&w.runtime), w.root.clone());

        // Warm up outside the count, and pin what a full ledger answers: this
        // host is its own only device.
        match placement.role().await {
            Role::Member { me, peers, .. } => {
                assert_eq!(peers.len(), 1);
                assert_eq!(me.map(|d| d.id), w.runtime.this_device(workspace_id));
            }
            other => panic!("expected Member, got {other:?}"),
        }

        // This host's own record, picked by its file name rather than by being
        // the first entry: a second device in the ledger would otherwise make
        // the test delete someone else's file and fail for the wrong reason.
        let dir = w.devices_dir();
        let own = w
            .runtime
            .this_device(workspace_id)
            .expect("the fixture admitted this host");
        let record = dir.join(format!("{own}.toml"));
        assert!(
            record.is_file(),
            "the fixture's ledger holds this host's record at {}",
            record.display()
        );
        let written = std::fs::read(&record).unwrap();

        /// This host's own record out of the ledger, and `role`'s answer for it.
        async fn role_me(placement: &Placement) -> Option<GrainId> {
            match placement.role().await {
                Role::Member { me, .. } => me.map(|d| d.id),
                other => panic!("expected Member, got {other:?}"),
            }
        }

        for _ in 0..3 {
            std::fs::remove_file(&record).unwrap();
            // First read: the ledger without this host's record, so `me` is
            // gone — the warm-up's answer, which came from a full ledger, is
            // not what this is.
            assert!(
                role_me(&placement).await.is_none(),
                "a cached answer, not a fresh read"
            );
            // Second read, against the restored ledger: a fresh read finds this
            // host again, a stale one would still answer `None`.
            std::fs::write(&record, &written).unwrap();
            assert!(
                role_me(&placement).await.is_some(),
                "the ledger is back, so a fresh read must find this host"
            );
        }
    }

    /// A device-ledger read failure is warned about once, not on every tick.
    ///
    /// `role` runs on every autonomous tick, so an unguarded `warn!` here would
    /// repeat the same line forever on a host with a corrupt ledger — the same
    /// shape the sync-id dedup removed. The ledger is made unreadable by putting
    /// a *file* where `Node::peers` expects its directory: `read_dir` on a
    /// missing directory yields no entries and so no error, while a file there
    /// makes it fail.
    #[tokio::test]
    async fn a_ledger_read_failure_is_warned_about_once() {
        let w = sync_world();
        w.runtime.enable(&w.root).await.unwrap();
        let devices = w.devices_dir();
        std::fs::remove_dir_all(&devices).unwrap();
        std::fs::write(&devices, "not a directory\n").unwrap();
        let placement = Placement::synced(Arc::clone(&w.runtime), w.root.clone());

        let logs = collect_warns(async {
            for _ in 0..3 {
                // The fallback keeps the host a member with an empty peer list,
                // not a silent demotion — so the dedup cannot hide a lost role.
                match placement.role().await {
                    Role::Member { peers, .. } => assert!(peers.is_empty()),
                    other => panic!("expected Member, got {other:?}"),
                }
            }
        })
        .await;
        assert_eq!(
            warn_count(&logs, "cannot read the device ledger"),
            1,
            "expected one warning, got {logs:?}"
        );
    }

    /// A distinct cause after the first is logged again: the dedup is per cause,
    /// so a ledger that changes its mind is not silent.
    ///
    /// It walks A-B, not A-B-A: the guards are not re-armed by a success, so a
    /// cause that returns after a working tick is not logged again. That is the
    /// documented semantics of both guards, not an oversight.
    #[tokio::test]
    async fn a_changed_ledger_failure_is_warned_about_again() {
        let w = sync_world();
        w.runtime.enable(&w.root).await.unwrap();
        let devices = w.devices_dir();
        std::fs::remove_dir_all(&devices).unwrap();
        std::fs::write(&devices, "not a directory\n").unwrap();
        let placement = Placement::synced(Arc::clone(&w.runtime), w.root.clone());

        let logs = collect_warns(async {
            assert!(matches!(placement.role().await, Role::Member { .. }));
            // Restore the ledger, then break it a different way: a bad record
            // inside it, which fails on parsing rather than on the open. The
            // second cause is a new failure and must not be swallowed by the
            // first.
            std::fs::remove_file(&devices).unwrap();
            std::fs::create_dir_all(&devices).unwrap();
            std::fs::write(devices.join("not-a-grain-id.toml"), "name = \"x\"\n").unwrap();
            assert!(matches!(placement.role().await, Role::Member { .. }));
            assert!(matches!(placement.role().await, Role::Member { .. }));
        })
        .await;
        assert_eq!(
            warn_count(&logs, "cannot read the device ledger"),
            2,
            "expected two warnings for two distinct causes, got {logs:?}"
        );
    }

    #[tokio::test]
    async fn a_corrupt_sync_id_is_warned_about_once() {
        let w = sync_world();
        let path = w
            .root
            .join(format!(".{}", crate::APP_CTX.app_name))
            .join("sync-id");
        std::fs::write(&path, "not-a-grain-id\n").unwrap();
        let placement = Placement::synced(Arc::clone(&w.runtime), w.root.clone());

        let logs = collect_warns(async {
            for _ in 0..3 {
                assert_eq!(placement.role().await, Role::Alone);
            }
        })
        .await;
        // `role` runs on every tick, so the same corrupt file must not repeat
        // the line; the count is what the dedup buys.
        assert_eq!(
            warn_count(&logs, "cannot resolve the workspace sync id"),
            1,
            "expected one warning, got {logs:?}"
        );

        // A different cause is a different problem and gets its own line: the
        // marker dir going away is what `sync_id` reports as missing, not the
        // unreadable file above.
        std::fs::remove_dir_all(w.root.join(format!(".{}", crate::APP_CTX.app_name))).unwrap();
        let logs = collect_warns(async {
            assert_eq!(placement.role().await, Role::Alone);
        })
        .await;
        assert_eq!(
            warn_count(&logs, "cannot resolve the workspace sync id"),
            1,
            "a new cause must be logged: {logs:?}"
        );
    }
}
