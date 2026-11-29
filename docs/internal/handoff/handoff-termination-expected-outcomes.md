# Hand-off termination: expected outcomes

Release: v0.3.0. Requirement: Rev 7 section 9.7. Work item 544dde15.
Observed case: friction e020a30c. Chat af8f0de1 was handed off (by its
coordinator, through `sourceChat`) to 752e7037 and archived, but its turn stayed
"working" and kept editing the successor's worktree.

This note is written before any code. Each outcome names the test that proves
it. The tests live in `crates/engine/tests/work_outline_launch.rs` (which has
the rig, the mock harness and the hand-off helpers) unless a different file is
named. A test may run extra cases inside its body; the name listed is the one
the coordinator filters on.

Implementation limits, stated so nothing is claimed that was not run: the mock
harness neither starts a real child process nor ignores cancel, so the two
extra cases in outcome 1 (a real child gone, a harness that ignores cancel)
are not covered; the interrupt itself is the one a user's Stop already uses.
The in-flight window of outcome 2 is not deterministic, so that test checks the
two sides of the commit (a call before it succeeds, every call after it is
refused) and the re-parenting of a late child. The credit-limit half of the
non-terminal test relies on its archive choice being false, which writes no
marker; it is not driven through `create_credit_successor`. Outcome 7 checks
the committed hand-off, the ended turn and the forwarded queue, not a count of
`Done` entries.

## Why the predecessor can still act today

1. A hand-off that archives its source does so in a registry batch (the
   completion batch, or a standing-role rotation). Nothing interrupts the
   source's running turn, so its harness process keeps its native tools (edit,
   shell) and keeps running.
2. A chat with no standing role that hands itself off with the
   `hand_off_orchestrator` tool is not archived at all: the agent origin
   (`HandOffOrigin::Agent`, `rpc.rs`) only rotates a standing role, and the
   tool text says "Your chat remains active". It carries on as a second owner.
3. Agent tool grants (`AgentTools::context`, `agent_tools.rs`) check that the
   chat exists and is in the Space. They never look at hand-off state, so an
   archived predecessor still calls every Mast tool and still writes. `context`
   is also behind `authenticate` and `call_context`, so it is the one place
   every call is checked.
4. Three paths un-archive a chat and run it: run dispatch (`dispatch_locked`,
   `sessions.rs`), `unarchive_on_send` and `restore_final_archived_worker`
   (`doc_host.rs`). A message to the predecessor revives it.
5. Crash recovery (`recover_stale`) re-dispatches stale sessions from the
   journal, and a graceful-restart or interrupted-run marker resumes a run.
6. Queue forwarding to the successor only applies to standing-role
   predecessors, so a plain chat's queued messages run on the predecessor.

## Terms

Which hand-offs are covered:

| Hand-off | Archives source today | After this change |
| --- | --- | --- |
| Dialog, archive chosen | yes | terminal |
| Dialog, archive declined | no | turn ended once, chat stays usable |
| `hand_off_orchestrator`, standing-role chat | yes (rotation) | terminal |
| `hand_off_orchestrator`, own chat with no role | no | terminal (decision, see below) |
| `hand_off_orchestrator` with `sourceChat` | yes | terminal, source only |
| Automatic context hand-off | yes | terminal |
| Credit-limit hand-off | no, the chat may run again | unchanged, nothing here applies |

Decision: a self hand-off of a chat with no role becomes terminal. Rev 7
section 9.7 says the predecessor's turn ends after an explicit hand-off, and
leaving the caller active is the same defect as the observed case. The tool
text changes from "Your chat remains active" to say the chat is archived and
its turn ends once the successor starts. This is flagged to the coordinator in
the report.

- **Commit point.** The registry batch that completes the hand-off is saved to
  disk. That is `complete_user_chat_hand_off` for a user, delegated or
  automatic hand-off, `rotate_standing_role` for a standing role rotated by the
  agent origin, and a new batch for the agent origin on a chat with no role
  (archive plus marker, one batch, replay-safe). This is "takeover".
- **Handed off marker.** `handedOffTo: <successor id>` on the predecessor's own
  chat row, written in the commit batch of a terminal hand-off. A standing
  predecessor's `standingRoleSuccessor` counts as the same marker. The proof
  lives on the predecessor, so a missing successor row cannot bring it back to
  life.
- **Superseded.** A chat carrying the marker. The check reads only the marker.
  It must not use `handed_off_to` or `hand_off_successor`, which also match a
  credit-limit hand-off. The marker is permanent: a user's explicit Unarchive
  changes visibility only and clears nothing. Someone who wants to continue the
  work starts a new chat. Nothing in this change removes a marker.
