# Instructions

## Harness context

D-90 and D-103: a harness Mast starts gets only Mast's managed context. Every adapter declares `Harness::reads_native_agent_files()`. The static table is `mast_harness::declared_reads_native_agent_files`, for clients with no adapter at hand. `native_context_warning(harness)` returns the D-101 text ("This harness has no Mast instruction channel") when a harness either reads native files or has no declared instruction channel. Clients show it on Work Outline chats. The UI chip is drawn in the new design (D-105), not here.

### Claude Code (`crates/harness/src/claude`)

Every non-title run, whatever the context profile or `claude_worker_setting_sources` says:

- `--setting-sources ""`: no user, project or local settings, so no `CLAUDE.md`, `CLAUDE.local.md` or `.claude/rules`.
- `CLAUDE_CODE_DISABLE_AUTO_MEMORY=1`, set after the worker env scrub.
- `--settings` with Mast's JSON: `attribution: {commit: "", pr: ""}`, `autoMemoryEnabled: false`, plus PreCompact hooks and per-run options. T8 adds imported hooks here.

`context_profile::apply` logs and ignores a non-empty `settings_sources` and `memory_index = true`. `claude_worker_setting_sources` only gates the `claude_launch_settings` diagnostic, which now always reads `user=off,memory=off`. Title runs keep their own argv: `--setting-sources ""` already, and no Mast settings.

**F-13 (Claude Code 2.1.336, 2026-12-03).** Live canary run in a throwaway git repo with `--tools ""`. Tokens sat in `CLAUDE.md`, `CLAUDE.local.md`, `.claude/rules/canary.md` and the project's `memory/MEMORY.md`.

| Launch | Seen by the model |
| --- | --- |
| default sources | all four tokens |
| `--setting-sources ""` only | memory token only |
| `--setting-sources ""` + `autoMemoryEnabled: false` | none |
| `--setting-sources ""` + `CLAUDE_CODE_DISABLE_AUTO_MEMORY=1` | none |

An empty `--setting-sources` stops the `CLAUDE.md` family but not auto-memory. Mast sets both memory switches.

### Codex (`crates/harness/src/codex`)

Every non-title `thread/start`, and so every resume (which re-sends the start params), carries `config.project_doc_max_bytes = 0` and `config.features.memories = false`. A profile's `memory_index = true` is logged and ignored.

**F-13 (codex-cli 0.169.0).** Canary run with `codex exec`. `project_doc_max_bytes=0` drops the project `AGENTS.md`. `$CODEX_HOME/AGENTS.md` is still delivered, and no config key or flag stops it. An empty or whitespace `AGENTS.override.md` falls through to `AGENTS.md`. Run through a shadow home without the file, the same canary saw nothing, while the real home still delivered it.

**Shadow home (`codex/shadow_home.rs`).** A non-title launch resolves the effective home: the managed account home, else `CODEX_HOME`, else `~/.codex`. It shadows that home when the home has a non-empty `AGENTS.override.md` or `AGENTS.md`, or already has a shadow. The shadow is `$MAST_DATA_DIR/codex-homes/<sha256(canonical home)[..16]>` (`~/.mast/codex-homes` by default). Each launch syncs it, and the child gets `CODEX_HOME` = shadow, set after the worker env scrub.

- Every real entry except the two agents files is symlinked in.
- Links whose real entry has gone or moved are removed, and so is any agents file in the shadow.
- An entry the shadow owns (one Codex created during a run while the real home lacked it) is kept, never replaced.

Checked live on 0.169: `auth.json` is rewritten in place through the link. SQLite resolves a linked database, so its WAL and SHM files stay beside the real file. Sessions and rollouts go through the linked `sessions/`. Mast never writes into the real home. Once a home has a shadow it keeps using it, so a thread started through the shadow always resumes through it. If the shadow can't be prepared (non-Unix, or an I/O error), the run falls back to the real home and logs that the file will be delivered.

### Antigravity, OpenCode, Cursor, ACP agents

All declare `reads_native_agent_files = true`.

- `agy` 1.5.23 read worktree `AGENTS.md` and `GEMINI.md` in a canary run, and neither its flags nor its `--settings` keys turn them off.
- `opencode serve` gets `OPENCODE_DISABLE_CLAUDE_CODE=1`, which stops the `~/.claude` fallback. It has no switch for `AGENTS.md`.
- Cursor, Devin, Grok, Hermes and Pi document no switch.

The Cursor and ACP instruction channel is a separate item.

### Tests

