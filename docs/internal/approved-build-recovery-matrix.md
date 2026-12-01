# Approved-build recovery: failure matrix v3

Work item d8bca581, v0.3.0. This is the design the code follows. The code is
in `build_jobs/approved.rs`, `build_jobs/store/approved.rs` and
`agent_tools/approved_build.rs`.

An approved review has to lead to exactly one build, whatever happens between
the approval and the build: a restart, a lost wake, a moved ref, a cancel, a
second wake. Today the approval is a chat message to the coordinator. If that
message is lost, the build never starts. This matrix says how the approval
becomes a durable request that the engine turns into one job.

Provenance: the text of matrix v3 was only ever sent as a chat message and is
gone. This file is a rewrite from matrix v2 and reviewer 75ebe8b0's eight
remaining points, checked against the code at 3ad50218c, then revised after
reviewer 3ef313e1's gate on 43e8f447e (see "Changes since 43e8f447e"). Rows are
renumbered; the v2 mapping is in the last section.

## Code facts this matrix depends on

Checked at 3ad50218c. Paths are under `crates/engine/src/`.

- F1. Nothing in `engine` or `proto` defines a build suite, and no coordinator
  states one. Dispatch is driven by the worker's `report_to_parent`
  completion (`review_dispatch.rs:275`), which carries only the tested commit
  and evidence, and the Manager's chat id. The suite is a new concept with a
  new coordinator-side source (P1).
- F2. `DispatchRecord` lives in a JSON file. `RecordFile::save` is atomic per
  save, but callers keep the in-memory state when a save fails
  (`review_dispatch.rs:125`, `:254-265`). A dispatch record is therefore not a
  transactional neighbor of anything in SQLite, and nothing durable that this
  design needs is put in it.
- F3. A reviewer chat Mast launches on a Worker's item takes the Worker tool
  profile, not the Verifier one. The profile comes from the item's task spec
  (`agent_tools.rs` `assigned_catalog_role`), and the doc on
  `VERIFIER_TOOL_NAMES` (`proto/src/context_slice.rs:58-64`) says so. The
  reviewer is identified by the dispatch record, not by profile (V5).
- F4. `detach_waiter` never removes the job's own chat: its `EXISTS` clause
  requires `jobs.chat_id != chat_id` (`build_jobs/store.rs:434-444`). A job
  the sweep creates under the owner's chat would be cancelled by that chat's
  `build_cancel` even when another chat waits on it
  (`build_jobs/mod.rs:725-740`).
- F5. `job.chat_id` is set once at insert and never changed. The approval card
  is found by `request.chat_id == job.chat_id` plus the dedupe key
  (`agent_tools.rs:1951-1976`). Wakes go to `waiters.chat_id`, which is also
  fixed at insert (`store.rs:318-322`, `build_jobs/mod.rs:1406-1431`).
- F6. Rule-or-approval is decided from the calling chat:
  `match_build_rule(&context.grant.chat_id, ...)` and the work-item check
  (`agent_tools.rs:1856-1881`). A sweep has no caller.
- F7. `enqueue` already rejects env on a remote host and requires `headSha`
  there (`build_jobs/mod.rs:661-673`), and `build_enqueue` rejects non-cargo
  argv for remote (`agent_tools.rs:1885`) and runs `validate_build_argv`
  (`agent_tools.rs:1854`). These are start-time errors today.
- F8. Enqueue is idempotent on `operations(op_id)`: the same op id and input
  hash returns the same job with `replay = true`, a different hash is
  `OperationConflict` (`store.rs:205-227`). The job insert, waiter insert and
  `operations` insert commit in one transaction (`store.rs:201-340`).
  Coalescing only joins a `queued` job with the same host, worktree key, cwd,
  argv, env, head sha, integration flag, lease and Space, and never when the
  new job is `awaiting_approval` (`store.rs:254-276`). A running twin is not
  joined.
- F9. A running remote job whose start was never confirmed is settled by
  `probe`: the host fences it (`fenced` means it never runs) or reports it,
  which is adopted. Local jobs have no fence; a crash between claim and pid
  ends the job `lost` (`build_jobs/recovery.rs:29-82`,
  `remote_executor.rs:371-462`).
