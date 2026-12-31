//! A worker process to talk to.
#![allow(dead_code)]

use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use sapphire_agent_core::render::*;

pub struct Worker {
    pub child: Child,
    pub stdin: Option<ChildStdin>,
    messages: Receiver<(FromWorker, Vec<u8>)>,
}

/// The `worker` example. Only a plain `cargo test -p sapphire-agent-render`
/// builds it beside the tests; one that picks a target (`--test`) does not.
fn exe() -> PathBuf {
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
