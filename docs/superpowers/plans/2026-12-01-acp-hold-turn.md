# ACP Hold-Turn Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** An ACP prompt is not answered while its session has background subagents or commands; each completion resumes the model inside the same prompt.

**Architecture:** `BackgroundTasks` gains an async wait woken by a `tokio::sync::Notify`. A new `TurnHost` method says whether a host holds its turn and gives a release token; `TurnLoop::run` waits at the reply branch when it does. ACP implements it, and a newer prompt on the session fires the older turns' release tokens.

**Tech Stack:** Rust, tokio, `tokio_util::sync::CancellationToken`.

**Spec:** `docs/superpowers/specs/2026-12-01-acp-hold-turn-design.md`

## Global Constraints

- Paths are under `crates/sapphire-agent-server/` unless noted.
- Only ACP holds; every other host keeps the trait default (`None`).
- `TaskKind::Question` never holds a turn.
- Neither cancel nor release stops a background task.
- Commits end with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`.

## Review Focus

- A task finishes between the wait's check and its sleep: must wake (Task 1).
- `background_task cancel` or session teardown ends the last task: must wake, not hang (Task 1).
- The completion message cannot be saved: the turn ends, the inbox keeps it, no loop (Task 2).
- A second prompt arrives without `session/cancel`: the first gets `end_turn`, the second holds (Task 3).
- Esc during the hold: `cancelled`, task still running, result reaches the next prompt (Task 3).

---

### Task 1: Waiting on the registry

**Files:** Modify and test: `src/background.rs`

**Interfaces:**
- Produces: `pub(crate) async fn wait_for_completion(&self, session: &str) -> bool` on `BackgroundTasks`. `true` once the session's inbox is non-empty (checked first); `false` when the inbox is empty and no non-question task is running.

- [ ] **Step 1: Write the failing tests** (`#[tokio::test]`, each wait wrapped in a 5 s `tokio::time::timeout`; use the module's `kind`, `fin` and `question` helpers)
  - `wait_returns_false_with_nothing_running`: unknown session → `false`.
  - `wait_ignores_questions`: only a registered question → `false`.
  - `wait_returns_true_for_an_undelivered_completion`: complete before waiting → `true`.
  - `wait_wakes_on_complete`: spawn the wait, `tokio::task::yield_now()`, assert `!handle.is_finished()`, `complete` → `true`.
  - `wait_wakes_on_cancel`: same, `cancel` → `true`.
  - `wait_wakes_on_teardown`: same, `cancel_all` → `false`.
  - `wait_wakes_on_discard`: same, `discard` → `false`.
  - `wait_is_per_session`: waiting on `"a"`, completing in `"b"` leaves it pending; completing in `"a"` → `true`.
- [ ] **Step 2:** `cargo test -p sapphire-agent-server background::` — fails to compile: no `wait_for_completion`.
- [ ] **Step 3: Implement.** Add `changed: tokio::sync::Notify` to `BackgroundTasks` (both constructors). Call `notify_waiters()` after the state change in `complete`, `cancel`, `cancel_all`, `discard`, `close_question`, `follow_up`, `rollback_delivery`. The wait loops; the waiter must be registered before the check, or a completion between the two is lost:

```rust
let changed = self.changed.notified();
tokio::pin!(changed);
changed.as_mut().enable();
// check under the lock and return here
changed.await;
```

  Do not hold the registry lock across the await.
- [ ] **Step 4:** same command — passes.
- [ ] **Step 5:** Commit `feat(agent): wait on a session's background tasks`.

### Task 2: Holding in the turn loop

**Files:** Modify and test: `src/serve/mod.rs`

**Interfaces:**
- Consumes: `wait_for_completion` (Task 1).
- Produces: on `TurnHost`: `fn hold_for_background(&self) -> Option<tokio_util::sync::CancellationToken> { None }`. `Some` means the main turn holds; a cancelled token releases it, and stays cancelled for the rest of the turn.

- [ ] **Step 1: Write the failing tests** next to `a_completion_is_prepended_to_the_next_turn`, with a test host `HoldingHost { release: CancellationToken, chunks: std::sync::Mutex<Vec<String>> }`. `CompletesTasks` and `finished_task_pending` supply tasks. Use a 5 s timeout around each turn.
  - `a_holding_turn_resumes_when_a_task_finishes`: script `[final_round("started"), final_round("all done")]`, one pending task. Spawn the turn, wait until `chunks == ["started"]`, assert the turn is unfinished, `complete_task(.., "found it")`. Outcome text is `"started\n\nall done"`; persisted messages are user, assistant, user (text contains `found it`), assistant; `!has_pending_or_inbox`.
  - `a_holding_turn_waits_for_every_task`: two pending tasks, three replies; complete one, wait for the second chunk, assert unfinished, complete the other → finished with three chunks.
  - `a_released_hold_ends_the_turn_and_keeps_the_task`: cancel the token while held → text `"started"`, `TurnStop::Replied`, task still in `background.pending(sid)`.
  - `an_already_released_turn_does_not_hold`: token cancelled before the turn → ends after one reply.
  - `a_host_that_does_not_hold_returns_at_once`: `NullProgress`, a pending task → ends after one reply.
  - `a_held_completion_that_cannot_be_saved_ends_the_turn`: `acp-unsaved` style session as in `a_completion_whose_message_was_not_saved_is_redelivered`, task completed while held → text `"started"`, `has_inbox(sid)`.
