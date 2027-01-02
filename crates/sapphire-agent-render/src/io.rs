//! The worker's stdin and stdout.

use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::sync::mpsc::Sender;
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};

use sapphire_agent_core::render::{
    AudioTag, FrameFormat, FromWorker, ToWorker, read_message, write_message,
};

/// The most tagged frames that wait per view.
const MAX_TAGGED: usize = 30;

/// The most characters of a reason; it may quote a name of any length.
const MAX_REASON: usize = 1000;

/// One encoded picture.
#[derive(Clone, Debug, PartialEq)]
pub struct FrameBytes {
    /// The size of the view it was drawn for.
    pub size: [u32; 2],
    /// Where it sits in the view: x, y, width, height.
    pub rect: [u32; 4],
    pub format: FrameFormat,
    pub bytes: Vec<u8>,
}

/// A message on its way out, with its payload.
#[derive(Debug, PartialEq)]
pub struct Outgoing {
    pub message: FromWorker,
    pub payload: Vec<u8>,
}

struct Queued {
    view: u32,
    tag: Option<AudioTag>,
    frame: FrameBytes,
}

#[derive(Default)]
struct Waiting {
    status: VecDeque<FromWorker>,
    frames: VecDeque<Queued>,
    closed: bool,
}

/// What waits to be written. A reader that falls behind loses old frames
/// instead of making the worker hoard them.
#[derive(Default)]
pub struct Outbox {
    waiting: Mutex<Waiting>,
    ready: Condvar,
}

impl Outbox {
    fn lock(&self) -> MutexGuard<'_, Waiting> {
        self.waiting.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Queue a status message, which goes ahead of frames.
    pub fn send(&self, mut message: FromWorker) {
        if let FromWorker::ViewError { reason, .. } | FromWorker::Unavailable { reason } =
            &mut message
            && let Some((end, _)) = reason.char_indices().nth(MAX_REASON)
        {
            reason.truncate(end);
            reason.push('…');
        }
        self.lock().status.push_back(message);
        self.ready.notify_one();
    }

    /// Queue a frame. An untagged one replaces the view's waiting untagged
    /// one; tagged ones queue, the oldest dropped past [`MAX_TAGGED`].
    pub fn push(&self, view: u32, tag: Option<AudioTag>, frame: FrameBytes) {
        let mut waiting = self.lock();
        let frames = &mut waiting.frames;
        let queued = Queued { view, tag, frame };
        if tag.is_some() {
            let mine = |q: &Queued| q.view == view && q.tag.is_some();
            if frames.iter().filter(|q| mine(q)).count() >= MAX_TAGGED
                && let Some(oldest) = frames.iter().position(mine)
            {
                frames.remove(oldest);
            }
            frames.push_back(queued);
        } else if let Some(at) = frames
            .iter()
            .position(|q| q.view == view && q.tag.is_none())
        {
            // In place, so that a busy view does not lose its turn, unless
            // that would put it ahead of an older frame of the same view.
            if frames.iter().skip(at + 1).any(|q| q.view == view) {
                frames.remove(at);
                frames.push_back(queued);
            } else {
                frames[at] = queued;
            }
        } else {
            frames.push_back(queued);
        }
        self.ready.notify_one();
    }

    /// Drop the frames of a view that was closed.
    pub fn forget(&self, view: u32) {
        self.lock().frames.retain(|q| q.view != view);
    }

    /// The next message, if one waits.
    pub fn next(&self) -> Option<Outgoing> {
        pop(&mut self.lock())
    }

