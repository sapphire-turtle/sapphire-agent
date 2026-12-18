# Interrupting a channel turn — design

## Intent

A Matrix (or Discord, Telegram) room is a conversation, but today a message
sent while the agent is working waits until the whole turn ends
(`turn_locks` in `agent.rs`). A long investigation cannot be told "stop, we
already know the answer". The room should be able to speak into a turn in
flight, and to stop it outright.

## Goals

- **Steer.** A message that arrives while the room's turn is running is
  queued, and the turn appends it to the history as a user message before its
  next provider call. The model reads it and may wrap up on its own.
- **Stop.** A message whose whole trimmed text is `!stop` (or `/stop`) cancels
  the running turn at once — the provider call or the tools in flight — and the
  agent replies `⏹ Stopped.`. With no turn running, it replies that nothing is
  running. `!stop` never enters the history.
- Applies to every channel turn, since all three channels and heartbeat/timer
  triggers go through `handle_message_with_origin`.

## Non-goals

- Autonomous runs and ACP/RPC turns (`run_llm_turn`): not room turns; ACP has
  its own cancel.
- The `[tools.tool_rounds]` budget for channel turns stays `Unattended`.

## Anti-goals

- A queued message is never lost: one the turn did not read (it ended by
  error, round limit or `!stop`) starts the next turn as today.
- History stays well-formed: every `tool_use` keeps a `tool_result`.

## Approaches

1. **Steer + stop (chosen).** Queue between rounds, plus a stop word that
   cancels.
2. Steer only — cheaper, but cannot stop a long-running tool.
3. Stop only — abrupt; the model gets no chance to summarise.

Picked 1 by the user.

## Design

- Per `ConversationKey`, an *active turn* record (`ActiveTurn`): an inbox
  (`Vec<Queued>`), a `CancellationToken`, and a `reset_by_room` flag, held in a
  map on `Agent` (`active_turns`). The record replaces the old per-room
  `turn_locks` mutex: it is what makes the room's state visible to a stop or
  reset arriving mid-turn.
- `handle_message_with_origin` on entry: if the content is a stop word, cancel
  the key's active turn (or say none is running) and return. If it is a reset
  word (`!reset` / `/reset`), mark the key's record `reset_by_room` and cancel
  it — or, with no turn running, take a record of its own and leave at once,
  so the reset still runs. Otherwise, if a turn is active for the key, push
  into its inbox and return. Otherwise register itself as active and run as
  today.
- Before each provider call after the first, drain the inbox: append each
  message (`build_user_message`, persisted) to history. When the model answers
  with no tool calls, drain once more; if anything was there, append it and
  loop instead of ending. The drain and the clearing of the active record are
  separate steps (`drain_inbox`, then `leave_and_redispatch`), not one lock.
- Cancellation: the provider call, the compaction pass and the join of tool
  handles run under `select!` with the token, and the loop head checks the
  token before steering or compressing. On cancel, abort the tool handles
  (shell children die through `kill_on_drop`), push a `tool_result` saying the
  user stopped the turn for each outstanding call, persist, stop typing, send
  `⏹ Stopped.`. A cancelled or reset-marked turn drains no inbox: what is
  queued stays for the next turn, so a message arriving before the cancel is
  seen is not lost. A message drained in the window before the cancel is
  noticed is answered only when the room sends its next message — a narrow,
  pre-existing race, not one this design closes.
- A panicking tool task still pushes a `tool_result` (saying the tool
  panicked), so no `tool_use` is ever left unpaired.
- The reset itself runs in `leave_and_redispatch`, while the record still
  holds the room, so no turn starts halfway through it; messages queued
  before the reset then run in the fresh session.
- On any exit other than the final drain (error, round limit, cancel), leftover
  inbox messages are re-dispatched as a fresh turn after the record is cleared.
- Heartbeat/timer turns share the key and so are steerable and stoppable too.

## Left to the builder

Names of types and helpers; exact reply wording; tests with the existing stub
provider in `agent.rs` covering steer, final-drain, stop mid-tool, stop idle,
and leftover redispatch.
