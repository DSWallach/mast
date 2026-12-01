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
the fallback. Each project pass reads landing facts once per item and uses the
same queue entries to choose an offer and decide whether to keep the Space held.
The UI, `work_queue_read` and the health probe still call the plain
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
  target moved is not terminal and reports nothing. An explicit submit of a
  failed, conflicted or cancelled commit creates a new request and a new
  `attempt_id`. An automatic replay keeps the original attempt. Repeating a
  submit of an unfinished, landed or rejected request returns the existing one.
- **After the change lock.** Each committed transition appends its callbacks
  under the change lock. One caller drains them in commit order after releasing
  that lock. A concurrent or reentrant change can return while the active caller
  still has its callbacks queued. Each callback is removed before invocation.
  Keep `record` cheap and non-blocking. The queue logs a warning above 50 ms
  (`SLOW_SINK`). Use `ChannelSink` (an unbounded `tokio` channel send) and write
  the ledger from the receiver.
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
  ran and exited with a code the engine did not ask for. A confirmed local
  child exit can count at any nonzero code. Legacy remote codes 126 and 127
  are ambiguous, and the remote wrapper reports setup failures such as
  missing Cargo as infrastructure. A job that never started, a job stopped
  by the engine, a timeout, a lost host and a cancelled job are also
  `Infra(BuildHost)`.
- **Routing.** The submitter supplies `NewLandRequest::routing` (additive,
  stored on the request with `serde(default)`). `ReviewerProvenance` is built
  from the request's `ReviewerChoice` (`cross_family` = `is_cross_family()`) and
  the verdict's `reviewer_chat_id`.
- **Not here.** No ledger, no review-record persistence (W5-T11 owns both), and
  no change to `ReviewVerdict` / `ReviewerChoice`.

## Completion hook

`ReviewDispatcher::set_completion_hook(hook)` runs `hook(&CompletionEvent)` for
eligible `report_to_parent` completions from the original implementing worker.
An eligible replay may invoke the hook again. Blocked dispatches still report
to the parent. Reviewer reports and replays from another worker do not invoke
the hook.

`merge_queue::completion::completion_hook(workspace, queue, resolver)` runs
`land_for_completion` on a blocking task. A bound replay returns the saved
attempt and skips the resolver. For an unbound operation, the resolver can
supply a plan with repository, target ref, build command, owner, routing and
reviewer. Before automatic insertion or binding, the owning engine rechecks
local authority, the live worker assignment and generation, and the current
Manager. The lock order is queue changes → registry → SQLite. Resolution,
Git and callback delivery are outside the registry lock. Automatic acceptance
first records a durable tested-pin intent. It hardens the Git ref with full
fsync, flushes the ref publication directories, and checks the tested OID
before the authorized SQLite write publishes the request and replay binding.
Refusal removes the unaccepted pin. A queue-root lock serializes acceptance and
recovery, including an interrupted Git writer. On reopen the queue matches
any intent to the request ID, repository and tested SHA. For an unfinished
request it verifies the pin against the expected commit and syncs the ref
publication directories again before retiring the intent. It restores a
missing ref if that commit is still available. A different OID or a failed
read, ref update, or sync leaves the intent for another recovery attempt. A lane
whose head still has an intent retries recovery before doing any work on that
request. If checking or recovering the intent fails, the request displays the
reason and waits. Explicit withdrawal remains available. Cleanup removes a
tested pin only if its ref still points to the intended SHA.

V1 did not record dispatch operation bindings. For an unbound legacy
completion, the policy is to use the oldest attempt for the canonical
repository, target ref, item and full tested SHA. If the inputs or recorded
owner disagree, or if the same item and SHA have history on another lane,
automatic landing refuses the operation. Binding leaves the original request
and evidence intact. An explicit submit can still start a new attempt after
failure, conflict or cancellation, including an intentional attempt on a
different lane.

## Auto-landing

