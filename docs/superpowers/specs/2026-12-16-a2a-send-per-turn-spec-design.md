# `a2a_send`: a per-turn spec that lists only this profile's remote agents

Issue: sapphire-turtle/sapphire-agent#414 (with its sibling #415, decided
separately — see "Not in scope").

Status: spec only, no implementation, per the spec-first rule.

## The problem

`A2aSendTool` builds its `ToolSpec` once, at registration
(`crates/sapphire-agent-server/src/tools/a2a_tools.rs`, `A2aSendTool::new`):

- `description` ends with a listing of **every** `[remote_agent.*]` name and
  description;
- `input_schema.properties.agent.enum` is **every** configured name.

Registration happens once per process (`tools/mod.rs`,
`default_tool_set`: the tool is pushed when `!config.remote_agents.is_empty()`),
so the spec is shared by all sessions. The session profile is resolved per
turn and enforced at execute time (`send()`: `profile.remote_agents` decides
whether `agent` is allowed), so access is correct — but a session whose
profile lists only `guest` still *sees* the names and descriptions of every
other remote agent, e.g. a booking agent it may never call.

Two consequences worth naming:

1. **A leak of operator-written names.** Small, but real: the issue asks
   whether remote agents count as private. The design below treats them as
   private-by-default, because the tool already refuses to name *any* agent
   to a profile with no remote agents (`NO_REMOTE_AGENTS`), and it would be
   odd for that refusal to be the only place the boundary is drawn.
2. **A spec that contradicts itself.** A session may be offered `a2a_send`
   and then be told, in the same turn, that the agent it just read about is
   "not available to this session profile". Narrowing the spec removes that
   contradiction, which is the more practical reason to do this.

## Design

### 1. Per-turn specialization, in the existing place

`serve/mod.rs` already narrows the turn's tool list twice: `turn_offers`
(per-profile visibility) and `avatar_tools::specialize_specs` (per-avatar
`enum`s). `a2a_send` joins the second step.

New function in `a2a_tools.rs`:

```rust
/// Narrow `a2a_send` to the remote agents this turn's session profile may
/// use: the description lists only those, and so does the `agent` enum.
/// A profile with no remote agents keeps the tool out of its list entirely
/// (`profile_offers` already does that); anything else left unspecialised
/// keeps the full listing, which is the pre-#414 behaviour.
pub(crate) fn specialize_specs(specs: &mut Vec<ToolSpec>, config: &Config, session_profile: &str)
```

Called from `serve/mod.rs` right after the `avatar_tools::specialize_specs`
call, and from the channel-turn path in `agent.rs` at the equivalent point,
so both turn loops behave the same.

### 2. What the narrowed spec says

Given a profile whose `remote_agents` is `["guest"]`:

- `description`: same preamble, then `Remote agents:\n- guest: <desc>` —
  only the allowed names, in sorted order, `(no description)` when unset.
- `input_schema.properties.agent.enum`: `["guest"]`.
- `agent`'s description is unchanged.

A profile with `remote_agents = []` is not offered the tool at all, so
specialization never has to decide what an empty enum means — the
`avatar_tools` case (an empty `enum` is a schema no name can satisfy, and
some providers reject it outright) does not arise. Still, the function is
written to leave the spec untouched rather than emit an empty enum, so a
future caller cannot hit it by accident.

### 3. What stays as it is

- **`send()`'s execute-time check** stays. The spec is a hint to the model;
  the profile check is the boundary. A model that invents an agent name is
  refused exactly as today.
- **The registered spec stays the full one.** It is the fallback for any
  caller that does not specialize, and it is what `ToolSet::execute` sees for
  non-turn callers.
