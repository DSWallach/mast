# Approved-build recovery: failure matrix v3

Work item d8bca581, v0.3.0. This is the design the code edits follow. No code
for it exists yet.

An approved review has to lead to exactly one build, whatever happens between
the approval and the build: a restart, a lost wake, a moved ref, a cancel, a
second wake. Today the approval is a chat message to the coordinator. If that
message is lost, the build never starts. This matrix says how the approval
becomes a durable request that the engine turns into one job.

Provenance: the text of matrix v3 was only ever sent as a chat message and is
gone. This file is a rewrite from matrix v2 and reviewer 75ebe8b0's eight
remaining points, checked against the code at 3ad50218c. Rows are renumbered;
the v2 mapping is in the last section.

## Code facts this matrix depends on

Checked at 3ad50218c. Paths are under `crates/engine/src/`.

- F1. `CompletionEvent` and `DispatchRecord` carry no suite or argv
  (`review_dispatch.rs:53`, `mast_proto::DispatchRecord`). Nothing in
  `engine` or `proto` defines a build suite. The suite is a new concept.
- F2. `DispatchRecord` lives in a JSON file. `RecordFile::save` is atomic per
  save, but callers keep the in-memory state when a save fails
  (`review_dispatch.rs:125`, `:254-265`). A dispatch record is therefore not
  a transactional neighbor of anything in SQLite.
- F3. A reviewer chat Mast launches on a Worker's item takes the Worker tool
  profile, not the Verifier one. The profile comes from the item's task spec
  (`agent_tools.rs` `assigned_catalog_role`), and the doc on
  `VERIFIER_TOOL_NAMES` (`proto/src/context_slice.rs:58-64`) says so. The
  reviewer is identified by the dispatch record, not by profile. The v2 claim
  that the tool is "visible to the reviewer role only" is wrong as written;
  see V5.
- F4. `detach_waiter` never removes the job's own chat: its `EXISTS` clause
  requires `jobs.chat_id != chat_id` (`build_jobs/store.rs:434-444`). A job
  the sweep creates under the owner's chat would be cancelled by that chat's
  `build_cancel` even when another chat waits on it
  (`build_jobs/mod.rs:725-740`).
- F5. `job.chat_id` is set once at insert and never changed. The approval card
  is found by `request.chat_id == job.chat_id` plus the dedupe key
  (`agent_tools.rs:1951-1976`). Wakes go to `waiters.chat_id`, which is
  also fixed at insert (`store.rs:318-322`, `build_jobs/mod.rs:1406-1431`).
- F6. Rule-or-approval is decided from the calling chat:
  `match_build_rule(&context.grant.chat_id, ...)` and the work-item check
  (`agent_tools.rs:1856-1881`). A sweep has no caller.
- F7. `enqueue` already rejects env on a remote host, requires `headSha` on a
  remote host, and `build_enqueue` rejects non-cargo argv for remote
  (`build_jobs/mod.rs:661-673`, `agent_tools.rs:1885`). These are start-time
  errors today.
- F8. Enqueue is idempotent on `operations(op_id)`: the same op id and input
  hash returns the same job, a different hash is `OperationConflict`
  (`store.rs:205-227`). Coalescing only joins a `queued` job with the same
  host, worktree key, cwd, argv, env, head sha, integration flag, lease and
  Space, and never when the new job is `awaiting_approval`
  (`store.rs:254-276`).
- F9. A running remote job whose start was never confirmed is settled by
  `probe`: the host fences it (`fenced` means it never runs) or reports it,
  which is adopted. Local jobs have no fence; a crash between claim and pid
  ends the job `lost` (`build_jobs/recovery.rs:29-82`,
  `remote_executor.rs:371-462`).
- F10. Wake state lives on `waiters.wake_state` (`none`, `pending`, `sent`,
  `failed`) and survives restart. Delivery failure leaves it `pending` and
  bumps attempts (`build_jobs/mod.rs:1406-1431`). The message id is
  `build-wake-{first job id}`. Whether `queue_event_message` drops a
  duplicate message id has not been checked; R6 depends on it and a test
  must pin it.
- F11. `merge_queue::record_verdict` approves or rejects a land request, not
  a dispatch (`merge_queue/mod.rs:873`). It is the wrong binding for a
  review the dispatcher started, so the new intake does not reuse it.

## Identity

K = (item, 40-hex SHA, suite id, argv hash). `opId = hash("approved-build",
item, sha, suite id, argv hash, generation)`. There is one start per K and
generation. Generation goes up by one only for a permitted explicit retry (R10).
The record is one additive SQLite table in the build-jobs store, with a
schema-version bump (`SCHEMA_VERSION` 1 to 2, `store.rs:15`; a newer database
is already refused at open, `store.rs:133`).