A Manager arms one lane per lead with `merge_queue_arm`. An armed lane lands
completions automatically, and only onto the local
`refs/heads/mast/int/<project>/<lead>` ref. No code path pushes or lands to
origin, `v0.3.0` or `david-rolling`; promoting those stays a manual
fast-forward. `main` is never auto-landed.

- **Arm store.** SQLite schema v3 adds `autoland_arm` (one row per
  `(project, lead)`: repository, integration ref, build, arming chat,
  `accept_same_family_reviewer`, `arm_generation`, strikes, disarm reason) and
  `autoland_strikes`. A store with a newer version is refused. An unreadable
  arm store turns auto-landing off. Arming needs the integration ref to exist
  and a build that no approval rule is waiting on. A lane reads unarmed once
  the arming chat stops being the project's Manager.
- **Flag.** Only the completion path sets `LandRequest::auto`. The driver steps
  only `auto` requests, and the first one of a lane: a non-auto request at the
  head never starves them, and a non-auto request that is active holds the
  lane. An explicit submit, to `main` or to an armed ref, stays Queued and is
  never stepped by the driver.
- **Resolver.** `merge_queue::host::HostResolver` plans a completion only when
  its Manager's project has exactly one armed lane and exactly one local
  non-`mast/int` branch points at the tested commit. Anything else returns no
  plan and the completion lands by hand.
- **Guards.** Run in `try_land` for `auto` requests. A hold waits; a failure
  ends the request Failed. They require an armed lane with the same repository
  and ref, the arming Manager still current, a succeeded build with at least
  one passed test and none failed, a reviewer different from the implementer
  and cross-family (or a same-family one the arm accepts), the branch tip equal
  to the tested commit, no AI attribution trailer in the landed range, and no
  open Required Action on the item.
- **Strikes.** Three consecutive failed auto attempts (gate failed, review
  rejected, conflicted) disarm the lane. A landed auto request clears them.
  Cancelled and infrastructure outcomes count none, a conflicted explicit
  submit is not a strike, and a replayed terminal event counts once.
  Force-cancelling an auto request disarms the lane.
- **Verdicts.** `review_publish` calls `MergeQueue::feed_review`, which records
  the verdict on the auto request awaiting review at the named tested commit,
  once, and only when the publishing chat is a reviewer dispatched for the
  item. A moved commit, a replay, a cancelled request and a verdict from any
  other chat are ignored.
- **Notice.** An auto landing tells the Manager once per request id, naming the
  item, the ref, the commit the ref held before (the pre-land SHA), the tested
  commit and the landed commit; startup replays any notice a crash lost, and
  the notice key makes a repeat a no-op.
- **Arming is idempotent.** `merge_queue_arm` takes `expectedGeneration` (0 for
  a lane never armed, else the lane's `armGeneration`). Arming succeeds only
  from that generation. A replay of an arm that took, by the same Manager with
  the same build, returns the lane unchanged; a replay after a later disarm or
  re-arm is refused, so it cannot re-arm a lane the Manager has since disarmed.
- **Driver.** `spawn_driver` sleeps while nothing is armed and otherwise wakes
  on an arm, a landing or a 15 second period.

## Follow-ups

- Make the UI use `work_queue_with_landed`. `work_queue_read` and the health
  probe already do. The UI needs the landed refs delivered to it first.
- `ReviewerProvenance::effort` stays `None` until `ReviewerChoice` carries one.

- Queue build jobs belong to the request's owner chat. Archiving that chat
  already cancels its queued and awaiting-approval jobs (the owner's other
  waiters only detach), so wiring `submit` must fail the land as Cancelled when
  the job is cancelled this way.
- Overlapping `tick` calls are single-flight, and `MergeQueue::cancel_checked`
  reports `AlreadyLanded` for a request whose merge already happened.
- A remote build host needs the merge commit pushed to it before its slot can
  check it out; the queue builds on a host that sees the local repository.
