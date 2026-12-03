# Spec loop driver

How a project's spec goes from `S0` to one "Ready to merge" hand-off, who starts it,
and what the engine saves so any Manager can resume it. Design: plan v3 section 7.2.

## Parts

| Part | File | Does |
| --- | --- | --- |
| State machine | `crates/engine/src/spec_orchestrator.rs` | `SpecOrchestrator`: stages `S0`-`S7`, gates, the three-loop remediation counter. Owns order and policy. |
| Driver | `crates/engine/src/spec_loop_driver.rs` | `SpecLoopDriver`: one background task per project, start, stop, status, one-line stop notice. |
| World | `crates/engine/src/spec_world.rs` | `RealSpecWorld`: maps each stage effect onto the engine through three ports. |
| Project port | `crates/engine/src/spec_project.rs` | `OutlineProject`: `S3`-`S7` from the work outline, the merge queue and git; closeout and requests through the registry. |
| State | `mast_proto::OrchestrationState` | One registry row per project (`KIND_ORCHESTRATION_STATES`), saved after every stage. |
| Tool | `agent_tools/spec_loop_tools.rs` | `spec_loop` `op` `start`, `stop` or `status`. |

## Starting: only on an explicit call (D-2)

The driver never starts by itself: not at engine boot, not when a plan is pinned, not when a
project is created, and not after a restart. The project's Manager or an admin chat calls
`spec_loop` with `op: start` (and `specArtifactId` the first time). A saved row of an earlier run
sits at its stage until that call. A start on a row that already has state resumes it and ignores
`specArtifactId`; the spec stays the one pinned at `S0` (`specSha256`). A second start while a task
runs changes nothing, except after a `stop`: a `start` that finds the task still finishing its
stage cancels the pending stop and the loop carries on (the tool replies "resumed; pending stop
cancelled"). The stop is committed under the registry lock, so a start either cancels it or
finds the task gone and begins a new one.

`op: stop` is cooperative: the stage in flight finishes (every world effect is safe to repeat), the
row is saved with `halted: true`, and the task exits. That holds when the stage in flight ends on a
block too: the stop is saved, never dropped. A stop also wakes a pending-audit wait at once. A halted row is never stepped; `op: start`
clears the flag and resumes. `op: status` reads the row: `stage`, `blocked`, `halted`, `reqIds`,
`executionRounds`, `auditLoops`, `openGaps`, `readyHandoffId`, and whether a task runs.

The driver advances until it blocks: a wait on workers, a missing auditor or a decision ends the
task, and the Manager re-starts it (or reads `status`) once the wait is over. The one wait it sits
out by itself is a pending audit (`Step::Pending`: the auditors are running and finish on their
own). It asks again every `PENDING_POLL` (60 s; `with_pending_poll` in tests) within the run the
Manager started, so D-2 holds; `status` shows `running: true` and the wait in `blocked`. A pending
audit is not a remediation loop: `auditLoops` does not change.
The loop stops by itself only on `Blocked`, `Finished` or an error. Each writes one log line
(`LogNotifier`); the Manager reads the same reason from `status`. The stage is kept, so the next
start retries it. The task ends under the registry lock and leaves the registry before that line
is written, so a `start` either reaches the running task, which then retries its stage once instead
of ending, or finds it gone and begins a new one. A start is never answered "already running" by a
task that then ends.

Errors: the tool answers `agent-tools/invalid` only for a bad call (a first start with no
`specArtifactId`); a row that cannot be read or saved, or no runtime, is `agent-tools/internal`.

## Stages and where each effect comes from

| Stage | Effect | Source |
| --- | --- | --- |
| `S0` ingest | pin `specSha256` | spec artifact text (`EngineSpecSource`) |
| `S1` clarify | upfront decision sheet | the Manager raises its own; the driver finds none |
| `S2` decompose and trace | `SpecTraceabilityMatrix` | the project's pinned `plan.json`, checked by `check_trace`; the driver never writes a plan |
| `S3` execute | tickets done | `OutlineProject`: every live descendant of the project is completed, else `Waiting`. Managers and Leads launch the workers. |
| `S4` lead merge | Lead subtrees on `main` | every merge-queue lane of the project (`mast/int/<project>/<lead>`) whose branch exists is on `main`, armed or not (a lane disarmed by hand or after failed auto-lands can still hold landed work), else `Blocked` with the Leads still off it. The driver never promotes one: that is the Manager's fast-forward. A lane whose every commit is on `main` as a copy (`git cherry`: promoted by a rebase or cherry-pick) also raises a Required Action to point its branch at the commit on `main` that holds the work. |
| `S5` integrate | integrated commit, doc re-sync | of the project's merge-queue landings on `main` and its Lead branch tips (a lane whose branch is gone counts by its last landing), the one commit that holds all the others (all must be on `main`); doc debt read from the ledger |
| `S6` spec audit | independent auditor, verdict | `ReviewerSpecAuditPort` (Lead-Audit, below), with the request filled from `OutlineProject::audit_context` |
| `S7` closeout | archive chats, remove worktrees, hand-off | `OutlineProject::closeout` after `closeout_guard` on `worktrees`, then `raise_ready_to_merge` |

Doc debt hard-blocks `S6` and `S7` (see `docs/internal/living-docs.md`, "Doc debt gate").

The integrated commit stays put while nothing of the project lands: other work moving `main` on
does not change it, so an audit in progress keeps its key. It is an error, and the loop blocks with
the reason, when the project has landed nothing on `main`, landed in more than one repository, its
Lead lanes are in another repository, a candidate is not on `main` yet, or two lines of its work met
only in a later merge (no single commit holds both). An engine with no merge queue has no Lead lanes
(`S4` passes) and no integrated commit (`S5` blocks).

A Lead lane promoted without a fast-forward never reaches `main` by itself, so waiting cannot
clear it:

- **Branch still there, work copied to `main`** (rebase or cherry-pick): `S4` raises one Required
  Action per lane (`spec-loop-lane-copied:<project>:<lead>`) naming the fix, `git branch -f <lane>
  <commit>`, where `<commit>` is the commit on `main` that holds the last of the lane's work. A squash
  of several commits is not recognised as a copy: `S4` waits as for any lane off `main`, and the same
  fix applies.
- **Branch deleted**: the lane counts by the newest merge-queue landing on its ref. If that commit is
  on `main` (a fast-forward or merge before the delete), it is a candidate as usual. If it is not (a
  squash or rebase, then the delete), `S5` raises one Required Action
  (`spec-loop-lane-gone:<project>:<ref>`): recreate the branch at the commit on `main` that holds the
  work, or land the work again. The stage stays blocked until then. A deleted lane with nothing landed
  on it has nothing to count.

Closeout (`S7`) works on the unarchived chats assigned to items below the project, never the
project's own chats (its Manager). `worktrees` is the linked worktrees among each such chat's bound worktrees (`bind_chat_worktree`
or the Changes pane), or its `cwd` when it bound none, measured against `main`. A repository's main
checkout (the Space checkout) is shared and never measured, so its state does not hold `S7`.
Each chat `archivable::reconcile` calls finished (its item completed, idle, no open Required Action)
is archived, judged again under the archive lock. As in the archive sweep, the chat must still be
Associated with an item and that item must have no open request, whoever raised it (a request the
chat raised itself is already in `reconcile`); otherwise it is kept with the reason. As in the worker archive sweep, closeout holds the
chat's dispatch lock while it does so, reads the live session and the turn queue (`ChatActivity`),
and cancels the archived chat's queued builds; a chat with a queued or dispatching turn is kept, so
its worktree stays too; the rest are kept with the reason. Then each
linked worktree of a chat it archived is removed with `git worktree remove` (no `--force`) after it
is checked clean and landed once more, unless any unarchived chat (in any project, the Manager, or
one with no item) still has it, or a directory inside it, as `cwd` or a bound worktree. A repository's main checkout is never
removed. A worktree that cannot be removed is listed with the reason (`kept_worktrees`, counted in
the hand-off) and is not an error. A repeat archives and removes nothing new.

`raise_required_action` and `raise_ready_to_merge` keep one open system-origin request per key on
the project item (`dedupeKey`). A repeat returns the open request, whatever its text now (counts and
errors change between runs). Once the user resolves it, the next call raises a fresh one. The
operation id is derived from the key and the number of requests raised under it, so a retry of the
same call replays. Ready to merge is a `handoff` request.

**S6 wiring.** The engine runs `S6` on `spec_audit::ReviewerSpecAuditPort`: the shared
`ReviewDispatcher` (signed-in accounts as candidates), `OrchestratorWakes::latest_reports()` as the
report source and the living-docs ledger. `RealSpecWorld::audit` fills the request with
`spec_world::audit_request` from `ProjectPort::audit_context`, which `OutlineProject` reads from the
merge-queue landings of the project's items (on `main` and on Lead lanes), newest first:

- **Manager chat**: the chat holding the project's Manager standing role. With none, `S6` stops with
  an error: an auditor would have no parent to report to.
- **Implementer**: the newest landing's routing (harness and model). If any landing's model family is
  unknown, that one is used instead, so no auditor counts as independent. A landing with no routing
  recorded counts as `Mock` (unknown family), even when other landings are routed.
- **Candidates**: the signed-in models from a family no landing used. When every signed-in family
  implemented part of the project, none is left and `S6` raises the "no independent auditor" request.
- **`pr-review` evidence**: one `pr-review: CLEAR` line only when there is a landing and every
  landing's merge-queue review approved it, else `pr-review: NOT CLEAR`, then one line per landing (up
  to 50) that starts with the item id, so a review summary cannot pass for a verdict line.
