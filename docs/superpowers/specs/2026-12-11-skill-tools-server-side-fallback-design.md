# Design: skill tools without an ACP client (server-side install fallback)

Date: 2026-12-11, revised 2026-12-18, revised 2026-12-22
Status: draft (spec only — no implementation)
Issue: #263 (skill tools: server-side install), informed by the 2026-12-10
visibility trace and the unattended-session findings.

## Problem

`skill` (load) already has a server-side body: with no ACP client it reads
the host's own skills directory (`SkillTool::execute`'s
`current_acp_client()` branch → `load_from_host`, `skills::index_host_dir`).
The other three do not. `skill_install`, `skill_update` and `skill_uninstall`
each begin with `current_acp_client().ok_or_else(no_editor_error)?`
(`skill_tools.rs:681`, `:851`, `:968`) and then run git on the editor, so
they refuse on any transport without a client.

They are also hidden on that path: `visible_tool_predicate`
(`serve/mod.rs:2505-2521`) returns `has_client && client_terminal` for the
three, with the comment "no agent-side body at all … the three that change
the skills directory run git on the editor". That was true when written and
is the reason they are invisible in autonomous and Matrix sessions.

Concretely: an unattended session cannot run `skill_install`, and skills had
to be copied into the host's XDG skill directory by hand (#451: superpowers,
14 skills, laid into `~/.local/share/sapphire-agent/skills` with `cp` plus a
hand-written `.git/config`). **#451 is the motivating repro for this spec**
(decision Q4): the implementation PR closes it.

## Goal

A session with no ACP client can resolve, load, **and install/update/remove**
skills — from the agent's own filesystem — without weakening the client-side
contract when a client *is* present.

## Non-goals

- Client-side script execution semantics (unchanged; still the ACP path).
- Scheduled skill updates pulled from remotes.
- Per-profile skill *sets*: one global set per host, shared across session
  profiles (decision, see Open questions). Per-profile *visibility* of the
  tools is a separate axis and already exists (D10).
- Any protocol change. No new config key: the two existing switches
  (`[tools.skills] enabled`, the `skills` permission group) are the gate (D10).

## Design decisions

### D1 — Local resolution fallback

With no ACP client, resolve from the *agent's own* XDG candidates —
`skills::host_skills_dir()` (`$XDG_DATA_HOME`/`BaseDirs` data dir +
`sapphire-agent/skills`), which is where `RESOLVE_AND_INDEX_SH` also lands —
and never trust client-reported paths.

Rationale: the agent process owns that filesystem. Client-reported paths are
only meaningful when a client is there to execute against them; trusting them
from the server side would let a hostile editor redirect skill resolution.

### D2 — Same globs, same parser, server-side

Resolution uses the identical globs as the script (`*/SKILL.md`,
`*/skills/*/SKILL.md`, each sorted, dot-names skipped) and the same
frontmatter handling, via `skills::index_host_dir` → `parse_index` — the
Rust mirror of the script that already exists and that `skill`'s no-client
path uses. No second implementation is added.

Rationale: one definition of "what a skill is", so the two paths cannot
drift. This is already true for `skill`; the install trio joins it.

### D3 — Install target

`skill_install` with no client writes into the agent's own skills directory
(`host_skills_dir()`), cloning via `gh`/git exactly as the client-side path
does, into `<dir>/<destination_name(url)>`.

Rationale: this is where a manual `gh skill install` already lands on the
host, so tool-driven and manual installs converge on one location instead of
fragmenting.

### D4 — No client: operate on the local set only

With no client, install/update/uninstall act only on the local set; no
client-side copy is attempted. `skill` (load) reads from the same set.

Rationale: script execution on a client is a separate concern. Keeping the
fallback minimal means the no-client path has one behavior to reason about.

### D5 — Tool visibility: always expose (decision Q2)

When the skill family is enabled — `[tools.skills] enabled` **and** the
session's permission profile lists `skills` (per D10) — all four tools are
offered even with an empty local set, with a clear "no skills installed;
`skill_install <source>` to add one" message rather than making them
invisible.

Rationale (fluo10, 2026-12-21): someone who enabled skills did so for a
reason, so hiding the install path from them helps nobody. Discoverability:
a first-run autonomous session should be able to find the install path
without prior knowledge.

### D6 — Test re-scope

`no_editor_refuses_rather_than_hanging` keeps its intent — no hang — but its
scope changes: a no-client session no longer refuses outright, it takes the
local-set path. Updated to assert the new behavior; the genuinely hanging
client path stays covered by the client-present cases.

### D7 — Security / untouchable paths: a tool-scoped carve-out (decision Q3)

The fallback reads and writes only the agent's own XDG skill candidates.
The injection guard's untouchable-path list (`~/.local/share/sapphire-agent/`
and friends) keeps forbidding `file_write` / `file_append` / `file_delete` /
`shell` under the data dir, `skills/` included — **not** an fs/shell
exception. Instead, `render_host_path_guard` (`workspace.rs:708`) names the
skill tools (`skill_install` / `skill_update` / `skill_uninstall`) alongside
the memory tools as the sanctioned way to change `<data dir>/skills`. This
keeps the guard tool-scoped and consistent with the wording settled in #459
(which has already landed). The guard's wording test is updated to pin it.