- **Termination.** Ending the source chat's run (the same interrupt a user Stop
  uses), then moving any children left under it to the successor
  (`repair_stale_parent_chats`). It targets the hand-off source only, never a
  delegated caller. It is issued after every other post-commit step (queue
  forward, role transfer, model-fit capture, the successor's first turn) and
  runs detached from the request that caused it. A self hand-off's own tool
  call is the predecessor's in-flight call, and ending the run drops that
  connection, so termination must neither wait on the reply nor run before the
  rest has finished. The reply to the hand-off call is returned first.

The linearization point for tool calls is the commit point. A call whose
superseded check ran before the commit is the predecessor's own earlier work
and may finish. A call whose check runs after the commit is refused.

## Rules that hold in every outcome

- A superseded chat makes no Mast tool call that succeeds. `AgentTools::context`
  refuses every call, read or write, with `forbidden` and a message naming the
  successor (or saying it is unavailable). The one exception is a replay of the
  same `hand_off_orchestrator` operation (outcome 4).
- A superseded chat never gets a running turn again. The single check lives in
  `dispatch_locked` and covers every run start. `unarchive_on_send`,
  `restore_final_archived_worker`, `resume_interrupted` and `recover_stale`
  also skip it, so none of them revives or resumes it.
- Nothing the user typed is lost: queued messages move to the successor.
- The hand-off itself never fails or rolls back because the predecessor's turn
  was hard to stop.
- A hand-off that archives nothing (credit-limit, or a dialog hand-off with
  archive declined) never refuses tool calls or blocks a later run on its
  source. The dialog case still has its running turn ended once.

## Outcomes

### 1. Explicit hand-off during an active turn

The predecessor is mid-turn (streaming, or running a native tool) when its
hand-off commits.

Expected: after the commit the predecessor's run is interrupted and settles as
`Done { interrupted }` with its streaming entry stamped `aborted`. Its status
leaves "working" and stays idle. Its harness process and any native tool child
process are torn down. No graceful-restart or interrupted-run marker is left
that could resume it. The successor's first turn starts whether or not the
predecessor stops promptly. A predecessor that is idle at the commit point
needs no interruption.

Test: `explicit_hand_off_ends_the_predecessors_running_turn`. It uses a fake
harness that starts a real child process and asserts the child is gone. A second
case in the body uses a fake harness that ignores cancel, and asserts the
hand-off reply returns and the successor's first turn starts without waiting
for the interrupt's settle wait (about 5 seconds).

### 2. A tool call already in flight

A Mast tool call from the predecessor is running at the commit point.

Expected: a call that passed the check before the commit may finish. The run it
belongs to is cancelled, so its result is not delivered and the predecessor
cannot chain a follow-up call. A call that reaches the check after the commit is
refused and writes nothing. A blocking call (`wait_for_turn`, `send_message`
with `wait`) returns an error to the cancelled caller once its run is
cancelled, and any `send_message` not admitted before the commit is never
delivered. A child launched by a call admitted before the commit (for example
`create_chat`) can exist under the predecessor after the commit; termination
moves it to the successor, so the successor owns every worker.

Test: `a_call_admitted_before_the_commit_finishes_and_one_after_is_refused`.
It also asserts the late child is re-parented to the successor.

### 3. Queued messages for the predecessor

Messages are queued on the predecessor at the commit point, or arrive after it
(a late sync from another device, a send that raced the hand-off).

Expected: every user row moves to the successor with its id kept, once, written
on the successor before it is removed from the predecessor, for a standing-role
predecessor and for any other terminal one. A row held behind an open edit or
review stays on the predecessor and the successor gets one notice. Mast's own
rows (status nudges, wakes) are not forwarded. A send addressed to the
predecessor after the commit is delivered to the successor and does not
un-archive or run the predecessor. A client retry of that send finds the same
row on the successor.

Test: `queued_and_late_messages_for_a_superseded_chat_go_to_the_successor`.

### 4. Replay of the hand-off command

The predecessor's agent (or the dialog) repeats `hand_off_orchestrator` with the
same operation id, before or after the commit, including after a lost reply.

Expected: the replay passes the superseded check only when its operation id
derives the recorded successor. It returns that successor and creates no second
chat, no second first turn and no second set of moved workers. It re-asserts
termination, so a hand-off that committed but never ended the turn is finished
by the replay. The existing "an archived chat cannot hand off orchestration"
check in `prepare_orchestrator_successor` gets the same exception, so a replay
of a role-less chat's own hand-off is not refused there. A different operation
id from a superseded chat is refused. A replay for a hand-off that never
committed completes it.

Test: `replaying_a_hand_off_returns_the_same_successor_and_still_ends_the_predecessor`.

### 5. Engine restart between hand-off and takeover

The engine stops while a hand-off is pending, or after the commit and before the
predecessor's turn was ended.

Expected, before the commit: nothing changes about how a pending hand-off is
recovered. With proof (a host reply or a synced completion) the existing
recovery completes it and the commit rules apply. Without proof it is dropped
and the predecessor carries on untouched: no marker, still able to run. After
the commit: startup finds every superseded chat, skips it in `recover_stale`
and in graceful-restart and interrupted-run recovery, clears those markers, and
settles a stale journal with one `Done { interrupted }`. It ends any run the
chat still has, moves leftover children to the successor and re-runs the queue
forward. The successor's first turn still starts. Doing this twice changes
nothing.

Test: `restart_around_the_commit_point_never_resumes_the_predecessor`. It
asserts both halves: restart without proof leaves the predecessor running, and
restart after the commit does not resume it.

### 6. Stale or missing successor reference

The marker names a successor whose chat row is not there (deleted, not yet
synced, or on a chain that cannot be walked).

Expected: it fails closed. The predecessor stays superseded, so it is refused
and never revived, and nothing clears the marker. Its queued rows stay queued
and visible (the existing retry path) and are forwarded once the successor row
appears. The refusal message says the successor is unavailable. Nothing is
dropped, nothing runs on the predecessor and no step panics. A hand-off whose
successor was never created has no marker and terminates nothing.

Test: `a_missing_successor_keeps_the_predecessor_terminated_and_its_queue_intact`.

### 7. Competing cancellation

The user presses Stop while the hand-off is ending the turn, or just before the
commit.

Expected: both stops use the same interrupt. The transcript gets exactly one
terminal `Done { interrupted }`, and the final state is the same whichever
stop landed first, or whether they overlapped (a second stop inside the settle
wait may cancel again, which is harmless). A user Stop before the commit does
not abort the hand-off: the successor is still created and the commit still
happens. A Stop never un-terminates the predecessor, never resumes it and never
leaves its queue paused with rows stuck on it.

Test: `a_user_stop_racing_the_hand_off_leaves_one_terminal_turn_and_a_committed_hand_off`.

### Not terminal: hand-offs that archive nothing

A dialog hand-off with archive declined, and a credit-limit hand-off.

Expected: neither writes the marker. For the dialog case the running turn is
ended once at the commit; for the credit-limit case nothing is ended (its
source has no turn in flight). Afterwards the source's tool calls succeed, a
message sent to it is queued and run on it, and a new run on it starts, so a
stalled chat can still run once its limit resets.

Test: `a_hand_off_that_archives_nothing_never_refuses_or_blocks_its_source`.
It covers both hand-offs and fails if either chat is marked superseded.

## End-to-end proof

One test drives the whole path against the real tool service and registry with
a fake harness (no provider account, no Keychain, no network):
`after_takeover_only_the_successor_can_act`.

It starts a predecessor with a running turn and a live agent grant, hands off,
and then asserts: the turn ended, the predecessor's token is refused for a read
tool and for Mast writes (`artifact_publish`, `work_outline_create_child`,
`send_message`, `work_outline_set_status`), none of those changes any registry
row, outline item or artifact, a message sent to the predecessor lands on the
successor and no run starts on the predecessor, and the successor's own token is
accepted for the same calls. It runs once for a delegated hand-off and once for
the agent's own hand-off of a chat with no role.

## Ordering: the predecessor ends before the successor starts (added after the first implementation)

The release coordinator ruled that no overlap is acceptable: after takeover only
the successor may act, so both chats must never run task work at once. The
order for a terminal hand-off launched by a user, the tool or a delegated call
is: commit the hand-off, end the predecessor's running turn, then let the
successor's first turn start.

- The successor's first turn is still queued before the commit (so recovery can
  find it), but its chat is held: `drain_commands` runs nothing for it while a
  hold is in memory. The hold is released by a guard, so every exit path of the
  launch (an error, a rejected successor, a replay) releases it.
