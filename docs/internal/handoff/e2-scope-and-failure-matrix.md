Batch E2 (04372f71): scope and failure matrix, step 1 (no code yet)

Base: origin/v0.3.0 = 6ef90a91a. Branch work/v030-e2. Written for independent review (Rev 7 E2).

## Landed check against 6ef90a91a

- W3-T5b: LANDED. merge_queue/{mod,completion,terminal}.rs, `TerminalSink`, `LandPlanResolver` trait, `record_verdict`, `work_queue_with_landed` exist. Only the wiring listed below is open (docs/internal/merge-queue.md "Follow-ups").
- W5-T12a: LANDED (1dd07716a, 781a7e738, 99c5c9f11, plus later review-launch commits; proto model_defaults.rs present). The ordering constraint is met, so the reviewer-role/effort piece is IN scope.
- A2 stamping: PARTIAL. `scripts/build-revision.sh` exists and is used by run-macos-dev.sh and package-macos.sh; engine/build.rs and apps/mast/build.rs read the env var. Gaps: (1) the script emits the full 40-char HEAD, not `--short=12`; apps/mast/build.rs requires exactly 40 hex chars to derive MAST_BUILD_SHA, so shortening needs that coupled change; (2) no stamping in remote-cargo.sh installs, scripts/dev-demo.sh, e2e-smoke.sh, install-linux-app.sh / installed-profile builds; (3) no "release build never reports unknown" test. be4fca429 is not an ancestor of the base (the stamping that did land arrived under another SHA).
- E1 (remote-cargo receipts + preflight): OPEN. remote-cargo.sh has pid/start/owner/exit files and --admit, but no selected-test-count preflight and no start/completion receipt file.
- 9c0dfbf3 cancel queued builds on archive: OPEN. `BuildJobs::cancel` exists, nothing calls it from chat archive.
- f15d6571 quota replay: reservation/estimate persistence landed (429246e1d, 938d73fe9, 84f1b6fba). Open part is only the replay-after-successful-enqueue acceptance (same op id: no second reservation, enqueue or provider start).
- 7a32ee83 / 3957f429 (W5-T1 deferrals): I could not find their definitions in the repo or release dir (only "W5-T1 deferrals" in open-item-map.md). Need the coordinator to supply the text, or they get a documented disposition only.

## Scope (proposed, small slices)

1. Merge-queue wiring: real `LandPlanResolver` (repo/target branch, build command vs approval rules, implementer model+effort+pinned flag, reviewer via `select_reviewer`), install `completion_hook`, engine-task tick driver for `MergeQueue::tick`.
2. `record_verdict` fed from `review_publish`; `ReviewerProvenance::effort` from the resolved reviewer role config; `ReviewDispatcher::dispatch` applies `ReviewerChoice::config`. One reviewer-role mechanism only, shared with the T12a resolver.
3. Landed-state reads. Engine `work_queue.rs:513` already uses `work_queue_with_landed`. Still on the plain `work_queue`: `agent_tools/queue_tools.rs:146` (work_queue_read), `agent_tools/health.rs:125`, and, to be checked separately, the UI (`ui/src/shell/team_ui/queue.rs:117`, `ui/src/work_outline/details_panel.rs:1298`). Switch those; for the UI, confirm it has the landing facts it needs before changing it.
4. 9c0dfbf3: ordinary archive of a job's owner chat cancels its Queued/AwaitingApproval jobs; the hand-off successor exception is preserved.
5. f15d6571: replay-after-enqueue test and fix if it fails (cite 6131df45 for the unfinished first submit).
6. A2: finish stamping (`--short=12`, `-dirty`), cover dev-demo, e2e-smoke, installed-profile builds, remote Cargo installs; a test that a release/package build never yields `unknown`.
7. E1: preflight (list selection and count; refuse zero or mismatch) and start/completion receipts in remote-cargo.sh.
8. 7a32ee83 / 3957f429: carried as a follow-up, not scoped (see Additions).

## Status after implementation (coordinator decisions)

- Items 1 and 2 (real `LandPlanResolver`, `completion_hook` install, tick driver, `record_verdict` feed, reviewer effort/config): DEFERRED, nothing wired to land. They need product policy (per-project repo and target branch source, build-command approval rule, whether auto-land is on). No production code calls `MergeQueue::submit`, `tick` or `ReviewDispatcher::set_completion_hook` (checked with rg), so no path can trigger a land. Rows A and B stay as the acceptance for that follow-up; the queue-level rows (replay, restart mid-landing, single-flight tick, cancel-too-late) are implemented and tested in `crates/engine/tests/merge_queue.rs`.
- Item 6 deviation from Rev 7: `scripts/build-revision.sh` keeps the full 40-hex HEAD (plus `-dirty`), not `--short=12`, because `scripts/ui-flow.py` and `apps/mast/build.rs` require 40 hex. Any short form shown to a user is derived at the display site.

