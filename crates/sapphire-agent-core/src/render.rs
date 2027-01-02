//! What the agent and its `render-worker` process say to each other.
//!
//! The worker draws the avatar in a process of its own, started from the same
//! binary. Commands ([`ToWorker`]) arrive on its stdin and frames and status
//! ([`FromWorker`]) leave on its stdout, each written by [`write_message`]:
//! the length of the JSON and of the payload (`u32`, little-endian), the
//! JSON, then the payload. Only a [`FromWorker::Frame`] has a payload.
//!
//! A client on the same host watches a view the agent opened for it in the
//! same framing: [`ViewEvent`]s over a local socket.

use std::io::{self, Read, Write};

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};

use crate::{AvatarCaps, AvatarConfig};

/// The most JSON one message carries, in bytes.
pub const MAX_JSON: usize = 64 * 1024;
/// The largest payload one message carries, in bytes.
pub const MAX_PAYLOAD: usize = 64 * 1024 * 1024;

/// The longest side of a view a client may open, in pixels.
pub const VIEW_MAX_SIDE: u32 = 2048;

/// How much of the character a view shows.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Framing {
    /// Chest up.
    Face,
    /// The whole body.
    #[default]
    Full,
}

/// Which kind of avatar a view asks for. The aliases are how the desktop's
/// preferences once wrote it.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub enum DisplayMode {
    #[default]
    #[serde(rename = "auto", alias = "Auto")]
    Auto,
    #[serde(rename = "vrm", alias = "Vrm")]
    Vrm,
    /// The puppet when the config has one, else the sprite.
    #[serde(rename = "2d", alias = "Sprite")]
    TwoD,
}

/// What draws the avatar; also the values of `prefer` in `avatar.toml`.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Renderer {
    Vrm,
    Puppet,
    Sprite,
}

/// How a frame's payload is encoded.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FrameFormat {
    Jpeg,
    /// Premultiplied RGBA rows of the frame's `rect`, as an LZ4 block with
    /// its size prepended.
    RgbaLz4,
}

/// One picture one client is watching.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ViewSpec {
    pub width: u32,
    pub height: u32,
    pub framing: Framing,
    pub mode: DisplayMode,
    /// sRGB; `None` is transparent.
    pub background: Option<[u8; 3]>,
    pub max_fps: u32,
    pub format: FrameFormat,
    /// How long an expression stays after the turn that set it, in seconds.
    pub revert_secs: u32,
}

/// The place in a spoken reply that a frame's mouth belongs to.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct AudioTag {
    pub reply: u32,
    pub sample: u64,
}

/// What the conversation is doing, which the character shows.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Mood {
    #[default]
    Neutral,
    Listening,
    Thinking,
}

/// A command to the worker. `view` is a number the agent picks.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ToWorker {
    Open {
        view: u32,
        spec: ViewSpec,
    },
    Update {
        view: u32,
        spec: ViewSpec,
    },
    Close {
        view: u32,
    },
    Expression {
        view: u32,
        name: String,
        intensity: f32,
    },
    Pose {
        view: u32,
        name: String,
    },
    Action {
        view: u32,
        name: String,
    },
    TurnStarted {
        view: u32,
    },
    TurnFinished {
        view: u32,
    },
    /// Back to the neutral expression now.
    Neutral {
        view: u32,
    },
    Mood {
        view: u32,
        mood: Mood,
    },
    /// Open the mouth this far (0 to 1); the next frame carries `tag`.
    Mouth {
        view: u32,
        open: f32,
        tag: AudioTag,
    },
    MouthEnd {
        view: u32,
    },
    /// Look at a point, -1 to 1 on each axis with y up; `None` is ahead.
    Look {
        view: u32,
        at: Option<[f32; 2]>,
    },
    /// The avatar's files changed.
    Reload,
    Ping {
        n: u64,
    },
}

/// What the worker answers.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum FromWorker {
    Ready {
        adapter: String,
    },
    /// Nothing can be drawn on this host; the worker exits after this.
    Unavailable {
        reason: String,
    },
    Loaded {
        view: u32,
        renderer: Renderer,
        caps: AvatarCaps,
    },
    ViewError {
        view: u32,
        reason: String,
    },
    Frame {
        view: u32,
        tag: Option<AudioTag>,
        /// The size of the view the picture was drawn for: its width and
        /// height. The view may have been resized since.
        size: [u32; 2],
        /// Where the picture sits in the view: x, y, width, height.
        rect: [u32; 4],
        format: FrameFormat,
    },
    Pong {
        n: u64,
    },
}

/// What a client reads from the socket of a view it opened. A
/// [`ViewEvent::Frame`]'s picture is the payload.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ViewEvent {
    Loading,
    Loaded {
        renderer: Renderer,
        caps: AvatarCaps,
        /// Why the picture is still the old one after the avatar changed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        problem: Option<String>,
    },
    Unavailable {
        reason: String,
    },
    /// As in [`FromWorker::Frame`].
    Frame {
        size: [u32; 2],
        rect: [u32; 4],
        format: FrameFormat,
    },
}

