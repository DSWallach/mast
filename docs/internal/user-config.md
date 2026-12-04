# User config: Mast-global instructions, skills and hooks

User config is the synced store for the settings that belong to the user
rather than to a Space: Mast-global instructions (D-85), skills and hooks
(D-92, D-102). All three live in the per-user registry room, the same room
that holds `preferences`, so they reach every paired device through the
ordinary registry sync (D-97, `registry-sync.md`). No Space owns them.

- Contract: `crates/proto/src/user_config.rs`
- Rows and write rules: `crates/doc/src/registry/user_config.rs`
- Tests: `crates/doc/src/registry/user_config/tests.rs`
  (`cargo nextest run --workspace -E 'test(user_config)'`)

## Capability

Devices advertise `user-config-v1`. A peer without it ignores the four kinds:
its typed reads never decode them, and none of its writes or delete paths name
them. It still stores the rows it receives and re-seeds them with their
original clocks after a server reset, so it cannot delete them.

## Row kinds

Every row carries provenance:

| field | meaning |
|---|---|
| `createdBy` | actor `{k, deviceId, chatId?, msgId?}` |
| `createdAt`, `updatedAt` | ms timestamps |
| `archivedAt?` | set while archived; archive never deletes the row |
| `source` | `{kind: "user"}` or `{kind: "import", locator, contentHash}` (hex SHA-256 of the imported content) |
| `v` | row schema version (1) |

### `userInstructions`

| field | rule |
|---|---|
| `text` | at most 1,000 characters, trimmed, required |
| `orderKey` | fractional order key; list order is `(orderKey, id)` |

Id: `derive_id(operationId, "userInstruction")`.

### `userSkills`

| field | rule |
|---|---|
| `name` | at most 64 characters, required |
| `description` | at most 1,024 characters |
| `enabled` | default true |
| `harnesses` | `"all"` (default: every harness that supports skills) or a list of harness ids |
| `revision` | id of the current file set (the manifest) |
| `fileCount`, `totalSize`, `manifestHash` | files, bytes and hash (sorted path, content hash, mode) of the current revision |

Id: `derive_id(operationId, "userSkill")`.

**Revisions.** A put that changes the file set writes a whole new revision:
every file (and chunk) row of the revision, then the skill row, whose
`revision`, `fileCount`, `totalSize` and `manifestHash` are one op with one
clock, then the put record (below), then deletes of revisions that are
provably superseded. Readers show only the files of the skill row's
`revision` and report `complete: false` until every row arrived, each chunk
names its file, index and revision, each file's joined content matches its
`size` and `contentHash`, and the files match `fileCount` and `manifestHash`.
So two devices replacing one skill at once converge on one whole revision
(the newer manifest), never a union of both file sets, and what readers see
never exceeds the caps. A put with an unchanged manifest writes only the
skill row and the put record.

The revision id derives from the skill id, the operation id and a nonce
(`{deviceId}/{clock}`), so two writers, or two attempts of one operation,
never share file or chunk ids.

**Cleanup.** A put deletes only the rows of revisions that are provably
superseded: the revision its own skill row replaces, revisions this device
wrote, and revisions whose put record the server has confirmed while the
confirmed skill row names another revision. A peer's revision whose put
record has not arrived may still win, so its rows are kept even when some of
its files are visible. A winning revision that is still syncing reads as
incomplete and loses no data; losers are removed by a later put.

**Put records.** Each put also writes a `userSkillFiles` row with id
`derive_id("{skillId}/{operationId}", "userSkillPut")` and fields `putOf`,
`skillId`, `revision`, `writer` and `inputsHash` (plus provenance). A put
whose record exists, live or tombstoned, writes nothing (while the record is
live, different inputs are an `operationConflict`; a tombstone keeps no
fields, so after that any reuse of the operation id is a no-op), so a retried replacement can never overwrite
newer content. Records are separate rows, so concurrent puts never race on a
shared list. Only a retry after the record's tombstone was garbage collected
(30 days) could write that operation's revision again.

### `userSkillFiles`

| field | rule |
|---|---|
| `skillId`, `revision` | owning skill and revision |
| `path` | relative `/`-separated path, no empty, `.` or `..` segments, at most 256 bytes |
| `content` | UTF-8; the first chunk of the file |
| `chunkCount`, `size`, `contentHash` | chunks, bytes, hex SHA-256 of the whole file |
| `mode` | `0o755` (executable) or `0o644` |

Id: `derive_id("{skillId}/{revision}/{path}", "userSkillFile")`.

