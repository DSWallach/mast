# Merge queue and cross-family reviewers

Code: `crates/engine/src/merge_queue/`, `crates/engine/src/review_dispatch.rs`.
The engine opens one queue (`spec_orchestrator::open_merge_queue`) with the
living-docs land hook, the work queue reads its landed signal, and the
completion and terminal-result seams below are in place. No agent tool, RPC or
UI submits to it yet, and no `LandPlanResolver` is installed.

## A land

| Step | State after | Failure |
| --- | --- | --- |
| `submit`: `git merge-tree --write-tree` against the current target | `queued` | `conflicted`, with the paths |
| Merge the tested commit in a scratch worktree, fold the changelog, commit, `BuildJobs::enqueue` | `building` | `conflicted` or `failed` |
| The build job reaches a terminal state | `awaiting_review` | `failed` |
| `record_verdict` approves, then `git update-ref <ref> <new> <old>` | `landed` | `rejected`, or back to `queued` if the target moved |

- Targets are `main` and `mast/int/<project>/<lead>`. A missing integration
  branch is created from `baseRef` by the first land; `main` must exist. A
  branch that existed or has landings is never created again: if it is deleted,
  its pending requests fail until it is restored. This includes a lead branch
  removed on purpose: after any landing the queue never recreates that name, so
  reusing it means creating the branch by hand.
- One request per `(repository, target ref)` is `building` or
  `awaiting_review`; a partial unique index enforces it. A request waiting for
  review holds its lane until the verdict or `cancel`.
- The changelog is folded **before** the build, into the merge commit, so the
  built commit is the landed commit. With a root `CHANGELOG.md` the fragment goes
  to its `Unreleased` section and `docs/changelog.d/<workItemId>.md` is removed;
  and the branch's own file there is folded too (an identical sent fragment is
  added once). Without one, the sent fragment is appended to that file, up to
  16 KB, so an earlier land of the item is kept. When there is something to
  write, a symbolic link on the way fails the land. CRLF changelogs stay CRLF.
- The merge commit is saved before the build is enqueued, under an operation id
  derived from it. After a crash or a full build queue the same commit and job
  are used if the target has not moved. Otherwise the old job is cancelled and
  must end before the commit is made again, even if the target moves back
  meanwhile.
- An approval covers only the tested commit or the current merge commit. Giving
  up a merge commit drops an approval of it.
- Repeating a submit returns the existing request only when branch, base, build,
  fragment and doc deltas match; different inputs are an error.
- `force_cancel` frees a lane whose repository can no longer be read, and records
  "landing status unverifiable" on the request.
- `docDeltas` are carried to the landed record. The queue does not edit shared
  documents.
- A verdict names the tested commit (it survives a requeue) or the current merge
  commit (it does not). It may arrive before the build ends. A rejection ends the
  request; submitting the same commit to the same target returns the rejection.
- After 5 requeues the request fails.

## Safety

- The target ref changes only through the compare-and-swap.
- A target checked out in any worktree, or held there by a paused rebase
  (including `--update-refs`) or a bisect, is not moved, because that checkout
  would be left stale. The request waits and says why. A `main` that stays
  checked out in the primary clone therefore never lands through the queue until
  it is detached or switched.
- Remaining race: a checkout made after that check and before `update-ref` is not
  detected. The compare-and-swap compares only the ref's value, so that worktree
  would be left behind the ref (`git status` shows the landed change reversed).
- Queue git commands run with hooks, signing and rerere off, as
  `Mast MergeQueue <merge-queue@mast.invalid>`.
- While unfinished, the tested and merge commits are pinned under
  `refs/mast/merge-queue/<requestId>/`. Scratch worktrees live under the queue's
  root, and one with a cancelled build is removed only after the build ends.
- If the engine stops between the ref update and the store write, the next step
  sees the merge commit in the target and records the landing.

## Landed signal

