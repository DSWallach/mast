# Hand-off termination: expected outcomes

Release: v0.3.0. Requirement: Rev 7 section 9.7. Work item 544dde15.
Observed case: friction e020a30c. Chat af8f0de1 handed off to 752e7037 and was
archived, but its turn stayed "working" and kept editing the successor's
worktree.

This note is written before any code. Each outcome names the test that proves
it. The tests live in `crates/engine/tests/handoff_termination.rs` unless a
different file is named.

## Why the predecessor can still act today

1. `create_orchestrator_successor` archives the source in the same registry
   batch that records the hand-off, but nothing interrupts the source's running
   turn. The harness process keeps its native tools (edit, shell) and keeps
   running.
2. Agent tool grants (`AgentTools::context`) check that the chat exists and is
   in the Space. They never look at hand-off state, so an archived predecessor
   still calls every Mast tool and still writes.
3. Starting any run on a chat un-archives it (`sessions.rs` run dispatch, and
   `unarchive_on_send` in `doc_host.rs`), so a message sent to the predecessor
   revives it.
4. Queue forwarding to the successor only applies to standing-role
   predecessors, so a plain chat's queued messages run on the predecessor.

## Terms

- **Commit point.** The registry batch of `complete_user_chat_hand_off` is
  saved to disk. This is "takeover". Before it the predecessor still owns the
  work. From it on, only the successor acts.
- **Terminal hand-off.** A completed hand-off whose archive choice is true, or
  a standing-role rotation (which archives by default). Explicit hand-offs from
  the dialog, the `hand_off_orchestrator` tool (including `sourceChat`) and the
  automatic context hand-off are all terminal. A credit-limit hand-off archives
  nothing and the stalled chat may run again after its limit resets, so it is
  not terminal and none of this applies to it.
- **Handed off marker.** At the commit point of a terminal hand-off, the same
  registry batch writes `handedOffTo: <successor id>` on the predecessor's own
  row. The predecessor does not depend on the successor row for the proof, so
  a missing successor cannot bring the predecessor back to life. A standing
  predecessor's `standingRoleSuccessor` counts as the same marker.
- **Superseded.** A chat that carries the handed off marker.

The linearization point for tool calls is the commit point. A call whose
superseded check ran before the commit is part of the predecessor's own earlier
work and may finish. A call whose check runs after the commit is refused.

## Rules that hold in every outcome

- A superseded chat makes no Mast tool call that succeeds. Every call, read or
  write, is refused with `forbidden` and a message naming the successor. The
  one exception is a replay of the same `hand_off_orchestrator` operation
  (outcome 4), which returns the recorded result and changes nothing.
- A superseded chat never gets a running turn again: its run is ended, no new
  run is dispatched, and sending to it never un-archives it.
- Nothing the user typed is lost: queued messages move to the successor.
- The hand-off itself never fails or rolls back because the predecessor's turn
  was hard to stop.

## Outcomes

### 1. Explicit hand-off during an active turn

The predecessor is mid-turn (streaming, or running a native tool) when its
hand-off commits.

Expected: after the commit the predecessor's run is interrupted and settles as
`Done { interrupted }` with its streaming entry stamped `aborted`. Its status
leaves "working" and stays idle. Its harness process and any native tool child
are torn down. No graceful-restart or interrupted-run marker is left that could
resume it. The successor's first turn starts regardless of how long the
predecessor takes to stop. A predecessor that is idle at the commit point needs
no interruption and nothing is reported.

Test: `explicit_hand_off_ends_the_predecessors_running_turn`.

### 2. A tool call already in flight

A Mast tool call from the predecessor is running at the commit point.

Expected: a call that passed the superseded check before the commit may
finish. The run it belongs to is cancelled, so its result is not delivered to
the predecessor and the predecessor cannot chain a follow-up call. Any call
that reaches the check after the commit is refused and writes nothing. A
long blocking call (`wait_for_turn`, `send_message` with `wait`) returns when
the run is cancelled.

Test: `a_call_admitted_before_the_commit_finishes_and_one_after_is_refused`.

