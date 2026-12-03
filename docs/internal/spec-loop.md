# Spec loop driver

How a project's spec goes from `S0` to one "Ready to merge" hand-off, who starts it,
and what the engine saves so any Manager can resume it. Design: plan v3 section 7.2.

## Parts

| Part | File | Does |
| --- | --- | --- |
| State machine | `crates/engine/src/spec_orchestrator.rs` | `SpecOrchestrator`: stages `S0`-`S7`, gates, the three-loop remediation counter. Owns order and policy. |
| Driver | `crates/engine/src/spec_loop_driver.rs` | `SpecLoopDriver`: one background task per project, start, stop, status, one-line stop notice. |
| World | `crates/engine/src/spec_world.rs` | `RealSpecWorld`: maps each stage effect onto the engine through three ports. |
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
| `S4` lead merge | merge Lead subtrees | `ProjectPort::merge_leads` |
| `S5` integrate | integrated commit, doc re-sync | `ProjectPort::integrate`; doc debt read from the ledger |
| `S6` spec audit | independent auditor, verdict | `SpecAuditPort`, owned by Lead-Audit (below) |
| `S7` closeout | archive chats, prune worktrees, hand-off | `ProjectPort::closeout`, `closeout_guard`, `raise_ready_to_merge` |

Doc debt hard-blocks `S6` and `S7` (see `docs/internal/living-docs.md`, "Doc debt gate").

**Not wired yet.** `OutlineProject` answers `S3` from the work outline. `merge_leads`, `integrate`,
`worktrees`, `closeout`, `raise_required_action` and `raise_ready_to_merge` return an error that says
so; the loop blocks at that stage with the reason, never guesses. Until each has an engine
implementation the Manager does it and records it, then starts the loop again. The audit port is
`UnwiredAudit` (answers "no independent auditor") until the production port is wired with the
report source (ticket 525247f0), so `S6` blocks and never passes. The Manager is not woken on a stop;
it polls `status`.

## S6 interface

The driver calls only `SpecWorld::audit`; `RealSpecWorld::audit` forwards to
`SpecAuditPort::audit(request) -> AuditResult`. `Pending` keeps `S6` (above).

Each auditor is one dispatch record keyed by the integrated commit, the shard and a hash of the
shard's requirements (`AuditShard::sha_key`), for a single auditor too, so a changed requirement set
at the same commit starts a new audit. A record left `Claimed` (a crash, or a launch that failed
before it recorded its chat) is finished with its recorded launch inputs on the next call, never
overwritten with fresh ones; a call that overlaps a launch in flight starts nothing. Lead-Audit implements
the port: dispatch through `review_dispatch::dispatch_spec_audit`, the verdict, and the mapping of
"no auditor from another family" to `NoIndependentAuditor`. The remediation counter and the
hand-back of gaps to `S3` stay in `SpecOrchestrator::audit`.

## Tests

`crates/engine/tests/spec_orchestrator.rs` (state machine and driver: no start without a call, one
task per project, stop between stages, halted row refused, resume, a pending audit kept at `S6` and
asked again, a stop waking that wait, a start or a stop racing the end of a stage) and `tests/agent_tools.rs`
`spec_loop_is_the_managers_explicit_start_and_never_starts_by_itself` (the tool end to end: role gate,
start, stop mid-stage, resume).
