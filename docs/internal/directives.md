# Directive ledger

A directive is one rule, decision or preference the user stated that should
steer future work, such as "Desktop slots a–f; heavy cap 2 in a–d, 1 in e/f".
The ledger stores each directive once, with an identity, a source and a status,
so a later directive can retire an earlier one everywhere instead of a model
re-copying both into every hand-off. This page covers the model and the
protocol (IS-T1) and, from "Enforcement" below, what successors and live chats
get (IS-T2), then copy retirement (IS-T4) and the Needs You card and
notices ("The review card" below, IS-T3).

Code: `crates/proto/src/directives.rs` (wire types and the shared resolver),
`crates/doc/src/registry/work_outline/directives.rs` (rows and write rules),
`crates/engine/src/directives/` (reads, conflict matcher, set diff),
`crates/engine/src/agent_tools/directive_tools.rs` (agent tools) and
`crates/engine/src/rpc/directives.rs` (RPCs). Capabilities: `directive-ledger-v1`,
and `directive-ledger-v2` for the focus/task/override kinds, approval-at-creation
and stored lapse dates (below). The registry writes v2 rows only once every
paired device advertises `directive-ledger-v2`; until then `proposeDirective`
writes a decision as a legacy row (no `ledgerVersion`, no default lapse) and
refuses focus, task and override, naming the devices that block, so an older
device never reads a v2 row with v1 semantics. Only devices seen within
`LEDGER_GATE_RECENT_DEVICE_MS` (30 days, by `lastSeenAt`) count, plus the
writing device itself; a device never seen or not seen for 30 days does not
block. Why 30 days: device rows are never deleted, so without a window one
abandoned or reinstalled device would hold focus, task and override back for
ever; a device that comes back after a month reads v2 rows with v1 semantics
until it updates (agent rows as proposals, user-cited rows as provisional),
which is safe because nothing extra takes effect there. The refusal names the
blocking devices so David can update or retire them.

## Rows

Three synced registry kinds, listed in `WORK_OUTLINE_KINDS` so the Space
cascade and the orphan sweep cover them:

| Kind | Id | Fields |
|---|---|---|
| `directives` | `derive_id(operationId, "directive")` | Written once: `spaceId`, `projectItemId`, `seq`, `scope`, `kind`, `topic`, `text`, `source`, `supersedes`, `overrides?`, `ledgerVersion?`, `rationale`, `createdBy`, `createdAt`, `inputsHash`. One last-writer-wins register each: `approval {by, at, text?, supersedes?}`, `rejection {by, at, reason?}`, `expiry {by, at, reason}`, `seen {by, at}`, and `expiresWhen` (set at creation; v2 approval and Renew rewrite it). |
| `directiveCopies` | `derive_id(operationId, "directiveCopy")` | `directiveId`, `spaceId`, `kind`, `locator`, `deviceId`, `hash?`, `recordedBy`, `recordedAt`. |
| `directiveSetRevisions` | `derive_id(operationId, "directiveSetRevision")` | `spaceId`, `projectItemId?`, `generation`, `entries [{id, label, textHash, state}]`, `hash`, `approvedBy?`, `approvedAt?`, `holderChatId?`, `createdBy`, `createdAt`. Immutable. |

`kind` is `focus`, `task`, `override` or `decision` (ledger v2). `rule` and
`preference` are legacy: still read and resolved, never proposed again (T5
migrates them). An `override` carries `overrides`, either
`{kind: "instruction", instructionId}` (a live instruction in the same Space)
or `{kind: "text", scope, quote}` (up to 400 characters of instruction text);
every other kind refuses it. `scope` is `{scope: "spaceRoot"}`
or `{scope: "workItem", workItemId}` (the item and its descendants; a
`proposeDirective` call without one targets the Space root, while a stored row
whose scope is missing or unreadable reads as `unknown` and applies nowhere), and
`projectItemId` is the nearest `isProject` item at or above the scope item.
`source` is one of:

- `userMessage {chatId, messageId, excerpt, contentHash}`: verified by the
  engine (below). The only source that is in force before review.
- `agent {chatId}`: the proposing agent's own words.
- `instruction {instructionId}`, `import {locator}`: for import (IS-T4).
- `user {}`: written by the user directly; approved at creation.

Every enum is lenient: a value from a newer peer reads as `unknown` (an
unknown source is treated like `agent`, an unknown expiry never fires, an
unknown status reads as `proposed`), and the mutators refuse `unknown`.

## Status is derived, never stored

`mast_proto::directives::resolve_directives` turns rows into views at a given
time. Every device runs the same function on the same synced facts, so there is
no background writer and nothing to race. Rows carry `ledgerVersion: 2` when
written by a v2 host; rows without it are legacy and resolve exactly as before.

### Ledger v2 rows

1. **Base.** An `approval` makes it approved, whatever the `rejection` says.
   Otherwise a `rejection` makes it rejected. Otherwise a verified
   `userMessage` source (or a `user` write) is approved at creation, with no
   24-hour window. Anything else (agent, import, instruction, a failed
   citation) is in force **unapproved**. Nothing lapses unreviewed by a
   resolver rule; lapse is the stored `expiresWhen`.
2. **Weight** (`DirectiveView.weight`, lowest first): `none` (not in force),
   `inert` (an unapproved override: shown, no effect), `unapproved`,
   `approved` (focus, task, decision; and an approved override without an `at`
   lapse or target), `instruction` (the rung instructions sit on), `override`
   (an approved override naming its target with an `at` lapse). So an approved
   override outranks instructions, instructions outrank approved directives,
   and those outrank unapproved ones. `effective_overrides` and
   `override_for_instruction` return the overrides at that rung.
3. **Supersession.** A `supersedes` link acts only once its source is
   approved. An approved, in-force row with a topic lists older in-force rows
   with the same topic and scope that it does not already replace in
   `offeredSupersedes`; the card offers them, the resolver never applies them.
