# Batching §4.3 expected outcomes (rev 4)

Rev 4 adds the held instruction-only notes outcomes (H1 to H16) at the end. They belong to proposal §4.8, a separate slice after §4.3 and after quota slice 1. The §4.3 outcomes 1 to 8 are unchanged.

Scope: when an agent note is delivered by steer or run, unread queued rows from the same sending chat to the same target chat are delivered ahead of it, oldest first, in one delivery. Rows from other senders and rows the user typed stay queued. Drain, dispatch and restore batching (§4.1, 4.2, 4.5) is out of scope.

## Design the outcomes assume

- **Row field.** `QueuedMessage` gains `source_chat_id: Option<String>`, serialized as `sourceChatId` with `#[serde(default, skip_serializing_if = "Option::is_none")]`, like `edited_at`. User-typed rows and rows written by older builds have none.
- **Stamping.** It happens where an agent note becomes a row: `queue_user_message`, plus the queue fallback of `deliver_auto_message`. `send_message` passes the caller's chat id through the queue-message params and the command payload.
- **Sender on commands.** The Steer, Run and AutoMessage command payloads gain an optional `sourceChatId`, declared `#[serde(default, skip_serializing_if = "Option::is_none")]` and absent on old commands. The sends without an operation id (tools.rs:2316-2340: `queue_message`, and `queue_command` for run and steer) carry it too. `SessionCommandPayload` (doc/src/commands.rs:44) has no `deny_unknown_fields`, so old hosts ignore the field. The sender is never parsed from the message header, which is too fragile.
- **Where the fold runs.** Steer and Run never reach `queue_user_message`. Their path is QUEUE_COMMAND, then `queue_user_command` (called at rpc.rs:2622, defined at doc_host.rs:3052), then `execute` (doc_host.rs:6596), then `deliver_prompt` or `execute_run`. The fold runs in `execute` for Steer and Run, under the existing `delivery_lock` and `drain_lock`. It claims rows with the existing `take_queued_for_delivery_claimed`. `drain_queue`, `dispatch_queued_unsettled` and the claim and restore code are unchanged.
- **Transcript ids.** Each folded row lands in the transcript as its own user message with its own row id, in the same delivery and before the note. `recover_interrupted_deliveries` (doc_host.rs:5094; the landed-id set is built at 5109 and the settled check is at 5137–5140) therefore sees each row as landed. The provider still gets one prompt: the folded rows oldest first, then the note, each with its header unchanged. The note keeps its own message id and command id.
- **Eligibility.** A row is eligible only if all of these hold:
  - its `source_chat_id` matches the sender, and its source is OtherChat or Admin;
  - it has no `delivery_gate`;
  - it has no instruction pin that differs from the delivery's revision, and no confirmed context reset;
  - it is not a steer-recovery row and is not already claimed.
  Rows are taken oldest first, and the fold stops at the first ineligible same-sender row.
- **Caps.** There is no single-note cap. The only limit at 337928362 is `send_message`'s `MAX_MESSAGE_BYTES = 24,000` per note (mcp/src/tools.rs:62). The fold takes at most 8 rows and 24,000 bytes of folded row text, not counting the new note. These are constants in `crates/doc/src/queue.rs` for §4.1 to reuse. Same-sender rows past a cap stay queued in order and are delivered after the note. This is the one permitted overtake, and a test pins it.

## Outcomes