Limits: **128 KiB per file, 1 MiB per skill, 64 files per skill.** A refusal
names the size, for example `Skill "release-notes" is 1.1 MiB (1153434 bytes),
over the 1.0 MiB (1048576 bytes) limit per skill`.

A registry op is capped at 15,000 UTF-16 units, so a file's content is split
into chunks of at most 9,000 escaped units, which leaves room for the other
fields and their clocks (see *Size gate*). The file row holds chunk 0;
continuation rows of the same kind hold the rest, keyed `{fileId}.{n}` with
`chunkOf`, `skillId`, `revision`, `chunkIndex`, `content` and the same
provenance fields as every other row. File ids are per revision, so chunks of
two revisions never mix. Readers join the chunks and check the hash; until
every chunk has synced the file reads as incomplete (`content: None`) and the
skill as `complete: false`. A 1 MiB skill is about 110 ops, so it can span
more than one pushed batch.

### `userHooks`

| field | rule |
|---|---|
| `event` | harness-neutral event name, at most 64 characters, no control characters |
| `matcher?` | at most 256 characters, no control characters |
| `command` | at most 4,000 characters and 6,000 UTF-16 units once JSON-escaped |
| `timeoutSecs?` | 1 to 3,600 |
| `enabled` | default true |
| `harnesses` | `"all"` or a list of harness ids |
| `devices` | `"all"` or a list of device ids |

Id: `derive_id(operationId, "userHook")`. `devices` defaults to the device
that wrote the hook, which is the importing device for an import; the user
widens it by hand (David, 2026-12-03). A row with an unreadable `devices`
narrows to its creating device.

## Write rules

- **Who writes.** Only the user actor creates, edits, reorders or archives a
  `userInstructions` row (D-86); agents, with or without an admin grant, may
  only propose. Skills and hooks are written by the user, or by the system
  when it applies an import the user approved (D-93); agents never write
  them. The actor check (`check_writer`) is the first statement of every
  mutation, so a non-user write is refused (`unauthorized`) before any
  validation or engine policy runs.
- **System writes** to skills and hooks are only for applying an import the
  user approved (D-93). No other system path writes them.
- **Creation** is one `upsert` whose id derives from the operation id and
  stores `inputsHash`. A replay with the same inputs returns the id and
  writes nothing, so it never undoes a later edit; different inputs are an
  `operationConflict`; a tombstoned id is never revived. A skill put whose
  put record exists writes nothing (see *Put records*).
- **Order keys.** Concurrent appends on two devices can share an order key.
  Placing next to tied keys, or next to a key over 64 characters, re-keys
  the whole list in display order (`(orderKey, id)`) in the same mutation,
  then places.
- **Edits** are `update` ops and stamp `updatedAt`.
- Every touched row is observed into the local clock first, every op passes
  the size gate before anything is queued, and one mutation is one enqueue.

## Size gate

After a server reset a device re-seeds every row as one upsert carrying all
its fields *and* their per-field clocks (`registry-sync.md`), which is larger
than the op that wrote it. A re-seed op over the 15,000-unit cap would be
rejected by the edge and wedge the queue. So every write is checked twice:
the op itself, and the row it produces in its re-seed encoding plus a reserve
of 64 units per field. A write that fails either check is refused
(`limitExceeded`) and nothing is queued.

The gate checks local state, but concurrent edits merge per field on the
server, so a merged row could hold the largest value of every field. Every
field is therefore bounded by construction so that even that row fits:
harness and device lists hold at most 16 ids of 1 to 64 characters from
`[A-Za-z0-9._:-]`; actor device, chat and message ids are at most 64
characters; hook commands are at most 6,000 escaped units; hook events,
matchers and import locators (at most 512 characters) have no control
characters; order keys over 64 characters are re-keyed; chunks are at most
9,000 escaped units. The worst-case row of each kind re-seeds under the cap.

## Delivery

Skills and hooks reach a launch through the harness's own mechanism (D-102,
T8). Mast runs no hook engine.

- Code: `crates/engine/src/user_config_delivery.rs` (which rows a launch
  gets), `crates/harness/src/agent_tools.rs` (`UserConfigLaunch`,
  `declared_user_config_support`), `crates/harness/src/claude/hooks.rs`
  (hooks into the settings JSON), `crates/harness/src/account_home.rs`
  (`materialize_user_skills`).
- Tests: `cargo nextest run --workspace -E 'test(user_config_passthrough)'`,
  including the fixture runs in `crates/harness/tests/claude_user_config.rs`.

