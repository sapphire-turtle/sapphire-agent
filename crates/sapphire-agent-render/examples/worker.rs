//! The render worker by itself, which the tests start as a process:
//! `worker <avatar dir> [--allow-software]`.

use sapphire_agent_render::{Options, run_worker};

fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let avatar_dir = args.next().expect("the avatar folder").into();
    run_worker(Options {
        avatar_dir,
        allow_software: args.any(|a| a == "--allow-software"),
    })
}
