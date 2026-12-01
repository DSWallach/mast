MergeQueue auto-landing wiring (item 6ad8c8b1): scope and failure matrix, step 1 (no code yet)

Base: origin/v0.3.0 = 94eb7f74a. Branch work/v030-mq-autoland. Written for independent review (Rev 7 E2 rule).
Rule, decided by David (RA b4d5874c, proposal item 1c601680 section 5), not re-opened here:

- The queue auto-lands ONLY to local `mast/int/<project>/<lead>` refs, and only after the Manager arms it.
- Promotion to origin/v0.3.0 and david-rolling stays a manual coordinator fast-forward. No code path may push or land to origin, v0.3.0 or david-rolling.

§5 of the proposal (mast-artifact:21d18c4b34893954473bc15d35ee1174) was read and this document follows it, including its eligibility list (1.1-1.7), the three-strikes disarm, and the Manager hand-off rule. `main` is excluded from auto-landing entirely.

## Facts at the base

- `MergeQueue::submit/tick/step/record_verdict/cancel_checked/recover_landed/landed*` exist and are tested (E2, `crates/engine/tests/merge_queue.rs`). Single-flight `tick`, `AlreadyLanded` and mid-landing recovery are implemented in the queue. What is open is the wiring that makes the engine call them.
- Nothing in production calls `set_completion_hook`, `submit`, `tick` or `record_verdict`; no `LandPlanResolver` is installed (docs/internal/merge-queue.md "Follow-ups").
- The queue itself never runs `git push`, `fetch` or touches `origin` (rg over `merge_queue/` finds none); it only moves a local ref with `git update-ref <ref> <new> <old>`.
- `normalize_target_ref` accepts `main` as well as `mast/int/<project>/<lead>`, and `tick` steps EVERY lane in the store. So today the queue guards are wider than the auto-land rule. The auto path needs its own, stricter guard (rows 4, 7 and 9).
- `completion_hook` runs `land_for_completion` on a blocking task. A bound replay returns the saved request and skips the resolver. `commit_automatic_land` already rechecks local authority, live worker assignment and generation, and the current Manager before an automatic insert.

## Scope (small slices, in order)