1. **Replay of a delivered steer after restart.** The command id and message id derive from the operation id, so the replay finds the command and returns the original result. It folds nothing a second time: the rows were claimed and settled with the first delivery. A crash after the provider accepted the delivery leaves every folded row's id in the transcript, so recovery clears the claims and restores nothing.
2. **Lost reply, automatic and manual retry.** The sender retries with the same operation id. If the first attempt reached the host, the retry is the replay case above. If it did not, the rows are still queued, or claimed and restored, and the retry folds them once. A retry never produces a second copy of a row.
3. **Fresh-client restart.** Fold state lives in the document (queue rows, delivery claims, transcript), not in the MCP client. A client that restarts mid-fold has no memory of it and sees either the rows still queued, or the claims, which existing recovery resolves. Nothing is lost and nothing is sent twice.
4. **Delayed sync from a peer whose rows have no `source_chat_id`.** Those rows deserialize with the field absent and are never folded. The normal drain delivers them exactly as today. Absent never matches a sender, so an old row cannot be folded into the wrong chat's note. An old peer that rewrites a row (an edit or a move) drops the key, and that row is then never folded.
5. **A different operation ID.** This is a new delivery. It folds whatever same-sender rows are eligible at that moment. Rows already delivered by the earlier operation are gone, so none repeat.
6. **A competing cancel or withdraw of a queued row while the fold runs.** Cancel and claim are serialized by `queue_mutation` (taken at queue.rs:571 in the claim path) plus the row-present check, so exactly one side wins. If the cancel wins, the fold skips that row and continues. If the fold wins, the cancel finds the row gone. A cancelled row is never delivered and a delivered row never reappears. A row the user has open for editing has a delivery gate, so the fold skips it and leaves it in place.
7. **Stale or missing rows.** A row that disappeared between listing and claiming is skipped without error. If every candidate is skipped, the note is delivered alone, which is today's behavior. Failure before the provider accepts: claimed rows return to the head of the queue in their original order. Host death after the claim with no transcript id: existing recovery restores the row at the head behind ReviewRequired with a visible notice. It is never auto-resent, so the row is neither lost nor duplicated.
8. **Quota hold after a fold.** In b8076e672, `drain_commands` sends Steer, Run and AutoMessage through quota, and `execute` runs inside `DELIVERY_COMMAND.scope`. It can return QuotaHeld or ProviderTurnBusy, which leaves the command Pending to run again. If `execute` returns QuotaHeld or ProviderTurnBusy, or fails in any way before the provider accepts the turn, the fold puts its claimed rows back at the head in their original order and writes no transcript entries for them. When the held command runs again, it folds again from the queue as it is then. The folded rows' transcript entries are written at the same point and in the same commit as the note's own user entry.

## Compatibility

- Wire: `sourceChatId` is optional on the row, the queue-message params and the Steer, Run and AutoMessage payloads. Old peers, old rows and old commands work unchanged.
- Sync: the field is one more key on the row map. Peers that do not know it ignore it.

## Quota boundary

Folded rows are delivered by the Steer/Run command, so they share that command's single quota admission (DELIVERY_COMMAND scope) and follow it if it is held (outcome 8). Quota owner 752e7037 confirms that slices 1 and 3 do not touch `queue_user_message`, `take_queued_for_delivery_claimed`, the row type or the QueueMessage params. Off limits for this change: `drain_queue`'s held-delivery hunks (restore_queued, QuotaHeld), `drain_commands`, `execute_command` (RetryProviderTurn and the hold notice), `quota_waker` and `quota_store`. Quota slice 1 (b8076e672) changes `execute` in three places next to the fold: the `delivery_lock` `matches!` gains `RetryProviderTurn`, a new `RetryProviderTurn` arm sits between Run and RunWithInstructions, and both RespondInput arms deliver with `Some("{id}-reply")` before `resolve_input`. The bodies of `deliver_prompt`, `execute_run` and `deliver_auto_message` and the Steer and Run payload fields are unchanged.

Implementation rebases onto quota slice 1 b8076e672 before coding. The folded Run and Steer go through the existing arms of `execute`. Slice 1's RetryProviderTurn arm and lock entry, and the RespondInput reply ids, are left untouched. The optional `sourceChatId` is additive alongside slice 1's new command variant.

Line numbers in this note are at 337928362 and shift after the rebase.

## Tests and gate

- `fold_takes_only_the_same_senders_rows`
- `a_steer_from_a_sender_delivers_its_queued_notes_first`
- `send_message_records_source_chat_on_queued_rows`
- an old-row serde round trip with no `sourceChatId` that comes back byte-identical
- the cap overtake test: rows past 8 rows or 24,000 bytes stay queued and follow the note
- one test per outcome 1 to 7
- `quota_hold_on_a_folded_steer_restores_rows_and_refolds_once` for outcome 8

## Held instruction-only notes (proposal §4.8)

Design the outcomes assume: `send_message` takes an optional `holdUntilWork`, which requires an `operationId` and is rejected with `wait` or an explicit `run` or `steer`. The row carries a new gate kind `HeldUntilWork` and the sender's `source_chat_id`. The drain skips held rows. Release takes every held row for the recipient from all senders, plus the actionable sender's ordinary eligible rows under §4.3, together in queue order, then the note. Held rows have their own budget of 32 rows and 96,000 bytes, enforced loudly at send time. Release uses the §4.3 claim, transcript-id and quota-hold rules.

H1. **Zero-turn broadcast to idle chats.** A manager sends a held note to several idle sub-chats. No turn starts in any of them, no provider admission is requested, and each sender call returns `delivery: "held"`. Test: `a_broadcast_of_held_instructions_to_idle_chats_starts_no_turns`.

