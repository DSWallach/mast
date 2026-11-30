# W5-T12a expected outcomes (Rev 7 §9.9 E2)

The outcomes the per-role model defaults, review dispatch and hand-off role changes promise, for re-review against the changed paths.

## Replay

- A hand-off successor inherits its predecessor's recorded harness, model, effort and window. It doesn't resolve the role defaults again, even after they changed.
- A launch retried under the same operation id reuses the config its first attempt stored (harness, model, effort, context window), even if a role default changed in between. It never resolves again.
- A review retried under the same `(item, commit)` operation keeps the launch config and `RecordedReviewer` its first attempt chose, through a blocked attempt and a changed or cleared Reviewer default. A review that already claimed its inputs replays exactly those inputs.
- A `hand_off_orchestrator` retry names the launch role its first attempt recorded (`handOffLaunchRole:<op>:coordinator|standing`). This holds even after the successor became a Manager or handed off again. An operation an older build claimed keeps no launch role.
- `setRoleModelDefault` with an operation id it has already applied changes nothing. Clearing a role on a Space with no settings row writes nothing.

## Restart

- Role defaults live in the synced registry (`modelDefault:<role>` cells and the legacy fields), so a restart resolves the same values.
- Review dispatch records, including `launch` and `reviewer`, live in `review-dispatches.json`. After a restart, a Claimed or Blocked record with a launch replays that launch, and a Started record answers with its chat.
- A hand-off's recorded launch role is a ledger key and survives a restart.

## Stale or missing ref

- A role default naming a harness this host doesn't offer, or whose CLI isn't installed, isn't applied. The launch runs on the host default harness and the reply carries a note.
- An effort the harness lacks is lowered to the nearest one it offers, or dropped, with a note. A window only reaches Codex.
- A role this build doesn't know survives a round trip unchanged. `LaunchRole::Unknown` falls back to Worker for a parented launch.
- A review whose Manager changed, or whose Manager or worker is archived or on another device, is recorded as Blocked with its launch and reviewer kept, and starts nothing. A worker without a stored config gets no reviewer choice, and the launch resolves the Reviewer default itself.

## Competing cancellation

- A Reviewer launch that quota would move to another harness is refused with `LimitExceeded` instead. Nothing is created, and the same operation later starts on the recorded reviewer.
- A blocked claim that resumes is set back to Claimed before its launch runs. A reviewer whose launch failed after queuing its first turn is still recognised as a reviewer, so its own completion dispatches nothing.
- A report that overlaps a running review launch, such as the worker reporting again after it was archived, writes nothing and answers that the review is already starting. The running launch keeps the record.
- The recursion guard recognises a reviewer chat from any record that holds its launch, whatever state a later report left that record in.
- A refused `setRoleModelDefault` (agent or system actor, an invalid model id, an unlisted window, Assistant off the Space root) changes nothing and records no operation id.