Table `approved_builds`:

- Key: `UNIQUE(item, sha, suite_id, argv_hash, generation)`.
- Binding copy (P2): reviewer chat id, dispatch operation id, item, space.
- Frozen spec (P1): argv, cwd, host, timeout, head sha, suite id, argv hash.
- Decision copy (P5): `decided_by` (the coordinator chat), `rule_id` or
  `needs_card`.
- Ownership: `owner_chat`, `wake_target`, `wake_state`.
- `state`: `pending`, `enqueued`, `blocked`, `withdrawn`, `cancelled`,
  `refused`, plus the job id once one exists.

## Verdict intake

A new agent tool, additive, called by the reviewer chat.

- V1. It builds on the `DispatchState::Started { chat_id }` record for the
  reviewer chat Mast launched for that item and SHA. The caller is the token's
  chat, never an input. The SHA must be 40 hex and must resolve to a commit in
  the item's repo. It does not reuse `record_verdict` (F11).
- V2. The same binding applies to rejecting verdicts. A refused call (wrong
  chat, wrong item, short or unresolvable SHA, no Started dispatch) is stored
  as `refused` with a reason, never as a rejection, and never withdraws or
  cancels anything.
- V3. Replay: the same (dispatch, K, outcome) returns the first result. An
  approval followed by a rejection from the same dispatch is a withdraw (R7). A
  rejection is final for that dispatch, and a later approval from it is
  `refused`. A new approval needs a new dispatch.
- V4. The suite is frozen on the coordinator's side, never taken from the
  worker's `report_to_parent` completion or from reviewer text. The approval
  records the suite id and argv hash it was bound to.
- V5. Visibility follows F3. The reviewer has the Worker profile, so the tool
  is added to `WORKER_TOOL_NAMES` and the engine's binding check is what
  keeps other workers out: a Worker with no Started dispatch gets `refused`.
  The Verifier list stays at 17 names and the release tip's test that says so
  keeps passing. The Worker catalog has a token budget (the release tip holds
  its directive tools to 200-byte descriptions), so the description stays short.

## The eight points from reviewer 75ebe8b0

Each is resolved here; the number is the reviewer's.

1. Frozen suite. Add optional `suite` (id, argv hash, resolved spec) to the
   dispatch request and to `DispatchRecord`, both `serde(default,
   skip_serializing_if = "Option::is_none")`, so old records read unchanged.
   A missing suite means the approval is stored `blocked` with reason
   `no frozen suite`. The suite is read from the coordinator's per-item
   freeze, not from the worker's report. Open item Q1 below: that freeze has
   no carrier yet.
2. Dispatch binding. Row 1 is no longer "one transaction with the dispatch
   record". At intake the engine copies the binding (reviewer chat id,
   dispatch operation id, item, space, suite, SHA) into the `approved_builds`
   row in one SQLite transaction with the pending request. The sweep trusts
   only that copy and never reads the JSON file (F2).
3. Waiter detach and cancel. Add one store operation,
   `cancel_if_sole_waiter(job_id, chat_id)`: in one transaction it deletes
   this chat's waiter row, and if no other waiter remains and the job is
   `awaiting_approval` or `queued`, it ends the job `cancelled`; otherwise it
   only detaches. It does not check `jobs.chat_id`, so the job's own chat
   can leave a shared job (F4). Rows R7 and R8 use it. A running job is
   never killed by it.
4. Hand-off. On a hand-off or archive of the owner, one transaction
   (a) sets `approved_builds.owner_chat` and `wake_target` to the successor,
   or to the nearest live coordinating ancestor, (b) inserts the successor's
   waiter row if a job exists and removes the old one, and (c) re-points the
   open approval card the way `stale_needs_you::repoint_requests` does
   (`stale_needs_you.rs:111`). `jobs.chat_id` stays as the original
   creator, because it is job history, and card lookup changes from
   `request.chat_id == job.chat_id` to the card's dedupe key alone. The
   waiter swap happens only after a job exists. A wake already delivered
   (`wake_state = sent`) is not resent. No job is created or cancelled by an
   ownership change.
5. Rule or approval. The decision is made when the approval is recorded, as
   the coordinator: the intake runs `match_build_rule` for the coordinator's
   chat and stores `rule_id` or `needs_card` on the row (F6). The sweep
   follows the stored decision. A `needs_card` row raises one card through
   the factored-out `raise_build_approval`; a successor never re-decides.
   A rule that is deleted afterwards does not change an enqueued job; it
   only matters to rows still `pending`, which keep the stored decision
   and still pass through the card if the row says so.