**Selection.** At launch the engine reads every skill and hook from the
registry and keeps, for the launch's harness id (`claude-code`, `codex`, …):
skills that are enabled, unarchived and `complete` (a revision still syncing
is skipped, never half-installed); hooks that are enabled, unarchived and
whose `devices` include this device. `harnesses: "all"` means every harness
with a native mechanism. A row whose `harnesses` *names* a harness without
one is skipped with the note `not supported on <harness>` (logged at launch;
`DeliveryPlan::notes` carries it for a settings UI to show). The payload rides
`RunControls::user_config`, apart from the agent-tool injection: the engine
fills it for every chat run, in a Space or projectless, with agent tools or
without (no IPC port). Title runs and Mast's own one-shot model steps (the
project re-sync) build their own controls and get none. The engine test
`user_config_passthrough_store_rows_reach_every_claude_launch` (in
`crates/engine/tests/e2e.rs`) seeds store rows and checks all three launch
kinds.

**Support.**

| Harness | Skills | Hooks |
|---|---|---|
| Claude Code | `--plugin-dir` | `--settings` JSON `hooks` |
| Codex | `$CODEX_HOME/skills` in T7's shadow home | no |
| everything else | no | no |

**Codex skills.** Codex 0.169 reads `$CODEX_HOME/skills/<name>/SKILL.md`.
The shadow home (`crates/harness/src/codex/shadow_home.rs`) hides the real
home's `skills/` and `prompts/`, and the adapter writes the user's skills into
the shadow's own `skills/`, tracked by name and content hash in
`.mast-skills.json`, under the shadow's sync lock. Codex's own `skills/.system`
and any folder Mast did not write are left alone; a Mast skill whose name
clashes with one is skipped. A home that signs in from the OS keyring is never
shadowed (keyring entries are keyed by the `CODEX_HOME` path), so its runs get
no Mast skills, with a warning. `~/.agents/skills` is outside `CODEX_HOME` and
still loads.

**Claude Code hooks.** Each hook becomes one matcher group,
`{"matcher"?, "hooks": [{"type": "command", "command", "timeout"?}]}`, under
its Claude event in the Mast settings JSON. Mast's own PreCompact group
(autonomous runs only) is appended after them, so on `PreCompact` the user's
groups come first and Mast's last; the two merge, neither replaces the other.
Store event names are camelCase (`preToolUse`); the Claude name is the
case-insensitive match in Claude's event list (`PreToolUse`, `PostToolUse`,
`PostToolUseFailure`, `PermissionRequest`, `UserPromptSubmit`,
`Notification`, `Stop`, `SubagentStart`, `SubagentStop`, `PreCompact`,
`SessionStart`, `SessionEnd`). Other events are skipped: in print mode a
settings value that fails validation is dropped silently, which would take
Mast's own settings with it.

**Claude Code skills.** Findings on 2.1.336 (F-13), with the no-model
`initialize` handshake under `--setting-sources ""`:

- `~/.claude/skills` (`$CLAUDE_CONFIG_DIR/skills`) does not load.
- `--add-dir <dir>` does not load `<dir>/.claude/skills`.
- `--plugin-dir <dir>` loads `<dir>/skills/<name>/SKILL.md` as
  `<plugin>:<name>`, the plugin name from `.claude-plugin/plugin.json`
  (the folder name without one). A live Haiku run confirmed the skill's body
  reaches the model and a `PreToolUse` hook in `--settings` fires.

So the enabled skills are written as one plugin named `mast` under
`<agent-tools>/user-skills/<home key>/<set hash>/`: the home key is
`default` or the first 16 hex of SHA-256 over the account home path, and the
set hash covers every name, path, mode and content. A launch with the same
set reuses the directory (only its `.last-used` marker is touched); a new set
is written to a staging directory and renamed into place. Directories are
`0700`, files `0600` (`0700` when executable). Sets unused for 7 days are
pruned when a new set is written. Names that are not safe directory names
(`[A-Za-z0-9._-]`, no leading `.`, at most 64; the store refuses them at
entry with `mast_proto::user_config::valid_skill_name`, and import flags them)
and paths with empty, `.` or `..` segments are skipped with a warning. Names
and paths are compared without case (a case-insensitive file system would
fold them): of two skills whose names differ only by case the older
(`createdAt`, then id) is kept, and a path listed twice and a path used both as
a file and as a folder (`x` alongside `x/y`) are skipped with a warning too.
Each skill is written on its own; one that fails to write is removed and
skipped with a warning, and the set is addressed by the skills actually
written. A `<full set hash>.partial` record then names that smaller set, so
launches in the next hour reuse it rather than staging the whole set again;
after the hour the failing skill is retried. The writing runs on the blocking
pool. Nothing is written into the account home.

## Import

