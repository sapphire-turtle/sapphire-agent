//! Draws the avatar without a window.
//!
//! [`run_worker`] is the body of `sapphire-agent render-worker`: it reads
//! [`ToWorker`](sapphire_agent_core::render::ToWorker) messages from stdin and
//! writes [`FromWorker`] messages, frames included, to stdout. Logs go to
//! stderr.

// What a bevy system asks for is its signature.
#![allow(clippy::too_many_arguments, clippy::type_complexity)]

mod app;
mod assets;
mod cues;
mod encode;
mod framing;
mod glb;
pub mod io;
pub mod probe;
mod puppet;
mod snapshot;
mod sprite;
mod texture;
mod vrm;

pub use snapshot::snapshot;

use std::io::{BufReader, BufWriter, ErrorKind};
use std::path::PathBuf;
use std::process::exit;
use std::sync::{Arc, mpsc};
use std::time::Duration;

use anyhow::Context as _;
use sapphire_agent_core::render::FromWorker;

/// How long the app may take to stop once stdin has ended.
const GRACE: Duration = Duration::from_secs(5);

/// What a worker is started with.
#[derive(Clone, Debug)]
pub struct Options {
    /// The workspace's `avatar/` folder.
    pub avatar_dir: PathBuf,
    /// Draw on the CPU when there is no GPU.
    pub allow_software: bool,
}

impl Options {
    /// The same wherever the process goes.
    fn absolute(self) -> anyhow::Result<Self> {
        Ok(Self {
            avatar_dir: std::path::absolute(&self.avatar_dir).context("the avatar folder")?,
            ..self
        })
    }
}

/// Serve frames over stdin and stdout until stdin ends. With no GPU it
/// answers [`FromWorker::Unavailable`] and returns.
pub fn run_worker(options: Options) -> anyhow::Result<()> {
    let options = options.absolute()?;
    let outbox = Arc::new(io::Outbox::default());
    let writer = std::thread::spawn({
        let outbox = outbox.clone();
        move || {
            let mut stdout = BufWriter::new(std::io::stdout());
            match io::write_loop(&outbox, &mut stdout) {
                Ok(()) => {}
                // Nobody is left to draw for.
                Err(e) if e.kind() == ErrorKind::BrokenPipe => exit(0),
                Err(e) => {
                    tracing::error!("writing to stdout: {e}");
                    exit(1);
                }
            }
        }
    });

    match probe::adapter(options.allow_software) {
        Err(reason) => outbox.send(FromWorker::Unavailable { reason }),
        Ok(adapter) => {
            outbox.send(FromWorker::Ready { adapter });
            let (commands, inbox) = mpsc::channel();
            std::thread::spawn(move || {
                let mut stdin = BufReader::new(std::io::stdin());
                let read = io::read_loop(&mut stdin, &commands);
                if let Err(e) = &read {
                    tracing::error!("reading from stdin: {e}");
                }
                // The app stops when `commands` is gone, unless the driver hangs.
                drop(commands);
                std::thread::sleep(GRACE);
                exit(i32::from(read.is_err()));
            });
            if let bevy::app::AppExit::Error(code) = app::run(&options, inbox, outbox.clone()) {
                anyhow::bail!("the renderer stopped with code {code}");
            }
        }
    }
    outbox.close();
    let _ = writer.join();
    Ok(())
}
