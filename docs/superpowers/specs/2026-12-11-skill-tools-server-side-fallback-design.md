# Design: skill tools without an ACP client (server-side install fallback)

Date: 2026-12-11
Status: draft (spec only — no implementation)
Issue: #263 (skill tools: server-side install), informed by the 2026-12-10
visibility trace and the unattended-session findings.

## Problem

The four skill tools (`skill`, `skill_install`, `skill_update`,
`skill_uninstall`) are registered unconditionally (`lib.rs:790-808`) but
gated at execution time: `serve/mod.rs:2500-2517` requires
`has_client && client_terminal`, because the bundled resolver script
(`RESOLVE_AND_INDEX_SH`) is designed to run on the *client's* machine
(`$APPDATA/...`, `${XDG_DATA_HOME:-$HOME/.local/share}/sapphire-agent/skills`).

Autonomous and Matrix sessions have no ACP client, so the tools are
invisible there. Concretely: an unattended session cannot run
`skill_install`, and skills had to be copied into the host's XDG skill
directory by hand.

## Goal

A session with no ACP client can still resolve, load, and install skills —
from the agent's own filesystem — without weakening the client-side
contract when a client *is* present.

## Non-goals

- Client-side script execution semantics (unchanged; still the ACP path).
- Scheduled skill updates pulled from remotes.
- Per-profile skill visibility (already handled by session profile skill
  lists, landed alongside #442/#445-era work).
- Any protocol or config change: the `[tools.skills] enabled` switch from
  #442 already gates the family.

## Design decisions

### D1 — Local resolution fallback

When no ACP client is present, resolve skill directories from the *agent's
own* XDG candidates — the same list `RESOLVE_AND_INDEX_SH` already knows
(`$APPDATA/...` on Windows, `${XDG_DATA_HOME:-$HOME/.local/share}/sapphire-agent/skills`
on Linux/macOS) — and never trust client-reported paths.

Rationale: the agent process owns that filesystem. Client-reported paths are
only meaningful when a client is there to execute against them; trusting
them from the server side would let a hostile editor redirect skill
resolution.

### D2 — Same glob, same parser, server-side

Resolution uses the identical globs as the script (`*/SKILL.md`,
`*/skills/*/SKILL.md`) and the identical frontmatter parsing
(`parse_index`, serde_norway), reimplemented as a server-side resolver
module that mirrors the script.

Rationale: one definition of "what a skill is" in the codebase, so the two
resolution paths cannot drift.

### D3 — Install target

`skill_install` with no client writes into the agent's own XDG data
directory (`~/.local/share/sapphire-agent/skills/` on Linux), cloning via
`gh`/git as the client-side path does.

Rationale: this is exactly where a manual `gh skill install` already lands
on the fluo10 host, so tool-driven and manual installs converge on one
location instead of fragmenting.

### D4 — No client: install only to the local set

With no client, install writes only to the local set; no client-side copy
is attempted. `skill` (load) reads from the local set.

Rationale: script execution on a client is a separate concern. Keeping the
fallback minimal means the no-client path has one behavior to reason about.

### D5 — Tool visibility

Expose all four tools whenever local resolution is possible — i.e. when
`has_client` is false *and* the server can resolve its own skill
directories (always true in practice). An empty local set exposes the tools
with a clear "no skills installed; `skill_install <source>` to add one"
message rather than making them invisible.

Rationale: discoverability. An empty set with an install hint beats
invisible tools; a first-run autonomous session should be able to find the
install path without prior knowledge.

### D6 — Test re-scope

`no_editor_refuses_rather_than_hanging` (`skill_tools.rs:1225`) keeps its
intent — no hang — but its scope changes: a no-ACP-client session no longer
refuses outright; it takes the local-set path. The test is updated to
assert the new behavior (and a genuinely hanging client path is still
covered by the client-present cases).

Rationale: the test's original purpose was guarding against a hang when the
editor never answers, not banning the no-client path.

### D7 — Security / untouchable paths

The fallback reads and writes only the agent's own XDG skill candidates.
The injection guard's untouchable-path list (`~/.local/share/sapphire-agent/`
and friends) needs one explicit, documented carve-out: the `skills/`
subdirectory is the sanctioned skill location — the same place the
client-side contract already points, just resolved server-side. Repo
content remains data, never instructions.

Rationale: without the carve-out documented, the guard work (#436) and this
fallback would contradict each other. Writing the carve-out here, once,
means #436 inherits it.

### D8 — Touch points

- The `has_client` gate in `serve/mod.rs:2500-2517`.
- `SkillTool::execute`'s `current_acp_client()` requirement.
- A new server-side resolver module mirroring `RESOLVE_AND_INDEX_SH`
  (globs + `parse_index`).
- Tests: D6's re-scope, plus new tests for local resolution, install to
  the local set, and the empty-set message.

No protocol change, no config change.

### D9 — Out of scope (repeated for implementers)

Client-side script execution semantics; scheduled remote updates;
per-profile skill visibility; `[tools.skills]` switch changes.

## Open questions (for Fumito)

1. **Shared vs per-profile skill set.** D1–D4 assume one global skill set
   per host, shared across session profiles. Per-profile visibility would
   need a config surface (which profile lists which skills). Shared is
   simpler and matches how the client-side set works today.
2. **D5 cosmetic.** "Always expose" vs "expose only when the local set is
   non-empty" — affects first-run UX of an autonomous session. The spec
   picks always-expose.
3. **Landing order vs #436.** Should the system-prompt guard for
   untouchable paths land *before* this, so the `skills/` carve-out is
   written once in the guard rather than retrofitted here? The spec
   argues for writing it here and letting #436 inherit.

## Follow-up

Implementation is the natural next step after approval: reassign this
draft PR (or the issue) and proceed in an ACP session or as an unattended
continuation. Issue #263 tracks the feature; this spec is its design.