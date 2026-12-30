# Changelog

All notable changes to `sapphire-agent-server` will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

Changes up to `0.8.0`, when this crate was a binary of its own, are recorded in
[`headless/CHANGELOG.md`](../../headless/CHANGELOG.md).

## [Unreleased]

## [0.16.2](https://github.com/sapphire-turtle/sapphire-agent/compare/sapphire-agent-server-v0.16.1...sapphire-agent-server-v0.16.2) - 2026-12-30

### Added

- *(voice)* Send Irodori-TTS-Server options from openai_tts
- *(tools)* Add `random_pick` and `random_config` for coin, dice and tarot draws
- *(tools)* Drop `variants` from `random_pick` and the tarot preset
- *(tools)* Stop naming tarot in `random_pick`'s description

### Changed

- *(verify)* Let rustfmt wrap the MEMORY.md namespace filter

### Documentation

- *(autonomous)* State the #458 status-file rule once, in terms of the background device
- *(autonomous)* Drop the doc fragment the retitle left behind
- *(placement)* Name both unreadable-id cases, and the guards' no-re-arm rule

### Fixed

- *(placement)* Log an unresolvable sync id, and pin the mint/corrupt paths
- *(placement)* Log an unresolvable sync id once, and say what differs
- *(placement)* Restore the sync_world doc, and say which case diverges
- *(placement)* Dedup the ledger-read warning, and name the unsynced host
- *(verify)* Report MEMORY.md from memory/<namespace>/, not the workspace root
- *(verify)* Say so when a MEMORY.md sits at the workspace root
- *(tools)* Name the count overflow, list the preset cap in random_config
- *(tools)* Sum random_pick's numeric total in i128, drop tarot from comments
- *(timer)* Warn when two preset files collide case-insensitively

### Other

- *(voice)* Note whether irodori options are attached in the POST log
- *(random)* Warn when two preset files collide case-insensitively

### Performance

- *(placement)* Resolve the workspace id without the status call

### Testing

- *(placement)* Pin which member the ledger fallback yields
- *(placement)* Derive the ledger path from the fixture; retitle the #458 doc
- *(placement)* Pin that role() reads the ledger once per call
- *(placement)* Make the ledger-read test observe the read, not count it
- *(placement)* Read the ledger twice per role() call, and see both answers
- *(placement)* Pick this host's ledger record by its file name
- *(skills)* Point HOME at a scratch dir so no test writes to the real home
- *(skills)* Name and document the scratch HOME the tests set
- *(random)* Cover the MAX_CHOICES bound
- *(random)* Share the warning-capture helper and skip the case-collision test on macOS



## [0.16.1](https://github.com/sapphire-turtle/sapphire-agent/compare/sapphire-agent-server-v0.16.0...sapphire-agent-server-v0.16.1) - 2026-12-25

### Added