- [ ] **Step 2:** `cargo test -p sapphire-agent-server serve::tests` — fails: `hold_for_background` is not a member of `TurnHost`.
- [ ] **Step 3: Implement.** Read the token once before the loop: `Some` only when `self.persistence` is `Some` and `subagent_depth == 0`. In the `!resp.has_tool_calls()` arm, after the existing append and `message_chunk`, before `break`:
  - no token, or token cancelled → break as today;
  - `tokio::select! { biased; () = token.cancelled() => break as today, more = wait_for_completion => … }`;
  - `more == false` → break as today;
  - otherwise build an empty `ChatMessage::user("")`-equivalent with no parts, `place_completions(.., Placement::Back)`; `false` (another turn took them) → wait again without calling the provider;
  - `append_message_paired`; failed → `rollback_delivery` and break as today; saved → `commit_delivery`, push to `history`, `continue` the outer loop. Do not touch `round`.
- [ ] **Step 4:** same command — passes.
- [ ] **Step 5:** Commit `feat(serve): hold a turn until its background tasks finish`.

### Task 3: ACP holds, and a newer prompt releases

**Files:** Modify and test: `src/serve/acp.rs`

**Interfaces:**
- Consumes: `TurnHost::hold_for_background` (Task 2).
- Produces: `AcpSession::turns: HashMap<u64, TurnTokens>`, `struct TurnTokens { cancel: CancellationToken, release: CancellationToken }`; `AcpProgress::hold: Option<CancellationToken>`.

- [ ] **Step 1: Write the failing tests** near `session_cancel_ends_the_turn_with_cancelled`. Open the session over the socket, resolve its agent session id, register a `Subagent` task in `state.background` directly, then prompt.
  - `a_prompt_is_not_answered_while_a_task_runs`: after the first `agent_message_chunk`, no frame with the prompt's id arrives for 200 ms; complete the task → a second chunk, then `stopReason == "end_turn"`.
  - `cancelling_a_held_prompt_keeps_the_task_and_its_result`: cancel while held → `"cancelled"`, task still pending; complete it, prompt again → the provider log's last call has the first reply and the completion text in its messages, and the reply is `end_turn`.
  - `a_second_prompt_releases_the_first`: prompt id 2 held, send prompt id 3 → id 2 answers `end_turn`; id 3 unanswered until the task completes, then `end_turn`.
  - `a_detached_host_does_not_hold`: extend the existing detached-host test: `host.detached().hold_for_background().is_none()`.
- [ ] **Step 2:** `cargo test -p sapphire-agent-server serve::acp` — the prompt is answered at once, so the new tests fail.
- [ ] **Step 3: Implement.** `AcpProgress::new` sets `hold: None` (which is what keeps detached copies from holding); the prompt handler sets `progress.hold = Some(release)` as it does `session_tools`. In the lock that inserts the new turn, cancel `release` of every turn already in `turns` first. `release` is a fresh token; `cancel` stays the connection's child, and `session/cancel` fires only `cancel`.
- [ ] **Step 4:** Rewrite the module doc's "A cancelled turn's future is dropped" bullet: history is re-read from storage each turn, so what was appended before the drop is in the next turn's context. Add one sentence on holding.
- [ ] **Step 5:** same command — passes.
- [ ] **Step 6:** Commit `feat(acp): do not end a prompt while background tasks run`.

### Task 4: Tell the model and the operator

**Files:** Modify and test: `src/tools/client_tools.rs`; modify `config.example.toml`

- [ ] **Step 1:** In `shell_start_points_at_background_shell`, also assert the description contains `The turn does not end while such a background command runs, so start one that never exits on its own with shell_start.`
- [ ] **Step 2:** `cargo test -p sapphire-agent-server shell_start_points_at_background_shell` — fails.
- [ ] **Step 3:** Append that sentence, after a space, to the `shell_start` description. In `config.example.toml`'s `[tools.background]` comment, after "between tool rounds.", add: `Over ACP the prompt is not answered until the session's background subagents and commands have finished.` (wrapped to the block's width).
- [ ] **Step 4:** Same test passes; then `cargo fmt --check`, `cargo clippy -p sapphire-agent-server --all-targets -- -D warnings`, `cargo test -p sapphire-agent-server` all clean.
- [ ] **Step 5:** Commit `docs(tools): point never-ending commands at shell_start over ACP`.
