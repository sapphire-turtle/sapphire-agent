//! The render worker by itself, which the tests start as a process:
//! `worker <avatar dir> [--allow-software] [--snapshot <dir>]`.

use sapphire_agent_core::render::DisplayMode;
use sapphire_agent_render::{Options, run_worker, snapshot};

fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let avatar_dir = args.next().expect("the avatar folder").into();
    let mut options = Options {
        avatar_dir,
        allow_software: false,
    };
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--allow-software" => options.allow_software = true,
            "--snapshot" => {
                let out = args.next().expect("the folder for the pictures");
                for path in snapshot(options, DisplayMode::Auto, out.as_ref())? {
                    println!("{}", path.display());
                }
                return Ok(());
            }
            other => panic!("{other}?"),
        }
    }
    run_worker(options)
}