/// The answer to [`crate::AVATAR_VIEW_OPEN`]: connect to `endpoint` and send
/// `token` as the first message.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ViewOpened {
    pub view_id: String,
    pub endpoint: String,
    pub token: String,
}

/// The params of [`crate::AVATAR_VIEW_UPDATE`]; what is absent stays.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ViewUpdate {
    pub view_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spec: Option<ViewSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub look: Option<Look>,
}

/// Where the character looks.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Look {
    Ahead,
    /// A point, -1 to 1 on each axis with y up.
    At([f32; 2]),
}

/// The renderer a view gets from what the avatar has.
pub fn choose(config: &AvatarConfig, mode: DisplayMode) -> Option<Renderer> {
    let has = |renderer: &Renderer| match renderer {
        Renderer::Vrm => config.vrm.is_some(),
        Renderer::Puppet => config.puppet.is_some(),
        Renderer::Sprite => config.sprite.is_some(),
    };
    let first = |of: &[Renderer]| of.iter().copied().find(has);
    match mode {
        DisplayMode::Auto => config
            .prefer
            .filter(has)
            .or_else(|| first(&[Renderer::Vrm, Renderer::Puppet, Renderer::Sprite])),
        DisplayMode::Vrm => first(&[Renderer::Vrm]),
        DisplayMode::TwoD => first(&[Renderer::Puppet, Renderer::Sprite]),
    }
}

fn too_large(what: &str, len: usize) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("a message's {what} of {len} bytes is too large"),
    )
}

fn check_lengths(json: usize, payload: usize) -> io::Result<()> {
    if json > MAX_JSON {
        return Err(too_large("JSON", json));
    }
    if payload > MAX_PAYLOAD {
        return Err(too_large("payload", payload));
    }
    Ok(())
}

/// Everything of a message before its payload.
fn head<T: Serialize>(msg: &T, payload: &[u8]) -> io::Result<Vec<u8>> {
    let json = serde_json::to_vec(msg)?;
    check_lengths(json.len(), payload.len())?;
    let mut head = Vec::with_capacity(8 + json.len());
    head.extend((json.len() as u32).to_le_bytes());
    head.extend((payload.len() as u32).to_le_bytes());
    head.extend(json);
    Ok(head)
}

/// The lengths of the JSON and the payload.
fn lengths(header: [u8; 8]) -> io::Result<(usize, usize)> {
    let len = |at: usize| u32::from_le_bytes(header[at..at + 4].try_into().unwrap()) as usize;
    check_lengths(len(0), len(4))?;
    Ok((len(0), len(4)))
}

/// Write one message. It is not flushed.
pub fn write_message<T: Serialize>(w: &mut impl Write, msg: &T, payload: &[u8]) -> io::Result<()> {
    w.write_all(&head(msg, payload)?)?;
    w.write_all(payload)
}

/// [`write_message`] to an async stream. Dropping it half way leaves part of
/// the message written.
pub async fn write_message_async<T: Serialize>(
    w: &mut (impl AsyncWrite + Unpin),
    msg: &T,
    payload: &[u8],
) -> io::Result<()> {
    let head = head(msg, payload)?;
    w.write_all(&head).await?;
    w.write_all(payload).await
}

/// [`read_message`] from an async stream. Dropping it half way loses what was
/// read of the message.
pub async fn read_message_async<T: DeserializeOwned>(
    r: &mut (impl AsyncRead + Unpin),
) -> io::Result<Option<(T, Vec<u8>)>> {
    let mut header = [0; 8];
    let got = r.read(&mut header).await?;
    if got == 0 {
        return Ok(None);
    }
    r.read_exact(&mut header[got..]).await?;
    let (json_len, payload_len) = lengths(header)?;
    let mut json = vec![0; json_len];
    r.read_exact(&mut json).await?;
    let mut payload = vec![0; payload_len];
    r.read_exact(&mut payload).await?;
    Ok(Some((serde_json::from_slice(&json)?, payload)))
}