H2. **Held instructions survive a turn end.** A worker finishes a turn while holding rows. The end-of-turn drain does not dispatch them, does not wake the worker and does not block a queued actionable note or a user row behind them. Test: `held_instructions_survive_a_turn_end_without_waking`.

H3. **Instruction-only updates do not flush.** A second and third held note only add rows, in order, and release nothing. Test: `further_held_notes_do_not_flush_earlier_ones`.

H4. **First actionable work carries every held row in order.** A Run or Steer for the recipient delivers all held rows oldest first, then the note, in one provider prompt, as separate transcript user messages with their own ids, in the same turn. Test: `held_instructions_ride_the_next_actionable_delivery_in_order`.

H5. **Several senders.** Held rows from managers A and B, and ordinary rows from A, with an actionable note from A. One delivery takes all held rows and A's ordinary rows together by queue position, then the note. Each row keeps its own header. B's ordinary rows and user rows stay in place. Test: `held_release_orders_rows_from_several_senders_by_queue_position`.

H6. **Backlog over the fold caps.** More than 8 rows and more than 24,000 bytes of held text, but within the held budget, all reach the first actionable turn in order. Nothing is dropped, nothing wakes for the overflow and the fold caps do not apply to held rows. A hold past the held budget is refused to the sender, never silently dropped. Tests: `a_held_backlog_over_the_fold_caps_reaches_the_first_actionable_turn`, `a_hold_beyond_the_held_budget_is_refused_not_dropped`.

H7. **Crash midway through releasing an over-cap backlog.** Before the commit, recovery restores every claimed row at the head in order and unclaimed rows stay held, so the retry folds the full backlog. After the commit, every id is in the transcript and recovery restores nothing. A torn write clears rows with a landed id and restores the others behind ReviewRequired with a notice, never auto-resent. Test: `a_crash_midway_through_releasing_an_over_cap_backlog_loses_and_replays_nothing`.

H8. **Restart while held.** Held rows are document state, so they survive an engine restart still held, unsent and in order. Test: `held_rows_survive_an_engine_restart_unsent`.

H9. **Restart mid-release, crash after provider accept.** Every folded row's id is in the transcript, so recovery clears the claims and restores nothing. No row is replayed. Test: `a_crash_after_provider_accept_clears_held_claims_and_restores_nothing`.

H10. **Lost reply, automatic and manual retry.** A retry of a hold with the same operation id finds the existing row and holds one copy. A retry of the release is the replay case of outcome 1. A hold sent without an operation id is rejected. Tests: `a_retried_hold_with_the_same_operation_id_holds_one_row`, `a_hold_without_an_operation_id_is_rejected`.

H11. **Hand-off.** A successor takes each held row exactly once, as a held row with its own id and the gate preserved, not wrapped in the "answer it now" text. A crash, a retry or a second sweep does not duplicate it. Test: `a_successor_takes_each_held_row_exactly_once`.

H12. **Old peer without the flag.** A row without the gate decodes and delivers as an ordinary note. The new gate kind round-trips on a new host, and an old reader fails closed as ReviewRequired and delivers nothing. Tests: `a_row_without_the_hold_gate_is_an_ordinary_note`, `the_held_gate_round_trips_and_an_unknown_gate_is_never_delivered`.

H13. **Cancel of a held row.** A cancel racing a release is serialized by `queue_mutation`. The cancelled row is never delivered, and a released row cannot be cancelled afterwards. Test: `cancelling_a_held_row_while_it_is_released_resolves_once`.

H14. **Immediate path for actionable commands.** With held rows present, an actionable Run or Steer still dispatches at once and is not delayed by the held rows. Test: `actionable_commands_dispatch_immediately_with_held_rows_present`.

H15. **Quota hold on a release.** If the delivery is held or fails before the provider accepts, every claimed held row returns to the head in order with no transcript entries, and the next attempt folds again once. Test: `held_release_under_a_quota_hold_restores_and_refolds_once`.

H16. **Validation.** A hold combined with `wait`, `run` or `steer` is rejected. A user-typed message releases held rows (pending David's answer to the product question in §4.8). Tests: `a_hold_with_wait_or_an_explicit_mode_is_rejected`, `a_user_typed_message_releases_held_rows`.

Scope: about 170 non-test lines, in its own slice after §4.3. It needs `doc_host.rs` hunks in `drain_queue` head selection, the release in `execute` and the hand-off forwarding, so it follows quota slice 1.

`rpc.rs` and `wire_parameters.rs` change, so the integrated SHA runs the full workspace nextest gate.
