# Registry sync — the workspace index without a CRDT

**Status: shipped behind the `reg1/` room namespace; replaces the `ws4/` Loro workspace doc.**

## Why

The workspace doc (sidebar index: devices, spaces, chats, session status) was a Loro CRDT
synced through a Durable Object. Three incidents in one week (2026-07-30, 2026-08-04,
2026-08-05) traced to the same root: the CRDT keeps *history*, and the DO must replay or
re-export that history in wasm under a CPU limit. Loro's full-snapshot export deterministically
RangeErrors on workerd for this doc (works locally), so the room could not self-compact — the
log only grew, cold replays crept toward the CPU limit, and the room wedged. All of that
machinery bought convergence-without-a-server that the topology never uses: every write
already flows through one DO, which can simply *be* the authority.

The sidebar's data is a keyed set of rows with independently-updatable scalar fields —
a replicated table, not a document. The registry stores **current state only**:

- 10,000 sessions ≈ a few MB of rows, bounded forever; history is discarded the moment it
  stops being true.
- The DO cold-starts by reading a SQLite table. No replay, no wasm, no compaction, no
  fold budgets, no wedge class.
- Conflict semantics are unchanged in practice: the Loro schema resolved same-field
  conflicts by last-write-wins map sets; the registry runs the same rule as ~40 lines of
  auditable code (per-field hybrid logical clocks) instead of a black-box wasm library.

Session docs (transcripts) stay on Loro — concurrent text has no "newest wins" answer,
and that side is measured and healthy.

## Topology

```
engine A ── RegistryDoc (rows + pending ops, SQLite-persisted) ── RegistryClient ─┐
                                                                                  ├─ RegistryRoom DO (reg1/{org}/{user})
engine B ── RegistryDoc ── RegistryClient ────────────────────────────────────────┘   rows table + seq counter
```

- **RegistryRoom DO** (`edge/src/registry-room.ts`): authoritative row table in DO SQLite.
  Applies pushed ops with per-field LWW (HLC compare), bumps a monotonic `seq` per batch,
  broadcasts merged rows to every socket. Cursor sync: a client joining with `cursor=N`
  gets only rows with `seq > N`. Pure merge logic lives in `registry-core.ts` (unit-tested;
  mirrored 1:1 in Rust).
- **RegistryDoc** (`crates/doc/src/registry.rs`): the client-side table. Authoritative rows
  (server truth) + a pending-op queue (offline writes, replayed as an overlay for reads).
  Typed API is a drop-in for the old `WorkspaceDoc`. Serialized whole into `DocsStore`
  (`registry1` snapshot row) — offline restarts keep full state, cursor, and queue.
- **RegistryClient** (`crates/sync/src/registry.rs`): WS transport — hello/cursor handshake,
  push/ack, rows broadcasts, presence, probe/redial liveness (same deaf-socket discipline
  as `RoomClient`), reconnect with backoff. Fills the same `RoomStatsSnapshot` the
  SyncStatus RPC and `mast sync` already render.

## Wire protocol (JSON text frames)

Client→server:

| frame | shape |
|---|---|
| hello | `{t:"hello", cursor: number\|null, device}` — must be first |
| push | `{t:"push", batch, ops: [Op]}` |
| presence | `{t:"presence", at}` |
| probe | `{t:"probe"}` |

Server→client:

| frame | shape |
|---|---|
| state | `{t:"state", seq, full, rows, gcFloor, presence}` — hello reply; `full=false` ⇒ rows are the `seq > cursor` delta |
| rows | `{t:"rows", seq, rows}` — merged full rows for every touched row, broadcast to all sockets |
| ack | `{t:"ack", batch, seq, applied}` |
| presence | `{t:"presence", device, at}` |
| probe-ok | `{t:"probe-ok", seq}` |

`Op = {kind, id, op: "upsert"|"update"|"delete", set?: {field: value|null}, hlc, clocks?}`
`Row = {kind, id, seq, deleted, delHlc?, fields, clocks}`

## Merge rules (identical in TS and Rust; shared test vectors)

- HLC strings `"{ms:013}-{counter:06}-{device}"` — lexicographic order = causal order,
  device id breaks ties totally.
- A field set applies iff its clock > the stored clock for that field. `null` deletes the
  field (still a clocked write).
- `update` ops never create or revive rows (the old "never invent rows" discipline);
  `upsert` creates, and revives a tombstone iff newer than `delHlc`.
- `delete` tombstones iff newer than every… no: iff newer than `delHlc`; fields/clocks are
  cleared. Tombstones GC after 30 days (daily alarm); `gcFloor` forces a full resync for
  cursors older than the horizon.