1. Arm store: a durable table `autoland_arm` in the queue's SQLite store, keyed by `(project_id, lead)` (the lane), holding the integration ref, the armer (Manager chat id) and `armed_at`, a monotonically increasing `arm_generation`, the Manager generation it was armed under, and a `strikes` counter (consecutive Failed, Rejected or Conflicted auto attempts on the lane, see 7c; three disarm it, a Landed resets it). Arm and disarm change it, and only the project's current Manager may. The arm is checked on every land step, not only at submit.
2. Land guard `auto_target_allowed(ref, project)`: true only for `refs/heads/mast/int/<project>/<lead>` that is armed. Never `main`, never a `v0.3.0` or `david-rolling` name, never a ref outside `refs/heads/mast/int/`. Used by the resolver, the tick driver and `try_land` for requests flagged `auto`.
2b. Land guards at `try_land` for `auto` requests (§5 eligibility): recorded build counts with selected > 0 (no zero-selection run); reviewer other than the implementer, cross-family or a same-family fallback with `fallbackReason` recorded AND Manager-accepted for that request; merge commit has 0 AI trailers (refused if any); tested SHA still the worker branch tip at submit; no open Required Action on the item; target not checked out, requeues < 5. The pre-land SHA is recorded on the request for manual rollback.
3. Real `LandPlanResolver` (`mast_autoland::Resolver`): maps a `CompletionEvent` to repo (the project's local repository), `base_ref`, `target_ref = refs/heads/mast/int/<project>/<lead>`, build command (checked against the existing approval rules), owner, routing (implementer harness/model/effort/pinned) and reviewer (`select_reviewer` over `signed_in_reviewers`). Returns `Ok(None)` when the lane is not armed.
4. Install `completion_hook(workspace, queue, resolver)` through `review_dispatch.set_completion_hook` at engine startup, only when an arm store exists. No arm, no plan, no land.
5. Tick driver: one engine task, single-flight, that stops when no lane is armed and restarts on arm; that calls `MergeQueue::tick` on `watch_landings` wake, on arm, on build completion and on a slow fallback interval. It runs `tick` on a blocking task and restricts stepping to armed lanes (new `tick_lanes(&allowed)` or a filter on `open_lanes`), so an unarmed lane is never advanced by the driver. The driver steps ONLY requests flagged `auto`, and only `commit_automatic_land` sets that flag (coordinator decision). An explicit, unflagged submit on an armed ref stays `Queued` and is never stepped automatically, so it cannot bypass the 2b guards. `step` takes the request's flag from the lane head and skips a head that is not `auto` when called by the driver.
6. `record_verdict` feed from `review_publish`: a published verdict for a land request's reviewer chat is passed to `record_verdict` with the reviewer provenance; `ReviewerProvenance::effort` from the resolved reviewer role config.
7. Landed reads: switch `agent_tools/queue_tools.rs` `work_queue_read` and `agent_tools/health.rs` to `work_queue_with_landed` (the UI stays out unless its landed facts exist; separate follow-up).
8. Docs: update docs/internal/merge-queue.md (remove the "nothing wired" text, document arm, guard, driver) and Worker MCP tool text only if a tool is added, kept inside the 4000-token catalog budget.

On a land, the Manager is notified (report to the Manager chat) so promotion can start. `force_cancel` of an auto request disarms its lane.

Also in scope: a lane is `(repository, target ref)`, so several requests may target the SAME `mast/int/<project>/<lead>` ref; the existing one-active-request-per-lane partial index serializes them (row 9).

Out of scope: any promotion to origin, v0.3.0 or david-rolling (manual coordinator fast-forward); the UI landed-state delivery; unarmed explicit `submit` behaviour (unchanged).

Arming surface (proposal, for the reviewer): one Manager-only agent tool `merge_queue_arm {project, lead, armed}`; a call from any chat that is not the project's current Manager is refused. If §5 names a different surface, use that.

## Failure matrix

Cases: R = replay of the same operation, S = engine restart, X = stale or missing ref, C = competing cancellation or concurrent change. Every outcome below is a test.

### 1. Arm and disarm
- R: arming an already armed lane with the same ref is a no-op returning the existing arm (same generation). Disarming an unarmed lane is a no-op and not an error. Same idempotency key replays the first result.
- S: the arm is committed to SQLite before the call returns. After restart the lane is still armed (or still disarmed); the driver reads the store, never memory. A restart mid-call leaves either the old state or the new one, never a half row.
- X: arm for an unknown project, a lead whose name fails `normalize_target_ref`, or a ref that is not `mast/int/<project>/<lead>`: refused with a typed reason, nothing stored. Arm when the integration branch does not exist yet is allowed (the first land creates it from `baseRef`, as today); arm for a Manager that is stale (not the current Manager, wrong generation) is refused and nothing is stored.
- Three strikes (list in 7c: Failed, ReviewRejected and Conflicted, auto attempts only): the third consecutive land on a lane disarms it in the same transaction as the terminal write; replaying that terminal event does not count twice (keyed by attempt id); a restart keeps the counter; a Landed in between resets it. Re-arm by the Manager clears it.
- C: arm racing disarm: both take the queue change lock; the later one wins and `arm_generation` increases, so a request submitted under the older generation is detected (row 4). Arm by a non-Manager is refused whatever else is happening.

### 2. Resolver: missing project, lead or ref
- R: resolving the same event twice gives the same plan or the same typed refusal; the resolver has no side effects (the hook replay skips it for a bound operation).
- S: resolver state is read from the store and the repository each time; nothing cached across a restart.
- X: unknown project, no lead for the item, lane not armed, repository path missing or unreadable, `baseRef` missing: no request is created, `Ok(None)` for "not armed", `Err(reason)` logged for the others; the hook never panics and never blocks the report. A missing integration ref is NOT an error (created from `baseRef` by the first land); a ref that existed and was deleted fails its pending requests as today. A resolved `target_ref` that fails the guard is `Err`, never a plan.
- C: lane disarmed between resolve and submit: submit rechecks the arm under the change lock and refuses (row 4). Item archived or worker reassigned meanwhile: `commit_automatic_land` refuses as it does now.

### 3. Hook firing twice
- R: the second event for the same item and SHA (dispatch operation id) returns the first request id and does not call the resolver again. One request exists. A replay after a terminal failure still returns the original, never a new attempt.
- S: restart between the first firing and the second: the binding is durable (`for_completion`), so the second still finds the original request. A restart before the first request was saved: the hook is not durable, the next completion report or an explicit submit creates it (same as today; documented, not a new gap).
- X: the second event names a different SHA for the same item: a new operation id, a new request; if the first is unfinished on the lane it queues behind it, never in parallel.
- C: two firings concurrent: serialized by the queue change lock and the queue-root lock; exactly one request. Cancellation of the first racing the second: the second returns the cancelled request (original attempt), not a new one.

### 4. Tick racing a disarm
- R: a tick after disarm that finds the lane unarmed makes no transition; repeating it changes nothing.
- S: a restart after disarm: the driver starts with the arm store, the lane is not stepped. Requests already queued stay queued, visible, and cancellable; nothing is lost.
- X: the arm row is missing (deleted, corrupt): treated as unarmed. Fail closed.
- C: the tick reads the arm under the change lock before every `step` and again before `update-ref`. Disarm commits before the step: no land, request shows "waiting: lane disarmed". Disarm commits after the `update-ref` compare-and-swap: that land completes and is recorded (a land past the ref update is never undone); the disarm only stops later ones. Single-flight tick means a second tick during the race returns at once. Test: hold the tick on a build wait, disarm, release; assert no ref move. Test: disarm after CAS; assert `Landed` and the ref moved once.

### 5. `record_verdict` replay
- R: the same `review_publish` verdict twice records once (same request, same reviewed SHA, same approved flag); a different verdict after a recorded one for the same request and reviewed SHA is rejected and logged, the first stands.
- S: verdict saved, engine dies before the request advances: restart applies the persisted verdict once; `try_land` sees the approval and lands; no second verdict row.
- X: verdict for an unknown request, a SHA that is neither the tested nor the current merge commit, or a request that already landed: refused with a logged reason, no other request is touched. Reviewer chat gone: provenance recorded at verdict time is kept. Effort is `None` when the role config has none, never guessed.
- C: verdict arriving after cancel: recorded as late, request stays Cancelled. Verdict arriving after disarm: recorded; the request waits, and lands only if the lane is armed again. A rejection racing a land past the CAS leaves the request Landed.

### 6. Land to a ref that moved
- R: after the retry the request lands once; a repeated tick after the land finds `Landed` and does nothing.
- S: engine restart after `update-ref` but before the store write: `recover_landed` finds the merge commit in the target and records `Landed`; exactly one merge commit (E2 row, now also exercised through the driver).
- X: the target tip moved between merge and CAS: `update-ref <ref> <new> <old>` fails, the request returns to `Queued` and is merged again on the new tip (bounded at 5 requeues, then Failed). A moved tip that already contains the tested SHA: Failed/Cancelled "already in the target", no second merge. A ref that was deleted: pending requests fail until restored (existing rule); the auto path never recreates a branch that has existed.
- C: cancellation racing the land: `cancel_checked` returns `AlreadyLanded` when the merge is already in the target and leaves the ref unchanged; otherwise Cancelled and the ref unchanged. A target checked out in a worktree is not moved (existing safety), the request waits.

### 7. Attempt to target a non-`mast/int` ref (must be refused)
- R: the same refused attempt returns the same refusal and stores nothing, however often repeated.
- S: nothing is stored, so a restart changes nothing.
- X: `main`, `refs/heads/main`, `v0.3.0`, `david-rolling`, `origin/*`, `refs/remotes/*`, `refs/tags/*`, `mast/int/<other-project>/<lead>`, `mast/int/<project>` (no lead), nested leads, names with `..`, a trailing `.lock`, a leading dash: all refused by `auto_target_allowed` (and by `normalize_target_ref` for anything outside main or mast/int). The refusal is enforced three times: at arm, in the resolver, and again in `try_land` for a request flagged `auto`, so a hand-built request cannot bypass it. A source-level test asserts the new autoland module and `merge_queue/` never invoke a push or fetch or name a remote branch. It is token-aware and uses an ALLOWLIST, not a denylist: it tokenizes the Rust source (strings and identifiers), then asserts every git subcommand string passed to the git helpers is in the allowed set (`merge-tree`, `merge`, `update-ref`, `rev-parse`, `rev-list`, `cat-file`, `commit`, `worktree`, `show-ref`, `for-each-ref`, `symbolic-ref`, `diff`, `log`, `merge-base`, plus whatever the existing code already uses, listed in the test) and that every ref-name literal matches `refs/heads/mast/int/` or `refs/mast/merge-queue/` or `main`. Identifiers such as `completion_origin` and words such as "original" are not ref or subcommand tokens, so they cannot trip it. A new subcommand or ref literal fails the test until a reviewer adds it to the allowlist.
- C: a ref name changed by a concurrent arm cannot widen the target: the ref is stored on the request at submit and compared with the arm's ref at land time; a mismatch is refused.
- Explicit un-armed `submit` to `main` (Decision 2, decided by the coordinator): stays possible as today. Test: an explicit submit to `main` is accepted and a driver tick leaves it `Queued` (no step, no ref move, no outcome). Replay of that submit returns the same request; restart keeps it `Queued`; cancel works as today.
- Unflagged requests on an ARMED `mast/int` ref (coordinator decision): an explicit submit with no `auto` flag is accepted and stays `Queued`. Test: arm the lane, submit explicitly, tick: still `Queued`, no merge, ref unchanged; the 2b guards are not skipped because the driver never steps it. Replay returns the same request; restart keeps it `Queued`; after disarm and re-arm still `Queued`; cancel withdraws it. A hand-edited flag cannot be set by `submit` (only `commit_automatic_land` writes it).

### 7b. Land guards (§5 eligibility) and rollback record
- R: re-evaluating the guards on a replayed tick gives the same refusal; the pre-land SHA is written once with the request and never overwritten.
- S: the pre-land SHA is saved with the request BEFORE `update-ref`, so a crash after the CAS still has it for rollback; recovery marks Landed from the target tip.
- X: zero selected tests, missing counts, same-family reviewer without a recorded and Manager-accepted fallback, any AI trailer in the merge commit, tested SHA no longer the worker branch tip, an open Required Action on the item: each refuses the land with a named reason; the request waits or fails per the existing state rules, never lands.
- C: a Required Action opened or a fallback acceptance withdrawn between verdict and CAS is checked again immediately before `update-ref`; the later fact wins. A Manager notification that fails does not undo the land.

### 7c. Merge-tree must be clean (§5 guard 1.3) and three-strikes accounting
- Rule: a `Conflicted` result (from `submit`, or from `prepare`/`merge_candidate`) counts as ONE strike toward the three-strikes disarm, and the request ends `Conflicted` (coordinator default). `Failed` and `ReviewRejected` count as one strike each, for auto attempts only: a Conflicted, Failed or Rejected UNFLAGGED explicit submit never counts (coordinator decision, test: conflicted explicit submit on an armed ref leaves `strikes` unchanged); `Cancelled`, `Infra` and a requeue after a moved target count as none. A `Landed` resets the counter.
- R: replaying the conflicted terminal event (same attempt id) counts once, not twice; an explicit re-submit of the same conflicted commit is a new attempt and counts again if it conflicts again.
- S: the counter lives in the arm row and is updated in the same transaction as the terminal write, so a restart between them cannot lose or double a strike.
- X: merge-tree reports conflicts: no merge commit, no build, no ref change, reason names the paths. Merge-tree cannot run (repo unreadable): `Infra(Git)`, not a conflict, no strike.
- Starvation (reviewer note b): a non-auto request at the head of a lane must not starve the auto requests behind it. The driver picks the OLDEST auto request in the lane, not the lane head. Test: lane with an unflagged queued head and an auto request behind it; a tick advances the auto one, the unflagged one stays `Queued`.
- C: a conflict found while the target moves is re-evaluated on the new tip (requeue), not counted until it ends `Conflicted`. The third strike disarms the lane while other queued auto requests stay `Queued`, visible, and cancellable. A cancel racing the conflict result yields one terminal outcome and at most one strike.

### 7d. Manager land notice
- Positive test: on `Landed` of an auto request the Manager chat receives exactly one notice naming the item, target ref, landed SHA and pre-land SHA.
- R: a replayed Landed event (recovery after restart, a repeated tick) sends no second notice (keyed by attempt id).
- S: the notice is not durable (like the terminal result); on restart the recovery path re-sends only if no notice marker is stored for the attempt, so at most one is delivered.
- X: Manager chat gone or handed off: the notice goes to the current Manager; if none, it is logged and the land stands.
- C: a failed notice never undoes or delays the land.

### 9. Concurrent requests onto the same `mast/int` ref
- Setup: two requests A and B for the same project and lead, so the same lane `(repo, refs/heads/mast/int/<project>/<lead>)`.
- R: submitting A or B again returns the existing request, never a third.
- S: restart with A `Building` and B `Queued`: A resumes, B waits; B is never prepared until A is terminal or requeued.
- X: A lands and moves the tip: B is merged on the new tip (its merge-tree and build are redone), never on the stale one. A fails: B becomes the lane head on the next tick.
- C: single-flight: the partial unique index allows one `building`/`awaiting_review` request per lane, and the driver takes one step per lane at a time, so A and B never both build or land. CAS-failure requeue: if the tip moves between A's merge and `update-ref` (for example by an explicit land), A fails the CAS, returns to `Queued`, is requeued (max 5), and B does not jump ahead. Test: two requests, one ref, A's CAS forced to fail by moving the tip; assert one landing at a time, A requeued, ref moved once per landing, B lands after A.

### 8. Engine restart while armed
- R: restarting twice in a row gives the same result: arm intact, no duplicate driver task, no duplicate hook.
- S: on start the engine opens the store, runs pin-intent recovery (existing), recovers any landing found after a mid-land crash, installs the hook, then starts the driver. Unfinished requests continue from their persisted state. A request that was `Building` with a build job re-adopts the job (existing `adopt_job`).
- `force_cancel` of an auto request (lane unverifiable) disarms the lane in the same change; replay is a no-op.
- X: the arm store unreadable or schema newer than known: the hook is NOT installed and the driver does not start; one logged error, nothing lands. Fail closed. Manager hand-off (§5): an arm recorded under an older Manager generation is NOT honoured until the successor confirms it; until then the lane reads unarmed and queued requests wait, visibly. After a restart the same check runs, so a hand-off that happened while the engine was down is still caught.
- C: a tick starting while the restart-time recovery runs: single-flight plus the queue-root lock serialize them; recovery runs first. Disarm during startup: applied before the first tick reads the store.

## Decisions to raise

1. Not David's: arming surface name and shape (`merge_queue_arm` tool). Defaults above unless §5 says otherwise.
2. DECIDED by the coordinator: explicit un-armed submits to `main` stay possible as today (`normalize_target_ref` unchanged); §5 keeps `main` out of auto-landing, and the driver never steps an unflagged request. Tests in row 7.
3. Not David's: automatic disarm when the integration branch is deleted or its lead leaves; proposed: no automatic disarm, requests fail with a clear reason.
