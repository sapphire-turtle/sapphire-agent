# Interrupting a channel turn — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** A message sent to a room while its turn runs reaches the model at the next round, and `!stop` cancels the turn outright.

**Architecture:** `Agent` gains a per-`ConversationKey` map of active turns (inbox + `CancellationToken`). `handle_message_with_origin` either queues into the active turn, cancels it, or becomes the active turn; the turn loop drains the inbox before each provider call and once more before it ends, and races its provider call and tool joins against the token.

**Tech Stack:** Rust, tokio, `tokio_util::sync::CancellationToken` (already a dependency).

**Spec:** `docs/superpowers/specs/2026-12-17-channel-turn-interrupt-design.md`

## Global Constraints

- Stop words: the whole trimmed content equals `!stop` or `/stop` (ASCII case-insensitive). Nothing else stops.
- Stop reply: `⏹ Stopped.`; idle reply: `Nothing is running.`
- Tool result text for a call cut off by stop: `The user stopped this turn before the tool finished.`
- Commit scope: `(channel)` for code (agent scope — goes to the changelog), `(test)` never needed. End commits with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`.
- Run tests with `cargo test -p sapphire-agent-server` ; `cargo clippy -p sapphire-agent-server --all-targets -- -D warnings` must pass.

## Review Focus

- A message arriving in the instant between the final drain and the turn deregistering must not be lost — drain and deregister happen under one lock (Task 1, `a_message_queued_after_the_answer_extends_the_turn`).
- A message queued in a turn that ends by provider error must still be answered (Task 1, `messages_left_by_a_failed_turn_start_the_next_one`).
- `!stop` in one room must not touch another room's turn (Task 2, `stop_only_reaches_its_own_room`).
- After a stop mid-tool, the next turn's history must have a `tool_result` for every `tool_use` (Task 2, `stop_mid_tool_leaves_paired_history`).
- Threads are separate conversations: a message in a thread is not steered into the room's main turn — falls out of keying by `ConversationKey`; no extra test.

---

### Task 1: Steer — queue mid-turn messages into the running turn

**Files:**
- Modify: `crates/sapphire-agent-server/src/agent.rs`

**Interfaces:**
- Produces:
  - `struct ActiveTurn { inbox: Vec<crate::channel::IncomingMessage>, cancel: tokio_util::sync::CancellationToken }` (private to `agent.rs`)
  - field `active_turns: Mutex<HashMap<ConversationKey, ActiveTurn>>` on `Agent`, replacing `turn_locks` (doc comment moved over and rewritten: the active record, not a lock, now keeps one turn per conversation)
  - `async fn enter_turn(&self, key: &ConversationKey, incoming: IncomingMessage) -> Option<CancellationToken>` — `Some(token)` when this call registered a new active turn; `None` after pushing `incoming` into the existing one's inbox.
  - `async fn drain_inbox(&self, key: &ConversationKey) -> Vec<IncomingMessage>` — takes the inbox, leaves the record.
  - `async fn finish_or_drain(&self, key: &ConversationKey) -> Vec<IncomingMessage>` — under one lock: if the inbox is empty remove the record and return empty; else take and return the inbox, keeping the record.
  - `async fn leave_turn(&self, key: &ConversationKey) -> Vec<IncomingMessage>` — removes the record, returns its leftover inbox.
  - `async fn leave_and_redispatch(self: &Arc<Self>, key: &ConversationKey)` — `leave_turn`, then `dispatch` each leftover in order (the first registers a new turn, the rest queue behind it).

- [ ] **Step 1: Rewrite `a_second_message_in_the_room_waits_for_the_turn_in_progress` as `a_message_mid_turn_is_read_by_the_turn_in_progress`**

Same script (tool call, `"first done"`, `"second done"`) and the same `tokio::join!` of `"first"` and `"second"`. Either message may win the race to start the turn, so assert symmetrically:

```rust
assert_eq!(calls.len(), 2, "one turn, two rounds; the third reply is never asked for");
assert!(mentions(&calls[1], "first") && mentions(&calls[1], "second"),
    "the second round sees both messages");