- F10. Wake state lives on `waiters.wake_state` (`none`, `pending`, `sent`,
  `failed`) and survives restart. Delivery failure leaves it `pending` and
  bumps attempts (`build_jobs/mod.rs:1406-1431`). The message id is
  `build-wake-{first job id}`, passed to `queue_event_message`
  (`doc_host.rs:3954`). Checked at implementation: the queue appends whatever it
  is given (`crates/doc/src/queue.rs` `push_queued_with_instructions`), so the
  "redelivery is deduplicated" comment on `queue_build_job_wake` was not true.
  `queue_build_job_wake` now skips an id still in the chat's queue (Q3 test).
- F11. `merge_queue::record_verdict` approves or rejects a land request, not a
  dispatch (`merge_queue/mod.rs:873`). It is the wrong binding for a review the
  dispatcher started, so the new intake does not reuse it.
- F12. `JobState` is `awaiting_approval`, `queued`, `running`, `succeeded`,
  `failed`, `cancelled`, `timed_out`, `lost` (`build_jobs/mod.rs:149`). The
  first three are non-terminal.

## Identity and tables

The argv hash is a hash of the suite's argv, host and timeout and of nothing about
where it was frozen, so a successor Manager that freezes the same command from
another directory, branch or device keeps every pending approval valid. A changed
command, host or timeout is a new suite and blocks pending rows (R13).

K = (item, 40-hex SHA, suite id, argv hash). `opId = hash("approved-build",
item, sha, suite id, argv hash, generation)`. There is one job per K and
generation. Generation goes up by one only for an explicit retry (R10). All
tables are additive, in the build-jobs SQLite store, with a schema-version bump
(`SCHEMA_VERSION` 1 to 2, `store.rs:15`; a newer database is already refused at
open, `store.rs:133`). Nothing is added to `DispatchRecord` or to any
`crates/proto` wire type. Store version 2 has not shipped, so there is no
migration: a development database made by an earlier commit is repaired on open
(`branch` is added if missing, and every stored suite and approval is re-hashed
once with the current argv, host and timeout hash and never blocked for it).

- `frozen_suites(item PRIMARY KEY, suite_id, argv_hash, spec_json, frozen_by,
  frozen_at)`. The coordinator's frozen spec (P1). One current suite per item.
- `approved_builds`, `UNIQUE(item, sha, suite_id, argv_hash, generation)`.
  Only an accepted approval has a row. Columns: the frozen spec copied from
  `frozen_suites` (argv, cwd, worktree key, host, timeout, suite id, argv
  hash), the full SHA, the repo directory, the implementer's `branch`
  (empty when unknown), `decided_by` (coordinator chat) and
  `rule_id` or `needs_card` (P5), `owner_chat` and `wake_target`, `job_id`
  (null until linked), and `state`: `pending`, `enqueued`, `blocked` (with
  reason), `withdrawn`, `superseded`, `cancelled`.
- `approved_build_approvers(row, dispatch_op_id, reviewer_chat,
  dispatch_started_at)`. The dispatches currently approving this row (P2, R1).
  A row has at least one until it is withdrawn. `dispatch_started_at` is
  copied from the Started record at intake and orders dispatches (R7).
- `approval_refusals(id, caller_chat, at, reason, detail)`. The audit trail of
  refused intake calls (V2). It takes no part in any uniqueness. It keeps the
  newest 20 rows per caller chat and the newest 500 overall; older rows are
  deleted in the same transaction as each insert.

## Verdict intake

A new agent tool, additive, called by the reviewer chat.

- V1. It builds on the `DispatchState::Started { chat_id }` record for the
  reviewer chat Mast launched for that item and SHA. The caller is the token's
  chat, never an input. The SHA must be 40 hex and must resolve to a commit in
  the item's repo. The commit the dispatch was for, expanded to its full id in
  that repo, must equal it; a prefix match is not enough. It does not reuse
  `record_verdict` (F11).