6. Non-cargo or env suites. The intake validates the frozen spec against the
   resolved host's profile when the approval is recorded: remote requires
   `argv[0] == "cargo"`, no env, and a head sha (F7). A spec that fails is
   stored `refused` with the reason at that moment, so a reviewer sees it in
   the tool reply instead of a build failing at start.
7. Re-approval of a terminal K. An approval for a K and generation whose job
   is terminal (`failed`, `cancelled`, `lost`, `timed_out`, `succeeded`) is
   stored `refused` with `already ran`, and returns the existing job id. The
   only way to a new attempt is the explicit retry path (R10), which raises
   the generation. An approval for a non-terminal K is a replay (R1).
8. Reviewer prompt. The review launch text names the verdict tool only when
   the engine reports it available for that chat: `review_launch` adds one
   sentence if the tool is in the chat's listed tools, and otherwise says
   nothing about it. The text never makes the tool mandatory, so an old
   engine that answers an unknown tool with an error leaves the reviewer
   able to finish with `review_publish`. This touches the same function the
   release tip changed (`review_launch` gained a `config` argument), so it
   waits for the merge in the last section.

## Rows

Each row gives the outcome and the mechanism. Every outcome is "at most one
job per K and generation".

| # | Failure | Exactly-one-build outcome | Mechanism |
|---|---------|---------------------------|-----------|
| R1 | Replay (reviewer retries, restart replays the intake, same approval sent twice) | The second call returns the first request and the same job id. One job. | `UNIQUE` on K plus generation; intake runs approval row and pending request in one transaction, so both exist or neither (P2). The job itself is idempotent on `operations(op_id)` (F8). A different input hash under the same op id is `OperationConflict`, which maps to `blocked`. |
| R2 | Engine restart before submission | The sweep enqueues under the same op id on the next tick. One job. | The pending request holds the full frozen spec, so the sweep needs no chat, no worktree read, and no JSON dispatch file. |
| R3 | Restart after the job exists | Nothing is re-enqueued; recovery owns the job. | The row is `enqueued` with a job id, and the sweep skips it. Running jobs are probed and adopted or marked `lost` by `recover` (F9). |
| R4 | Crash after remote launch, before the receipt | At most one process per K and generation. | Probe adopts, or fences and requeues under a new `remote_name` (F9). Approved builds go only to a host that can fence (remote). With none, the request is `blocked` with a reason, because a local crash between claim and pid ends the job `lost` and nothing could tell whether it ran. |
| R5 | Missed notification: the coordinator never hears of the approval or the result | The build still starts, and the result is still readable. | The sweep needs no chat. The receipt is readable by K. The completion wake is a pending `waiters.wake_state` that survives restart and is retried (F10). With no live owner the row stays pending or running and the wake stays pending until an owner exists (P4). |
| R6 | Duplicate wake: the same completion is delivered twice, or a retry races a delivered wake | The coordinator is told at most once per job and owner, and no second build starts. | `wake_state` moves to `sent` after delivery and is never reset. The message id is stable per job, and a test pins that `queue_event_message` drops a repeat id (F10). A wake never calls enqueue, so a duplicate cannot start a build. |
| R7 | Superseded SHA: the branch moved, a newer approval exists | The superseded SHA is never enqueued. If it already has a queued job, that job is detached or cancelled. A running job is flagged only. | `cancel_if_sole_waiter` (P3): detach this request's waiter; cancel only when no other waiter shares the queued job. A running job is flagged on the row and never killed. |
| R8 | Later rejection or request-level withdraw | A pending request is `withdrawn` and never enqueued. | Same operation as R7. The approval card is resolved with outcome `superseded` (the `close_cancelled_build_approval` path, `agent_tools.rs:1951`). A rejection is final for that dispatch (V3). |
| R9 | Stale or missing ref: the SHA does not resolve | `blocked` with a reason. Never silently retried, never dropped, never enqueued against a guess. | The sweep resolves the 40-hex SHA in the item's repo before enqueue. It stays `blocked` and is cleared to `pending` when the SHA resolves; the sweep rechecks it each tick. |
| R10 | Explicit retry | Generation plus one, only from `failed`, `cancelled`, `lost` or `timed_out`. At most one live generation. | A new op id from the new generation. Refused and flagged when the old attempt's reason says the host may still be running it, or when the old job is not terminal. This is also the only path for P7. |
| R11 | Cancellation: user cancel, or a denied approval card | The request reads `cancelled` or `blocked`, derived from job state under one store lock. That generation is never re-enqueued. | `jobs.cancel` and `deny` end the job; the row's state follows the job rather than a copy that can disagree. `cancel_from` already retries against a stale snapshot (`mod.rs:764`). A cancel that races the sweep either wins before enqueue (the row is `cancelled`) or ends the queued job. |
| R12 | Capacity and holds: `Limit` from per-chat or per-Space caps, or a hold | The row stays `pending` and is retried. No duplicate. | The sweep uses the same rule check and the same card path as `build_enqueue`, factored out of `agent_tools.rs:1849-1990` so there is one copy, with the decision taken from the stored coordinator decision (P5). A `Limit` leaves the row pending. Before enqueue it looks up a job for the same K, so coalescing adds a waiter and never a second job. It uses the frozen spec's cwd and worktree key, because coalescing requires equal values (F8), and an `awaiting_approval` job never coalesces. |
| R13 | Suite changed under the request | `blocked`; never a build of a different command. | At sweep, the suite id and argv hash on the frozen spec must equal the bound ones. |
| R14 | Ownership change (hand-off, archive, retired owner) | No second job. The new owner gets the card and the wake. | P4. Dispatch does not wait for a live owner. |