4. **Lapse is data.** `proposeDirective` stores `expiresWhen`: `itemCompleted`
   for a work-item scope, otherwise `at` = creation + 7 days. An override
   lapses `at` approval + 24 hours (unapproved: creation + 7 days). On
   approval the registry rewrites `expiresWhen` in the same update as
   `approval` (`default_lapse`), unless the row was already approved or its
   lapse is `itemCompleted`/`commitLanded`; the user may pass `expiresAt`
   instead. **Renew** (`renew`) restarts an `at` lapse from the renewal: the
   resolved lifetime (T15) from now, 24 hours for an override. Older peers read the stored `at` and agree. A row approved on a
   ledger-v1 device carries only the `approval`; when its stored lapse is
   still the unapproved creation default, the resolver reads it as the
   default from the approval (`effective_expiry`): an override lapses 24 hours
   after approval, any other row 7 days after it. A row scoped to a work item
   also lapses when that item completes, whatever its other lapse (an
   override's 24 hours).
5. **Undo.** A user-cited row is `undoable` until the user marks it `seen` (or
   approves it explicitly). Rejecting it while undoable puts back what it
   replaced; a seen row must be retired instead.

### The directive lifetime (T15)

The lapse of a dated non-override v2 row follows one configurable duration, 1 h to 90 d (`MIN_LIFETIME_MS`, `MAX_LIFETIME_MS`). It is resolved most specific first:

1. `workItems.directiveLifetimeMs` on the nearest item on the path from the row's scope item (else its project item) up to the root.
2. `workOutlineSpaceSettings.directiveLifetimeMs`.
3. The `preferences` row `directiveLifetime` (`directiveLifetimeMs`).
4. The built-in 7 days.

Overrides keep 24 h after approval (D-106), and item-scoped rows keep `itemCompleted` (D-99). Code: `crates/doc/src/registry/work_outline/directives/lifetime.rs`.

Each `at` lapse records `lapseBasis`:

- `{kind: default, anchor}` means `at = anchor + lifetime`. The anchor is the creation, approval or renewal time. Renew (D4) sets the anchor to the renewal time and `at` to it plus the resolved lifetime.
- `{kind: explicit}` is a user-set date, a caller-given date or an override. It never moves.

Rows tied to an item or a commit, and legacy kinds, carry no basis. `effective_expiry` reads any row with a basis as stored (an `explicit` date equal to the creation default is not moved to the approval default).

A reader without `lapseBasis` (before T15) reads an approved row whose stored `at` is still the creation default as the default from the approval. So every `at` written on an approved row goes through `old_reader_safe_at`: when it equals the creation default but means another date (a 5 d lifetime approved 2 days in stores creation + 7 d), it is stored 1 ms earlier, and both versions read the same date.

`setDirectiveLifetime {spaceId, level, workItemId?, lifetimeMs?, citation?, operationId}` writes the level's row:

- the value, or null to clear it;
- `directiveLifetimeSetBy {by, source, at}`;
- an op ring `directiveLifetimeOps` (16 entries), so a retry applies once.

In the same batch it re-dates every default-basis row in force that resolves through the level; a global change covers every live Space. The user may call it. An agent may call it only with a `userMessage` citation of its own chat (`authorize_agent_directive`), and the engine tool also requires a Manager or Coordinator, or a roleless chat with live workers (D3). The engine checks that the cited message (or the quoted `sourceExcerpt`) asks for that level and that value or a clear: it names the level (global, everywhere, all spaces; Space; item, ticket, task), and only that level, and the duration (digits or number words with h, day, week, fortnight, month), and no other duration. Anything else is refused, so the coordinator asks David to confirm. The system is refused.

`reconcileDirectiveLapses` (system only; the host runs it in the card loop through `crates/engine/src/directives/lapse.rs` after the T5 migration, read-first with `directive_lapse_reconcile_preview`) is both the upgrade pass and the safety net:

- A row in force with no basis gets one. An override is `explicit`. Otherwise, when `at - 7 d` equals its creation, approval or a T5 migration revision time, it is `default` with that anchor; the date the row read as is written alongside, so a v1-device approval keeps its date. Any other date is `explicit`.
- A default-basis row approved after its anchor whose `at` is off the lifetime in force (before a pending change) becomes `explicit`, keeping its date: an approval on this version re-anchors or writes `explicit`, so a peer without `lapseBasis` stored a date the user chose. `setDirectiveLifetime` applies this too. The older-peer readings below are tried first.
- A default-basis row whose `at` differs from anchor + the resolved lifetime is re-stamped.
- While a recently seen paired device lacks `directive-lifetime-v1`, its writes are read for what they meant. An approval that stored `approval + 7 d` re-anchors at the approval (also during `setDirectiveLifetime`). A Renew that stored `anchor + lifetime + 7 d` re-anchors at the date it renewed from. Only the reconcile applies the Renew reading, never `setDirectiveLifetime`: when the lifetime is cut from 14 d to 7 d, a row at `anchor + 14 d` would look like a legacy Renew.

The pass is idempotent: a second run writes nothing.

The rendered block shows every in-force non-override row's lapse (`lapses <UTC>`, `lapses when work item X completes`). The delivery key includes the `at` of every dated row in force, so a Renew or a lifetime change refreshes running chats (one refresh of every chat on upgrade).

### Legacy rows

1. **Base.** An `approval` makes it approved, whatever the `rejection` says.
   Otherwise a `rejection` makes it rejected. Otherwise a `userMessage` source
   is provisional (in force) and reads as confirmed 24 hours after creation
   (`autoConfirmedAt`). Otherwise it is proposed (not in force) and reads as
   rejected with reason `unreviewed` 7 days after creation.
2. **Supersession.** Each `supersedes` link of an approved or provisional
   directive retires its target (`superseded {by, at}`), oldest source first.
   Links of proposed or rejected directives do nothing. Rejecting a provisional
   directive therefore puts the directives it replaced back in force. An
   approval may replace the proposed links (`approval.supersedes`).
3. **Expiry.** An explicit `expiry`, or `expiresWhen` met (`itemCompleted` when
   the item's status is completed, `at` when the time has passed), makes it
   expired. An expired directive keeps its targets retired. `commitLanded`
   needs an explicit `expireDirective` when the commit lands; no merge-queue
   hook writes it yet.

The view's `text` is the approved edit when there is one, else the proposal
(`proposedText` keeps the original).

### The ledger-v2 migration (T5)

`RegistryDoc::migrate_directive_ledger` (`directives/migrate.rs`) rewrites a
Space's legacy rows that are in force or pending as v2 rows, once. The device
that hosts the Space runs it, from the card loop before each reconcile
(`crates/engine/src/directives/migrate.rs`). The pass decides with a read
first: it skips a Space whose shared resolve holds no legacy row in force or
proposed, then asks `ledger_migration_preview` and takes the write path only
when the gate is open and some row would be rewritten. A row that stays legacy
for good (its item completed) keeps the first check true, so the preview is
what keeps the loop quiet: a write would bump the change counter and wake the
loop again. It writes only while the
v2 gate is open (no paired device seen in 30 days lacks `directive-ledger-v2`),
in one batch, with one set revision per touched set: the Space-level set when a
Space-root row moved, and each live project whose set holds a moved row. A
revision's id is `derive_id("<space>/<project|space>/ledger-v2",
"directiveSetRevision")`, its `reason` is `migration` and it is written by the
system actor, so a second run writes nothing.

| Legacy row | Written |
|---|---|
| approved, confirmed or provisional (`decision`) | `ledgerVersion: 2`; when it has no lapse, `itemCompleted` for an item scope, else `at` = migration + 7 days (D-99) |
| proposed (agent or import) | `ledgerVersion: 2`; `at` = creation + 7 days (the instant the legacy reading would have rejected it unreviewed), unless an earlier `at` is stored (D-88) |
| `rule` or `preference` in force | `ledgerVersion: 2`, no lapse of its own; it waits for the user's choice (`migrationChoice`). An item-scoped one still lapses when its item completes (D-99) |
| proposed `rule` or `preference` (agent or import) | `ledgerVersion: 2`; `at` = creation + 7 days; in force at unapproved weight, it waits for the user's choice until then |
| rejected, expired, superseded | nothing |

A user-cited row past its 24 hours, and every legacy rule, gets `seen
{by: system, reason: migration}` so it does not return as undoable; a
provisional row stays undoable. A row whose scope item already completed stays
legacy (a v2 row would lapse with the item), and any row that would leave force
is reverted to legacy before the commit: the migration never takes a row out
of force.

A v2 `rule` or `preference` that is in force reads `migrationChoice: true` and
`awaitsReview`. An approved one keeps approved weight and has no lapse of its
own: a Space-root one stays in force until the user chooses, an item-scoped one
lapses when its item completes (D-99). The migration writes it no
`expiresWhen`; a lapse the user set (an `at`) is honoured. An agent's or an import's
proposal is in force at unapproved weight and lapses at creation + 7 days if
the user has not chosen by then. Approving either is refused, so no approval
ever starts a 7-day clock on a legacy kind. The card
counts it under `Legacy rules` (not `New` or `Changed`), and the review takes
exactly one of:

- `makeInstruction`: a Space instruction (or the item's, for an item-scoped
  row) with the row's text (or `text`), id `derive_id("<operationId>/<directive>",
  "instruction")`, the cited message as its source; the row is retired with
  reason `made an instruction` in the same batch.
- `makeGlobalInstruction`: a Mast-global instruction (user config) with
  `sourceProposalId` = the directive; the review's writes join that commit.
  Gated like a Mast-global proposal: refused while a paired device lacks
  `user-config-v1`.
- `keepAsOverride`: a new approved v2 `override` with the row's text and no
  `overrides` target (the rule names no instruction it overrides, so it keeps
  approved weight and does not outrank instructions), id
  `derive_id("<operationId>/<directive>", "directive")`, lapsing 24 hours later
  or at `expiresAt` (in the future); the row is retired with reason `kept as an
  override`.
- `retire`.

`approve` and `edit` on such a row are refused, Accept all skips it, and one
review makes at most one instruction. Nothing becomes an instruction without
the user's choice (D-93/D-100).

## Who may write what

| Operation | User | Agent | System |
|---|---|---|---|
| `proposeDirective` | yes, approved at creation | yes: its Space root, its item, or an item above it; source `agent` or a `userMessage` in its own chat | `import` / `instruction` sources only |
| `reviewDirectives` (approve, edit, reject, retire, renew, seen, accept all) | yes | **never**, admin grant or not | never |
| `recordDirectiveCopy` | yes | its own Space's directives | yes |
| `recordDirectiveSetRevision` | yes, and only the user may mark a set approved | never | yes |
| `expireDirective` | yes | never | yes |
| `setDirectiveAutoAccept` (a project's skip-review rule) | yes | **never**, admin grant or not | never |

The dispatcher refuses a non-user `reviewDirectives` (and a non-user
`setDirectiveAutoAccept`) before the agent or admin policy runs. This is stricter than instruction proposals, which an
admin-granted agent may approve.

On the same device, rejecting an approved directive is refused ("retire it
instead"), approving a rejected one is allowed and wins, and approving an
already approved directive with no new text or links writes nothing. On a v2
row, rejecting is refused once the user has marked it `seen` ("already
reviewed; retire it instead"); `renew` needs a v2 row in force with an `at`
lapse; `seen` is written once. An override must carry an `at` lapse (an
`itemCompleted` or `commitLanded` one is refused); one scoped to a work item
also lapses when the item completes. `proposeDirective` refuses `rule` and
`preference`, an `override` without `overrides`, and any other kind with
them; a non-user caller may not set an override's lapse, and may set only
`itemCompleted` for the row's own scope item or an `at` lapse within 7 days
(never `commitLanded`, which no hook lapses yet, nor another item, which may
live for months). `seen`, and the reject-after-seen refusal, apply only to
user-cited rows.

## Concurrency and replay

- A concurrent approve and reject (two devices, or two clients) converge to
  approved on every device, because the approval and the rejection are
  separate registers and the reader lets an approval win. The rejection stays
  readable as history.
- Two concurrent approvals with different edits: the approval register is
  last-writer-wins by HLC, so every device ends on the same edit.
- A retry with the same `operationId` returns the same id (the row's
  `inputsHash` and the engine's replay ledger), and the same key with
  different inputs is `operationConflict`. Set revisions always write a new
  generation, so callers compare `currentHash` with the latest revision first.
- A `supersedes` link that would close a cycle, link a directive to itself or
  name an unknown directive is refused when written. A cycle can still appear
  after two peers sync concurrent edits; the resolver then applies links
  oldest-created first and drops the one that closes the cycle, the same way
  on every device.

## Numbering

`seq` is allocated as the Space's highest `seq` plus one when the row is
written, and the label is `D-<seq>`. The design numbered per project; per
Space keeps labels unambiguous for agents that work across projects. Two peers
can allocate the same number offline; the earliest-created row keeps `D-n` and
the other reads as `D-n.<first 4 id characters>`. Tools accept an id or a
label, and an ambiguous label is refused with the matching ids.

## Verifying a cited message

`directive_propose` with `sourceMessageId` reads the caller's own transcript.
The entry must exist there, have the user role, not be an agent relay or a Mast
system message (`is_relayed_or_system_message`, and `message_source::classify`
must say `Human`), and contain `sourceExcerpt` when one is given
(whitespace-insensitive). The stored excerpt is that quote, or the message's
first 200 characters, and `contentHash` is the sha256 of the message text. A
message relayed "via the manager" therefore counts as the agent's.

The user's words must also state the directive (`conflicts::substantiates`):
the quote, or the whole message when there is none, must name at least two
subject words and at least three quarters of the directive's (which needs at
least two), agree with it on negation ("never", "not", "don't", "no",
"without", "stop"), and state every slot letter and quantity it states. A bare
"ok", an unrelated quote, "never X" cited for "always X", or an agent's
paraphrase with other numbers fails. Nor may a citation widen what the user
said: a Space-root scope from a chat that has a work item, or replacing a
directive whose scope is not at or above the new one's, fails too. These are
ambiguous changes, so they go through the user's batched review instead. A failed
check is not an error: the directive is stored with source `agent`, is in force
unapproved at the lowest weight (a legacy host: proposed, not in force), and
the reply says why (`sourceRejected`). The registry also refuses an
agent citing another chat's message.

## Conflicts

`crates/engine/src/directives/conflicts.rs` compares a new directive with the
Space's directives that are in force or proposed and its live instructions. It
calls no model. A candidate is reported when it has the same topic, when the
token Jaccard score is at least 0.35, or when the two texts share at least two
subject words and state contradicting quantities: slot letters (`a/b/c`
against `a–f`) or a number next to the same quantity word (`cap 3` against
`cap 2`). The last is a hint. Case C2 is the fixture: PM-007 ("One job per slot
a/b/c, cap 3 total") against the Space root slot rule.

When candidates exist, `directive_propose` records nothing until the agent
passes `supersedes` (the directives it replaces) or `coexists: true`, and the
reply tells it to ask the user when unsure. Instruction conflicts are
informational for now; retiring an instruction goes through an instruction
edit or remove proposal.

## Sets and diffs

A set revision is an immutable snapshot of a project's set: the Space-root
directives plus those whose `projectItemId` is the project, each entry with
its text hash and state (`inForce`, `provisional` or `proposed`). At most 60
entries; a larger set must be consolidated first. `compareDirectiveSets`
diffs two revisions, or the latest revision against the current set, into
`carried`, `added`, `dropped` (with the current status, such as superseded)
and `changed` (with the earlier wording when it is still known).

## Instruction proposals

`proposeWorkItemInstruction` takes `supersedesProposalId`, a pending proposal
in the same Space. Approving the new proposal writes a rejection ("Superseded by
proposal …") onto the old one in the same batch, so stale proposals no longer
wait for someone to remember them (case C5). A proposal that was already
reviewed cannot be superseded.

## Retiring copies

The status has no writer, so retirement is a level-triggered reconcile
(`crates/engine/src/directives/retire.rs`): for each copy this device owns, it
compares what the directive should show now (`retire_target`) with the copy's
`retirement` value and moves it in either direction. It runs at startup, on any
registry change (a synced batch included, which covers a peer connecting) and on
a five-minute tick, single-flight, at most 64 copies per pass. A pass takes a window of the
copies that need work, starting where the last pass of that Space stopped, so copies that stay
stuck (a diagnostic is looked at again every pass) cannot starve the ones behind them.
Acceptance and failure cases: `docs/internal/is-t4-acceptance-matrix.md`.

**Which directives.** Only one that was ever in force: an approval is recorded, or
its source is a verified user message, or it is superseded by an in-force directive
and was not created by an agent (an imported rule a user-cited directive replaces).
An agent-only directive never retires a copy, even when the resolver reads it
`expired` (an `At` expiry) or `rejected (unreviewed)`. An `At` expiry counts only
ten minutes after the time on the local clock; the skew beyond that is accepted.

**The terminal replacement.** The copy names the replacement at the end of the
`supersedes` chain (the earliest-created one when several remain) and its state. An
expired replacement does not bring the old rule back: the banner reads
"superseded by D-9 (expired)".

**The `retirement` value.** One last-writer-wins value on the copy row
(`at`, `byDeviceId`, `outcome`, `reason`, `terminalId`, `terminalState`, `opId`), written
with `retiredAt` in one batch. Outcomes: `retired`, `owed` (a document that still
holds the stale text), `refused`, `missing`, `unrelated`, `changedDuringWrite`,
`editedSinceRetire`, `orphanedDevice`, `dismissed`, `unsupportedKind`, `overCap`
(copies beyond the first 32 of a directive are left alone). The read side derives a
typed `state` per copy (`pending`, `retired`, `owed`, ... with the owning device id)
that IS-T3 draws; a copy whose device is not in the registry reads `orphanedDevice`.

**Restore leaves a tombstone.** A restore does not remove the value: it writes
`outcome: unknown` with the restore's operation id and clears `retiredAt`. Readers treat it
as absent. The engine chains each write's operation id from the previous value's, and its
replay ledger is permanent, so with the value gone retire, restore, retire again would reuse the
first retire's id and replay as a no-op.

**Who writes.** `retireDirectiveCopy` accepts only the system actor of the device that
owns the copy. It is state based: it re-resolves the directive when it applies and
refuses unless the directive is retired and ever in force and the named terminal
still matches, so a late replay after a reversal cannot retire again. The engine
derives the operation id from the copy, the desired state and the previous
retirement's op id, so a retry replays and retire, restore, retire is three writes.
`dismissDirectiveCopy` is user only and never touches a file. Both ops are in
`is_directive_op`, which the assistant bridge refuses.

**Claude memory notes** (`directives/memory.rs`). The owning device writes only inside
the allowlist it computes itself: `<home>/.claude/projects/<key>/memory/` for the
Space's folder and its `.worktrees/*` (`<key>` is the absolute path with every
character outside `A-Za-z0-9-` replaced by `-`), plus directories from the
`directive-memory-roots.json` file in the data directory (a JSON array of absolute
paths; see "The extra-roots file" below). A locator from a row is a request: it must be an absolute path to a regular
`*.md` note (not `MEMORY.md`, not a symlink, at most 256 KiB, UTF-8, no BOM or CRLF)
whose canonical parent is an allowed `memory` directory, and the note must relate to
the directive (its recorded hash matches, or the token matcher scores it at least 0.35).
The marker is textual frontmatter under `metadata:` (`status: superseded`,
`supersededById`, `terminalState`, `supersededBy`, `retiredIndexLine`, `retiredFrom`,
`bannerSha`), one banner line first in the body, and the note's `MEMORY.md` index line
rewritten (`... — SUPERSEDED by D-3`). Retire order is note, index, row; restore order
is index, note, row; a crash between steps is finished by the next pass. `MEMORY.md` is held to the
same rules as a note (no symlink, regular file, size cap, no BOM or CRLF) and is checked before
the note is written, and a restore first checks that the note can be restored before it touches
the index. The index line keeps the whole link (`- [Title](file.md)`), so a title with a dash in
it is not cut. The wanted state is decided inside the note's lock from the ledger as it is then:
a decision made before a rejection is never applied after it, and a retirement whose row the
registry refuses is looked at again at once, so no banner, delta or proposal is left behind.
A reversal whose restore is refused (a root no longer allowed, an unreadable note) keeps the
`refused` claim with its reason and tries again; only a note that is gone clears it. Restore strips
exactly what was added and checks the result against `retiredFrom`, so an edited note
reads `editedSinceRetire` and is left alone. Every write is a temp file created with
`O_EXCL|O_NOFOLLOW` in the same directory, the mode kept, the parent and content
checked again just before the rename, under a per-note and per-directory lock.

**The extra-roots file.** The engine setting that widens the memory allowlist is a file
in the engine's data directory, with no UI: `directive-memory-roots.json`, a JSON array of
absolute directory paths, edited by hand on the device that owns the notes. Worktrees
outside the Space's folder (whose Claude memory the default roots do not cover) are the
use. Each entry goes through the same checks as a default root: it must be an absolute path
to an existing directory, it is canonicalized (a symlink becomes its target, and the
filesystem root is never a root), and a note in it is still written only when its canonical
parent is a directory named `memory`, it is a regular `*.md` file that is not `MEMORY.md`
and not a symlink, and it relates to the directive. A malformed file is ignored whole and a
relative entry is dropped. The file is read on every pass and the roots are checked again
at each write, so an edit needs no restart; a copy that was refused as outside the allowed
directories is retried on the next pass and written once its directory is listed.

**Documents.** `artifact:` and `repo:` copies, and an absolute file path outside the
repository (`file:<deviceId>:<path>`), get one owed-update delta
(`docs/internal/living-docs.md`). The copy reads `owed` until the document stops holding
the wording. The reconcile reads a `repo:` file under the Space folder, or an `artifact:`
through the artifact store (same Space, this device, UTF-8, at most 256 KiB), and
never a `file:` document. A reversal clears the delta; a document already updated to the
replacement's wording (the copy read `retired`) is owed the inverse edit instead, a delta keyed
`directive-restored:<id>` ("D-m is back in force: restore ..."), which clears when the
directive retires again or the user dismisses it.

**Instructions** (`directives/retire/instructions.rs`). The engine never rewrites a Work
Outline instruction that holds retired wording. It proposes an edit (the replacement's
wording, substituted into the instruction) or a remove (the directive expired, or its
replacement did), and only the user approves, so there is no auto-approve. The 24-hour
auto-confirm of a user-cited directive leaves the proposal pending: the copy reads
`owed` and the instruction and the retired directive stay visible together until the user
decides. The proposal id derives from the retiring directive, the instruction, the hash of
the text it is made against and a generation, so a retry finds it and two peers with
different base text never collide. The chain is read from the proposals themselves:

| What the proposals say | The copy reads |
|---|---|
| none | one is created, `owed` |
| one is approved, or the instruction is archived or no longer holds the wording | `retired` |
| one is pending and current | `owed` |
| the user rejected one | `dismissed` at once, never proposed again |
| the pending one lapsed (see below) | one re-proposal, a second lapse reads `dismissed` |
| the pending one is stale against the instruction's text | one re-proposal against the current text, a second stale reads `dismissed` |

A re-proposal names the one it replaces (`supersedesProposalId`); when the copy ends as
`dismissed` for either cause the pending ones are rejected. Registry proposals have no
expiry of their own, so "lapsed" is a pending proposal older than the seven days an
unreviewed directive proposal lasts. A proposal the system withdrew, or another
approval replaced, is not the user's refusal. When the supersession is reversed the
pending proposals of the chain are rejected by the system and the copy is cleared; an
edit the user already approved is not reverted, and a later retirement starts a new
proposal. An instruction that follows a child template reads `unsupportedKind` (change
the template rule). A new replacement for a directive whose proposal is pending does not
rewrite it: the user sees the old proposal's rationale and the newer retirement together.

**Live-chat notice.** IS-T4 sends nothing. `directives/retirement_notice.rs` writes the text
of one payload for a project's set, and IS-T2's update message (`directive_update_message`,
queued by `queue_directive_update_message`) appends it after the block. IS-T2's key
(`directive_update_message_id`, chat and delivery key) is the only key, so a chat gets one
message per revision however many retirements it carries, and one that already has the
revision gets none. The payload says, as statements, `D-m is replaced by D-n.` (or `D-m has
expired.`, or `... which has expired.`), then under each retirement the copies still owed: a
document that still holds the old wording, an instruction whose proposed change awaits the
user's approval, a copy pending on another device (by its name) and a copy on a device that is
no longer paired. At most 12 lines, then `N more.` The payload lists the retirements since the revision the chat
last had (its selected revision's creation time), not the whole history, counts copies over the
limit in one line, and shows an agent-supplied locator on one line with control characters
removed. A chat that takes its revision in place
(Claude on a host that reads envelope version 2) gets no message, so it sees only IS-T2's
Retired section, which lists the retired wording and its replacement.

## Import

`ImportDirectives` (`crates/engine/src/directives/import.rs`) proposes the rules that
already live elsewhere: Manager status Decisions and Standing preferences bullets
(Open questions and Recent user requests are facts), live Work Outline instructions
(source `instruction`), and Claude `feedback` and `project` notes inside the allowlist
(linked as copies). Everything lands `proposed`: the scanner writes as the system actor,
whose only sources are `import` and `instruction`, so nothing is in force until the user
accepts. A row's id derives from `(locator, content hash, epoch)`; a second or partial run
adds only what is missing, and the epoch rises only for a row that reads
`rejected (unreviewed)`, never for one the user rejected. "Which holds?" pairs are
computed from the rows at read time (the conflict matcher over proposed directives, other
directives and instructions) and returned on `ListDirectives` and `ImportDirectives` as
`conflictPairs`; nothing stores them.

## Protocol

RPCs (local registry replica; forwardable with `targetDeviceId`):
`ProposeDirective`, `ReviewDirectives` and `RecordDirectiveCopy` write as the
local user and reply with `WorkOutlineMutateReply` (`directiveId`,
`directiveCopyId`). `ListDirectives`, `GetDirectiveSet` and
`CompareDirectiveSets` read. The same writes are `WorkOutlineMutate` ops
(`proposeDirective`, `reviewDirectives`, `recordDirectiveCopy`,
`recordDirectiveSetRevision`, `expireDirective`), which is how agent tools and
the engine reach them with their own actors. Every proto change is additive.

Copy retirement (capability `directive-retire-v1`) adds `DismissDirectiveCopy`,
`DismissOwedUpdate` and `ImportDirectives`, all forwardable (the caller addresses the
device that holds the state; an engine that does not host the ledger refuses
`DismissOwedUpdate` with "not hosted here"). They exist only on the control RPC surface,
so an agent token cannot reach them, and no agent tool or assistant operation names them.

MCP tools are documented in `docs/mcp.md` ("Directive ledger tools").

## Enforcement (IS-T2)

Code: `crates/proto/src/directives_render.rs` (the block and its keys),
`crates/engine/src/directives/render.rs` and `nudge.rs` (hand-off text, the
recorded generation, status substitution, update messages and the marker
nudge), `crates/doc/src/registry/work_outline/instructions.rs`
(`directive_refresh`, envelope version 2) and `DocHost::refresh_directive_revision`.

### The block and its keys

`render_directive_block` writes a `<mast_directives>` block for a project's set
(the Space root plus the project's items). Its preamble says only the In force
rows are approved by David. **In force** groups the rows that take full
effect (`takes_full_effect`: in force, approved or legacy, and not an inert
override) by kind (D-98): **Overrides in force**, **Focus**, **Tasks**,
**Decisions** (an unknown kind reads as a decision) and **Rules and
preferences (earlier model)**. Each override line names the instruction it
overrides and when it lapses: `(overrides instruction "<text>" until
YYYY-MM-DD HH:MM UTC)`, "until work item X completes" or "until commit X
lands". The text comes from `BlockOptions::instructions` (the instructions in
effect where the block is read); an instruction not listed shows its id, and a
`Text` override its quote. When two approved overrides name the same
instruction, the older line says the newer one takes precedence
(`override_for_instruction`). Then come **Provisional** (in force, pending
confirmation), **Unapproved (lower weight; never overrides an instruction)**
(ledger-v2 rows in force without approval; never under In force),
**Proposed, NOT in force** (legacy proposals) and **Retired**. An unapproved
override has no effect and is not shown.

Budget: 40 entries and 6,000 characters of entry lines. Overrides, focus,
tasks and legacy rules are never cut, even past the limits
(`rules_over_budget`). The rest fill newest first in this order: decisions,
preferences, unapproved rows, proposals. What does not fit is counted:
the oldest decisions and preferences collapse into one "N more in force"
line (`decisions_collapsed`, `preferences_collapsed`), unapproved rows into
"N unapproved not shown" (`unapproved_hidden`) and proposals into "N proposed
not shown" (`proposed_hidden`, which never counts an unapproved row). Retired
is capped at ten lines. A set too long for a hand-off adds a one-line note to
the prompt.

The engine reads the instruction text only when the project's set has an
override in force (`override_targets` in `engine/src/directives/render.rs`);
the doc-side envelope passes the revision's effective entries. The delivery
key does not depend on the rendered text, so the instruction text never sends
an update.

### Precedence ladder

`PRECEDENCE_LADDER_GUIDANCE` is appended by the host to every delivered
envelope (D-96, D-88; no repository or harness-file rung, D-90):

1. Runtime safety.
2. The user's latest message in this chat (this chat only).
3. Approved override directives, for the instruction each names, until they lapse.
4. Mast-global instructions.
5. Space instructions.
6. Work-item instructions (the more specific item wins).
7. Approved focus, task and decision directives.
8. Unapproved directives (lower weight; never override an instruction).
9. History, for facts only.

`INSTRUCTION_PRECEDENCE_RULE` (the Effective Instructions view) says the same
for the instruction levels and the directive weights.

### The resolved-ledger cache (D-118 F5/F7)

`RegistryDoc` keeps one resolved ledger per Space (`DirectiveLedgerCache`).
An entry holds while the directive and copy kind generation is unchanged, the
completed work items are the same (checked only when the work-items
generation moved), and the read time is inside the resolver's window
(`resolution_window`: the last and next instants at which any row's status
can change with time: a legacy auto-confirm or unreviewed lapse, an `at`
lapse and its margin). Every doc-side reader (the review mutation, the set
revision, the envelope's directive section, copy retirement) shares it.

`WorkspaceHost::directive_views_shared` checks the cache under one short
registry read; on a miss it takes a single-flight gate, copies the inputs out
(`directive_ledger_inputs`), resolves without the registry lock and stores
the result (dropped if a directive row changed meanwhile). The
`ReviewDirectives` RPC warms the cache this way before its mutation, so an
Accept click never resolves under the lock. `directive_resolve_count` is the
test hook: one resolve per change.

Three hashes, none of them the stored `set_hash` (which includes the state, and
state changes with time and no write):

| Key | Covers | Used for |
|---|---|---|
| Delivery key | directives taking full effect (id, text hash) and the retired set; not unapproved rows | whether a live chat needs an update (an agent's directive appearing sends none; its approval does) |
| `retiredSetHash` | sorted ids of the retired set, uncapped | stored in the version 2 body, so "since the selected revision" is a set comparison and never a clock comparison |
| Mint key | active (in force and provisional merged), unapproved and proposed directives, each with its class | whether a hand-off writes a set revision |

The **retired set** is the superseded or expired directives of the project's
scope that were *ever in force*: an approval was recorded, or the source is a
user message. A ledger-v2 row also joins it once rejected, lapsed or
superseded if a chat could have seen it in force (approved, or shown as
Unapproved; an unapproved override was never shown), so the delivery key
changes and the chat is told to stop acting on it. Its Retired line reads
"→ rejected" for a rejection. A proposal that was only ever proposed and then expires or is
superseded is excluded, so it never changes a key and never respawns a chat.
The 24-hour provisional confirmation changes neither the delivery key nor the
mint key. A retired directive purged from the registry drops out of the set
and changes the delivery key once (one Replace respawn with an empty diff).

### Hand-offs

Every successor prompt gets the block with the directives retired since the
predecessor started (`handoff_directives`): the launch adds it after the
hand-off lines for every recorded hand-off (dialog, `hand_off_orchestrator`,
automatic Manager and coordinator, credit fallback, context swap), and
`create_credit_successor` adds it to a successor that is not a recorded
hand-off. The text is added after the launch inputs are claimed, so a retry
keeps what the first attempt delivered.

The hand-off records one set revision when the mint key differs from the latest
revision's, as the system actor. The operation id hashes the project, the
parent revision and the mint key, so a replay or a racing hand-off over the same
parent writes one row. The shared row has no holder chat. Over the 60-entry
revision limit nothing is recorded, the block renders from the live views and
the prompt says to call `directive_list`.

The Manager and Coordinator status seeds have the bodies of `## Decisions` and
`## Standing preferences` replaced by "Replaced by Mast with the current
directive set (...)" when the project has a directive in force. The headings,
their order and every other line stay, so the stored status and the validator
are unchanged.

### Envelope version 2

`InstructionRevisionBody.directives` holds the rendered block, the delivery key,
`retiredSetHash` and `retiredCount`. A version 2 hash covers the section, and the
envelope renders the block after the Work Outline instructions. Version 1 bodies
serialize, hash and render exactly as before. A revision is built as version 2
only when a launch runs on this host (which reads version 2) or when the hosting
peer advertises `directive-ledger-v1` (`CreateInstructionRevisionParams.directives`),
and only when the project has directives to show.

### Live delivery

At the next message to a chat (queue time, and for a user-authored send), the
engine compares the selected revision's delivery key with the current one
(`directive_refresh`). When they differ it creates a revision from the selected
one, so unapplied instruction edits stay unapplied, and applies it at that
message's turn boundary. Claude replaces it in place. Codex and Cursor, and a
host that does not advertise `directive-ledger-v1`, get a system message
instead, with an id derived from the chat and the delivery key. "Delivered" for
that path means the id is already queued, a command or a transcript entry
(`DocHost::message_id_seen`). Command ingestion (`queue_command`) refuses an
existing id, but the queue of held messages (`push_queued_with_instructions`)
does not, so the check is made before queueing, and a process remembers the
ids it queued so a later send does not scan the transcript again. A set that
became empty sends a message saying so.

### Nudges

The Manager and Coordinator status requests end with one sentence asking the
chat to call `directive_list` and propose what is missing. At the end of a
completed turn of a Manager, Lead or coordinator, a last message from David
containing a marker word ("instead", "from now on", "never", "always", "any
more", "replace", "correction", "stop") with no `directive_propose` call after it
queues one system message, once per message id.

### Hand-off record

The revision recorded for a hand-off is stored on the successor's chat row as
`directiveRevisionId` (`WorkspaceHost::hand_off_directive_revision`), next to
the `orchestratorHandOff` provenance, so that register is not rewritten. It is
absent when the set was over the 60-entry revision limit and nothing was
recorded.

### Drift

`instruction_content_key` and the "Instructions changed" badge are unchanged on
purpose. That badge is for instruction edits the user applies, and Apply on a
Codex or Cursor chat forces a context reset. A directive change is delivered by
`directive_refresh` at the next message instead, so the engine never needs the
user to apply it, and a version 2 body's delivery key is compared there rather
than in the snapshot.

### Overflow

When a hand-off or a live update leaves something out, the engine raises one
`fyi` Needs You notice per project (`directives-overflow:<projectItemId>`, kind
`notice`) as the system actor, and a hand-off prompt also carries a one-line
note. A repeat with other counts is ignored, not an error.

### Not covered

`LeadContextPacket.directiveRevisionId` is on the wire and rendered as one line.
The pin waiter (`wait_for_set_revision`) exists and is tested, but no
production code builds the packet yet, so nothing calls it.

## Routing (T16)

Plan `docs/plans/t16-directive-routing.md`. A directive's home set is its `projectItemId` (`in_project_set`); routing changes which set a row is in, never copies it.

- Capture (R3): an agent proposal whose scope item is below a project the chat manages (and not the chat's own item or above it) records `routedBy: [{chatId, fromProjectItemId, at}]`. Authorization admits a WorkItem scope when `routing_manager_scope(chat, space, target)` holds: the chat has the Manager standing role on a strict ancestor. `routingReason` stores the `keepHere` reason.
- Hint (R4): engine `directives::routing::hint`: item links / 8- or 32-hex ids in the text then the cited message, resolved in the Manager's subtree (a task resolves to its sub-project); else the topic head used by in-force rows of exactly one sub-project. Returns `needsRouting`; the model step is T16b.
- Route proposals (R5): `proposeDirectiveRoute` writes one LWW `routeProposal {targetWorkItemId, targetProjectItemId, reason, proposedBy, proposedAt, operationId, resolution?}`; replay by `operationId`. The row stays in force. The review actions `move` and `keepHere` resolve it; `acceptAll` (scope All) applies every open Move in the set in the same batch, the Move's item-tied lapse winning over the approval lapse.
- Move (R6, R7): rewrites `scope`, `projectItemId`, appends to `routedBy`, and for any row except an override, an explicit date or a commit lapse sets `expiresWhen: itemCompleted{target}` with `lapseBasis` cleared.
- Up-supersession (R8): an agent proposal for project P may not supersede a row whose `projectItemId` is a strict ancestor of P unless that row has an open route proposal to P, or the proposal itself is routed. The engine pre-checks and returns `needsDecision`.
- Card: rows with an open route proposal are pending; facts `Route to sub-projects` and `Routed from above`. Packet: "Directives routed to sub-projects", 600 characters, counts and links only, omitted when empty. `directive_list` uses `in_project_set`, plus `includeRouted`. The keepHere guard stops at `KEEP_HERE_MAX_IN_FORCE` (20).
- Old peers ignore the three fields; an unknown resolution action decodes as `unknown` (open stays closed).

## The review card (IS-T3)

Status is derived at read time, so nothing writes when a change needs review,
when a row confirms itself or when a proposal lapses. `directives/card.rs` is
the level-triggered writer that turns the ledger into Needs You requests, per
project, as the system actor of each device. The ledger stays the truth: the
card is a pointer plus counts, and the UI draws every row from
`ListDirectives`.

### The card

One `directives:<projectItemId>` request per project: kind `review`, origin
`system`, priority `fyi` in every case (so it never banners and never lands in
"Ready"). Text is `Hand-off contents: <project>`, or `Import N directives:
<project>` when every pending row has an `import` source. Facts (at most 8,
omitted when zero): `New` (pending rows that replace nothing), `Changed`
(pending rows that replace an earlier directive), `Dropped` (the directives
those rows replace), `Agent proposals` (proposed rows that are not imports) and
`Auto-confirms at`, the earliest `createdAt + 24 hours` of a pending
provisional row as a UTC epoch in milliseconds (a decimal string). The text,
facts and priority hold no local clock string and nothing that depends on the
device that wrote them, so two devices write the same content; the card
renderer formats the epoch on the viewing device.

A row is pending when it is provisional or proposed. The project's set is the
Space-root directives plus its own (`in_project_set`), so one Space-root row
raises a card in every project and one review clears them all.

| Pending rows | Card | The reconciler |
|---|---|---|
| none | open | resolves it (`done`, note "No pending directive changes", no `via`) |
| some | open | updates it only when the hash of its text, facts and priority differs |
| some | none | creates one, unless the latest card for the key was resolved by a **person** and every pending row was created at or before that resolution |

The engine is the only closer. A resolution written by the reconciler never
suppresses a re-raise, so a row that synced late, a row from a device whose
clock is behind, and rows that were pending when the skip-review rule was
turned off all raise a card. Archived or removed projects get no card, and an
open card and its notices resolve.

Ids and replay: the create operation id hashes `("directive-card", space,
project, the sorted ids of the pending rows, the newest creation time among
them, previous card id or "none")`, so a retry, a restart or a second device
converges on one row. The Space's request list holds only the open requests
and the 50 most recently resolved, so the id is built from what the ledger
keeps for good. The previous card id is an extra input only while that card is
still in the list; an id built from it alone would repeat the first card's id
once the last card had aged out, and the registry would then answer
`OperationConflict` (or return the old row without writing) for ever. A create
replayed with other inputs answers `OperationConflict`, which the reconciler
reads as "already created": it reads the requests again and updates the card by
its key. An update carries only a derived id (updates have no operation
ledger); correctness comes from reading first and writing only when the hash
differs, and a resolve is monotone. A person's resolution that has aged out of
the list no longer suppresses.

A pass remembers a Space as clean only when its last round had nothing left to
do. A create that was skipped (the second round never creates) or refused
leaves the Space unremembered, so the next pass tries again.

### Notices

`directive-autoconfirm:<projectItemId>` ("D-21, D-22 confirmed themselves
after 24 hours") and `directive-lapsed:<projectItemId>` ("2 proposed
directives lapsed unreviewed: D-12, D-13"): kind `notice`, priority `fyi`, at
most five labels then "and N more", updated in place while open. An event
counts when it happened after the last resolution of the key (by anyone) and
not after now, so a notice a person closed returns only for a newer event. The
auto-confirm instant is `autoConfirmedAt`; the lapse instant is `createdAt + 7
days` of a row that reads `rejected` with reason `unreviewed` and no rejection
record. A row a person approved or rejected never produces one, and neither
does a row citing the user while the project's rule is on. The create
operation id of a notice hashes its kind, the space and project, the sorted
labels of the events it names, the newest event time and the previous notice
id while that one is still in the list, for the same reason as the card's. A
notice a person closed and that has since aged out of the list does not hold
back older events: they are listed again with any newer one.

### Skip review for changes citing the user

`setDirectiveAutoAccept { workItemId, enabled, operationId }` (user only,
refused through `mast_manage` and for agent, system and admin actors) sets
`workItems.directiveAutoAccept` on a project's row, surfaced as
`directiveAutoAccept` on `WorkItemView`. It works with or without a Manager. A
short ring of the last 16 applied operation ids (`directiveAutoAcceptOps`, the
pattern of `modelDefaultOps`) makes a retried toggle apply once, so a delayed
retry of an earlier click cannot override a later one; each click carries its
own operation id. The rule never writes an approval: user-cited rows stay
provisional and in force and confirm by the clock, and while it is on they are
not pending for the card or the notices. Agent and import rows are unaffected.

### The loop and its timers

`card::spawn` is its own task, started beside `retire::spawn` in `lib.rs`
(not when the engine runs for a soak, unless the `ui-driver-hooks` feature is
on: the embedded driver runs under soak and needs the card closed by the
engine like a live one). It runs at startup, on a registry change after the
same two second debounce, and on a timer that sleeps until the next
auto-confirm, lapse or `At` expiry instant, at most five minutes. A pass is single-flight.
The card's own writes are registry changes and trigger one more pass, which
writes nothing. A pass skips a Space whose resolved directive rows and outline
inputs are unchanged since its last clean pass, so a heartbeat costs no read of
the outline. Between devices whose clocks differ, a row can read provisional on
one and confirmed on the other for as long as the skew lasts (a few seconds in
practice); each device converges as soon as its own clock passes the instant.


A user review through the `reviewDirectives` RPC (Accept, Accept all, Accept
David's only, Undo, Reject) does not wait for the loop: `card::review_and_reconcile`
warms the shared resolve, applies the review and reconciles that Space's card
in the same blocking call (D-118 F6), so the card updates when the RPC
answers. Every other change keeps the two second debounce.

### `approvedBase`

`ListDirectivesReply.approvedBase` is `{ revisionId, generation, approvedAt }`
of the latest revision (by generation) of the requested project (the request's
`workItemId`; the Space-level set when there is none) whose `approvedAt` is
set. Hand-offs record revisions with `approved: false`, and only the user
records an approved one, so this is the base the diff view and the hand-off
dialog compare against. It is absent on an older host or before any approval.