- V2. The same binding applies to rejecting verdicts. A refused call (wrong
  chat, wrong item, short or unresolvable SHA, no Started dispatch, no frozen
  suite) is written only to `approval_refusals`, with a reason. It never takes
  a K slot in `approved_builds`, so a caller cannot occupy someone else's K by
  being refused first. It never withdraws or cancels anything.
  A genuine approval from the bound reviewer on an item with no frozen suite
  is not a refusal: it is stored as a `blocked` row with reason
  `no frozen suite`, an empty suite id and argv hash, and no spec. Only the
  bound reviewer can create it (V1), so it cannot be used to occupy a K. When
  the Manager freezes a suite, the sweep binds such rows to it in one
  transaction (copies the spec, sets the suite id and argv hash) and moves
  them to `pending`; if a row for the bound K already exists, the blocked row
  becomes an approver of it (R1) and is deleted. A no-suite row has no spec,
  so intake could not compute its rule-or-card decision (P5); binding does.
  Just before the bind transaction the sweep runs `match_build_rule` for the
  chat that froze the suite (`frozen_suites.frozen_by`, or the item's current
  Manager when that chat has been handed off or archived) against the frozen
  argv and cwd, and the transaction writes `decided_by` and `rule_id` or
  `needs_card` together with the spec. The rule match is not SQLite, so the
  transaction re-reads `frozen_suites` and aborts to retry on the next tick if
  the argv hash changed since the match. A row cannot reach `pending` without a
  decision.
- V3. Replay: the same (dispatch, K, outcome) returns the first result. See R1
  for a second dispatch approving the same K. A rejection is final for that
  dispatch, and a later approval from that dispatch is refused (audited).
  A rejection from a dispatch that never approved the K changes no row.
- V4. The suite comes from the coordinator's freeze (P1), read at intake and
  copied onto the row. It is never taken from the worker's report, from
  reviewer text, or from tool input. The approval records the suite id and
  argv hash it was bound to.
- V5. Visibility follows F3. The reviewer has the Worker profile, so the
  verdict tool is added to `WORKER_TOOL_NAMES`, and the engine's binding check
  keeps other workers out: a Worker with no Started dispatch is refused. The
  Verifier list also gains the verdict tool, so a reviewer that has the
  Verifier profile can record its verdict too: it grows from 17 to 18 names,
  and the `jsonrpc.rs` test that pins the count is updated with it. The
  control tool stays out of both lists. The Worker catalog has a token budget (the release tip holds its
  directive tools to 200-byte descriptions), so the description stays short.
  Hiding the tool from implementers would need per-chat roles, which the
  Verifier doc calls a dispatch follow-up; this design does not do that.

## Coordinator tool

One coordinator-only tool, `approved_build_control`, with two actions. It is
not in `WORKER_TOOL_NAMES` or `VERIFIER_TOOL_NAMES`; Manager and Lead catalogs
list everything else, and the engine accepts it only from the Manager of the
item's project (`standing_role_of_chat` is Manager for that item's project).
A Lead, a Worker or the PA is refused. A successor Manager holds the role and
is accepted.

- `freeze {item, suiteId, argv, host?, timeoutSecs?, idempotencyKey}`. Resolves
  the cwd and worktree key from the Manager's chat directory the way
  `build_enqueue` does (`agent_tools.rs:1856-1866`), then validates exactly
  what `build_enqueue` and `enqueue` validate, so a bad suite fails here and
  not at start: `validate_build_argv` and the manifest-path check on the
  argv, no env (the spec has no env field), the host exists, and for a
  remote host `argv[0] == "cargo"` (F7). It stores the row in
  `frozen_suites`, replacing the item's current suite. Replacing it changes
  the argv hash, so a `pending` row bound to the old one becomes `blocked`
  (R13); an `enqueued` job is never touched.
- `retry {item, sha, suiteId, idempotencyKey}`. The explicit retry of R10.
- `withdraw {item, sha, idempotencyKey}`. Calls off every request for the commit
  that has not started building, in any suite (including a request blocked for
  want of a suite): `pending` and `blocked` ones with no job, and ones whose job
  is still `awaiting_approval` or `queued`, which are cancelled through the same
  sole-waiter rule as a rejection (P3, the existing cancel path) with their card
  closed. It deletes the request's approvers, so only a fresh approval from a new
  review revives it (R1); the same review's approval sent again is a replay and
  revives nothing. A running or finished build is not touched: the Manager
  cancels a running one with `build_cancel`. It is safe to repeat and answers
  how many it withdrew. A `blocked` request has no age limit: it stays visible
  as `blocked` with its reason until the blocker clears or the Manager withdraws
  it, because dropping it silently would lose a genuine approval.

## Changes since 43e8f447e

Reviewer 3ef313e1 gated 43e8f447e with CHANGES. The four changes and where
they are met:

1. Refused rows no longer take the K slot: `approval_refusals` (V2). A new
   dispatch approving a `withdrawn` K that never had a job, and a second
   dispatch approving a K already pending under another: R1.
2. The window between the enqueue commit and the job-id link, and replay never
   being a create: R2 and R3.
3. A waiter swap copies `wake_state`, and enqueue reads the current owner at
   sweep time: P4, R14.
4. R12 adopts a non-terminal twin and puts the rest out of scope; R2 and R9
   no longer disagree about reading the repo; R7 has a trigger; R10 has a
   coordinator-only caller. Q1 was decided as the coordinator tool above, and
   `suite` was dropped from `DispatchRecord`.

Reviewer 3ef313e1 then agreed those four and Q1 at db17fbd3a and raised four
more, met here:

1. A replay of a `needs_card` job makes sure its card exists through the
   idempotent dedupe key instead of skipping it: R2, R3.
2. A late approval for an older SHA is ordered against the newer dispatch and
   created `superseded`: R7, with `dispatch_started_at` on the approver row.
3. Adoption uses the full coalescing predicate plus head sha: R12.
4. Binding a no-suite row computes its rule-or-card decision (V2), and `retry`
   never revives a `withdrawn` row without a fresh approval: R1, R10.

## The eight points from reviewer 75ebe8b0

Each is resolved here; the number is the reviewer's.

1. Frozen suite. The suite is frozen by the Manager with
   `approved_build_control freeze` into `frozen_suites`, a build-jobs table,
   not by the dispatcher and not in `DispatchRecord`. Intake copies it onto the
   approval row. An item with no frozen suite gets a `blocked` row with
   reason `no frozen suite`, which is the safe default (V2).
2. Dispatch binding. Row creation is not one transaction with the dispatch
   record. At intake the engine copies the binding (reviewer chat id, dispatch
   operation id, item, space, repo directory, SHA, suite) into the
   `approved_builds` row and an `approved_build_approvers` row in one SQLite
   transaction with the pending request. The sweep trusts only that copy and
   never reads the JSON file (F2).
3. Waiter detach and cancel. Add one store operation,
   `cancel_if_sole_waiter(job_id, chat_id)`: in one transaction it deletes
   this chat's waiter row, and if no other waiter remains and the job is
   `awaiting_approval` or `queued`, it ends the job `cancelled`; otherwise it
   only detaches. It does not check `jobs.chat_id`, so the job's own chat can
   leave a shared job (F4). R7 and R8 use it. A running job is never killed
   by it.
4. Hand-off. On a hand-off or archive of the owner, one transaction
   (a) sets `owner_chat` and `wake_target` to the successor, or to the nearest
   live coordinating ancestor, (b) if a job exists, inserts the successor's
   waiter row with the old row's `wake` and `wake_state` copied (`sent` stays
   `sent`, `pending` stays `pending`, attempts reset only for `pending`) and
   removes the old row, and (c) re-points the open approval card the way
   `stale_needs_you::repoint_requests` does (`stale_needs_you.rs:111`).
   `jobs.chat_id` stays as the original creator, because it is job history,
   and card lookup changes from `request.chat_id == job.chat_id` to the
   card's dedupe key alone. When no job exists yet there is no waiter to
   swap; the sweep reads `owner_chat` inside its enqueue transaction, so a
   job created after a hand-off gets the current owner. No job is created or
   cancelled by an ownership change.
5. Rule or approval. The decision is made at intake, as the coordinator: the
   intake runs `match_build_rule` for `decided_by` (the Manager that froze the
   suite) and stores `rule_id` or `needs_card` on the row (F6). The sweep
   follows the stored decision. A `needs_card` row raises one card through the
   factored-out `raise_build_approval`; a successor never re-decides. A rule
   deleted afterwards does not change an enqueued job; it only matters to rows
   still `pending`, which keep the stored decision.
6. Non-cargo or env suites. Rejected at freeze (above), where the coordinator
   sees the error. Intake and sweep recheck the host profile, because the
   build-jobs config can change between freeze and approval; a spec that no
   longer passes is `blocked` with the reason.
7. Re-approval of a terminal K. An approval for a K and generation whose job
   is terminal (`succeeded`, `failed`, `cancelled`, `timed_out`, `lost`) is
   refused (audited) with `already ran` and the existing job id. The only way to
   a new attempt is the explicit retry (R10), which raises the generation. An
   approval for a non-terminal K is R1.