## Wire

Only the new agent tool and optional additive fields. Nothing is added to
`crates/proto` types that use `deny_unknown_fields`; tests cover old-shape and
extra-field payloads. An old engine answers an unknown tool with an error,
which fails safe because the reviewer prompt never requires the tool (P8).
`crates/rpc` and the engine's `rpc.rs` are untouched unless a UI action is
added. The workspace wire gate applies regardless. A new tool name in
`WORKER_TOOL_NAMES` also changes the fixed-size array and the tool counts in
`mcp` tests (V5).

## Open items for reviewer 3ef313e1

- Q1. The carrier of the coordinator's suite freeze. Nothing in `engine` or
  `proto` lets a coordinator state a suite for an item (F1), and dispatch
  starts from the worker's report. This matrix needs a coordinator-only way
  to freeze the suite per item, stored in the build-jobs SQLite store. Whether
  that is a second small coordinator tool or an optional field on an existing
  coordinator call is a choice for the reviewer; either satisfies P1 and V4.
  Until it is chosen, every approval is `blocked` with `no frozen suite`,
  which is the safe default.
- Q2. The tool is visible to every Worker (V5). The binding check refuses
  non-reviewers, but if the reviewer wants the tool hidden from implementers,
  that needs per-chat roles, which the Verifier doc calls a dispatch
  follow-up. This matrix does not do it.
- Q3. F10: the duplicate message id behaviour must be tested before R6 is
  claimed.

## Merge of origin/v0.3.0

`origin/v0.3.0` is 06ca62ae4. At 3ad50218c this branch is an ancestor of it: the
merge base is 3ad50218c itself, and the release tip is 32 commits ahead. Once
this document is committed the merge is a real merge, not a fast-forward, but
the file is new and no release change touches it, so it cannot conflict.

A merge is needed before any code edit, not before this document. The release
tip rewrites parts of what this design builds on:

- `review_dispatch.rs` (+317 lines): a `launching` set that makes an
  overlapping report write nothing, replay of a claimed launch,
  `DispatchRecord.reviewer`, and `review_launch` taking a `config`. V1, P2 and
  P8 rest on this code.
- `proto/src/review_dispatch.rs`: the new `reviewer` field on
  `DispatchRecord`; the optional `suite` field of P1 sits beside it.
- A Worker tool added: `WORKER_TOOL_NAMES` is 26 at the tip (25 here), with
  matching changes in `tool_catalog.rs` and the `jsonrpc.rs` catalog test. V5
  makes it 27.
- `agent_tools.rs` and `rpc.rs` changed elsewhere (directive tools,
  role defaults), so line numbers cited above move. The `build_enqueue` code
  this design factors out is not in the release diff.

`build_jobs/` is not touched by the release diff, so R1 to R4 and R12 hold at
either commit. This document is not yet checked against the review dispatch
code at 06ca62ae4 line by line; that is the first task after the merge.

## v2 to v3 row map

v2 1 is R1 with P2. v2 2 is R2. v2 3 is R5. v2 4 was merged into v2 15 and is
R14. v2 5 is R4. v2 6 is R1. v2 7 is R7. v2 8 is R8. v2 9 is R9. v2 10 is R11.
v2 11 is R10. v2 12 is R12. v2 13 is V1 to V3. v2 14 is R13. v2 15 is R14.
R3 and R6 are new: restart after the job exists, and the duplicate wake.
