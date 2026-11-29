# Batching §4.3 expected outcomes (rev 6)

Rev 6 adds the held instruction-only notes outcomes (H1 to H21) at the end. They belong to proposal §4.8, a separate slice after §4.3 and after quota slice 1. The §4.3 outcomes 1 to 8 are unchanged.

Scope: when an agent note is delivered by steer or run, unread queued rows from the same sending chat to the same target chat are delivered ahead of it, oldest first, in one delivery. Rows from other senders and rows the user typed stay queued. Drain, dispatch and restore batching (§4.1, 4.2, 4.5) is out of scope.

## Design the outcomes assume

- **Row field.** `QueuedMessage` gains `source_chat_id: Option<String>`, serialized as `sourceChatId` with `#[serde(default, skip_serializing_if = "Option::is_none")]`, like `edited_at`. User-typed rows and rows written by older builds have none.
- **Stamping.** It happens where an agent note becomes a row: `queue_user_message`, plus the queue fallback of `deliver_auto_message`. `send_message` passes the caller's chat id through the queue-message params and the command payload.
- **Sender on commands.** The Steer, Run and AutoMessage command payloads gain an optional `sourceChatId`, declared `#[serde(default, skip_serializing_if = "Option::is_none")]` and absent on old commands. The sends without an operation id (tools.rs:2316-2340: `queue_message`, and `queue_command` for run and steer) carry it too. `SessionCommandPayload` (doc/src/commands.rs:44) has no `deny_unknown_fields`, so old hosts ignore the field. The sender is never parsed from the message header, which is too fragile.
- **Where the fold runs.** Steer and Run never reach `queue_user_message`. Their path is QUEUE_COMMAND, then `queue_user_command` (called at rpc.rs:2622, defined at doc_host.rs:3052), then `execute` (doc_host.rs:6596), then `deliver_prompt` or `execute_run`. The fold runs in `execute` for Steer and Run, under the existing `delivery_lock` and `drain_lock`. It claims rows with the existing `take_queued_for_delivery_claimed`. `drain_queue`, `dispatch_queued_unsettled` and the claim and restore code are unchanged.
- **Transcript ids.** Each folded row lands in the transcript as its own user message with its own row id, written only after the delivery is accepted: on `SteerOutcome::Accepted` for steer paths, on the accepted branch of `settle_folded_rows` for Run and AutoMessage (a "steer" resolution counts; "queue" and "held until" do not), and after `dispatch_queued_unsettled` returns Ok for a drain, before the claims are cleared. Each entry keeps its row's own `issued_at`, so the transcript reads in send order even though the entries are appended after the note's. `recover_interrupted_deliveries` (doc_host.rs:5094; the landed-id set is built at 5109 and the settled check is at 5137–5140) sees a row as landed only once it was written, so a crash between accept and write restores the rows behind ReviewRequired. The provider still gets one prompt: the folded rows oldest first, then the note, each with its header unchanged. The note keeps its own message id and command id.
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
8. **Quota hold after a fold.** In b8076e672, `drain_commands` sends Steer, Run and AutoMessage through quota, and `execute` runs inside `DELIVERY_COMMAND.scope`. It can return QuotaHeld or ProviderTurnBusy, which leaves the command Pending to run again. If `execute` returns QuotaHeld or ProviderTurnBusy, or fails in any way before the provider accepts the turn, the fold puts its claimed rows back at the head in their original order and writes no transcript entries for them. When the held command runs again, it folds again from the queue as it is then. The folded rows' transcript entries are written only after acceptance, as described under Transcript ids. Tests, in-crate next to the quota fixture (`quota_probes/entry_point_tests.rs`): `a_quota_held_fold_restores_the_sender_rows_and_refolds_once`, and the held variant `held_release_under_a_quota_hold_restores_and_refolds_once` (H15).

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

Design the outcomes assume:

- **Flag and send.** `send_message` takes an optional `holdUntilWork`. It requires an `idempotencyKey`, and it is rejected with `wait` or an explicit `run` or `steer`. The row carries a new gate kind `HeldUntilWork` and the sender's `source_chat_id`. It is queued without an instruction pin, and release ignores pins, so a held row survives instruction revisions.
- **Claim path.** `take_queued_for_delivery_claimed` refuses every gated row (queue.rs:587), so release uses a new `take_held_for_release`, which claims only `HeldUntilWork` rows. A failure before the provider accepts puts the rows back at the head with the `HeldUntilWork` gate, so `drain_queue` never sends them alone and nothing wakes the worker.
- **Eligibility.** The fold's eligibility function treats `HeldUntilWork` as the only gate that is eligible, and only in a release. Every other gate still makes a row ineligible.
- **What releases.** Any delivery that starts or steers a turn for the recipient releases every held row from all senders, plus the actionable sender's ordinary eligible rows under §4.3, together in queue order, then the work. That covers Run, RunWithInstructions, Steer, an AutoMessage that starts a turn, a queued actionable note dispatched by `drain_queue` (`dispatch_queued_unsettled`), and a user message that would normally start or steer a turn. Only a user row, or an agent note with a `source_chat_id`, releases. A queued row releases only when the document records it as a person's own message (the `queueReleases` map beside the queue, keyed by row id, written when a person-typed row is queued or re-queued) or when it carries an agent sender. A wake (`queue_event_message`, `queue_build_job_wake`), a context row (`queue_context_message`) and any row written before the record existed have no entry and never release, before or after a restart. A Run, Steer or AutoMessage command is not a row, so it never releases when it is a registered orchestrator event or its text starts with `[Mast system message`. Test across a restart: `only_a_persons_queued_message_releases_held_notes_before_and_after_a_restart`. That covers auto-continue, Worker-updates wakes, `queue_event_message`, `queue_context_message`, the hand-off summary Run and the checkpoint. "User message" means a row with no `source_chat_id` that is not a system row. The `from_user` flag is not used, because agent notes set it (doc_host.rs:3936). Every entry keeps its real author in the transcript, user or manager.
- **Release paths.** Three paths release held rows through `take_held_for_release`: `queue_user_command` then `execute`, for Run, RunWithInstructions, Steer, and an AutoMessage that starts a turn (an AutoMessage arrives via `queue_command_with_transfers_and_id`, rpc.rs:2624, and one that falls back to the queue does not release; it releases later through the drain path), a queued user or agent row dispatched by `drain_queue`, and `steer_queued_now` (Send now and an automatic steer of a user row). The drain release is in this slice and does not wait for §4.1. This is a carve-out from §4.4: a user row delivered by `steer_queued_now`, Send now or an automatic steer takes the held rows with it, and all other rows stay single.
- **Authorship.** Each released held row's transcript entry is the row text exactly, relay header first, under the row id. The user's message is its own entry with its own id and its exact text, never prefixed or merged. `is_relayed_or_system_message` (work_outline_user_actions.rs:228) is true for every held entry and false for the user's entry. `answer_user_action_request` (agent_tools.rs:3434) succeeds with the user entry's id and is refused with a held row's id.
- **Provider prompt.** Before the user's text the provider prompt gets one prompt-only line, never written to the transcript: `[Mast system message, not from the user: the messages above are held instructions from other chats. The user's own message follows.]`
- **Budget.** Held rows have a budget of 32 rows and 96,000 bytes. It is checked under the recipient's `drain_lock` at send time only. A release takes every held row, even past the budget, and hand-off forwarding never refuses. A refused hold reads: "held budget full for <chat> (N rows, B bytes). Send this as actionable work (auto, run or steer), which delivers every held row first." A retry with the same `idempotencyKey` is checked against the budget again, so it is refused while the budget is still full and accepted once room has been made.
- **Hand-off.** Held rows are forwarded with a gated push that neither revives nor interrupts the successor (`queue_message_inner(from_user=true)` does both). A held row carried by an automatic hand-off intent (`delivered`, doc_host.rs:3204) counts as released into the successor's first prompt.

H1. **Zero-turn broadcast to idle chats.** A manager sends a held note to several idle sub-chats. No turn starts in any of them, no provider admission is requested, and each sender call returns `delivery: "held"`. Test: `a_broadcast_of_held_instructions_to_idle_chats_starts_no_turns`.

H2. **Held instructions survive a turn end.** A worker finishes a turn while holding rows. The end-of-turn drain does not dispatch them, does not wake the worker and does not block a queued actionable note or a user row behind them. Test: `held_instructions_survive_a_turn_end_without_waking`.

H3. **Instruction-only updates do not flush.** A second and third held note only add rows, in order, and release nothing. Test: `further_held_notes_do_not_flush_earlier_ones`.

H4. **First actionable work carries every held row in order.** A Run or Steer for the recipient delivers all held rows oldest first, then the note, in one provider prompt, as separate transcript user messages with their own ids, in the same turn. Tests: `held_instructions_ride_the_next_actionable_delivery_in_order`, `a_held_row_survives_an_instruction_revision_change` (a pin change between the hold and the release does not stop the release).

H5. **Several senders.** Held rows from managers A and B, and ordinary rows from A, with an actionable note from A. One delivery takes all held rows and A's ordinary rows together by queue position, then the note. Each row keeps its own header. B's ordinary rows and user rows stay in place. Test: `held_release_orders_rows_from_several_senders_by_queue_position`.

H6. **Backlog over the fold caps and the budget.** More than 8 rows and more than 24,000 bytes of held text, within the held budget, all reach the first actionable turn in order. Nothing is dropped and nothing wakes for the overflow. A hold past the budget is refused to the sender with the exact error above, never silently dropped. A release takes every held row even past the budget, and a retry of the refused hold with the same `idempotencyKey` is checked against the budget again: refused while it is still full, accepted once there is room. Tests: `a_held_backlog_over_the_fold_caps_reaches_the_first_actionable_turn`, `a_hold_beyond_the_held_budget_is_refused_not_dropped`, `a_release_takes_every_held_row_even_past_the_budget`, `a_refused_hold_retried_with_the_same_operation_id_is_refused_again`.

H7. **Crash midway through releasing an over-cap backlog.** The release claims every row. The transcript entries are written only after the provider accepts, and the claims are cleared after that.
  - Crash before accept: no transcript ids exist. Test: `a_crash_before_accept_restores_folded_rows_behind_review`. `recover_interrupted_deliveries` (doc_host.rs:5141-5145) restores each claim with no transcript id behind `ReviewRequired` with a visible notice. Those rows block the queue head until the user acts. They are not auto-resent and not lost. Rows not yet claimed stay held. There is no automatic re-fold of the backlog.
  - Crash after the entries are written: every id is in the transcript, so recovery clears the claims and restores nothing. A crash between accept and write behaves as a crash before accept.
  - Torn write: rows with a landed id are cleared, and the others follow the crash-before case.
  Test: `a_crash_midway_through_releasing_an_over_cap_backlog_restores_unlanded_rows_behind_review`.

H8. **Restart while held.** Held rows are document state, so they survive an engine restart still held, unsent and in order. Test: `held_rows_survive_an_engine_restart_unsent`.

H9. **Restart mid-release, crash after provider accept.** Every folded row's id is in the transcript, so recovery clears the claims and restores nothing. No row is replayed. Test: `a_crash_after_provider_accept_clears_held_claims_and_restores_nothing`.

H10. **Lost reply, automatic and manual retry.** A retry of a hold with the same operation id finds the existing row and holds one copy. A retry of the release is the replay case of outcome 1. A hold sent without an operation id is rejected. Tests: `a_retried_hold_with_the_same_operation_id_holds_one_row`, `a_hold_without_an_operation_id_is_rejected`.

H11. **Hand-off.** A successor takes each held row exactly once, as a held row with its own id and the gate preserved, not wrapped in the "answer it now" text. The forwarding is a gated push, so it does not revive or interrupt the successor. A row carried by an automatic hand-off intent counts as released into the successor's first prompt and is not forwarded again. A crash, a retry or a second sweep does not duplicate any row. Tests: `a_successor_takes_each_held_row_exactly_once`, `a_forwarded_held_row_does_not_wake_the_successor`, `a_held_row_carried_by_a_handoff_intent_is_released_not_forwarded`.

H12. **Old peer without the flag.** A row without the gate decodes and delivers as an ordinary note. The new gate kind round-trips on a new host, and an old reader fails closed as ReviewRequired and delivers nothing. Tests: `a_row_without_the_hold_gate_is_an_ordinary_note`, `the_held_gate_round_trips_and_an_unknown_gate_is_never_delivered`.

H13. **Cancel of a held row.** A cancel racing a release is serialized by `queue_mutation`. The cancelled row is never delivered, and a released row cannot be cancelled afterwards. Test: `cancelling_a_held_row_while_it_is_released_resolves_once`.

H14. **Immediate path for actionable commands.** With held rows present, an actionable Run or Steer still dispatches at once and is not delayed by the held rows. Test: `actionable_commands_dispatch_immediately_with_held_rows_present`.

H15. **Quota hold on a release.** If the delivery is held or fails before the provider accepts, every claimed held row returns to the head in order with the `HeldUntilWork` gate and no transcript entries, so `drain_queue` cannot send them alone. A quota hold is the same case. The next attempt releases them again once. Tests: `held_release_under_a_quota_hold_restores_and_refolds_once`, `a_failed_held_release_restores_rows_with_the_held_gate`.

H16. **Validation.** A hold combined with `wait`, `run` or `steer` is rejected. Test: `a_hold_with_wait_or_an_explicit_mode_is_rejected`.

H17. **Archived or finished chat.** A hold sent to an archived chat is refused at send. A finished chat is not refused. Rows already held when a chat is archived stay visibly held. They are never delivered or lost unless the chat is unarchived and given work. Tests: `a_hold_to_an_archived_chat_is_refused`, `rows_held_when_a_chat_is_archived_stay_held_until_it_is_unarchived_and_given_work`.

H18. **Stale held row.** A held row is delivered as written, after its header and a held-since time. The held-since time is a prompt-only line just before each held row's header, like the boundary line, and is never written to the transcript. A sender corrects it with a later held note, which goes out after it. Agents cannot withdraw a queued row; only the user can, through the UI. Test: `a_stale_held_row_is_delivered_as_written_and_a_later_note_follows_it` (asserts the held-since line is in the provider prompt and not in the transcript).

H21. **System turns never release.** An auto-continue, a Worker-updates wake, an event or context row, a build row, the hand-off summary Run and the checkpoint leave held rows held. Test: `a_system_wake_or_auto_continue_does_not_release_held_rows`.

H19. **User message releases held rows.** A user message that would normally start or steer a turn releases the held rows in queue order into that same turn, and each entry keeps its real author. A user row is a row with no `source_chat_id` that is not a system row. The queue label shows that held rows go out with the user's message. This is decided by the Manager: yes; a user message that starts or steers a turn releases the held rows into that turn, in queue order. Each held entry is relayed and the user's entry is not, so `answer_user_action_request` succeeds with the user entry's id and is refused with a held row's id. The provider prompt carries the prompt-only line before the user's text, and the transcript does not. The UI shows held rows as relays and the user's row as the user's. Tests: `a_user_typed_message_releases_held_rows`, `a_system_row_does_not_release_held_rows`, `a_user_message_that_releases_held_rows_keeps_its_authorship` (asserts the authorship and the prompt-only line). The UI rendering check has no fixture and is not written; it is left out of this revision on the coordinator's say-so.

H20. **User steer releases held rows.** A user row delivered by `steer_queued_now`, Send now or an automatic steer takes the held rows with it into the running turn. Other rows stay single deliveries. Test: `a_user_steer_releases_held_rows_into_the_running_turn`.

Drain path: a queued actionable note dispatched by `drain_queue` also releases held rows. Test: `held_rows_ride_a_drained_queued_note`.

Scope: about 215 non-test lines, in its own slice after §4.3. It needs `doc_host.rs` hunks in `drain_queue` (head selection and the drain release), the release in `execute`, a gated push and the hand-off forwarding, so it follows quota slice 1.

`rpc.rs` and `wire_parameters.rs` change, so the integrated SHA runs the full workspace nextest gate.
