//! A worker process to talk to.
#![allow(dead_code)]

use std::collections::HashMap;
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::time::{Duration, Instant};

use sapphire_agent_core::render::*;

pub struct Worker {
    pub child: Child,
    pub stdin: Option<ChildStdin>,
    messages: Receiver<(FromWorker, Vec<u8>)>,
}

/// The `worker` example. Only a plain `cargo test -p sapphire-agent-render`
/// builds it beside the tests; one that picks a target (`--test`) does not.
pub fn exe() -> PathBuf {
    let test = std::env::current_exe().unwrap();
    let dir = test.ancestors().nth(2).unwrap().join("examples");
    dir.join(format!("worker{}", std::env::consts::EXE_SUFFIX))
}

impl Worker {
    pub fn start(avatar_dir: &Path) -> Self {
        let mut child = Command::new(exe())
            .arg(avatar_dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let (tx, messages) = channel();
        std::thread::spawn(move || {
            while let Ok(Some(message)) = read_message(&mut stdout) {
                if tx.send(message).is_err() {
                    break;
                }
            }
        });
        Self {
            stdin: child.stdin.take(),
            child,
            messages,
        }
    }

    pub fn send(&mut self, message: &ToWorker) {
        write_message(self.stdin.as_mut().unwrap(), message, &[]).unwrap();
    }

    /// The first message `want` accepts, within 30 seconds.
    pub fn wait<T>(&self, want: impl Fn(&FromWorker, &[u8]) -> Option<T>) -> T {
        let end = Instant::now() + Duration::from_secs(30);
        loop {
            let left = end.saturating_duration_since(Instant::now());
            let (message, payload) = self
                .messages
                .recv_timeout(left)
                .expect("the worker's answer");
            if let Some(found) = want(&message, &payload) {
                return found;
            }
        }
    }

    /// The view's next picture of this size, unpacked.
    pub fn picture(&self, view: u32, size: (u32, u32)) -> Picture {
        self.picture_within(view, size, Duration::from_secs(30))
            .expect("a picture")
    }

    pub fn picture_within(
        &self,
        view: u32,
        (width, height): (u32, u32),
        within: Duration,
    ) -> Option<Picture> {
        let end = Instant::now() + within;
        loop {
            let left = end.saturating_duration_since(Instant::now());
            let (message, payload) = match self.messages.recv_timeout(left) {
                Ok(message) => message,
                Err(RecvTimeoutError::Timeout) => return None,
                Err(e) => panic!("{e}"),
            };
            match message {
                FromWorker::Frame {
                    view: v,
                    rect,
                    format: FrameFormat::RgbaLz4,
                    ..
                } if v == view && rect[0] + rect[2] <= width && rect[1] + rect[3] <= height => {
                    return Some(Picture::unpack(width, height, rect, &payload));
                }
                _ => {}
            }
        }
    }

    /// What each view shows once none has visibly changed for a while: longer
    /// than a blink, and shorter than what lies between two.
    pub fn still(&self, size: (u32, u32)) -> HashMap<u32, Picture> {
        let mut shown: HashMap<u32, Picture> = HashMap::new();
        // The pictures the next ones must differ from.
        let mut seen: HashMap<u32, Picture> = HashMap::new();
        let end = Instant::now() + Duration::from_secs(20);
        let mut changed = Instant::now();
        while changed.elapsed() < Duration::from_millis(400) || shown.is_empty() {
            assert!(Instant::now() < end, "the picture does not come to rest");
            let next = self.messages.recv_timeout(Duration::from_millis(50));
            let Ok((FromWorker::Frame { view, rect, .. }, payload)) = next else {
                assert_ne!(next.err(), Some(RecvTimeoutError::Disconnected));
                continue;
            };
            let picture = Picture::unpack(size.0, size.1, rect, &payload);
            let same = |old: &Picture| !old.differing(&picture).visible;
            if !seen.get(&view).is_some_and(same) {
                changed = Instant::now();
                seen.insert(view, picture.clone());
            }
            shown.insert(view, picture);
        }
        shown
    }

    pub fn ready(&self) {
        self.wait(|m, _| match m {
            FromWorker::Ready { .. } => Some(()),
            FromWorker::Unavailable { reason } => panic!("{reason}"),
            _ => None,
        });
    }

    /// Close stdin and wait for the worker to leave.
    pub fn finish(mut self) -> std::process::ExitStatus {
        drop(self.stdin.take());
        let end = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status;
            }
            assert!(Instant::now() < end, "the worker does not exit");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

pub fn face_view() -> ViewSpec {
    ViewSpec {
        width: 320,
        height: 240,
        framing: Framing::Face,
        mode: DisplayMode::Auto,
        background: Some([200, 30, 40]),
        max_fps: 15,
        format: FrameFormat::Jpeg,
        revert_secs: 30,
    }
}

/// A view's whole picture, premultiplied.
#[derive(Clone)]
pub struct Picture {
    pub width: u32,
    pub px: Vec<[u8; 4]>,
}

/// Where two pictures differ, and in how many pixels.
#[derive(Debug)]
pub struct Change {
    pub rect: [u32; 4],
    pub count: u32,
    /// More than the tips of hair on springs, which never quite come to rest.
    pub visible: bool,
}

impl Picture {
    pub fn filled(width: u32, height: u32, px: [u8; 4]) -> Self {
        Self {
            width,
            px: vec![px; (width * height) as usize],
        }
    }

    fn unpack(width: u32, height: u32, [x, y, w, h]: [u32; 4], payload: &[u8]) -> Self {
        let mut picture = Self::filled(width, height, [0; 4]);
        if w > 0 {
            let px = lz4_flex::decompress_size_prepended(payload).unwrap();
            assert_eq!(px.len(), (w * h * 4) as usize);
            for (i, p) in px.as_chunks::<4>().0.iter().enumerate() {
                let (px_x, px_y) = (x + i as u32 % w, y + i as u32 / w);
                picture.px[(px_y * width + px_x) as usize] = *p;
            }
        }
        picture
    }

    /// Keep the picture for a look, when `SAPPHIRE_TEST_OUT` names a folder.
    pub fn save(&self, name: &str) {
        if let Some(dir) = std::env::var_os("SAPPHIRE_TEST_OUT") {
            let file = Path::new(&dir).join(format!("{name}.png"));
            let height = self.px.len() as u32 / self.width;
            image::save_buffer(
                file,
                self.px.as_flattened(),
                self.width,
                height,
                image::ExtendedColorType::Rgba8,
            )
            .unwrap();
        }
    }

    pub fn at(&self, x: u32, y: u32) -> [u8; 4] {
        self.px[(y * self.width + x) as usize]
    }

    /// The same picture with this part painted over.
    pub fn without(&self, [x, y, w, h]: [u32; 4]) -> Self {
        let mut picture = self.clone();
        for (i, px) in picture.px.iter_mut().enumerate() {
            let at = (i as u32 % self.width, i as u32 / self.width);
            if (x..x + w).contains(&at.0) && (y..y + h).contains(&at.1) {
                *px = [0; 4];
            }
        }
        picture
    }

    /// The pixels where a channel differs by more than 24.
    pub fn differing(&self, other: &Self) -> Change {
        assert_eq!(self.px.len(), other.px.len());
        let (mut min, mut max, mut count) = ([u32::MAX; 2], [0; 2], 0);
        for (i, (a, b)) in self.px.iter().zip(&other.px).enumerate() {
            if a.iter().zip(b).any(|(a, b)| a.abs_diff(*b) > 24) {
                let at = [i as u32 % self.width, i as u32 / self.width];
                min = [min[0].min(at[0]), min[1].min(at[1])];
                max = [max[0].max(at[0]), max[1].max(at[1])];
                count += 1;
            }
        }
        let rect = if count == 0 {
            [0; 4]
        } else {
            [min[0], min[1], max[0] - min[0] + 1, max[1] - min[1] + 1]
        };
        let visible = count as usize * 200 > self.px.len();
        Change {
            rect,
            count,
            visible,
        }
    }
}
