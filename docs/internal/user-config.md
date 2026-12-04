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
| `fileCount` | files in the current set |

Id: `derive_id(operationId, "userSkill")`. A put replaces the skill's whole file
set: files not in the new set are deleted, unchanged files (same hash and
mode) are not rewritten.

### `userSkillFiles`

| field | rule |
|---|---|
| `skillId`, `path` | relative `/`-separated path, no empty, `.` or `..` segments, at most 256 bytes |
| `content` | UTF-8; the first chunk of the file |
| `chunkCount`, `size`, `contentHash` | chunks, bytes, hex SHA-256 of the whole file |
| `mode` | `0o755` (executable) or `0o644` |

Id: `derive_id("{skillId}/{path}", "userSkillFile")`.

Limits: **128 KiB per file, 1 MiB per skill, 64 files per skill.** A refusal
names the size, for example `Skill "release-notes" is 1.1 MiB (1153434 bytes),
over the 1.0 MiB (1048576 bytes) limit per skill`.

A registry op is capped at 15,000 UTF-16 units, so a file's content is split
into chunks of at most 12,000 escaped units. The file row holds chunk 0;
continuation rows of the same kind hold the rest, keyed
`{fileId}.{first 16 hex of contentHash}.{n}` with `chunkOf`, `skillId`,
`chunkIndex`, `contentHash` and `content`. Because chunk ids include the hash,
two devices rewriting one file at once never mix chunks. Readers join the
chunks and check the hash; until every chunk has synced the file reads as
incomplete (`content: None`). A rewrite deletes the chunks of the old content.
A 1 MiB skill is about 90 ops, so it can span more than one pushed batch.

### `userHooks`

| field | rule |
|---|---|
| `event` | harness-neutral event name, at most 64 characters |
| `matcher?` | at most 256 characters |
| `command` | at most 4,000 characters |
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
- **Creation** is one `upsert` whose id derives from the operation id. A
  replay with the same inputs returns the id; different inputs are an
  `operationConflict`; a tombstoned id is never revived.
- **Edits** are `update` ops and stamp `updatedAt`.
- Every touched row is observed into the local clock first, every op passes
  the size gate before anything is queued, and one mutation is one enqueue.

## Edge precondition

The edge (`edge/src/registry-core.ts`, not in this repo) must accept these
unknown row kinds and the per-op size of a full chunk, as for `chatPurges`
(`registry-sync.md`). A batch the edge rejects wedges the registry queue, so
confirm against the deployed edge before a release writes these rows.