- Re-applying any op is a no-op (`>` compare) — reconnect re-pushes are idempotent by
  construction.

## Cursor + recovery

- `seq` bumps once per accepted batch; every touched row is stamped with it. Delta sync is
  `SELECT * WHERE seq > cursor`.
- Server behind the client (`state.seq < cursor`, e.g. wiped DO storage): the client keeps
  its rows and re-seeds the server from them with **original per-field clocks** (`clocks`
  on the op) — the ws4 manual repair recipe, automated and lossless.
- Local-only rows on a full resync re-seed the same way; unpushed writes always live in
  the pending queue and replay over whatever the server returns.

## Migration (instant, on first boot after update)

`WorkspaceHost::open`: if no `registry1` snapshot exists, read the legacy `workspace2`
Loro snapshot, convert every row into pending upsert ops (HLCs derived from the rows' own
timestamps, so genuinely-newer live writes beat migrated values), and save. The UI reads
the overlay immediately — zero visible gap. Each device seeds the same converged values
idempotently; the old `ws4` rooms are simply never joined again (hibernated, ~zero cost).
The legacy snapshot is retained for rollback.

## Parity notes

- Presence stays ephemeral: in-memory map in the DO, 15s beats, 45s freshness window,
  same relay-probe fallback and deaf-socket tripwire in the host.
- Per-device push attribution (`pushOutcomes`) is on `/registry/:orgId/stats` from day one —
  the only per-device surface that made the 2026-08-05 incident debuggable.
- Nightly R2 backup of the row table (seq-monotonic guard), `/registry/:orgId/rows` repair
  read, `POST /registry/:orgId/reset` operator wipe (fleet re-seeds automatically).
- Legacy `/workspace/*` routes remain for older engine builds; nothing new joins them.

## Sidebar sections

For compatibility with older clients, signed-in profiles store section metadata in `sidebarSections` rows and session
placement in `sidebarLocations` rows in the same per-user registry as pins.
A session's single `location` field is either a section ID, `pinned`, or empty.
Concurrent placements converge by field clock; renaming and collapsing a section
update separate fields. Deletion marks the section deleted without deleting chats.
Archived chats retain membership. Section IDs are never reused or revived.

The sidebar's Scheduled section order is one `sidebarScheduledOrder` row per
task, keyed by task ID and carrying an order key, so concurrent moves of
different tasks both survive. The `MoveScheduled` section change writes it. A
host that predates `MoveScheduled` rejects the action, so reordering needs an
updated app, the same as section syncing.

Scheduled task pins are one `sidebarScheduledPins` row per task, keyed by task
ID with a `pinned` bool, so a pin follows the task's latest run and a task with
no row is unpinned. The `PinScheduled` section change writes it; an unpin of a
never-pinned task writes nothing. A host that predates it rejects the action.

The existing sidebar preferences watch includes sections. Pin and section intents
share the UI's ordered optimistic queue; a rejected write reveals the latest
confirmed state. Later pin toggles from older apps still take effect through their
existing `pinned` field clocks. Section syncing itself requires an updated app.

Current clients discard retired Sessions section data from device-local settings
on startup and ignore custom sections in the preferences watch. The registry
continues accepting older clients' section writes and imports. An older client
moving a pinned chat into a custom section still explicitly unpins it, so the
pin change remains visible to current clients.

## Scheduled-run retention (`chatPurges`)

Permanent deletion of archived scheduled-run chats (setting `retentionDays`,
off by default) adds a registry row kind, `chatPurges`, keyed by chat id. A row
holds ids only (`chatId`, `purgeId`, `deviceId`, `taskId`, `runId`,
`committedAt`) and is never deleted; it is queued before the chat's tombstones
so every device sees the reason. Each device erases its own session snapshot,
rollback copy, run journal and token-usage rows from the record, idempotently,
only once no registry batch is unacknowledged and the registry is saved. An
archive's period starts at the later of its `archivedAt` and when the owner
turned retention on (`retentionEnabledAt`, owner ledger setting).
Chat rows also carry `archivedAt`, `archivedAtObserved` and a sticky
`restoreProtected` stamp written by every archive/unarchive path.

**Two edge preconditions.** `apply_op` here mirrors
`edge/src/registry-core.ts`, which is not in this repo. A batch the edge rejects
is a permanent wedge (op and size caps), so verify against the deployed edge:

1. *Before shipping this build to anyone:* the extra chat fields (`archivedAt`,
   `archivedAtObserved`, `restoreProtected`) are written on every archive and
   restore and by the owner backfill, even with retention Off, so the edge must
   accept them.