`MergeQueue::landed(workItemId)` returns the newest `LandedRecord`;
`landings` returns all of them. Each names its target ref: a land on a lead
branch is not a land on `main`.

The work queue reads it: `WorkQueueDispatcher::with_merge_queue` passes
`MergeQueue::landed_for_project(item, project)` to
`WorkOutlineSnapshot::work_queue_with_landed` / `next_queue_offer_with_landed`
(proto `work_queue.rs`; the plain methods keep today's rule). For an item whose
`queueCompletion` is `landed`, only a landing on `main` or on one of the
queue's project's own integration branches (`mast/int/<project>/<lead>`,
`lands_for_project`) counts; another project's branch does not, and an archived
item never counts. A store error is logged and reads as not landed for that
pass. Each landing ticks `MergeQueue::watch_landings()`, which wakes the
dispatcher to look at its held Spaces at once; the held recheck clock stays as
the fallback. The lookup is one store read per queued item and prerequisite per
pass, deliberately uncached. The UI, `work_queue_read` and the health probe still call the plain
`work_queue` and do not see merge-queue landings: a follow-up.

## Cross-family reviewers

`model_family(harness, model)` goes by the model id first (Cursor or opencode may
run any vendor's model), then by a single-vendor harness. `select_reviewer` takes
the first candidate of a known family other than the implementer's. Otherwise it
falls back and sets `fallbackReason`: only the same family is signed in, or a
family is unknown. `signed_in_reviewers` offers the harnesses whose local sign-in
can be checked (Claude Code, Codex, Antigravity).
`MergeQueue::assign_reviewer` keeps the choice on the land request.

## Terminal result (hook contract for W5-T11)

Module `merge_queue::terminal`. Every land request ends in exactly one
`TerminalResult`, handed to the sink installed with
`MergeQueue::set_terminal_sink(Arc<dyn TerminalSink>)`:

```rust
pub trait TerminalSink: Send + Sync {
    fn record(&self, result: &TerminalResult);
}
pub struct TerminalResult {
    pub attempt_id: String,            // LandRequest.id: unique per attempt, the idempotency key
    pub implementing_chat_id: String,  // the build owner = the chat that did the work
    pub work_item_id: String,
    pub project_id: String,
    pub tested_sha: String,            // full id the build and review covered
    pub landed_sha: Option<String>,    // Landed only
    pub outcome: TerminalOutcome,
    pub reason: Option<String>,
    pub routing: Option<RoutingProvenance>,   // harness, model, effort, experiment_pinned
    pub reviewer: Option<ReviewerProvenance>, // harness, model, effort (None for now), cross_family, chat_id
}
pub enum TerminalOutcome {
    Landed, ReviewRejected, GateFailed, Conflicted,
    Infra(InfraKind /* BuildHost | Git | Store | Contention */), Cancelled,
}
```

- **When.** At the transition into a terminal `LandState`: `mark_landed` (also for a
  landing found after a crash), and `finish` (failed, conflicted, rejected,
  cancelled). A `Conflicted` found by `submit` reports at submit. A requeue after the
  target moved is not terminal and reports nothing. Resubmitting a failed,
  conflicted or cancelled commit is a new request, so a new attempt and a new
  `attempt_id`. Repeating a submit of an unfinished, landed or rejected request
  returns the existing one and reports nothing.
- **After the change lock.** The queue saves the change, drops its lock, and
  only then calls the sink (and the land hook), on the thread of the call that
  made the change (`submit`, `record_verdict`, `cancel`, `force_cancel`,
  `tick`), before that call returns. Each result is taken off a pending list
  before it is delivered, so it is delivered once, and a sink that calls back
  into the queue (even `submit`) cannot deadlock; what that call saves is
  delivered in turn. `record` still delays its caller, so keep it cheap and
  non-blocking: no file, database or network I/O, no waiting on other locks.
  The queue logs a warning above 50 ms (`SLOW_SINK`). Use `ChannelSink` (an
  unbounded `tokio` channel send) and write the ledger from the receiver.
- **Not durable.** The call is in memory after the request is saved. A result is
  lost if the engine stops in between and is not replayed. A persisting sink
  dedupes on `attempt_id` and may reconcile against `MergeQueue::list()`
  (terminal requests carry state and reason).
- **`scoreable()`** is the queue's advice on what counts against or for a model:
  `Landed` (passed build and review), `GateFailed` (its change failed its own
  tests) and `ReviewRejected` (a reviewer rejected it on the merits) count;
  `Infra` (not the model's doing), `Conflicted` (depends on what landed first),
  `Cancelled` (withdrawn, or already in the target: that case ends the request
  in state `Failed` with the reason "the tested commit is already in the
  target", and `reason` tells it from a withdrawal), `routing.experiment_pinned`
  (model fixed by hand) and a missing `routing` (cannot be attributed) do not.
  An excluded result is still delivered, so a sink can write a run record
  without an outcome row. Mapping onto `model_fit::failure::TaskResult` is the
  sink's: `Landed` → `CleanPass`, `GateFailed` → `GateCompileOrTestFail`,
  `ReviewRejected` → `SubstantiveReviewReject`, the excluded kinds →
  `Attribution::Excluded`. No second outcome taxonomy lives here.
- **`GateFailed` vs `Infra`.** A failed build job is `GateFailed` only when it
  ran and exited with a code the engine did not ask for (`exit_code` set and no
  `stop_reason`). A job that never started (no exit code: the commit is not on
  the build host, a spawn failure), one stopped by the engine (the disk-abort
  gate, which also leaves an exit code), a timeout, a lost host and a cancelled
  job are `Infra(BuildHost)`.
- **Routing.** The submitter supplies `NewLandRequest::routing` (additive,
  stored on the request with `serde(default)`). `ReviewerProvenance` is built
  from the request's `ReviewerChoice` (`cross_family` = `is_cross_family()`) and
  the verdict's `reviewer_chat_id`.
- **Not here.** No ledger, no review-record persistence (W5-T11 owns both), and
  no change to `ReviewVerdict` / `ReviewerChoice`.

## Completion hook

`ReviewDispatcher::set_completion_hook(hook)` runs `hook(&CompletionEvent)` after
every `dispatch` of a worker's `report_to_parent` completion that belongs to a
project run by a Manager (replays included, so a hook is idempotent; a reviewer
reporting back and a worker outside a Manager's project produce no event).
`merge_queue::completion::completion_hook(queue, resolver)` is the hook that
submits: a `LandPlanResolver` turns the event into a `LandPlan` (repository,
target ref, build argv, owner, routing, reviewer) or `None`; the hook submits it
on a blocking task and assigns the reviewer. `land_for_completion` is the same
thing synchronously.

## Follow-ups

- A real `LandPlanResolver`: where a project lands (repository, `main` or the
  Lead's integration branch), the build command checked against the approval
  rules, the implementer's resolved model and effort and whether it is
  experiment-pinned, and the reviewer from `select_reviewer` over
  `signed_in_reviewers`. Install it with
  `review_dispatch.set_completion_hook(completion_hook(queue, resolver))`
  and drive `MergeQueue::tick` from an engine task.
- Feed the reviewer's verdict (from `review_publish`) to `record_verdict`.
- Make the UI, `work_queue_read` and the health probe use
  `work_queue_with_landed`.
- `ReviewerProvenance::effort` stays `None` until `ReviewerChoice` carries one.

- Apply `ReviewerChoice::config` in `ReviewDispatcher::dispatch`, and record the
  reviewer's verdict with `record_verdict`.
- Decide who owns queue build jobs before wiring `submit`: a job belongs to the
  request's owner chat, and archiving that chat cancels its queued and
  awaiting-approval jobs, which fails the land.
- A remote build host needs the merge commit pushed to it before its slot can
  check it out; the queue builds on a host that sees the local repository.