- After the commit, a detached task ends the predecessor's turn (the same
  interrupt a user's Stop uses) and waits for it, bounded by 8 seconds. When
  the bound passes, the successor starts anyway, the predecessor stays marked
  (every call and turn refused) and its ending keeps being tried in the
  background. The successor's wakes (`finish_orchestrator_hand_off`, evaluate)
  also wait for the same point.
- A restart or crash between the commit and the dispatch drops the in-memory
  hold. The pending first turn then dispatches on startup exactly once (its
  command id is derived from the operation, and the ledger marks it before it
  runs). The marker keeps the predecessor from resuming, and the startup sweep
  ends anything left of it.
- A replay never queues or dispatches a second first turn (landed commands are
  left alone); it only repeats the idempotent ending.
- Automatic context hand-offs take no hold: their source is idle at a quiet
  point. A hand-off that archives nothing holds the successor only until the
  commit step finishes.
- Trade-off: the item also says to preserve the original if the successor's
  startup fails. Failures that can be seen before the commit (agent not
  installed, a rejected launch, a failed save) keep the original, since nothing
  commits. A failure only discovered once the held first turn runs comes after
  the predecessor was ended and is not undone; the successor reports it like
  any failed turn.

Tests (same file as above):
`the_predecessors_turn_has_ended_before_the_successors_first_turn_starts`
(a gate on the interrupt, no sleeps: while it is stalled the predecessor still
runs, the successor's command is pending and no successor turn exists; after
release the predecessor has ended before the successor's turn appears),
`an_interrupt_that_does_not_acknowledge_times_out_and_the_successor_still_starts`
and
`a_restart_between_commit_and_dispatch_starts_the_successor_once_and_keeps_the_predecessor_ended`.

## Not in scope

- Commands the predecessor started with `run_command` keep running. Their exit
  already wakes the successor through the recorded hand-off.
- A credit-limit hand-off (not terminal, see Terms).
- Showing the predecessor's state in the UI. The sidebar already shows it as
  archived.