/// Read one message, or `None` when the stream ends between messages.
pub fn read_message<T: DeserializeOwned>(r: &mut impl Read) -> io::Result<Option<(T, Vec<u8>)>> {
    let mut header = [0; 8];
    let got = loop {
        match r.read(&mut header) {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            other => break other?,
        }
    };
    if got == 0 {
        return Ok(None);
    }
    r.read_exact(&mut header[got..])?;
    let (json_len, payload_len) = lengths(header)?;
    let mut json = vec![0; json_len];
    r.read_exact(&mut json)?;
    let mut payload = vec![0; payload_len];
    r.read_exact(&mut payload)?;
    Ok(Some((serde_json::from_slice(&json)?, payload)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame() -> FromWorker {
        FromWorker::Frame {
            view: 3,
            tag: Some(AudioTag {
                reply: 7,
                sample: 48_000,
            }),
            rect: [10, 20, 320, 240],
            size: [640, 480],
            format: FrameFormat::Jpeg,
        }
    }

    #[tokio::test]
    async fn async_and_sync_messages_are_the_same_bytes() {
        let mut sync = Vec::new();
        write_message(&mut sync, &frame(), &[1, 2, 3]).unwrap();
        write_message(&mut sync, &FromWorker::Pong { n: 9 }, &[]).unwrap();
        let mut wire = Vec::new();
        write_message_async(&mut wire, &frame(), &[1, 2, 3])
            .await
            .unwrap();
        write_message_async(&mut wire, &FromWorker::Pong { n: 9 }, &[])
            .await
            .unwrap();
        assert_eq!(wire, sync);
        let mut r = wire.as_slice();
        assert_eq!(
            read_message_async::<FromWorker>(&mut r).await.unwrap(),
            Some((frame(), vec![1, 2, 3]))
        );
        assert_eq!(
            read_message_async::<FromWorker>(&mut r).await.unwrap(),
            Some((FromWorker::Pong { n: 9 }, vec![]))
        );
        assert_eq!(
            read_message_async::<FromWorker>(&mut r).await.unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn an_async_reader_refuses_an_oversized_length() {
        for header in [[u32::MAX, 0], [2, u32::MAX]] {
            let mut wire: Vec<u8> = header.iter().flat_map(|n| n.to_le_bytes()).collect();
            wire.extend(b"{}");
            let err = read_message_async::<ToWorker>(&mut wire.as_slice())
                .await
                .unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        }
    }

    #[tokio::test]
    async fn a_cut_async_message_is_an_error() {
        let mut wire = Vec::new();
        write_message(&mut wire, &frame(), &[1, 2, 3]).unwrap();
        for len in [1, 7, 12, wire.len() - 1] {
            let err = read_message_async::<FromWorker>(&mut &wire[..len])
                .await
                .unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof, "at {len}");
        }
    }

    #[test]
    fn look_survives_the_wire() {
        for look in [Some(Look::Ahead), Some(Look::At([0.5, -1.0])), None] {
            let update = ViewUpdate {
                view_id: "v".into(),
                spec: None,
                look,
            };
            let wire = serde_json::to_string(&update).unwrap();
            assert_eq!(serde_json::from_str::<ViewUpdate>(&wire).unwrap(), update);
        }
        let bare: ViewUpdate = serde_json::from_str(r#"{"view_id":"v"}"#).unwrap();
        assert_eq!((bare.spec, bare.look), (None, None));
    }

    #[test]
    fn a_message_round_trips_with_its_payload() {
        let mut wire = Vec::new();
        write_message(&mut wire, &frame(), &[1, 2, 3]).unwrap();
        write_message(&mut wire, &FromWorker::Pong { n: 9 }, &[]).unwrap();
        let mut r = wire.as_slice();
        assert_eq!(
            read_message::<FromWorker>(&mut r).unwrap(),
            Some((frame(), vec![1, 2, 3]))
        );
        assert_eq!(
            read_message::<FromWorker>(&mut r).unwrap(),
            Some((FromWorker::Pong { n: 9 }, vec![]))
        );
    }

    #[test]
    fn the_stream_ends_cleanly_between_messages() {
        assert_eq!(read_message::<ToWorker>(&mut [].as_slice()).unwrap(), None);
    }

    #[test]
    fn a_cut_message_is_an_error() {
        let mut wire = Vec::new();
        write_message(&mut wire, &frame(), &[1, 2, 3]).unwrap();
        // Inside the header, the JSON and the payload.
        for len in [1, 7, 12, wire.len() - 1] {
            let err = read_message::<FromWorker>(&mut &wire[..len]).unwrap_err();
            assert_eq!(err.kind(), std::io::ErrorKind::UnexpectedEof, "at {len}");
        }
    }

    #[test]
    fn an_oversized_length_is_refused_before_allocating() {
        for header in [[u32::MAX, 0], [2, u32::MAX]] {
            let mut wire: Vec<u8> = header.iter().flat_map(|n| n.to_le_bytes()).collect();
            wire.extend(b"{}");
            let err = read_message::<ToWorker>(&mut wire.as_slice()).unwrap_err();
            assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        }
    }

    #[test]
    fn an_oversized_message_is_not_written() {
        let mut wire = Vec::new();
        let msg = ToWorker::Pose {
            view: 1,
            name: "x".repeat(MAX_JSON),
        };
        let err = write_message(&mut wire, &msg, &[]).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        assert!(wire.is_empty());
    }
}