## Failure matrix (durable state changes)

Cases: R = replay of the same operation id/event; S = engine restart mid-operation; X = stale or missing ref (chat, job, request, SHA, branch, project, snapshot); C = competing cancellation.

### A. completion hook and queue submit (items 1, 2)
- R: the same terminal completion event delivered twice yields one queue request (keyed by item, SHA, lane); the second is a no-op that returns the first request id.
- S: restart after submit but before tick resumes from the persisted request; no second submit, no lost request. A tick interrupted mid-transition re-enters the same state, never skips one.
- X: resolver finds the project, item, implementer chat or branch missing or archived: no request is created, a typed "unresolvable" outcome is recorded with the reason, the hook never panics and never blocks the sink. A SHA that is no longer on the branch tip at submit time is refused as stale, not silently rebased.
- C: item cancelled or archived while a request is queued: the request ends Cancelled, any queued build is cancelled, evidence is kept. A land already past the merge step is not undone. Observable state: the request is `Landed` (or the target tip contains its SHA) and the cancel call returns a typed `AlreadyLanded` outcome without changing the request or the ref. Test: advance a request to merged, call cancel, assert state `Landed`, target tip unchanged, the outcome is `AlreadyLanded`, and a replayed cancel returns the same outcome.
- S (mid-landing): engine restarts after the merge but before the state is saved. On restart the request is still `AwaitingReview`/`Building` with a recorded merge attempt; recovery checks that the target tip contains the request SHA, marks it `Landed`, and never merges again. If the tip does not contain it, the merge is retried once. Test: kill between merge and save, restart, assert exactly one merge commit.
- Overlapping or duplicate ticks: `MergeQueue::tick` is single-flight (a second call while one runs returns immediately with no outcomes, or waits on the same guard); the tick driver never starts a second tick before the first returns. Test: two concurrent ticks produce one transition and one merge.

### B. record_verdict / reviewer provenance (item 2)
- R: the same `review_publish` verdict twice records once; a different verdict for the same review id after a recorded one is rejected and logged.
- S: verdict published, engine dies before the request advances: on restart the persisted verdict is applied once.
- X: verdict for an unknown request or a request whose SHA moved: ignored with a logged reason; never advances a different request. A reviewer chat that is gone keeps its recorded provenance (model, effort).
- C: verdict arrives after the request was cancelled: recorded as late, request stays Cancelled. Effort `None` is written when the role config has none, never guessed.

### C. work_queue_with_landed in UI, read tool, health (item 3)
- R/S: read-only; two reads of the same snapshot give identical output; a store error reads as not landed for that pass and is logged (existing rule).
- X: archived item never counts as landed; another project's branch does not count.
- C: a landing racing a read is seen on the next read or the `watch_landings` wake, never half-applied.

### D. archive cancels builds (item 4, 9c0dfbf3)
- R: archiving an already-archived chat cancels nothing further and does not error.
- S: restart after archive but before cancel completes: recovery or startup sweep cancels any Queued/AwaitingApproval job whose owner is archived; Running jobs reach `cancelled` through the existing stop path (stop_reason "cancel", reaper retry).
- X: job id already finished or missing: skip with no error. Owner chat missing: treat as archived.
- C: archive vs a user/waiter cancel on the same job: `cancel_from` already re-reads, so the job ends Cancelled once. Archive vs job start: a job that started meanwhile is stopped, not left running. Hand-off: the successor chat takes over as owner before the old chat is archived, so its jobs survive. A job shared with another waiting chat only detaches the archived chat, the owner included (`detach_waiter` has no owner exception); the job is cancelled only when no waiter is left, so archiving the owner of a coalesced job never cancels it for the others. Archive paths: `archive_chat`, the UI archive RPCs, the automatic worker archive (`auto_archive_workers`) and the startup sweep, which runs on its own thread after open so a build host that is slow to answer cannot block engine start. A merge-queue build job is cancelled with the queue request failing as Cancelled (Decision 2 adopted the owner-chat ownership rule).

### E. quota replay (item 5, f15d6571)
- R: same operation id after a successful enqueue: no extra reservation, no second enqueue, no provider start; returns the first outcome.
- S: restart between reservation and enqueue is 6131df45's case (fresh admission with a redacted attempt receipt); restart after enqueue is this item's replay case.
- X: operation id with a reservation whose chat or window is gone: released, not leaked; replay returns the recorded outcome.
- C: replay racing a cancel of the turn: one terminal outcome; the reservation is released exactly once.