```

Update its doc comment: the 2026-12-08 interleaving is still prevented, now by queueing rather than waiting.

- [ ] **Step 2: Add `a_message_during_a_tool_is_read_next_round`**

The deterministic form of Step 1. Add a test tool `GateTool` to the test module (`name = "gate"`, `ToolKind::Read`; `execute` calls `started.notify_one()` on a `tokio::sync::Notify`, then awaits `release.notified()`), registered next to `EchoTool` through `build_test_agent_with_tools(.., Some((config, toolset)))` with the same `[anthropic]` test config the builder uses. Script: `gate` call, then `"done"`. Spawn the turn for `"first"`; await `started`; `handle_message(incoming("late"))` returns `Ok` at once; `release.notify_one()`; join.

```rust
assert_eq!(calls.len(), 2);
assert!(mentions(&calls[1], "late"));
assert_eq!(bodies, vec!["done".to_string()]);
```

- [ ] **Step 3: Add `a_message_queued_after_the_answer_extends_the_turn`**

Drives `finish_or_drain` directly: build an agent, `enter_turn` for the key with `"a"`, then `enter_turn` with `"b"` (returns `None`), then `finish_or_drain` returns `["b"]` and the record remains; a second `finish_or_drain` returns empty and `enter_turn` with `"c"` now returns `Some`.

- [ ] **Step 4: Add `messages_left_by_a_failed_turn_start_the_next_one`**

A message that arrives while the failing provider call is open is never drained, so the error exit must hand it on. The scripted stub cannot hold a call open, so test at the helper level: script `[reply("second answered")]`; `enter_turn(key, incoming("a"))` → `Some`; `enter_turn(key, incoming("queued"))` → `None`; `agent.leave_and_redispatch(&key).await`; poll (10 s timeout) until `sent` holds `"second answered"`; assert the provider's only call mentions `"queued"`.

- [ ] **Step 5: Run the four tests, see them fail**

Run: `cargo test -p sapphire-agent-server -- a_message_ messages_left_by`
Expected: FAIL (call counts / missing helpers).

- [ ] **Step 6: Implement**

In `handle_message_with_origin`: replace the `turn_locks` acquisition with `let Some(cancel) = self.enter_turn(&key, incoming.clone()).await else { return Ok(()) };` (`cancel` is unused until Task 2 — name it `_cancel` for now). The entering message itself is not put in the inbox. In the loop, before `maybe_compress`, when `round > 0` (or any drain after the first call), `drain_inbox` and append each with `build_user_message` + `persist`. Replace the no-tool-calls `break` with: send the reply as today, then `let late = self.finish_or_drain(&key).await; if late.is_empty() { break } else { append them; restart typing; continue }`. Every other exit (provider error `return`, round-limit `break`) calls `leave_and_redispatch`; the function must not return with the record still present.

Messages appended mid-turn: log `info!("Steering turn for {key:?} with a message from {}", m.sender)`.

- [ ] **Step 7: Run the whole crate's tests**

Run: `cargo test -p sapphire-agent-server`
Expected: PASS, including `session_reset_starts_the_room_over_after_the_turn` and `typing_is_not_restarted_after_the_turns_last_send`.

- [ ] **Step 8: Commit**

```bash
git add crates/sapphire-agent-server/src/agent.rs
git commit -m "feat(channel): a message sent mid-turn reaches the turn in progress"
```

### Task 2: Stop — `!stop` cancels the running turn

**Files:**
- Modify: `crates/sapphire-agent-server/src/agent.rs`
- Modify: `crates/sapphire-agent-server/config.example.toml` (the `[tools.tool_rounds]` note near line 512: one line saying a channel turn can be stopped with `!stop`)

**Interfaces:**
- Consumes: `ActiveTurn`, `enter_turn`, `leave_and_redispatch`, `GateTool` from Task 1.
- Produces: `fn is_stop_word(content: &str) -> bool` (free function in `agent.rs`); `async fn stop_turn(&self, key: &ConversationKey) -> bool` — cancels the key's token, `true` if a turn was running.

- [ ] **Step 1: Write the tests**

- `stop_words_are_exact`: `is_stop_word` true for `"!stop"`, `" /STOP \n"`; false for `"stop"`, `"!stop now"`, `"please !stop"`.
- `stop_mid_tool_leaves_paired_history`: GateTool turn (script: `gate` call, then `"after"`); await `started`; `handle_message(incoming("!stop"))`; join the turn (must finish within 10 s, never releasing the gate). Assert `bodies == ["⏹ Stopped."]`, `calls.len() == 1`, then a new turn `"next"` with script reply `"ok"`: its provider call's history has a `ToolResult` for `gate`'s call id whose text is `The user stopped this turn before the tool finished.`, and no message mentions `"!stop"`.
- `stop_during_the_provider_call`: an agent on `StubProvider::new_hanging()` (add `build_test_agent_with_provider(provider: StubProvider, custom: Option<(Config, Arc<ToolSet>)>) -> (TestAgentHandles, ChatLog)` and make `build_test_agent_with_options` delegate to it); wait for `entered >= 1`, send `!stop`, join; assert `dropped >= 1` and `bodies == ["⏹ Stopped."]`.
- `stop_with_nothing_running`: `handle_message(incoming("!stop"))` on a fresh agent → `bodies == ["Nothing is running."]`, provider never called.
- `stop_only_reaches_its_own_room`: GateTool turn in `test-room`; `!stop` with `room_id = "other-room"` → that room gets `Nothing is running.`; release the gate; the first turn completes normally with its scripted reply.

- [ ] **Step 2: Run them, see them fail**

Run: `cargo test -p sapphire-agent-server stop_`
Expected: FAIL (`is_stop_word` undefined).

- [ ] **Step 3: Implement**

At the top of `handle_message_with_origin`, before `enter_turn`: if `is_stop_word(&incoming.content)`, `stop_turn(&key)`; when it returns `false` send `Nothing is running.` to the room; return `Ok(())` either way (the stopped turn sends `⏹ Stopped.` itself, so the reply follows the stop rather than racing it). Rename `_cancel` to `cancel`. Wrap `provider.chat(..)` in `tokio::select! { r = .. => r, () = cancel.cancelled() => { stopped; break-out } }` and the tool-join loop likewise, keeping the `JoinHandle`s so a cancel calls `.abort()` on each still running. On cancel after the `tool_use` message was pushed: build `ChatMessage::tool_results_with_images` with the finished results plus the stop text for every outstanding call id, push and persist it (only if `tool_use_persisted`). Then the shared stop exit: scrub images as at the normal end, `typing_keepalive.stop()`, `stop_typing`, send `⏹ Stopped.`, `leave_and_redispatch`, no prefetch, honour `reset_requested` as the normal end does. Log `info!("Turn for {key:?} stopped by the user")`.

- [ ] **Step 4: Update `config.example.toml` and the `round_limit` comment in `agent.rs`** — the comment saying Matrix and Discord cannot cancel a turn is now false; say the budget stays `Unattended` because a channel turn usually runs with nobody watching, `!stop` notwithstanding.

- [ ] **Step 5: Run everything**

Run: `cargo test -p sapphire-agent-server && cargo clippy -p sapphire-agent-server --all-targets -- -D warnings`
Expected: PASS, no warnings.

- [ ] **Step 6: Commit**

```bash
git add crates/sapphire-agent-server/src/agent.rs crates/sapphire-agent-server/config.example.toml
git commit -m "feat(channel): !stop cancels the turn running in the room"
```

### Task 3: Review fixes — races at the turn's edges (post-review)

**Files:**
- Modify: `crates/sapphire-agent-server/src/agent.rs`
- Modify: `docs/superpowers/specs/2026-12-17-channel-turn-interrupt-design.md`
- Modify: `README.md`

**Findings addressed (from the PR #462 review):**

1. *Critical — steered messages lost when `!stop`/`!reset` races `steer()`.*
   A message drained into a turn that is already cancelled (or reset-marked)
   lands in a history that is about to be dropped or left unanswered. Fix:
   `drain_inbox` returns nothing while `turn.cancel.is_cancelled() ||
   turn.reset_by_room`, so the messages stay queued and `leave_and_redispatch`
   starts the next turn with them — after `!reset`, in the fresh session.
2. *A panicking tool left an unpaired `tool_use`.* Both join arms now push a
   `tool_result` (`The tool panicked: {e}`), keeping the pairing invariant.
3. *`!stop` could not interrupt compaction.* The loop head checks
   `cancel.is_cancelled()` before steering or compressing, and
   `maybe_compress` runs under `select!` with the token.
4. *Docs.* The spec now describes `ActiveTurn` (not `turn_locks`), the reset
   word, the no-drain rule and the panic result; the README's Channels bullet
   documents steer / `!stop` / `!reset`.

**Tests:** `a_cancelled_turn_drains_nothing`,
`a_message_queued_before_the_stop_starts_the_next_turn`,
`a_message_queued_before_the_reset_runs_in_the_new_session`,
`a_panicked_tool_leaves_a_paired_history`.