- **Tokens and endpoints** are untouched: still read once at registration
  (#415), still never in the spec.

### 4. Where the listing comes from

`A2aSendTool` keeps `config` (it already holds a clone). The listing and
the enum are derived from **one** helper, a pure function taking
`&Config` and the profile name:

```rust
/// The sorted, deduplicated remote-agent names a profile may use, and the
/// description lines built from them. Both `new()` (full listing) and
/// `specialize_specs` (narrowed listing) call this, so the description
/// string and the enum cannot drift apart.
fn remote_agent_listing(config: &Config, names: &[String]) -> String
```

`new()` builds the description **before** constructing `Self`, so the
formatter must not take `&self` — it takes `&Config` and the name set.
The name set is sorted and deduplicated: the profile allowlist is a `Vec`
and validation does not reject duplicates, while the registered enum is
unique by construction, so duplicates would show up as repeated lines.

## Tests

In `a2a_tools.rs`'s test module, which already has a two-agent config
(`peer`, `other`) and profiles (`liaison` → `peer`, `default` → none):

1. `specialize_narrows_the_enum_and_the_listing_to_the_profiles_agents` —
   profile `liaison`: enum is `["peer"]`, description contains `peer` and
   not `other`.
2. `specialize_leaves_a_profile_with_no_remote_agents_alone` — profile
   `default`: spec unchanged (full listing), because such a session is not
   offered the tool anyway.
3. `specialize_is_a_no_op_for_another_tool` — a spec named `weather` passes
   through untouched.
4. Existing `refuses_*` tests keep passing unchanged: the execute-time
   boundary is untouched.
5. **Provider-boundary regressions, one per turn loop.** The unit tests
   above can all pass while a turn path still advertises the full listing,
   so each loop gets one: a restricted profile's provider sees a spec whose
   description and enum both hold only its agents, and a profile with no
   remote agents is not offered the tool at all. `ScriptedProvider`'s
   `ChatLog` currently records tool *names* only
   (`serve/mod.rs:4228-4240`); it gains a test-only capture of the full
   specs so the assertion can read the description and enum.

## Not in scope

- **#415 (config and tokens snapshotted at registration).** A separate
  decision: whether config reload should reach tools at all. Doing it here
  would mean re-reading `Config` per call, which touches every tool that
  snapshots config, not just this one. Left as its own issue.
- **Hiding the tool from a profile whose agents have no token.** Not a
  live branch: startup rejects a config whose profile-listed agents lack a
  token (see Decisions #2), so a turn never offers `a2a_send` to a profile
  whose agents are all tokenless. The execute-time branch stays as-is.

## Decisions (settled 2026-12-16, from the spec review)

1. **Both the description and the enum narrow.** An enum-only change would
   leave the names and descriptions disclosed — the very thing the issue
   asks about. Private-per-profile is the default, matching the existing
   `NO_REMOTE_AGENTS` refusal that hides the tool entirely from a profile
   with no remote agents.
2. **The token question is moot, not a design choice.** Startup rejects the
   config when a profile-listed agent's token env var is unset or empty
   (`lib.rs` load path calls `missing_remote_agent_tokens` and bails), so
   a configured turn never meets a tokenless agent. The execute-time
   missing-token branch in `send()` is a belt-and-braces path for callers
   that skip the startup check; the spec does not change it, and does not
   offer a "drop the tool for tokenless profiles" variant on a premise
   that cannot occur in practice.

## Exact call sites

Verified against `origin/main` at the time of writing; the anchor is the
surrounding code, not the line number.

- `crates/sapphire-agent-server/src/serve/mod.rs`, in `run_llm_turn`
  (starts :3320): immediately after the `crate::tools::avatar_tools::
  specialize_specs(&mut tool_specs, …)` call at :3557, with `session_profile`
  already resolved at :3343 and the `turn_offers` retain just above at :3546.
- `crates/sapphire-agent-server/src/agent.rs`, in
  `handle_message_with_origin`: immediately after the `specs.retain(…
  turn_offers …)` block at :738-748, with `profile_name` resolved at :631-633.
  Avatar specialization does not run on this path today, so the new call is
  additive here rather than a second narrowing of an existing one.

## Review notes (self-review, 2026-12-16)

Checked the spec's claims against `origin/main`:

- The two narrowing sites and the resolved-profile bindings exist as cited.
- `profile_offers` (`tools/mod.rs:428`) already hides `a2a_send` from a
  profile with no `remote_agents`, so the "empty enum" case genuinely cannot
  reach a turn; the spec's decision to leave such a spec untouched is a
  belt-and-braces rule, not a live branch.
- The test fixtures the plan leans on exist in `a2a_tools.rs` (`config()`
  defines `peer`/`other` and profiles `liaison`/`default`), so tests 1-3 are
  writable without new fixtures.
- One correction to the draft: the channel path's narrowing block is at
  :738-748, not :748, and the serve path's profile binding is at :3343, not
  :3542. Both are now stated above.

The subagent review gate ran on 2026-12-16 and returned **Issues Found**
(three findings, all addressed above): the open questions reopened the
core decision and mis-stated the token premise; the shared formatter had
no receiver reachable from a free function and no dedup story; and the
unit tests could pass while a turn path still advertised the full listing.
The formatter is now a pure `&Config` function with sorted, deduplicated
names; the questions are settled as Decisions; and each turn loop gets a
provider-boundary regression. This was a spec-only draft PR, which the
rules exempt from the gate; flagged here so the next round can re-run it
if the spec is promoted.