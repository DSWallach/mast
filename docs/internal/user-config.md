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
| everything else | no | no |

Codex 0.169 has `$CODEX_HOME/skills`; delivering into T7's shadow home is
follow-up work.

**Claude Code hooks.** Each hook becomes one matcher group,
`{"matcher"?, "hooks": [{"type": "command", "command", "timeout"?}]}`, under
its Claude event in the Mast settings JSON, after Mast's own groups
(PreCompact on autonomous runs; the two merge, neither replaces the other).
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
(`[A-Za-z0-9._-]`, no leading `.`, at most 64) and paths with empty, `.` or
`..` segments are skipped with a warning. Names and paths are compared
without case (a case-insensitive file system would fold them): a second
skill of one name, a path listed twice, and a path used both as a file and as
a folder (`x` alongside `x/y`) are skipped with a warning too. Each skill is
written on its own; one that fails to write is removed and skipped with a
warning, and the set is addressed by the skills actually written.
Nothing is written into the account home.

## Edge precondition

The edge (`edge/src/registry-core.ts`, not in this repo) must accept these
unknown row kinds and the per-op size of a full chunk, as for `chatPurges`
(`registry-sync.md`). A batch the edge rejects wedges the registry queue, so
confirm against the deployed edge before a release writes these rows.