### 3. Queued messages for the predecessor

Messages are queued on the predecessor at the commit point, or arrive after it
(a late sync from another device, a send that raced the hand-off).

Expected: every user row moves to the successor with its id kept, once, written
on the successor before it is removed from the predecessor, whether the
predecessor held a standing role or not. A row held behind an open edit or
review stays on the predecessor and the successor gets one notice. Mast's own
rows (status nudges, wakes) are not forwarded. A send addressed to the
predecessor after the commit is delivered to the successor and does not
un-archive or run the predecessor. A client retry of that send finds the same
row on the successor.

Test: `queued_and_late_messages_for_a_superseded_chat_go_to_the_successor`.

### 4. Replay of the hand-off command

The predecessor's agent (or the dialog) repeats `hand_off_orchestrator` with the
same operation id, before or after the commit, including after a lost reply.

Expected: the replay is allowed even though the predecessor is superseded, but
only for that operation id. It returns the recorded successor and creates no
second chat, no second first turn and no second set of moved workers. It
re-asserts termination, so a hand-off that committed but crashed before ending
the turn is finished by the replay. A different operation id from a superseded
chat is refused. A replay for a hand-off that never committed completes it.

Test: `replaying_a_hand_off_returns_the_same_successor_and_still_ends_the_predecessor`.

### 5. Engine restart between hand-off and takeover

The engine stops while a hand-off is pending, or after the commit and before
the predecessor's turn was ended.

Expected, before the commit: the predecessor has no marker and is not
terminated. Recovery either completes the hand-off (then the next rule
applies) or drops it and the predecessor carries on. Expected, after the
commit: startup finds every superseded chat, clears its graceful-restart and
interrupted-run markers, never resumes it, ends any run it still has, and
re-runs the queue forward. The successor's first turn still starts. Doing
this twice changes nothing.

Test: `restart_around_the_commit_point_never_resumes_the_predecessor`
(asserts both halves: restart before the commit leaves the predecessor
untouched, restart after it does not resume the predecessor).

### 6. Stale or missing successor reference

The marker names a successor whose chat row is not there (deleted, not yet
synced, or on a chain that cannot be walked).

Expected: it fails closed. The predecessor stays superseded: refused, never
revived. Its queued rows stay queued and visible (the existing retry path) and
are forwarded once the successor row appears. The refusal message says the
successor is unavailable instead of naming it. Nothing is dropped, nothing is
run on the predecessor, and no step panics. A hand-off whose successor was
never created has no marker and does not terminate anything.

Test: `a_missing_successor_keeps_the_predecessor_terminated_and_its_queue_intact`.

### 7. Competing cancellation

The user presses Stop while the hand-off is ending the turn, or just before the
commit.

Expected: both stops go through the same interrupt. The first ends the run and
the second finds no live run and does nothing. The transcript gets one terminal
`Done { interrupted }`, not two. A user Stop before the commit does not abort
the hand-off: the successor is still created and the commit still happens. A
Stop never un-terminates the predecessor, never resumes it and never leaves
its queue paused with rows stuck on it.

Test: `a_user_stop_racing_the_hand_off_leaves_one_terminal_turn_and_a_committed_hand_off`.

## End-to-end proof

One test drives the whole path against the real tool service and registry with
a fake harness (no provider account, no Keychain, no network):
`after_takeover_only_the_successor_can_act`.

It starts a predecessor with a running turn and a live agent grant, hands off,
and then asserts: the turn ended, the predecessor's token is refused for a read
tool and for Mast writes (`artifact_publish`, `work_outline_create_child`,
`send_message`, `work_outline_set_status`), none of those changes any
registry row, outline item or artifact, a message sent to the predecessor lands
on the successor, and the successor's own token is accepted for the same
calls.

## Not in scope

- Commands the predecessor started with `run_command` keep running. Their exit
  already wakes the successor through the recorded hand-off.
- A credit-limit hand-off (not terminal, see Terms).
- Showing the predecessor's state in the UI. The sidebar already shows it as
  archived.