Import Agents Files (D-90, D-92, D-93, D-104) turns this device's agents
files into proposals. Code: `crates/engine/src/directives/import/agents_files.rs`
(scanner, ledger, `propose`, `review`), `agent_tools/agents_import_tools.rs`
(`import_propose`) and `rpc/agents_import.rs` (the three RPCs). User guide:
`docs/guide/import-agents-files.md`.

**Sources and mapping.**

| Source | `AgentsFileKind` | Target |
| --- | --- | --- |
| `~/.claude/CLAUDE.md`, `~/.codex/AGENTS.md`, `~/.gemini/GEMINI.md` | `userInstructions` | `mastGlobal` instruction proposal |
| Space folder `CLAUDE.md`, `AGENTS.md` (nested, depth 8, hidden and git-ignored dirs skipped), `.claude/CLAUDE.md` | `repoInstructions` | `spaceInstruction` (Space-root proposal) |
| `.claude/rules/*.md` | `rule` | `directive` (`focus`/`task`/`decision`) |
| Claude memory notes under the Space's memory roots, not `MEMORY.md`, not retired | `memoryNote` | `directive`, plus a `claudeMemory` copy link |
| `~/.claude/skills/*/` (folders with `SKILL.md`) | `skill` | `userSkill` |
| `hooks` of `~/.claude/settings.json` (command hooks) | `hook` | `userHook` |

Project-level skills (`<space>/.claude/skills/*/`) and hooks
(`<space>/.claude/settings.json`) are not proposed while
`IMPORT_PROJECT_SKILLS_AND_HOOKS` is `false` (pending a decision):
`userSkills` and `userHooks` have no Space scope, so a repository's hook
would run in every Space. Each one skipped is listed in the reply's
`skipped` (`{path, note}`, note `skipped: project-level hook/skill, pending
a decision`) and in the run's work item description, which gives the count
and names the first 10 (as many as fit the 8,000-character limit).

A file is claimed once (user level first, then Spaces by id). Only Spaces
hosted on this device are read; one scan stops at 2,000 clauses. A file's
size is checked before it is read: one over 512 KiB (a skill file over
128 KiB) is not read, and a file that is over the limit or cannot be read is
listed in `skipped` with a `Not read: …` note (a skill file is the skill's
problem instead).

**Clauses.** Markdown: one clause per top-level list item (with its
continuation and nested lines) or paragraph; frontmatter, headings, thematic
breaks and HTML comments are not clauses; a code fence joins the clause
before it; a one-line lead-in ending in `:` before a list is dropped. A
memory note is one clause (its body). A skill is one clause cited at its
whole `SKILL.md`, hashed over the folder's file manifest (path, content hash,
executable bit), so any file edit is a new hash. A hook is one clause per
command, cited at the line of its command, hashed over its canonical JSON
(event as lower camel case, matcher, command, timeout). Its locator is
`agentsFile:<path>#<event>:<matcher or *>:<command hash>:<index>`: a hook is
identified by its event, matcher and command, and the index (its place among
identical commands) is only a tie-break. Sibling hooks are separate rows, and
inserting a hook never changes another hook's locator.

**The worker.** `ImportAgentsFiles {spaceId}` scans and, when a clause is new,
creates an "Import agents files" work item in that Space and starts a worker
chat there (`launchRole: worker`) with up to 200 clauses in its prompt.
`AgentsImport::start_run` creates the item and registers the worker under
one lock. The run's nonce is the device, Space and the sorted `(path, hash)`
of its clauses, plus the number of earlier runs of the same clauses; no
time. While a run in the Space is live (item neither completed nor
archived), every start returns it, even mid-run when the fresh set has
shrunk: a double click, a resent request or a second click is one item and
one chat (`create_chat` with the same operation id is one chat), and a live
run is answered with its chat and item without launching again. Once that
run's item is completed or archived, the next run gets a new nonce. A
launch that fails closes its run (`abandon_run`: the record is finished and
the item archived), so the next click launches afresh. A live run whose
chat is no longer running (archived, failed, or idle after its turn) with
clauses left is closed the same way, and the click launches a new run. The chat id is derived from the launch operation id and registered
before the launch, so its first tool list is already its catalog: the
`AgentsImport` role sees only `import_propose`, and no other role sees it.
Its native tools are restricted too: every run of a registered worker is
read-only at dispatch (`DocHost::restrict_manager_request`, as for a
Manager), whatever its stored config. Claude Code then denies Bash and the
file-writing tools. Codex cannot switch its shell off, so it keeps a shell
but runs it in Codex's read-only sandbox, where commands cannot write; the
worker can still read files. A harness with no read-only mode (the ACP
agents, Antigravity included, and Cursor) refuses the run rather than run
it wider, so the import needs Claude Code or Codex. When the Space's
default harness for a Worker (else the host's default) has no read-only
mode, `ImportAgentsFiles` launches the worker on Claude Code, else Codex,
whichever this device offers, read-only on that harness's default model.
When neither is offered it refuses before any run, item or chat exists,
with a message naming what to set up; nothing is left to retry.
`import_propose {path, startLine, endLine, contentHash, target,
directiveKind?, text}` (routed to the engine by `is_engine_agent_tool`)
rescans, requires that clause to exist now at those
lines with that target, clips `text` to its row's cap and flags (never
refuses) a level that would go over budget (`overBudget`). It writes as this
device's system actor, so nothing is in force:

- `mastGlobal` / `spaceInstruction`: `proposeWorkItemInstruction` (action
  `add`), reviewed under Proposed instructions.
- `directive`: `proposeDirective` with source `import` and locator
  `agentsFile:<path>#L<a>-L<b>`, reviewed on Directive changes. Unlike a
  directive created in chat (D-88), such a row stays `proposed` until
  approved (D-93): it is not in force and not in the rendered directive
  block, and it is in no directive set: not in `current_entries`, the set
  revision or its mint key (`DirectiveView::is_pending_agents_file_import`),
  so pending imports never overflow a hand-off. A proposal that, approved
  with the other pending imports, would take a set past the 40 entries a
  block shows or the 60 a revision holds is flagged (`overBudget`), not
  refused. `override` is
  refused: an imported rule names no instruction.
- `userSkill` / `userHook`: nothing is written to the user config; the
  proposal lives only in the ledger until `ReviewAgentsImport {proposalId,
  approve}`. Approving re-reads the source and refuses if it changed, then
  writes the row as the user (`source: import {locator, contentHash}`).

Each answer carries `remaining`, the run's clauses neither in the ledger
nor gone from their file (including `alreadyProposed` answers). A clause
whose file changed mid-run counts as resolved ("source changed"; the edited
text is a new clause for the next run), and a refused stale citation also
completes the run when it was the last one. At 0 the engine completes the run's
work item as the system actor and records `completedAtMs` on the worker
record; the worker's prompt tells it to reply once and stop.

Decision-model suggestions (T6): when import classification is on, the
clauses are classified before the worker's prompt is written.
`classification_hint` gives the prompt the suggested directive kind of a
clause whose D-104 target is a directive (`suggest` mode only); any other
placement is recorded on the proposal as `suggestedPlacement`. The target is
never changed. See `docs/internal/decision-suggestions.md`.

**Ledger.** `<data dir>/agents-import.json` (device-local, written
atomically): the registered workers and one record per proposed span (path,
lines, content hash, target, the proposed text, what was written). Write
operation ids derive from `(path, hash, target)`, so a retry lands on the
same row. A missing ledger is empty. A ledger that does not parse is copied
to `agents-import.json.<ms>.bak` (once per distinct content) and every
operation that reads it fails, so nothing overwrites the span history and a
rejected span stays rejected. Unknown `written` and decision kinds (a later
version's) are kept as they are.

**Idempotency.** A span already in the ledger (same path and hash) is
`alreadyProposed` and never handed to a worker again, whatever its review
state, so a rejected span is never proposed again. A run with nothing new
starts no worker. `ListAgentsImport` reads each record's state from its
store (pending, approved, rejected, lapsed). An approved record whose
`(path, hash)` is no longer in the scan is `sourceChanged`: the ledger keeps
the approved copy, and the edited span is a new clause.

**Re-import policy (pending confirmation).** Approving a new version
of a skill or hook imported before (same locator) replaces the earlier row:
a skill is updated in place, a hook is created anew and the old one archived
(an identical hook is a no-op). An edited hook replaces a row of the same
file, event and matcher only when that row's command is gone from the file
(the nearest by position); a hook still in the file is never archived. Whether the user's `enabled`, `harnesses` and
(hooks) `devices` are kept is one constant, `REIMPORT_KEEPS_USER_SETTINGS`
(currently `true`: kept).

**Not yet.** The settings button and the skill/hook review card follow the
UI overhaul (D-105); until then the RPCs are the surface.

## Edge precondition

The edge (`edge/src/registry-core.ts`, not in this repo) must accept these
unknown row kinds and the per-op size of a full chunk, as for `chatPurges`
(`registry-sync.md`). A batch the edge rejects wedges the registry queue, so
confirm against the deployed edge before a release writes these rows.