- **Diff range**: `<base>..<integrated>`, the base being the target commit the oldest landing's
  merge sat on; empty when unknown.
- **Packet**: sized for `AUDIT_WINDOW_TOKENS` (200,000, the smallest window workers run with), no
  traceability matrix rows (each requirement is a row of its own, with no diff size), no manifest,
  test logs or updated-docs list yet.

The Manager is not woken on a stop; it polls `status`.

## S6 interface

The driver calls only `SpecWorld::audit`; `RealSpecWorld::audit` forwards to
`SpecAuditPort::audit(request) -> AuditResult`. `Pending` keeps `S6` (above).

Each auditor is one dispatch record keyed by the integrated commit, the shard and a hash of the
shard's requirements (`AuditShard::sha_key`), for a single auditor too, so a changed requirement set
at the same commit starts a new audit. Every call first names the auditors already started (or
being launched by a concurrent call) for each shard, before the doc-debt gate and the auditor
choice: a pending audit whose auditor has since signed out, or whose documents went owed, stays
pending and never blocks `S6` or raises a Required Action. So does a `Claimed` record whose launch
already made its chat. The record keeps the auditor it chose
(`reviewer`), and the reply's `choice` is always the auditor that runs. A record left `Claimed` (a
crash, or a launch that failed before it recorded its chat) is finished with its recorded launch
inputs when its chat exists or the same auditor is chosen again: never a second auditor. When the
launch made no chat and another independent auditor is chosen now, the record is replaced: its
`attempt` goes up and the new launch has its own operation id. A call that overlaps a launch in
flight starts nothing. Lead-Audit implements
the port: dispatch through `review_dispatch::dispatch_spec_audit`, the verdict, and the mapping of
"no auditor from another family" to `NoIndependentAuditor`. The remediation counter and the
hand-back of gaps to `S3` stay in `SpecOrchestrator::audit`.

## Tests

`crates/engine/tests/spec_orchestrator.rs` (state machine and driver: no start without a call, one
task per project, stop between stages, halted row refused, resume, a pending audit kept at `S6` and
asked again, a stop waking that wait, a start or a stop racing the end of a stage, Lead branches off
`main` blocking `S4`), `src/spec_project.rs` unit tests (Lead lanes against `main`, the integrated
commit, one open request per key (new text, after a resolution), closeout archiving and removing only clean worktrees of finished
chats, read from bound worktrees and kept while the Manager or any live chat, even in a subdirectory, uses
them, and never a chat with a queued or dispatching turn or whose item has an open request; a copied
lane's request; a deleted lane counted by its last landing or raising its request; the audit context's
`pr-review` evidence), `src/spec_world.rs` (the audit request's implementer and candidates), `tests/work_outline_launch.rs` spec-audit dispatch (a `Claimed` record finished or replaced,
a started audit named with no auditor signed in) and `tests/agent_tools.rs`
`spec_loop_is_the_managers_explicit_start_and_never_starts_by_itself` (the tool end to end: role gate,
start, stop mid-stage, resume).
