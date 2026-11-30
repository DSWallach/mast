# Shared message queue

Ported from `jg-personal-cut` at `fd3f97b`. The queue spans the session document,
host executor, RPC and desktop composer.

## Storage and ownership

`SessionDoc.queue` is a Loro movable list, separate from the immutable command
ledger and host-authored transcript. Each row holds a stable ID, editable text,
committed attachment paths, author/timestamps, an optional hold-until-turn-end
policy and an optional delivery gate. Real move operations preserve row identity
and converge across devices without delete-and-insert duplicates.

Clients can enqueue and reorder through their local document. Only the chat host
may deliver, remove or grant an edit lease. Desktop routes these actions with
`targetDeviceId`. `WatchQueue` sends whole-list snapshots.
Failed or unacknowledged mutations trigger a fresh authoritative projection.

## Delivery

The host drains after document changes and session status changes. A per-chat
mutex serializes drains, explicit delivery, removal and protected edits.

| State | Automatic delivery |
| --- | --- |
| Idle | Start the head as the next turn. |
| Working or awaiting input, mid-turn steering supported | Steer a text-only head unless it is held for turn end. |
| Working or awaiting input, steering unavailable | Keep the head queued until the turn ends. |
| Head has attachments | Wait for a new turn that can accept files. |
| Head has an editing or review gate | Block delivery; do not skip the head. |
| Queue paused after Cancel or snapshot recovery | Wait for a successful explicit prompt or queue delivery. |

Explicit steering never interrupts. Send-now interrupts the active turn before
dispatching the selected row. The desktop labels both delivery paths **Steer**
and explains their semantics in the tooltip. Provider metadata must explicitly resolve the available action.

Dispatch retains the queue ID as the user-message ID. Failed dispatch restores
the row. An acknowledged removal cannot subsequently be consumed by this host.
Shutdown freezes open queues before stopping runs, and handles opened with
recovered queued work start paused.

## Provider quota holds

A turn that would start a provider request first passes the quota gate on the
host that runs it (`docs/guide/accounts.md`). A refused turn is a hold, not a
failure: the row or command stays queued with its ID and position, a durable
receipt records the reason, and a notice with that reason is written to the
transcript. While the head is held, rows behind it do not deliver, and a
relayed command is saved to this chat's own queue before the sender is told.
The host wakes the chat's drain when a fresh reading for the held provider has
room, and again at startup for holds that survived a restart. Taking the row out
of the queue, cancelling or resolving the command, archiving the chat or moving
it to another host deletes the hold. A hold left by a row that went some other
way only wakes a drain that finds nothing to send. A
harness with no quota provider skips the gate, and its turn records a
`provider_untracked` receipt instead. An attempt ID reused for another
operation or chat is rejected, never treated as an already-claimed replay.

## Protected editing

`BeginQueuedMessageEdit` acquires a host-issued generation under the drain mutex
and persists its delivery gate before acknowledging. Leases last 60 seconds and
clients renew every 20 seconds. Expiry changes the gate to `ReviewRequired`; it
never silently releases the row. Timers check both generation and deadline, and
snapshot recovery rearms all outstanding leases.

Finish supports commit, cancel, discard and release-unchanged. Commit checks the
lease generation and original text hash. Text, optional replacement attachments
and gate removal commit atomically. Stale/conflicting finishes preserve the row
for review. Desktop edits restore the previous composer draft after finishing;
the edited row retains its place in the queue.

## Composer and compatibility

Desktop defaults to automatic steering when supported and exposes a persisted
Queue/Steer preference.
Cmd/Ctrl+Enter on desktop submits content, saves an active edit, or activates
the most recently added queue row when the composer is empty. A blocked shortcut
target is never skipped and an
empty modified submit never stops the agent.

Queued submissions do not create optimistic transcript bubbles. Desktop retains
the active reply's scroll runway and anchors a locally queued message only when
its stable ID appears in the transcript. Attachment paths remain separate from
editable text and are expanded at dispatch; legacy expanded rows are recognized
to avoid duplicate trailers. Queue attachments use committed host uploads.

Support is negotiated through `EngineInfo` and device-registry capabilities:
`message-queue-v1`, `message-queue-actions-v1`, `message-queue-attachments-v1`,
`message-queue-clean-attachment-text-v1`, `message-queue-edit-lease-v1` and
`message-queue-id-replay-v1` (`QueueMessage` with a caller-chosen `messageId`
replays a row still held, already drained or sent as a command, and refuses an
id whose command the host rejected; a caller that re-sends an id only to
confirm an earlier send requires it).
Missing capabilities default to unsupported, regardless of matching version
numbers. Older hosts retain the existing command-send path.

## Validation

- Document tests cover round trips, concurrent moves/edits and delivery gates.
- Engine queue tests cover drain serialization, awaiting-input behavior,
  steering, attachments, Cancel/restart recovery, protected edits and removal.
- Device-routing tests race local and remote consumers over the same row.
- Desktop tests cover action selection, modifier submission, optimistic echo,
  settings compatibility and transcript anchoring.

Failed automatic dispatch pauses the queue before restoring its head, so the restore cannot trigger another delivery attempt. Fix the host configuration or connection, then explicitly send a queued row or a new prompt to resume. New queued turns use the current chat configuration.
