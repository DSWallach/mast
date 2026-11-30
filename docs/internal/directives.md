# Directive ledger

A directive is one rule, decision or preference the user stated that should
steer future work, such as "Desktop slots a–f; heavy cap 2 in a–d, 1 in e/f".
The ledger stores each directive once, with an identity, a source and a status,
so a later directive can retire an earlier one everywhere instead of a model
re-copying both into every hand-off. This page covers the model and the
protocol (IS-T1) and, from "Enforcement" below, what successors and live chats
get (IS-T2). The Needs You card and copy retirement come in later tasks.

Code: `crates/proto/src/directives.rs` (wire types and the shared resolver),
`crates/doc/src/registry/work_outline/directives.rs` (rows and write rules),
`crates/engine/src/directives/` (reads, conflict matcher, set diff),
`crates/engine/src/agent_tools/directive_tools.rs` (agent tools) and
`crates/engine/src/rpc/directives.rs` (RPCs). Capability: `directive-ledger-v1`.

## Rows

Three synced registry kinds, listed in `WORK_OUTLINE_KINDS` so the Space
cascade and the orphan sweep cover them:

| Kind | Id | Fields |
|---|---|---|
| `directives` | `derive_id(operationId, "directive")` | Written once: `spaceId`, `projectItemId`, `seq`, `scope`, `kind`, `topic`, `text`, `source`, `supersedes`, `expiresWhen`, `rationale`, `createdBy`, `createdAt`, `inputsHash`. One last-writer-wins register each: `approval {by, at, text?, supersedes?}`, `rejection {by, at, reason?}`, `expiry {by, at, reason}`. |
| `directiveCopies` | `derive_id(operationId, "directiveCopy")` | `directiveId`, `spaceId`, `kind`, `locator`, `deviceId`, `hash?`, `recordedBy`, `recordedAt`. |
| `directiveSetRevisions` | `derive_id(operationId, "directiveSetRevision")` | `spaceId`, `projectItemId?`, `generation`, `entries [{id, label, textHash, state}]`, `hash`, `approvedBy?`, `approvedAt?`, `holderChatId?`, `createdBy`, `createdAt`. Immutable. |

`kind` is `rule`, `decision` or `preference`. `scope` is `{scope: "spaceRoot"}`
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
no background writer and nothing to race:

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

## Who may write what

| Operation | User | Agent | System |
|---|---|---|---|
| `proposeDirective` | yes, approved at creation | yes: its Space root, its item, or an item above it; source `agent` or a `userMessage` in its own chat | `import` / `instruction` sources only |
| `reviewDirectives` (approve, edit, reject, retire, accept all) | yes | **never**, admin grant or not | never |
| `recordDirectiveCopy` | yes | its own Space's directives | yes |
| `recordDirectiveSetRevision` | yes, and only the user may mark a set approved | never | yes |
| `expireDirective` | yes | never | yes |

The dispatcher refuses a non-user `reviewDirectives` before the agent or admin
policy runs. This is stricter than instruction proposals, which an
admin-granted agent may approve.

On the same device, rejecting an approved directive is refused ("retire it
instead"), approving a rejected one is allowed and wins, and approving an
already approved directive with no new text or links writes nothing.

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
check is not an error: the directive is stored with source `agent`, is not in
force, and the reply says why (`sourceRejected`). The registry also refuses an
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

## Protocol

RPCs (local registry replica; forwardable with `targetDeviceId`):
`ProposeDirective`, `ReviewDirectives` and `RecordDirectiveCopy` write as the
local user and reply with `WorkOutlineMutateReply` (`directiveId`,
`directiveCopyId`). `ListDirectives`, `GetDirectiveSet` and
`CompareDirectiveSets` read. The same writes are `WorkOutlineMutate` ops
(`proposeDirective`, `reviewDirectives`, `recordDirectiveCopy`,
`recordDirectiveSetRevision`, `expireDirective`), which is how agent tools and
the engine reach them with their own actors. Every proto change is additive.

MCP tools are documented in `docs/mcp.md` ("Directive ledger tools").

## Enforcement (IS-T2)

Code: `crates/proto/src/directives_render.rs` (the block and its keys),
`crates/engine/src/directives/render.rs` and `nudge.rs` (hand-off text, the
recorded generation, status substitution, update messages and the marker
nudge), `crates/doc/src/registry/work_outline/instructions.rs`
(`directive_refresh`, envelope version 2) and `DocHost::refresh_directive_revision`.

### The block and its keys

`render_directive_block` writes a `<mast_directives>` block for a project's set
(the Space root plus the project's items): **In force**, **Provisional** (in
force, pending confirmation), **Proposed, NOT in force** and **Retired**.
Rules and decisions are never dropped. Over 40 entries or 6,000 characters the
oldest in-force preferences collapse into a counted line, then proposals are
cut with a count; Retired is capped at ten lines. A set too long for a
hand-off adds a one-line note to the prompt.

Three hashes, none of them the stored `set_hash` (which includes the state, and
state changes with time and no write):

| Key | Covers | Used for |
|---|---|---|
| Delivery key | active directives (id, text hash) and the retired set | whether a live chat needs an update |
| `retiredSetHash` | sorted ids of the retired set, uncapped | stored in the version 2 body, so "since the selected revision" is a set comparison and never a clock comparison |
| Mint key | active (in force and provisional merged) and proposed directives | whether a hand-off writes a set revision |

The **retired set** is the superseded or expired directives of the project's
scope that were *ever in force*: an approval was recorded, or the source is a
user message. A proposal that was only ever proposed and then expires or is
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