2. *Before any release lets a user turn retention on:* the edge must accept the
   unknown row kind `chatPurges` and converge it across devices. Until that is
   confirmed the setting stays off by default, and the
   `scheduled-run-retention-v1` capability is the only gate in the UI.

Not covered by a purge: the synced server document, devices that never see the
record, harness-owned transcripts (Claude/Codex), artifacts and uploads, boot
recovery and `doc_host.open` fencing for a purged id, and clients that predate
the record and may revive a tombstone.

## User config (`userInstructions`, `userSkills`, `userSkillFiles`, `userHooks`)

Four row kinds in the per-user room, beside `preferences`, hold Mast-global
instructions, skills and hooks (D-97). Every row carries `createdBy`,
`createdAt`, `updatedAt`, `archivedAt?` and `source` (`user` or
`import {locator, contentHash}`). Skill files belong to a revision named by
the skill row, so concurrent replacements converge on one whole file set;
file content larger than one op is split into continuation rows of
`userSkillFiles`; readers verify the hash and show the skill as incomplete
until every row of its revision has arrived. A put deletes only revisions
that are provably superseded, so a peer's in-flight revision is never lost,
and a per-operation put record makes retries no-ops. Writes are size-checked
against their re-seed encoding (fields plus clocks), and every field is
bounded so that even a row merged from concurrent edits re-seeds under the
cap. Only the user actor writes `userInstructions`; the system writes skills and
hooks only to apply an import the user approved. Devices advertise
`user-config-v1`; a peer without it ignores the kinds and, since none of its
write or delete paths name them, keeps and re-seeds them unchanged. The edge
must accept these unknown kinds (same precondition as `chatPurges`). Row
schemas, limits and write rules: `user-config.md`.

## Daily Briefing rows (`briefingSettings`, `briefingBinding`, `briefingFeed`, `briefingEdition`)

Four row kinds carry the Daily Briefing. Each row holds its JSON payload in one
`payload` field, plus a few short index fields (`device`, `briefing`, `date`)
so readers can filter without decoding. A payload that would push an op past
`MAX_OP_UTF16_UNITS` (15,000 UTF-16 units, under the edge's 16,384) is split
into part rows `{id}#{i}` of the same kind (`partOf`, `index`, `hash`, `chunk`,
at most 10,000 escaped units each, at most 30 parts). The head row then holds
`parts` and `hash` instead of `payload`. A reader assembles the parts and checks
the hash; a row whose parts do not match its head reads as torn (an error, never a shorter value) until the rest arrive. Rewriting
with fewer parts tombstones the extra ones. Every write is gated by const
assertions on the per-op and per-batch bounds, and the writers cap payloads
first (D6: digest 4 KB, headline 32 KB, edition 64 KB; a feed keeps at most 96
runs and drops the oldest first).

Feeds are written by the device that runs the task; a Space edition only by
the Space's home device. The Global edition is assembled locally on each device
and never stored. Feeds and editions past the briefing's retention (7, 30 or 90
days, or forever) are deleted at most hourly by the device that wrote them.

Deleting a Space tombstones its settings row and every edition head and part
indexed `briefing == "space:<id>"` in the same transaction, and each device
resets its own bindings to that Space to no briefing on its next pass. Rows a
device misses (written by a peer after the delete arrived) are swept by any
device once the Space row is tombstoned. An edition whose settings row is gone
is swept after the default retention by the device that wrote it, or by any
device once that writer is no longer registered. A moved home keeps the
settings row, so the new home's retention sweep covers the old editions.

**Edge precondition.** As with `chatPurges`, the deployed edge must accept and
converge these unknown row kinds before `briefing-v1` is advertised. Until then
the capability stays off and nothing writes these rows: `WorkspaceHost::put_briefing_row`
and `delete_briefing_row` refuse while `capabilities::briefing_enabled()` is
false, so the RPC, the feed writer, the assembler and the sweeps are all inert.

Protocol-level acceptance is covered by `briefing_rows_cross_the_room_and_reassemble`
(`crates/sync/tests/registry_client.rs`): all four kinds, a chunked edition
with its parts, through the mock room that shares `apply_op` with the edge
mirror, every op under the 16,384-unit cap. The deployed TS edge is checked by
the ignored `briefing_rows_converge_through_a_real_registry_do`
(`crates/sync/tests/registry_edge.rs`, needs `MAST_EDGE_WS`); run it against
the edge build before `briefing-v1` goes into `CURRENT`.
