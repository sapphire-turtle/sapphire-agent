//! Starting a render worker and talking to it.

use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use anyhow::Context as _;
use sapphire_agent_core::render::{FromWorker, ToWorker, read_message_async, write_message_async};
use tokio::io::{AsyncBufReadExt as _, AsyncRead, AsyncWrite, AsyncWriteExt as _, BufReader};
use tokio::sync::mpsc::{Sender, UnboundedReceiver};
use tokio::sync::oneshot;
use tracing::{debug, error, info, warn};

/// A worker that was started.
pub(crate) struct Link {
    /// Its stdin; it stops when this closes.
    pub input: Box<dyn AsyncWrite + Send + Unpin>,
    /// Its stdout.
    pub output: Box<dyn AsyncRead + Send + Unpin>,
    pub kill: Box<dyn FnOnce() + Send>,
}

/// Starts workers.
pub(crate) trait Launch: Send + Sync {
    fn launch(&self) -> io::Result<Link>;
}

/// Starts this executable's own `render-worker`.
pub(crate) struct Exe {
    pub avatar_dir: PathBuf,
    pub allow_software: bool,
}

impl Launch for Exe {
    fn launch(&self) -> io::Result<Link> {
        self.launch_from(&std::env::current_exe()?)
    }
}

impl Exe {
    pub(crate) fn launch_from(&self, agent: &Path) -> io::Result<Link> {
        let mut command = tokio::process::Command::new(agent);
        command.arg("render-worker").arg(&self.avatar_dir);
        if self.allow_software {
            command.arg("--allow-software");
        }
        start(command)
    }
}

pub(super) fn start(mut command: tokio::process::Command) -> io::Result<Link> {
    command
        // Its log goes into ours.
        .env("NO_COLOR", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = command.spawn()?;
    let missing = || io::Error::other("the render worker has no pipes");
    let input = child.stdin.take().ok_or_else(missing)?;
    let output = child.stdout.take().ok_or_else(missing)?;
    let stderr = child.stderr.take().ok_or_else(missing)?;
    tokio::spawn(copy_log(stderr));
    let (kill, killed) = oneshot::channel::<()>();
    tokio::spawn(async move {
        tokio::select! {
            // Also when nobody is left to say so.
            _ = killed => {
                if let Err(e) = child.kill().await {
                    warn!("the render worker could not be stopped: {e}");
                }
            }
            status = child.wait() => match status {
                Ok(status) => debug!("the render worker ended: {status}"),
                Err(e) => warn!("waiting for the render worker: {e}"),
            },
        }
    });
    Ok(Link {
        input: Box::new(input),
        output: Box::new(output),
        kill: Box::new(move || {
            let _ = kill.send(());
        }),
    })
}

/// Copy a worker's log, at the level each line names.
async fn copy_log(stderr: impl AsyncRead + Unpin) {
    let mut stderr = BufReader::new(stderr);
    let mut line = Vec::new();
    loop {
        line.clear();
        match stderr.read_until(b'\n', &mut line).await {
            Ok(0) => return,
            Ok(_) => {}
            Err(e) => return debug!("the render worker's log: {e}"),
        }
        let text = String::from_utf8_lossy(&line);
        let text = text.trim_end();
        if text.contains(" WARN ") || text.contains(" ERROR ") || text.contains("panicked") {
            warn!("render worker: {text}");
        } else {
            info!("render worker: {text}");
        }
    }
}

/// Write the commands that come until there are no more.
pub(super) async fn write_commands(
    mut input: Box<dyn AsyncWrite + Send + Unpin>,
    mut commands: UnboundedReceiver<ToWorker>,
) {
    while let Some(command) = commands.recv().await {
        let written = async {
            write_message_async(&mut input, &command, &[]).await?;
            input.flush().await
        };
        match written.await {
            Ok(()) => {}
            // Too long, and nothing of it is written yet.
            Err(e) if e.kind() == io::ErrorKind::InvalidData => {
                error!("a command to the render worker is left out: {e}");
            }
            // The reader notices that the worker is gone.
            Err(e) => return debug!("writing to the render worker: {e}"),
        }
    }
}

/// What the worker numbered `worker` said, or `None` once it is gone.
pub(super) struct Heard {
    pub worker: u64,
    pub message: Option<(FromWorker, Vec<u8>)>,
}

/// Hand on what a worker says until it ends.
pub(super) async fn read_messages(
    worker: u64,
    output: Box<dyn AsyncRead + Send + Unpin>,
    heard: Sender<Heard>,
) {
    let mut output = BufReader::with_capacity(1 << 16, output);
    loop {
        let message = match read_message_async(&mut output)
            .await
            .context("reading from the render worker")
        {
            Ok(message) => message,
            Err(e) => {
                warn!("{e:#}");
                None
            }
        };
        let ended = message.is_none();
        if heard.send(Heard { worker, message }).await.is_err() || ended {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncReadExt as _;

    #[tokio::test]
    async fn a_started_process_is_read_to_its_end() {
        let mut command = tokio::process::Command::new(std::env::current_exe().unwrap());
        command.args(["--list", "avatar_hub::worker"]);
        let mut link = start(command).unwrap();
        let mut out = String::new();
        link.output.read_to_string(&mut out).await.unwrap();
        assert!(out.contains("a_started_process_is_read"), "{out}");
        // Already gone.
        (link.kill)();
    }
}
