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

`A2aSendTool` keeps `config` (it already holds a clone) and exposes the
listing it would build for a given name set, so the description string is
built in one place and cannot drift from the enum. Concretely: a private
`fn listing(&self, names: &[String]) -> String` used by both `new()` and
`specialize_specs`.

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

## Not in scope

- **#415 (config and tokens snapshotted at registration).** A separate
  decision: whether config reload should reach tools at all. Doing it here
  would mean re-reading `Config` per call, which touches every tool that
  snapshots config, not just this one. Left as its own issue.
- **Hiding the tool from a profile whose agents have no token.** Today
  `agents` drops tokenless agents and `send()` says so at execute time.
  Specializing the enum to only tokened agents would be tidier, but it makes
  the spec depend on process environment at turn time; not worth it.

## Open questions for Fumito

1. Is "remote agent names are private per profile" the right default, or
   should the listing stay full and only the enum narrow? (The design above
   narrows both.)
2. Should `a2a_send` be dropped from a profile that lists agents but none of
   them has a token, rather than offered and refused at execute time?## Exact call sites

- `crates/sapphire-agent-server/src/serve/mod.rs:3557` — immediately after
  the `avatar_tools::specialize_specs` call, with the `session_profile`
  already resolved at :3542.
- `crates/sapphire-agent-server/src/agent.rs:748` — immediately after the
  `turn_offers` `retain` block, with `profile_name` in scope (resolved at
  :631-633). This is the first per-turn spec narrowing on the channel path
  (avatar specialization exists only on the serve path today), so the new
  call is additive there.