    /// The next message, waiting for one; `None` once closed and empty.
    fn wait(&self) -> Option<Outgoing> {
        let mut waiting = self.lock();
        loop {
            if let Some(out) = pop(&mut waiting) {
                return Some(out);
            }
            if waiting.closed {
                return None;
            }
            waiting = self
                .ready
                .wait(waiting)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    /// Let the writer stop once everything waiting is written.
    pub fn close(&self) {
        self.lock().closed = true;
        self.ready.notify_all();
    }
}

fn pop(waiting: &mut Waiting) -> Option<Outgoing> {
    if let Some(message) = waiting.status.pop_front() {
        return Some(Outgoing {
            message,
            payload: Vec::new(),
        });
    }
    let Queued { view, tag, frame } = waiting.frames.pop_front()?;
    Some(Outgoing {
        message: FromWorker::Frame {
            view,
            tag,
            size: frame.size,
            rect: frame.rect,
            format: frame.format,
        },
        payload: frame.bytes,
    })
}

/// Write what the outbox gets until it is closed.
pub(crate) fn write_loop(outbox: &Outbox, w: &mut impl Write) -> io::Result<()> {
    while let Some(out) = outbox.wait() {
        match write_message(w, &out.message, &out.payload) {
            // Nothing of it is written yet.
            Err(e) if e.kind() == io::ErrorKind::InvalidData => {
                tracing::error!("a message is left out: {e}");
                continue;
            }
            written => written?,
        }
        w.flush()?;
    }
    Ok(())
}

/// Hand on every command until the stream ends or nobody listens.
pub(crate) fn read_loop(r: &mut impl Read, commands: &Sender<ToWorker>) -> io::Result<()> {
    while let Some((message, _)) = read_message(r)? {
        if commands.send(message).is_err() {
            break;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(n: u32) -> FrameBytes {
        FrameBytes {
            size: [1, 1],
            rect: [n, 0, 1, 1],
            format: FrameFormat::Jpeg,
            bytes: vec![0; 100],
        }
    }

    fn tag(sample: u64) -> Option<AudioTag> {
        Some(AudioTag { reply: 1, sample })
    }

    /// (view, frame number, sample) of every waiting frame.
    fn drain(outbox: &Outbox) -> Vec<(u32, u32, Option<u64>)> {
        std::iter::from_fn(|| outbox.next())
            .map(|out| match out.message {
                FromWorker::Frame {
                    view, tag, rect, ..
                } => (view, rect[0], tag.map(|t| t.sample)),
                other => panic!("{other:?}"),
            })
            .collect()
    }

    #[test]
    fn outbox_keeps_only_the_newest_untagged_frame() {
        let outbox = Outbox::default();
        for n in 0..10_000 {
            outbox.push(1, None, frame(n));
        }
        assert_eq!(drain(&outbox), [(1, 9_999, None)]);
    }

    #[test]
    fn outbox_keeps_tagged_frames_in_order_and_bounded() {
        let outbox = Outbox::default();
        for n in 0..40 {
            outbox.push(1, tag(n), frame(n as u32));
        }
        let samples: Vec<_> = drain(&outbox).iter().map(|f| f.2.unwrap()).collect();
        assert_eq!(samples, (10..40).collect::<Vec<_>>());
    }

    #[test]
    fn outbox_keeps_views_apart_and_a_views_frames_in_order() {
        let outbox = Outbox::default();
        outbox.push(1, None, frame(0));
        outbox.push(2, None, frame(1));
        outbox.push(1, tag(5), frame(2));
        // Newer than the tagged one, so it must not take the old one's place.
        outbox.push(1, None, frame(3));
        outbox.push(2, None, frame(4));
        assert_eq!(
            drain(&outbox),
            [(2, 4, None), (1, 2, Some(5)), (1, 3, None)]
        );
    }

    #[test]
    fn a_closed_views_frames_are_forgotten() {
        let outbox = Outbox::default();
        outbox.push(1, None, frame(0));
        outbox.push(2, None, frame(1));
        outbox.forget(1);
        assert_eq!(drain(&outbox), [(2, 1, None)]);
    }

    #[test]
    fn status_goes_ahead_of_frames() {
        let outbox = Outbox::default();
        outbox.push(1, None, frame(0));
        outbox.send(FromWorker::Pong { n: 1 });
        assert_eq!(outbox.next().unwrap().message, FromWorker::Pong { n: 1 });
    }

    /// A reason may quote a name out of a file, which can be of any length.
    #[test]
    fn a_long_reason_is_cut_and_never_stops_the_writer() {
        let outbox = Outbox::default();
        outbox.send(FromWorker::ViewError {
            view: 1,
            reason: "名".repeat(100_000),
        });
        // Too long all the same.
        outbox.send(FromWorker::Ready {
            adapter: "x".repeat(100_000),
        });
        outbox.send(FromWorker::Pong { n: 1 });
        outbox.close();
        let mut wire = Vec::new();
        write_loop(&outbox, &mut wire).unwrap();
        let mut r = wire.as_slice();
        let (error, _) = read_message::<FromWorker>(&mut r).unwrap().unwrap();
        let FromWorker::ViewError { view: 1, reason } = error else {
            panic!("{error:?}");
        };
        assert!(reason.starts_with('名') && reason.ends_with('…'));
        let (pong, _) = read_message::<FromWorker>(&mut r).unwrap().unwrap();
        assert_eq!(pong, FromWorker::Pong { n: 1 });
    }

    #[test]
    fn the_writer_drains_and_stops_when_closed() {
        let outbox = Outbox::default();
        outbox.send(FromWorker::Pong { n: 1 });
        outbox.push(1, None, frame(0));
        outbox.close();
        let mut wire = Vec::new();
        write_loop(&outbox, &mut wire).unwrap();
        let mut r = wire.as_slice();
        let (pong, _) = read_message::<FromWorker>(&mut r).unwrap().unwrap();
        assert_eq!(pong, FromWorker::Pong { n: 1 });
        let (_, payload) = read_message::<FromWorker>(&mut r).unwrap().unwrap();
        assert_eq!(payload.len(), 100);
        assert_eq!(read_message::<FromWorker>(&mut r).unwrap(), None);
    }
}