8. Reviewer prompt. The review launch text names the verdict tool only when
   the engine reports it available for that chat: `review_launch` adds one
   sentence if the tool is in the chat's listed tools, and otherwise says
   nothing about it. The text never makes the tool mandatory, so an old engine
   that answers an unknown tool with an error leaves the reviewer able to
   finish with `review_publish`. This touches the same function the release tip
   changed (`review_launch` gained a `config` argument), so it waits for the
   merge in the last section.

## Rows

Each row gives the outcome and the mechanism. Every outcome is "at most one job
per K and generation". Row state is always read from the job where a job
exists (R11); the row copy is a cache.

| # | Failure | Exactly-one-build outcome | Mechanism |
|---|---------|---------------------------|-----------|
| R1 | Replay, or a second dispatch approves a K that is already live | The second call returns the first row and the same job id. One row, one job. | `UNIQUE` on K plus generation, and the intake transaction writes the row, its approver and the pending request together. A second dispatch approving a K whose row is `pending`, `blocked` or `enqueued` adds an `approved_build_approvers` entry and returns the first result. A `superseded` row is not revived by an approval: the call is refused (audited) with `superseded`, and only `retry` (R10) revives it. A rejection from one dispatch deletes only its approver entry. The row is `withdrawn` only when no approver is left (R8). A `withdrawn` row is revived only by a fresh approval from a new dispatch (never by `retry`, R10), and the approval must come from a dispatch with no approver entry on the row. With no `job_id` the same row goes back to `pending` at the same generation, because no job was spent. With a job still `running` (it was flagged, not killed) the approval re-links it and clears the flag. With a job that the withdraw itself cancelled while queued, the row goes to generation plus one, since that job never ran. A job that ended for any other reason is the terminal-K rule (P7). |
| R2 | Engine restart before submission, or between the enqueue commit and the job-id link | One job. The sweep never creates a second one. | Enqueue commits the job, its waiter and `operations(op_id)` in one transaction (F8); the link to `approved_builds.job_id` is written in that same transaction (the store `insert` gains an optional row id), so there is no window when the sweep is the only writer. The window still has to be handled, for a crash in older rows, for an adopted twin (R12) and for an interrupted link: a `pending` row with no `job_id` makes the sweep call `enqueue` under the row's op id, and the enqueue transaction reads `operations(op_id)` before it does anything else. If a job exists in any state, including terminal, that transaction links it and the sweep maps its state onto the row. `replay = true` from `enqueue` is a link, never a create: no second job, no second rule-use record, no wake armed twice. It is not "no card": a replay of a `needs_card` row whose job is `awaiting_approval` makes sure the card exists. The sweep calls the factored-out `raise_build_approval` for the job under the item's live Manager chat (the owner, or its live successor, if none is live), from a context built only inside the sweep, and the dedupe key `BUILD_APPROVAL_KEY_PREFIX + job id` updates an open card in place and never makes a second (`agent_tools.rs:1995`). A crash after the job commits and before its card is raised therefore leaves nothing stuck. After raising it, the sweep re-reads the job and closes the card if the job was cancelled meanwhile, as `build_enqueue` does (`agent_tools.rs:1927-1931`). A job that is `queued`, `running` or terminal needs no card. Only when that read finds nothing does the transaction create a job, and the check, the insert and the link share one transaction, so a withdraw cannot fall between them. The sweep needs no chat and no worktree. It does read the repo to re-resolve the SHA (R9), through the repo directory copied onto the row. There is no intermediate `dispatching` claim and none is needed: the single transaction that inserts the job, its waiter and `operations(op_id)` and links the row (`store.rs` `insert`, with `InsertExtras::link_row`) replaces a claim-then-enqueue sequence, so a crash leaves either nothing (the row is still `pending` and the sweep starts again) or a linked job. A row linked by the replay path is the one case where the job exists first, and the same transaction links it. |
| R3 | Restart after the job exists | Nothing is re-enqueued; recovery owns the job. | An `enqueued` row with a `job_id` is skipped, except that every tick checks a `needs_card` row whose job is `awaiting_approval` for its card, by the same dedupe-key call as R2. Running jobs are probed and adopted or marked `lost` by `recover` (F9). A job that ended while the engine was down is linked and read as terminal by the same link-in-any-state rule as R2. |
| R4 | Crash after remote launch, before the receipt | At most one process per K and generation. | Probe adopts, or fences and requeues under a new `remote_name` (F9). Approved builds go only to a host that can fence (remote). With none, the request is `blocked` with a reason, because a local crash between claim and pid ends the job `lost` and nothing could tell whether it ran. |
| R5 | Missed notification: the coordinator never hears of the approval or the result | The build still starts, and the result is still readable. | The sweep needs no chat. The receipt is readable by K. The completion wake is a pending `waiters.wake_state` that survives restart and is retried (F10). With no live owner the row stays pending or running and the wake stays pending until an owner exists (P4). |
| R6 | Duplicate wake: the same completion is delivered twice, a retry races a delivered wake, or a hand-off falls between delivery and the mark | The coordinator is told at least once per job and owner, and a repeat is rare and harmless: no second build starts. | `wake_state` moves to `sent` after delivery and is never reset; the hand-off swap copies it (P4), so a wake already `sent` is not resent to the successor. The message id is stable per job, and `queue_build_job_wake` drops an id still in the same chat's queue (Q3 test). A successor has its own queue, so a repeat after a hand-off is stopped by the copied `wake_state`, not by the id; a test pins both. A wake never calls enqueue, so a duplicate cannot start a build. Wake delivery is at-least-once, not exactly-once: a crash after the message is queued and drained but before `wake_state` becomes `sent` can deliver it again. That is accepted, because a repeated wake only repeats a notice and cannot start a build. |
| R7 | Superseded SHA, including a late approval for an older SHA | The superseded SHA is never enqueued. A queued job for it is detached or cancelled. A running job is flagged only. | Dispatch order is `(dispatch_started_at, dispatch_op_id)`, copied onto the `approved_build_approvers` row at intake. `dispatch_started_at` is the reviewer chat's creation time, which never changes (the dispatch record's own `updated_at` changes on every save), so the sweep and the intake never read the JSON file for it (F2). Trigger: an accepted approval for the same item and suite with a different SHA is ordered against the item's other approvers rows in the intake transaction. If it is the newest, it marks every earlier-ordered row of that item and suite `superseded`. If a later-ordered row exists, whatever its state, the new approval is created `superseded` with reason `superseded by <sha>`, with no job, card or waiter. A dispatch that has started but not yet approved does not count: an older approval arriving first is accepted and is superseded when the newer one arrives. A coordinator `retry` for another SHA also supersedes. Superseded rows are never revived by approval (R1). A second trigger is read at sweep time: the intake copies the implementer's branch (the dispatch's worker chat's branch) onto the row, and before a row with no job is built the sweep reads that local branch's head in the row's repository. A head equal to the row's commit proceeds. A different head means the branch moved on, and the row becomes `superseded` with reason `branch <name> moved to <sha>`. A branch that is missing or cannot be read makes the row `blocked` with that reason, and it is read again every 30 seconds and cleared when it reads. A row with no recorded branch skips the check. A row that already has a job is not changed by this check; a moved head reaches it only through the order trigger above. The earlier rows' waiters leave through `cancel_if_sole_waiter` (P3): cancel only when no other waiter shares the queued job. A running job is flagged on the row and never killed. |
| R8 | Later rejection or request-level withdraw | A pending request is `withdrawn` and never enqueued, once its last approver has rejected. | A rejection removes its dispatch's approver entry (R1). With none left, the row is `withdrawn`, its waiter leaves through `cancel_if_sole_waiter` (the row records `cancelled_by_withdraw` when that ended a queued job, which R1 reads), and the approval card is resolved with outcome `superseded` (the `close_cancelled_build_approval` path, `agent_tools.rs:1951`). A running job is flagged, not killed. A rejection is final for that dispatch (V3). |
| R9 | Stale or missing ref: the SHA does not resolve | `blocked` with a reason. Never silently retried, never dropped, never enqueued against a guess. | Intake requires the 40-hex SHA to resolve (V1). The sweep re-resolves it before enqueue, through the repo directory on the row, and reads the repo for nothing else. An unreadable repo or an unresolved SHA is `blocked`; it moves back to `pending` when the SHA resolves, rechecked each tick. |
| R10 | Explicit retry | Generation plus one, only from `failed`, `cancelled`, `lost` or `timed_out`. At most one live generation. | `approved_build_control retry`, callable only by the item's Manager (above). It uses a new op id from the new generation. Refused and flagged when the old job shows structured evidence that the host may still be running it (`stop_unreachable`, or `stop_attempts` at the stop cap), or when the old job is not terminal. The job's reason text is never read. The evidence is read from this request's own previous job only (the latest generation of the same commit and suite), never from another request's job. It is the only path for P7. For a `superseded` row that never had a job, `retry` revives the same row at the same generation, since no job was spent. `retry` never revives a `withdrawn` row, with or without a job: a rejection ended that approval, and only a fresh approval from a new dispatch can revive it (R1). The call is refused with `withdrawn by rejection`. |
| R11 | Cancellation: user cancel, or a denied approval card | The request reads `cancelled` or `blocked`, derived from job state under one store lock. That generation is never re-enqueued. | `jobs.cancel` and `deny` end the job; the row's state follows the job rather than a copy that can disagree. `cancel_from` already retries against a stale snapshot (`mod.rs:764`). A cancel that races the sweep either wins before enqueue (the row is `cancelled`) or ends the queued job. |
| R12 | Capacity, holds, and an existing job for the same build | The row stays `pending` on a limit, and adopts a matching job instead of creating one. No duplicate. | The sweep uses the same rule check and card path as `build_enqueue`, factored out of `agent_tools.rs:1849-1990`, with the stored decision (P5). A `Limit` leaves the row pending. Before creating a job, the enqueue transaction looks for a job that is `queued`, `running` or `succeeded` and matches the coalescing predicate of `store.insert` (`store.rs:256-270`) on every column, not only argv and sha: host, Space, worktree key, cwd, argv, env, integration flag, lease id and head sha. It adopts it: it adds the owner as a waiter, links the row, and maps the same op id to that job. A running twin is adopted because an approved build is a remote build of one exact commit, unlike a local tree that may change (F8). A twin that is `awaiting_approval` is another chat's unapproved request that may never run; it is not adopted, and manual twins in that state are out of scope. Adopting never changes the adopted job's state or approval. Adopting starts nothing, so a per-chat or per-Space limit never refuses it: the limits are checked only when a new job would be created. A twin that already succeeded is adopted and its new waiter's wake is made pending at once, since that job will not finish again. A `failed` or `cancelled` twin is not adopted; a rebuild after one goes through the retry guard in R10 with a new generation. The sweep starts only after `BuildJobs::serve` has finished `recover()`, signalled by `wait_recovered`, never by a delay. The rule-or-card decision is read again at dispatch, with no chat: a row stored under a rule has its frozen command matched against the Space's approval rules (`match_build_rule_in_space`, any harness, only a command under the Space's own folder) just before its job is created, and no match sends the build to an approval card, never to `blocked`; the new decision is kept on the row, so a restart raises the same card. The approval card is raised under the item's live Manager chat (the owner if none is live), from a context built only inside the sweep; a system actor for it is a post-v0.3.0 follow-up. A twin's head sha matches when it equals the full commit or is an abbreviation of it of at least seven hex digits, so a manual build of a short sha is the same build. Known limit: directory, worktree key and argv must still match exactly, so a manual build from another directory is not adopted and a second build runs. |
| R13 | Suite changed under the request | `blocked`; never a build of a different command. | The sweep compares the row's suite id and argv hash with `frozen_suites`; a re-freeze with another hash makes pending rows `blocked`. `OperationConflict` also maps to `blocked`. |
| R14 | Ownership change (hand-off, archive, retired owner) | No second job. The new owner gets the card and, if still pending, the wake. | P4: one transaction re-points `owner_chat`, `wake_target`, the waiter (with its `wake_state` copied) and the card. Enqueue reads the current `owner_chat` inside its transaction. Dispatch does not wait for a live owner. |
| R15 | The build host cannot fetch the commit | A visible, retryable `blocked`, never a silent failure. At most one job per generation. | A remote start checks the commit out of the host's own clone (`remote-cargo.sh start --checkout`), so a commit the host lacks ends the job `failed` before any process exists, which the engine cannot tell beforehand: nothing local says what is in the host's clone. The precheck is therefore not built. Instead a job that ended `failed` with no pid, no exit code and no signal (structured evidence; the reason text is never read) reads `blocked` in the request's view, with a reason that says to push the commit to the host and retry. The Manager's `retry` makes the next generation (R10), and a test pins both. A host that cannot be reached is a different case and already handled by the build queue: the start is refused as `HostBusy`, the job goes back to `queued`, and starts on that host pause for a backoff (`UNREACHABLE_PROBE_BACKOFF_MS`), so the request stays pending and visible with no failure. Nothing here runs unbounded in the queue's `before_pass` hook: the sweep is its own task, one pass every five seconds on a blocking thread, it makes one git read per row that is waiting and not recently blocked (a blocked row is read again only every 30 seconds), and it never talks to the host. |

## Wire

New agent tools and tables, and additive entries in `crates/proto`: the two tool
names, their usage entries, and the tool lists. No wire struct changes, so the
`deny_unknown_fields` types are untouched. The verdict tool is added to
`WORKER_TOOL_NAMES` (26 to 27) and to `VERIFIER_TOOL_NAMES` (17 to 18), which
changes the fixed-size arrays and the tool counts in `mcp` tests (V5).
`approved_build_control` is listed to Manager and Lead only and does not change
those counts. Tool-level tests call both tools through the engine's tool
dispatch with old-shape payloads (only the required fields), payloads with extra
fields, and a payload from a mixed-version pair: an old engine answers an
unknown tool or action with an error and a new engine answers an old caller's
payload as before. An old engine answers an unknown tool with an
error, which fails safe because the reviewer prompt never requires the tool
(P8), and a coordinator on an old engine simply cannot freeze a suite, so
approvals there stay `blocked`. `crates/rpc` and the engine's `rpc.rs` are
untouched unless a UI action is added. The workspace wire gate applies
regardless.

## Open items

- Q1 is decided (reviewer 3ef313e1): the coordinator tool and `frozen_suites`.
- Q2 is accepted: the verdict tool is visible to every Worker; the engine
  binding refuses non-reviewers (V5).
- Q3 is written: redelivery of a wake with the same id is dropped
  (`a_build_wake_redelivered_with_its_stable_id_is_queued_once` in
  `doc_host.rs`), and a hand-off keeps a sent wake sent and a pending wake
  pending (`a_hand_off_keeps_a_sent_wake_sent_and_a_pending_wake_pending` in
  `build_jobs/tests.rs`) (R6).
- Q4. Does a Lead of the item count as its coordinator for `approved_build_control`?
  This matrix says no: Manager only, as the reviewer asked. A change needs a
  reason.

## Merge of origin/v0.3.0

This merge is done: `origin/v0.3.0` was merged into the branch (0480c7a4b), and
the code was written on top of it. What follows is the record of why the merge
came first. At the time `origin/v0.3.0` was 06ca62ae4, 32 commits ahead of the
branch's base 3ad50218c, and its tip rewrote parts of what this design builds on:

- `review_dispatch.rs` (+317 lines): a `launching` set that makes an
  overlapping report write nothing, replay of a claimed launch,
  `DispatchRecord.reviewer`, and `review_launch` taking a `config`. V1, P2 and
  P8 rest on this code.
- A Worker tool added: `WORKER_TOOL_NAMES` is 26 at the tip (25 here), with
  matching changes in `tool_catalog.rs` and the `jsonrpc.rs` catalog test. V5
  makes it 27.
- `agent_tools.rs` and `rpc.rs` changed elsewhere (directive tools, role
  defaults), so line numbers cited above move. The `build_enqueue` code this
  design factors out is not in the release diff.

`DispatchRecord` is no longer changed by this design, so the release's new
`reviewer` field no longer sits beside an addition of ours. `build_jobs/` is not
touched by the release diff, so R1 to R4 and R12 hold at either commit. The
tool tests in `crates/engine/tests/agent_tools.rs` run both tools through the
engine's dispatch on the merged code.

## v2 to v3 row map

v2 1 is R1 with P2. v2 2 is R2. v2 3 is R5. v2 4 was merged into v2 15 and is
R14. v2 5 is R4. v2 6 is R1. v2 7 is R7. v2 8 is R8. v2 9 is R9. v2 10 is R11.
v2 11 is R10. v2 12 is R12. v2 13 is V1 to V3. v2 14 is R13. v2 15 is R14.
R3 and R6 are new: restart after the job exists, and the duplicate wake.