Disposition (implementation): already covered. `replayed_create_is_free_but_a_new_turn_in_the_same_chat_requires_admission` (quota_probes/entry_point_tests.rs) replays the same operation after a successful enqueue and asserts the same chat, message and command ids, one provider start and an unchanged `reservations_issued`; `submission_replay_is_free_and_a_new_attempt_on_the_same_chat_is_gated` (quota_admission.rs) covers the restart replay. No new code.

### F. build stamping (item 6)
- Entry points: `package-macos.sh` and `check-installed-clean.sh` refuse an unknown revision; `install-linux-app.sh` installs a prebuilt binary, so it prints the stamped build command instead. Follow-up (not done): `test-build-revision.sh` checks the entry points by grep, not by running them, because each one starts a full Cargo build; a behavioral check needs a stub `cargo` on PATH per script.
- R: stamping is pure derivation from the checkout; repeated runs give the same value for the same tree.
- S/X: not a git checkout, or git fails: value is `unknown` in dev builds and a hard failure in release packaging and installs ("a release build never reports unknown"). Dirty tree appends `-dirty`; untracked files are excluded, as now.
- C: Cargo cache shared across worktrees: build.rs reruns on env change (already `rerun-if-env-changed`); a build with no env set must not reuse another checkout's value.

### G. remote-cargo receipts and preflight (item 7)
- Atomic writes: every receipt is written to a temp file and renamed into place, so a reader never sees a partial receipt; a crash leaves either no receipt or a complete one. Test: kill the writer mid-write and read.
- Hand-off, exactly once: each completion receipt carries a durable consumed marker keyed by job name (written by the owner that processes it, with a rename). A successor coordinator after a hand-off processes only unconsumed receipts, so each completion is delivered once, none is missed, and a replay or a double wake finds the marker and does nothing. Test: two parallel jobs on different slots complete while ownership hands off; the successor consumes each exactly once, with distinct PIDs, targets and counts, and misses no failure.
- R: a second `start` with the same name is refused (existing "name in use"); receipt is written once per start, completion receipt once per exit.
- S: runner or host restart mid-job: the start receipt exists, no completion receipt, the job reads lost via the pid and start-time check; the completion receipt is written at reap with exit "lost", never invented.
- X: selection command fails or lists zero: refuse the start with the reason; a count differing from the declared selection refuses. Missing target dir or slot is refused before any receipt.
- C: two parallel jobs on different slots write separate receipt files keyed by name; `kill`/`stop` racing normal exit writes one completion receipt. Every writer (the runner, the stop path's KILL branch with exit 137, the lost-job reap) creates `.done` once with `ln`, so the first one wins and a later writer changes nothing. Tested with two stops racing to kill a job that ignores TERM.
- Selection: `select --checkout` counts under the slot lock after the checkout, and refuses to move a busy slot; without `--checkout` it still takes the lock and counts the tree as it is.
- The start receipt's `target` is the slot env's CARGO_TARGET_DIR (or the slot default), on admit and non-admit starts alike.

## Decisions to raise (none are David's unless noted)

1. W5-T1 deferrals 7a32ee83/3957f429: carried as a follow-up, not scoped (Rev 7 W5-T1 text and open-item-map.md:49 give no concrete deferred work). Not David's.
2. Who owns queue build jobs (docs/internal/merge-queue.md) when the owner chat is archived: proposal is the request's owner chat, archive cancels and fails the land with a clear reason. Adopted by the coordinator (nothing goes to David).
3. Short vs full revision: Rev 7 says `--short=12`, existing code uses the full 40 chars and apps/mast/build.rs needs the full SHA. Proposal: keep the full SHA internally, stamp 12 chars in the usage revision only. Not David's.
4. Owner-label follow-up: resolved, no change (section H).

## Additions after coordinator answers

- Items 7a32ee83 / 3957f429: `git log --grep W5-T1` and the d6d05dcc3 body hold no deferral notes. Unresolvable from the MacBook, carried as a follow-up, not blocking.
- Item 9, owner labels: REMOVED from E2 by coordinator decision. `remote-cargo.sh:138` refuses `laptop` on purpose and the MacBook is the only owner of slots a-f; release/aux is a property of the slot, not an owner label, so there is nothing to rename and no old labels to stay compatible with. `laptop` is not re-accepted.

### H. owner labels: resolved by the takeover; no change
No scope, no tests, no matrix rows.