`cargo nextest run --workspace -E 'test(native_agent_files) | test(worker_settings)'` selects:

- the Claude and Codex canaries (`tests/claude.rs`, `tests/codex.rs`). Tokens in worktree and account-home agents files and memory notes must not reach the fake CLI's argv, env or first requests.
- the Codex shadow-home canary and resume-through-shadow tests.
- the Codex floor, home-file and shadow-sync unit tests.
- the per-adapter declaration tests and the OpenCode env test.
- the Claude profile-cannot-widen test.

## Mast-global level and envelope version 3

This note covers how Mast-global instructions (D-85, D-97) join the effective
instruction list and the revision envelope. The rows themselves, their sync and
their write rules are in `docs/internal/user-config.md`; envelope version 2 and
the directive section are in `docs/internal/directives.md`.

### Effective order

`resolve_effective_instructions_with_global` (proto,
`work_outline_instructions.rs`) builds the effective list as:

1. Mast-global entries (`InstructionSourceKind::MastGlobal`, scope id
   `mastGlobal`, scope title "Mast global"), non-archived
   `userInstructions` rows sorted by `(orderKey, id)`
   (`mast_global_effective_entries`).
2. Space-root entries.
3. Work-item entries from the root down to the item, as before.

Rank (D-85, D-96): runtime safety, then the user's live message in that chat
(that chat only), then Mast-global instructions, then the Space root, then work
items, with directives at their own weights. Space-root and work-item
instructions add detail only where they do not contradict Mast-global ones;
among them, later, more specific instructions win. `INSTRUCTION_PRECEDENCE_RULE`
(shown in Details) says this, as does `ENVELOPE_V3_PREAMBLE`. Versions 1 and 2
keep `ENVELOPE_V1_PREAMBLE` byte for byte. The ladder appended to every envelope
(`PRECEDENCE_LADDER_GUIDANCE`) has nine rungs; see [directives.md](directives.md#precedence-ladder).

The built-in Manager role entry is stacked after the leading Mast-global
entries and before the Space root (`stack_manager_role_entry`).
`InstructionScope::MastGlobal` and `InstructionSourceKind::MastGlobal` are
lenient on read: an older reader maps an unknown value to its fallback instead
of failing.

### Budgets

Mast-global entries have their own budget, `mast_global_limits`: 4,000
characters and 16 entries. They do not count toward the Space budget (9,000
characters, 32 entries); `EffectiveInstructions` reports
`mastGlobalChars`, `mastGlobalEntryCount` and `mastGlobalBudget` next to the
Space totals. The budget is checked:

- on `createUserInstruction` and `updateUserInstruction`
  (`check_mast_global_budget_after`; an edit that does not grow the list
  passes);
- when a Mast-global proposal is approved.

A revision build clamps instead of checking (below).

Over budget, the error names the overflow ("N characters over, M instruction(s)
over"). A write that does not grow the list (an edit that shortens, an archive)
passes even when the list is already over.

Two devices can each stay within the budget offline and go over it once their
rows merge. A launch or refresh never fails for that. `clamp_mast_global` keeps
the longest prefix of the list in `(orderKey, id)` order that fits (16 entries,
4,000 characters; the first entry that does not fit and every one after it are
left out), so every device keeps the same entries. The effective view
(`mastGlobalWarning`) and the revision body (`mastGlobalWarning`, version 3
only) carry a warning naming what was left out. The body's warning is derived
from the rows, is not rendered and is not part of the hash. Showing it in the
UI is S4/T13.

The single revision body cap (14,000 UTF-16 units) applies to the whole
serialized body. Mast-global entries never cause a body that fits without them
to be refused: `build_revision_body_carrying` first applies the budget clamp,
then, while the body is over the cap, leaves out the last remaining
Mast-global entry, and adds "The last N Mast-global instruction(s) (C
characters) ... left out of this Chat's instructions to keep them within the
revision size limit" to the warning. Space-root and item entries are never cut;
a body over the cap with no Mast-global entries left is refused as before.

### Envelope version 3

A body with at least one Mast-global entry is version 3
(`INSTRUCTION_ENVELOPE_VERSION_MAST_GLOBAL`). Its hash is
`canonical_revision_hash_v3`, which covers the entries (with their
`mastGlobal` source kind) and, when present, the directive section from
version 2. The envelope uses `ENVELOPE_V3_PREAMBLE` and renders the
Mast-global entries first under a `[Mast global]` label. Version 1 and version 2 bodies serialize, hash and
render exactly as before.

A revision is built as version 3 only when
`CreateInstructionRevisionParams.mastGlobal` is set. The engine sets it for a
launch on this device, and otherwise only when the chat's hosting peer
advertises `user-config-v1` (`host_reads_user_config`). For a host that does
not, Mast-global entries are left out and the body is version 1 or 2 as
before.

### Drift and delivery

`instruction_content_key` skips Mast-global entries, so a Mast-global change
does not show "Instructions changed" on every chat. `mast_global_content_key`
covers the Mast-global entries alone.

`directive_refresh(chat, now, mastGlobal)` compares the selected revision's
Mast-global key with the current one (when the host reads Mast global). If it
differs it returns `Needed { mastGlobalChanged: true, mastGlobalKey }`. It
returns `NotNeeded` when the revision that would be built carries the same
Mast-global entries as the selected one (for example when the body cap leaves
the new entries out), so a clamped chat is not refreshed on every send.

A refresh mints a revision from the selected one (so unapplied Space or item
edits stay unapplied) with the current Mast-global entries, and applies it at
the chat's next Turn through the harness's Replace strategy. The
system-message fallback used for directive-only changes is not used for a
Mast-global change. The revision and apply operation ids carry the Mast-global
key, so each device mints the same ids for the same change. A push (no message)
keys its apply operation by the new revision id, which covers the base, so a
list that goes K1, K0, K1 (archive, then restore) applies a new revision each
time instead of colliding with the first K1 apply.

Delivery is pushed, not send-driven. Every engine runs `mast_global_push`: at
startup and after each registry change (2 s debounce), when the Mast-global
key differs from the last pass that succeeded,
`DocHost::push_mast_global_revisions` refreshes every non-archived chat this
device hosts that has a live session (`SessionsEngine::has_live_run`: a turn
in flight or a warm child parked between turns), through
`refresh_instruction_revision` with turn boundary "next Turn". Because the
rows sync, an edit on device A reaches a running chat on device B once the
rows arrive on B, without waiting for a send there. A chat with no live
session gets no push: its next send refreshes the revision anyway
(`capture_selected_revision`). Directive-only changes stay send-driven.

Chats without a selected revision or without an assignment:

- A chat assigned to a live work item but with no selected revision gets a
  revision on an empty base: the Mast-global entries only, so none of the
  item's unapplied instructions are applied by the push.
- A chat without a work item gets no push, live session or not: it cannot
  apply a revision ("Assign the Chat to a work item before applying
  instructions"). It takes the Mast-global list once it is assigned again or
  at its next launch.

Launches with only Mast-global rows: the snapshot carries
`mastGlobalEntryCount` (live rows after the budget clamp, filled from the
user-config rows; a change to them re-emits the snapshot).
`WorkOutlineSnapshot::has_launch_instructions` is true when that count or the
item's effective list is non-empty. A launch with no Space or item
instructions still builds and delivers a revision when Mast-global rows exist
(`no_effective` counts them), a scheduled run delivers on the same rule, and
the UI's "Instructions changed since the last launch" counts them. Such a
launch therefore needs a harness with an instruction channel.

A retried Manager start detects the Manager from its stored revision by
looking for the Manager role entry anywhere in the body, since Mast-global
entries come first.

### Proposals

`proposeWorkItemInstruction` accepts target `mastGlobal`
(`ProposalTargetScope::MastGlobal`). It takes no work item; the proposal row is
stored in the proposing chat's Space. Agents may only propose from their own
Space. Approval and rejection are user-only: an admin grant (`admin_proposal`)
does not cover a Mast-global proposal, and only an Add is accepted. Approval
writes the `userInstructions` row (id derived from the proposal id), the
review update and the supersede in one commit, after the writer, character and
budget checks, through the user-config write path
(`approve_user_instruction_proposal`: `instruction_placement`, then
`commit_user_config`). The row keeps `sourceProposalId` and `provenance` (the
proposal's chat, message and an excerpt of its text), as an approved Space
instruction does.

Mixed versions: a Mast-global proposal row is only written when every paired
device advertises `user-config-v1` (`mast_global_proposal_gate` in the
engine). Otherwise the proposal is refused with a `capability` error naming the
devices to update, and the proposer can propose for the Space root instead.
The UI labels a Mast-global proposal "Mast global" (the details proposal
list, Needs You and the menu bar), not as the Space root. The Space root's
"Accept all updates" leaves Mast-global proposals out, because they reach
every Space; each is approved on its own. Needs You still lists them.

`InstructionScope` decodes leniently: an unknown scope decodes as `unknown`,
which every writer, approver and admin check refuses.
