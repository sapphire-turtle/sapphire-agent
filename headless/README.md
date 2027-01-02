# sapphire-agent-headless

The headless edition of [sapphire-agent](https://github.com/sapphire-turtle/sapphire-agent) — a personal AI
assistant agent that works on file-based, local-first sapphire-framework workspaces — for hosts
without a GUI. Its one binary, `sapphire-agent`, is the agent server (`serve`) and its CLI (`chat`,
`acp`, `init`, `verify`, and sapphire-framework's `status`, `service`, `workspace`, …). The
desktop app's binary runs the same commands and is put on PATH under the same name.

## Installation

```sh
# Install script (Linux, macOS)
curl -fsSL https://raw.githubusercontent.com/sapphire-turtle/sapphire-agent/main/install/install.sh | sh

# The release file
cargo binstall --git https://github.com/sapphire-turtle/sapphire-agent sapphire-agent-headless
# or build it
cargo install --git https://github.com/sapphire-turtle/sapphire-agent sapphire-agent-headless
```

Either installs the `sapphire-agent` binary. Versions after 0.16 are not on crates.io. The desktop app's binary runs the same
commands; install only one of the two. Up to 0.11 this edition was published as the
`sapphire-agent` crate.

## Drawing the character

The agent draws the character that the desktop app shows, from the workspace's `avatar/` folder,
and needs a GPU for it. A host without one, or without a desktop environment, runs the agent as
usual; only the character is missing. `[avatar_render]` in the config turns drawing off
(`enabled = false`) or allows the CPU for it (`allow_software = true`, slow). To leave the drawing
code out, build with `--no-default-features`.

To check an avatar without the desktop app, have each of its expressions and actions written as
a PNG:

```sh
sapphire-agent render-worker <workspace>/avatar --snapshot <folder>
```

See the [repository's README](https://github.com/sapphire-turtle/sapphire-agent#readme) for
configuration and usage.

## License

MIT OR Apache-2.0.