Rationale: a path-level exception would weaken the guard for every tool; a
tool-scoped carve-out says exactly which tools may write there and why.

### D8 — Touch points

- `visible_tool_predicate` (`serve/mod.rs:2505-2521`): the three names leave
  the "no agent-side body" arm and join `skill`'s arm —
  `!has_client || client_terminal`.
- `SkillInstallTool::execute`, `SkillUpdateTool::execute`,
  `SkillUninstallTool::execute`: replace
  `current_acp_client().ok_or_else(no_editor_error)?` with a branch — client
  present, unchanged; none, the local-set path from D3/D4. The
  validate-before-client property each already has is preserved: `validate_source_url`,
  `destination_name` and `validate_entry_name` still run before anything else.
- No new resolver module: `skills::index_host_dir` / `host_skills_dir` /
  `open_host_index` already are it (D2).
- Tests: D6's re-scope, plus local install/update/uninstall, the empty-set
  message, and the gating test in D10.

No protocol change, no config change.

### D9 — Out of scope (repeated for implementers)

Client-side script execution semantics; scheduled remote updates; per-profile
skill sets; changes to the `[tools.skills]` switch or the `skills` group.

### D10 — Gating: the same two switches as every other host tool group

The fallback paths are gated by exactly the two switches that already gate
the skill family on every other path, and by nothing new:

1. **Host switch** — `[tools.skills] enabled` (`SkillsToolConfig`, host-only,
   default `true`). Read through `Config::group_enabled(ToolGroup::Skills)`.
2. **Permission profile** — the session's profile must list the `skills`
   group. Read through `Config::skills_allowed(session_profile)`, which is
   `group_enabled(Skills) && profile.lists(Skills)`.

Both are already wired on every path today: `run_llm_turn` computes
`skills_enabled = state.config.skills_allowed(&session_profile)` and passes it
to `turn_tool_predicate`, which drops every `is_skill_tool` name when it is
false (`serve/mod.rs:3507`, `:2413`); the channels do the same in
`Agent::handle_message` (`agent.rs:941`, `:970`). So the three tools gain the
no-client body without gaining a new gate — the existing predicate is the
gate, and it applies to all four names alike.

Consequence, stated for the implementer: with `enabled = false`, or with a
session whose permission profile does not list `skills`, **none** of the four
tools is offered — including `skill`, whose no-client body already exists.
That is the intended reading of "gated by these same two switches", and it is
what the test in D10 pins.

Test to add (D10): with `[tools.skills] enabled = false`, and separately with
a profile that does not list `skills`, the no-client turn offers none of
`skill`, `skill_install`, `skill_update`, `skill_uninstall`; with both on, it
offers all four.

## Open questions — all resolved

1. **Shared vs per-profile skill set.** Resolved 2026-12-18: one global
   skill set per host, shared across session profiles (D1–D4).
2. **D5 visibility.** Resolved 2026-12-21: always expose (D5).
3. **Landing order vs #436.** Resolved 2026-12-21: #459 has landed, so the
   carve-out is written into the guard as part of this implementation, as a
   tool-scoped carve-out (D7).
4. **Scope of #451.** Resolved 2026-12-21: #451 is named explicitly as the
   motivating repro in the Problem section, and the implementation PR closes
   it.

## Decisions taken (fluo10, 2026-12-18)

- **Open question 1 — answered.** One global skill set per host, shared
  across session profiles, as D1–D4 assume. No config surface.
- **Gating — answered.** The skill tools must work like the other host tool
  groups: a host `enabled` flag for the family, and a `permission_profile`
  that can allow or deny the family as a whole. Both exist on main
  (`[tools.skills] enabled`, `SkillsToolConfig`; the `skills` group in
  `permission_profile`). The fallback paths — including `skill_install`,
  `skill_update` and `skill_uninstall` from open question 4 — are gated by
  those same two switches, and a test pins it. Recorded as D10.
- Questions 2, 3 and 4 remain open.

### Decisions taken (fluo10, 2026-12-21)

- **Q2 (D5 visibility) — answered: always expose.** When the skill family is
  enabled (per D10), all four tools are offered even with an empty local
  set, with the "no skills installed" hint. Recorded in D5.
- **Q3 (landing order vs #436) — answered: #459 has landed, write the
  carve-out into the guard as part of this implementation.** Not an
  fs/shell exception: the guard keeps forbidding the direct filesystem tools
  and `shell` under the data dir; `render_host_path_guard` names the skill
  tools alongside the memory tools as the sanctioned way to change
  `<data dir>/skills`, and the guard's wording test pins it. Recorded in D7.
- **Q4 — answered: name #451 explicitly** as the motivating repro in the
  Problem section, and close #451 with the implementation PR.

All four open questions are now resolved; the spec is complete.

## Follow-up

Implementation is the natural next step after approval: reassign this
draft PR (or the issue) and proceed in an ACP session or as an unattended
continuation. Issue #263 tracks the feature; this spec is its design.