- *(prompt)* Untouchable-runtime-paths guard for worker-shaped sessions ([#436](https://github.com/sapphire-turtle/sapphire-agent/pull/436))
- *(a2a)* Show each session only its own profile's remote agents ([#414](https://github.com/sapphire-turtle/sapphire-agent/pull/414))
- *(autonomous)* Pin an autonomous task to a device with `device:` ([#494](https://github.com/sapphire-turtle/sapphire-agent/pull/494))
- *(placement)* Run background work on the workspace's `background_device` ([#495](https://github.com/sapphire-turtle/sapphire-agent/pull/495))

### Changed

- *(timer)* Put the preset bounds at the sink, in bytes
- *(tools)* Read each definition once in list; correct the doc claim
- *(autonomous)* One role query per tick, skip_reason(&Role), no dead bool ([#484](https://github.com/sapphire-turtle/sapphire-agent/pull/484))
- *(autonomous)* Note_skip takes the reason it always got; pin the running branch ([#484](https://github.com/sapphire-turtle/sapphire-agent/pull/484))

### Documentation

- Comments left behind by the timer bridge's removal
- *(timer)* Fix the stale clamp comment; drop the redundant display clamp
- *(autonomous)* Skip_reason's doc matches the three-state None

### Fixed

- *(prompt)* Name the workspace path, carry the guard to subagents ([#436](https://github.com/sapphire-turtle/sapphire-agent/pull/436))
- *(prompt)* Scope the host-path guard to the fs/shell tools ([#436](https://github.com/sapphire-turtle/sapphire-agent/pull/436))
- *(autonomous)* The skip reason goes to the log, not the synced status file ([#437](https://github.com/sapphire-turtle/sapphire-agent/pull/437))
- *(prompt)* Scope the host-path guard by tool, not by path ([#436](https://github.com/sapphire-turtle/sapphire-agent/pull/436))
- *(timer)* Bound preset size and neutralise the notes fence
- *(autonomous)* Skip diagnostic at info level; fix stale AutonomousState doc
- *(autonomous)* Keep main's placed-cycle gate, log the richer skip reason
- *(autonomous)* Drop the dead spawn snapshot and fix the stale state doc
- *(timer)* One cycles refuser at the sink; fold the duplicate check into check_preset
- *(a2a)* Specialize_specs takes &mut [ToolSpec] instead of &mut Vec
- *(a2a)* An empty profile narrows to an empty allowlist, not the full list ([#414](https://github.com/sapphire-turtle/sapphire-agent/pull/414))
- *(channel)* Store tool results in call order, refusals interleaved ([#464](https://github.com/sapphire-turtle/sapphire-agent/pull/464))
- *(channel)* Store refusals at their own call position, not trailing ([#464](https://github.com/sapphire-turtle/sapphire-agent/pull/464))
- *(tools)* Config list marks a file the loader would skip, in every directory ([#482](https://github.com/sapphire-turtle/sapphire-agent/pull/482))
- *(channel)* A panicked turn is marked finished, so !stop says nothing is running ([#486](https://github.com/sapphire-turtle/sapphire-agent/pull/486))
- *(server)* Acknowledge !reset at once when a turn is running ([#463](https://github.com/sapphire-turtle/sapphire-agent/pull/463))
- *(server)* A finished turn is not told 'resetting' first ([#463](https://github.com/sapphire-turtle/sapphire-agent/pull/463))

### Testing

- *(server)* !reset while the turn is blocked in provider.chat()
- Name the fixture profile, fail on an absent system prompt, account for XDG failure ([#473](https://github.com/sapphire-turtle/sapphire-agent/pull/473))
- *(autonomous)* Fold the two placement-skip tests into one ([#475](https://github.com/sapphire-turtle/sapphire-agent/pull/475))
- *(placement)* Pin role() against a real SyncRuntime ([#479](https://github.com/sapphire-turtle/sapphire-agent/pull/479))
- *(placement)* Give each role test its own AppContext
- *(channel)* Assert the panicked turn's record survives the unwind (#486 review)
- *(autonomous)* Drive the skip through run_placed_cycle, not the helpers (#454 review)
- *(timer)* Pin the sink's None arm and its no-echo error; document the caps (#472 review)
- *(server)* The second !reset test drives the unwind window it names ([#463](https://github.com/sapphire-turtle/sapphire-agent/pull/463))
- *(server)* Pin the second-!reset ack with a held send, not a race



## [0.16.0](https://github.com/sapphire-turtle/sapphire-agent/compare/sapphire-agent-server-v0.15.3...sapphire-agent-server-v0.16.0) - 2026-12-18

### Added

- [**breaking**] *(tools)* Grant skills per permission profile, not per memory namespace
- *(tools)* Add a host-only [tools.skills] switch, on by default
- *(tools)* Add page_fetch, a read-permission page fetch tool ([#266](https://github.com/sapphire-turtle/sapphire-agent/pull/266))
- *(config)* Warn when a config sits where this host does not read it ([#456](https://github.com/sapphire-turtle/sapphire-agent/pull/456))
- *(channel)* A message sent mid-turn reaches the turn in progress
- *(channel)* !stop cancels the turn running in the room
- *(channel)* !reset starts the room's conversation over
- *(timer)* Load timer presets from <workspace>/timer/*.md
- [**breaking**] *(timer)* Run timers in the agent again
- *(timer)* Timer_set, timer_preset, timer_cancel and timer_status
- *(timer)* Timer_config edits presets from any room
- *(timer)* Wire the built-in timer, ship a pomodoro preset and document it

### Changed

- *(server)* The agentless reason travels with the tunnels, not a global
- Cargo fmt on the compression match

### Documentation

- *(autonomous)* Clarify the pre-cycle placement gate comment

### Fixed

- *(tools)* Warn when a remote-agent session profile lists skills
- *(tools)* Check and pin every redirect hop before sending
- *(tools)* Page_fetch review round 2 — pinning test, gate seam, host-only opt-in
- *(tools)* Page_fetch review round 3 — proxy pinning, test gaps, cap budget
- *(tools)* Page_fetch review round 4 — gate review findings
- *(tools)* Page_fetch review round 5 — gate seam coherence, config-driven opt-in
- *(tools)* Page_fetch review round 6 — verdict seam, no socket in opt-in test
- *(server)* Acknowledge rustls 0.23.48's ring-provider deprecation
- *(server)* An agentless server says why it has no agent ([#401](https://github.com/sapphire-turtle/sapphire-agent/pull/401))
- *(server)* Strip the path from the removed-settings wording too
- *(server)* Strip the config path wherever a load layer names it
- *(server)* The reason keeps the real cause, not the wrapper's wording
- *(config)* The stray-config check is a pure helper, and says the right thing
- *(autonomous)* Report when this device is not primary
- *(autonomous)* Keep secondary placement diagnostics log-only
- *(channel)* Keep steering and stop safe at a turn's edges
- *(channel)* Keep steer/stop/reset safe at the turn's edges
- *(timer)* Fence preset notes and bound what a preset can start

### Testing

- Test_support cache dirs are per user and per process ([#446](https://github.com/sapphire-turtle/sapphire-agent/pull/446))
- *(config)* Pin how a nested [tools.<sub>] fragment is read ([#447](https://github.com/sapphire-turtle/sapphire-agent/pull/447))
- Route the last four cache dirs through test_support (#446 review)
- *(autonomous)* A primary startup logs nothing; doc the spawn snapshot
- *(tools)* The timer tools are in the registry classification tests



## [0.15.3](https://github.com/sapphire-turtle/sapphire-agent/compare/sapphire-agent-server-v0.15.2...sapphire-agent-server-v0.15.3) - 2026-12-10

### Added

- *(tools)* Skill loads from the server's skills directory without an editor
- *(autonomous)* Resume a run a restart cut off mid-turn

### Fixed

- *(tools)* Gate channel skill on the namespace and match the editor index
- *(tools)* Try the editor script's skills candidates on the server too
- *(autonomous)* Tidy edge cases in resuming a stopped run
- *(tools)* Read one fixed skills directory on the server, created on first use



## [0.15.2](https://github.com/sapphire-turtle/sapphire-agent/compare/sapphire-agent-server-v0.15.1...sapphire-agent-server-v0.15.2) - 2026-12-08

### Added

- *(tools)* Session_reset starts a chat room's conversation over

### Fixed

- *(agent)* Keep the newest context and the turn's request through compaction
- *(agent)* Run one turn at a time per conversation

### Testing

- *(agent)* Use both turns' results in the one-turn-per-room test
- *(tools)* Pin session_reset as offered in every chat room



## [0.15.1](https://github.com/sapphire-turtle/sapphire-agent/compare/sapphire-agent-server-v0.15.0...sapphire-agent-server-v0.15.1) - 2026-12-08

### Fixed

- *(channel)* Keep the typing indicator up while the agent holds the turn
- *(channel)* Don't resend a round's text when it repeats the last one sent



## [0.15.0](https://github.com/sapphire-turtle/sapphire-agent/compare/sapphire-agent-server-v0.14.0...sapphire-agent-server-v0.15.0) - 2026-12-06

### Added

- *(workspace)* Per-session-profile prompt files merged over the root ones
- *(agent)* Load session-profile prompt files in chat and RPC turns
- *(memory)* Memory tools reach namespaces in the include chain
- *(memory)* Describe the include chain's namespaces in the prompt
- *(memory)* Read-only namespace import
- *(config)* Remote agents, with admin refused and other risks warned
- *(tools)* Per-profile outbound tool switch and a2a_send visibility
- *(a2a)* A2a_send tool for talking to configured remote agents
- *(agent)* Wait on a session's background tasks
- *(serve)* Hold a turn until its background tasks finish
- *(acp)* Do not end a prompt while background tasks run
- [**breaking**] *(workspace)* Sync and embed without the Sapphire Bridge
- *(ambient)* Report the key id from /audio/hello so devices can talk

### Changed

- *(tools)* One turn_offers check for both turn paths' spec filters

### Documentation

- Liaison between agent instances over A2A
- Fix liaison room key and qualify the residual-risk claim
- Say a liaison's imports are visible to the remote agent
- *(memory)* Say read-only namespaces cannot be written; reattach a doc comment
- *(tools)* Point never-ending commands at shell_start over ACP

### Fixed

- *(tools)* Workspace_search and workspace_sync need the fs group
- *(workspace)* Confine profile prompt paths and fail closed on unknown merge
- *(memory)* Refuse a non-string namespace argument instead of using the own one
- *(workspace)* Warn once per unknown merge value; slash paths in verify
- *(workspace)* Note that the example reviewer's file tools need [tools.fs]
- *(a2a)* Label remote text echoed in a2a_send errors as untrusted
- *(tools)* Hide ambient tools from session profiles with remote agents
- *(memory)* Leave read-only namespaces untouched on memory_read
- *(a2a)* Harden a2a_send against a hostile peer
- *(a2a)* Cap the response body a remote agent may send
- *(cli)* Verify lists remote agents before the keys that warn about them
- *(acp)* One holder per session, a break between held replies, no blank ones

### Testing

- *(memory)* Background subagents scope the whole include chain
- *(memory)* Cover the import upgrade-and-rewalk path
- *(config)* Workspace layer cannot give an admin profile remote agents
- *(config)* Fold the liaison test helpers into one



## [0.14.0](https://github.com/sapphire-turtle/sapphire-agent/compare/sapphire-agent-server-v0.13.1...sapphire-agent-server-v0.14.0) - 2026-11-20

### Added

- *(mcp)* An rmcp transport that carries MCP over ACP mcp/message
- *(mcp)* Run McpClient over ACP and classify its tools by annotations
- *(acp)* Offer and run per-session tools in a turn
- *(acp)* Accept client MCP servers over ACP (mcp/message)
- *(acp)* Keep tool-list subscriptions alive; make client tool names collision-free
- *(channel)* Cache attachment originals for seven days
- *(tools)* Read local image files as multimodal results
- *(tools)* Save conversation-owned attachment originals
- *(channel)* Receive and cache non-image attachments
- *(agent)* Scope attachment saving to channel conversations
- *(config)* Add ToolGroup and the session/permission profile types
- [**breaking**] *(tools)* Register by group, guard the definitions on the opened path
- Let an unattended task declare its session profile
- *(config)* Add per-room channel blocks
- *(channel)* Telegram inbound topics as composite rooms
- *(channel)* Telegram outbound — 4096-character chunking, topic-aware send
- *(channel)* Telegram attachments and channel wiring; seed routing from per-room blocks

### Changed

- [**breaking**] *(config)* Bind session profiles on the declaration side
- [**breaking**] *(policy)* Carry group and kind on the spec, decide with allow
- [**breaking**] Let both turn loops decide through allow
- Times are jiff's, not chrono's (RUSTSEC-2026-0543)

### Documentation

- *(acp)* Document tools a client provides over MCP over ACP
- *(tools)* Document attachment retention and image reading
- Telegram and per-room blocks in the example config and READMEs

### Fixed

- *(acp)* Wait for client MCP tools only before the first turn, install them once
- *(channel)* Shrink oversized images and tell the model about dropped attachments
- *(tools)* Make the image_read tilde check cross-platform
- *(channel)* Scope the lossless-root test to the platform that can create it
- *(config)* Preserve admin profile key and clarify migration
- *(config)* Restore the duplicate room binding guard
- *(policy)* Restore the lost coverage and kill the second kind source
- Keep the room binding governing ordinary channel turns
- Complete task 6 end-to-end coverage
- The unattended turn's one resolved profile governs everything it touches
- *(config)* Preserve room order and reject cross-channel duplicates
- *(channel)* Validate Telegram tokens and advance past closed queues
- *(channel)* Route Telegram media captions with drop notes
- Carry telers dependency policy and validate Telegram user ids

### Other

- Clean the accumulated review residue

### Testing

- *(acp)* Round-trip a client-provided MCP tool
- *(acp)* Wait for the initialize reply before sending the next request
- *(acp)* Wait for the initialize reply in the load-then-prompt test too
- *(provider)* Pin image tool-result serialization



### Changed

- Times are jiff's, not chrono's, which is unmaintained (RUSTSEC-2026-0543). Session logs, transcripts and caches read and write as before (RFC 3339). chrono is left only where a dependency's API takes it: the `cron` crate's schedules (`HeartbeatTask::next_after` converts at the edge) and the A2A message timestamp.
- sapphire-framework 0.29, corundum-framework 0.13.

## [0.13.1](https://github.com/sapphire-turtle/sapphire-agent/compare/sapphire-agent-server-v0.13.0...sapphire-agent-server-v0.13.1) - 2026-11-09

### Added

- *(tools)* Background tasks and background subagents ([#380](https://github.com/sapphire-turtle/sapphire-agent/pull/380))
- *(autonomous)* A consult room where autonomous sessions ask a person (ask_human) ([#381](https://github.com/sapphire-turtle/sapphire-agent/pull/381))
- *(workspace)* Init seeds a suggested character, CHARACTER.md ([#382](https://github.com/sapphire-turtle/sapphire-agent/pull/382))
- The first conversation introduces the default character ([#383](https://github.com/sapphire-turtle/sapphire-agent/pull/383))
- *(tools)* Run shell commands in the background ([#384](https://github.com/sapphire-turtle/sapphire-agent/pull/384))
- *(api)* Reasoning_effort setting for openai_compatible providers



## [0.13.0](https://github.com/sapphire-turtle/sapphire-agent/compare/sapphire-agent-server-v0.12.1...sapphire-agent-server-v0.13.0) - 2026-11-06

### Added

- *(workspace)* Download and install the default avatar ([#340](https://github.com/sapphire-turtle/sapphire-agent/pull/340)) ([#370](https://github.com/sapphire-turtle/sapphire-agent/pull/370))
- Install the default avatar when the GUI finds none ([#373](https://github.com/sapphire-turtle/sapphire-agent/pull/373))

### Other

- [**breaking**] *(deps)* sapphire-framework 0.28, corundum-framework 0.11

## [0.12.1](https://github.com/sapphire-turtle/sapphire-agent/compare/sapphire-agent-server-v0.12.0...sapphire-agent-server-v0.12.1) - 2026-11-04

### Other

- sapphire-framework 0.27.1 and corundum 0.9.1 ([#365](https://github.com/sapphire-turtle/sapphire-agent/pull/365)); tokio 1.54.1, uuid 1.29.0, rmcp 3.8.0, bevy 0.20.1 and sherpa-onnx 2.0.1

## [0.12.0](https://github.com/sapphire-turtle/sapphire-agent/compare/v0.11.2...v0.12.0) - 2026-11-04

### Changed

- The agent's app server as a library, which both sapphire-agent editions run. Published as a binary crate up to 0.8.0, it resumes at 0.12.0 with the editions' version; see [`headless/CHANGELOG.md`](../../headless/CHANGELOG.md) for the user-visible changes (API keys under room profiles, avatar tools and files, image attachments)
- Built on sapphire-framework 0.26 (server API 6) and sapphire-agent-core 0.11
