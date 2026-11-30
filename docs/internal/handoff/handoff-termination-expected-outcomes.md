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

Test coverage added after the first implementation, so the agreed spec is met
where a fixture allows: a real child process that ignores INT and TERM
(`crates/harness/tests/fixtures/fake-claude-stubborn.sh`, run through
`ClaudeHarness` with an isolated profile), the count of terminal `Done` entries
in outcome 7, and the credit-limit path through the existing credit-fallback
test. What is still not covered is listed at the end of the Ordering section.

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
  uses), repeated until the run is confirmed stopped, then moving any children
  left under it to the successor (`repair_stale_parent_chats`). It targets the
  hand-off source only, never a delegated caller. It starts right after the
  commit and runs detached from the request that caused it: a self hand-off's
  own tool call is the predecessor's in-flight call, and ending the run drops
  that connection, so the request neither waits for it nor can cancel it. The
  reply to the hand-off call is returned first. The successor's first turn does
  not start until the stop is confirmed and recorded (see Ordering).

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
  archive declined) of a chat that holds no standing role never refuses tool
  calls or blocks a later run on its source. The dialog case still has its
  running turn ended once.
- A standing-role holder is the exception. The role moves to the successor
  whether or not the source is archived, so the source's `standingRoleSuccessor`
  makes it superseded: it is refused and never runs again, exactly as if it had
  been archived. Two chats acting as one role is the conflict this change
  removes. Rev 7 §9.7 does not decide this case; it follows the existing
  meaning of `standingRoleSuccessor` and the purpose of the item, and the
  Manager has the call. Test:
  `a_role_holder_handed_off_without_archiving_is_still_superseded`.

## Outcomes

### 1. Explicit hand-off during an active turn

The predecessor is mid-turn (streaming, or running a native tool) when its
hand-off commits.

Expected: after the commit the predecessor's run is interrupted and settles as
`Done { interrupted }` with its streaming entry stamped `aborted`. Its status
leaves "working" and stays idle. Its harness process and any native tool child
process are torn down. No graceful-restart or interrupted-run marker is left
that could resume it. The successor's first turn starts only after the predecessor is
confirmed stopped. A predecessor that is idle at the commit point is
confirmed at once.

Test: `explicit_hand_off_ends_the_predecessors_running_turn`. The two extra
cases of the agreed spec (a real child process gone, a process that ignores the
interrupt) are the two stubborn-process tests in the Ordering section, which use
a real process group instead of the mock.

### 2. A tool call already in flight

A Mast tool call from the predecessor is running at the commit point.

Expected: a call that passed the check before the commit may finish, but the
successor does not start until it has: admitted calls are counted per calling
chat, from before the check until the call ends, and the stop is recorded only
when the run is gone and that count is zero. (A call that only waits, such as
`wait_for_turn`, `await_background`, `build_wait` and a `send_message` with
`wait`, is not counted, or it would hold the successor for the length of someone
else's turn. A launch that a call prepares and the RPC layer then executes (a
child launch, a Lead launch, a hand-off successor) stays on the count after the
call returns: the prepare step takes the count before it starts and keeps it,
keyed by the launch's operation id, until the launch service reports the launch
ended, or for 30 seconds if nobody ever runs it. This needs no change in
`rpc.rs`.) The run it belongs to is cancelled, so its result is not delivered and
the predecessor cannot chain a follow-up call. A call that reaches the check after the commit is
refused and writes nothing. A blocking call (`wait_for_turn`, `send_message`
with `wait`) returns an error to the cancelled caller once its run is
cancelled, and any `send_message` not admitted before the commit is never
delivered. A child launched by a call admitted before the commit (for example
`create_chat`) can exist under the predecessor after the commit; termination
moves it to the successor, so the successor owns every worker.

Test: `a_call_admitted_before_the_commit_finishes_and_one_after_is_refused`.
It also asserts the late child is re-parented to the successor. The fence on an
admitted write is
`a_mast_write_admitted_before_the_commit_is_settled_before_the_stop_is_recorded_and_the_successor_starts`:
a hook holds the predecessor's first call after admission, the run ends, the
stop is still not recorded (the count is 1) and the successor has not started;
after the call is released the successor starts, and at its first command the
count was 0. The same for a launch:
`a_launch_admitted_before_the_commit_holds_the_stop_and_the_successor_until_it_settles`
holds a child launch after its call was prepared and before it runs; the call
has returned yet still counts, the run ends, no stop is recorded and the
successor waits; after the launch is released the successor starts and its first
command saw count 0.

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
It drives the dialog hand-off with archive declined and fails if that chat is
marked superseded. The credit-limit half is asserted in the existing
`credit_fallback::a_codex_credits_error_yields_one_sonnet_successor_through_a_restart`,
which already drives a real credit hand-off: no marker on the stalled chat and
the successor is not held.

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

## Ordering: the predecessor is confirmed stopped before the successor starts

The release coordinator ruled that no overlap is acceptable and that no timeout
may release the successor: refusing new calls does not stop a tool call or a
worktree write already in flight. The rules:

1. Before durable takeover (the commit), a failure while setting up the
   successor leaves the original fully usable: nothing is marked, nothing is
   ended. The successor's first turn is queued before the commit but held by an
   in-memory guard for that short window; the guard is released on every exit
   path.
2. At the commit the predecessor gets its `handedOffTo` marker. From then on
   the registry holds the successor: `drain_commands` runs nothing for a chat
   whose predecessor carries the marker but not `handedOffStopped`. This is
   read from registry rows only, so it survives a restart.
3. After the commit a detached loop ends the predecessor's turn and checks that
   its run is gone (the interrupt reports only after the harness tore the turn
   down) and that no Mast tool call it admitted is still running. Only the
   chat's host runs this loop: its row must exist and name this device, so
   another device, an unknown chat and an unreadable row are never asked and
   never record a stop (a host change while it waits ends the loop). It retries with a growing
   pause (250 ms doubling to 10 s) until that holds, with no timeout. Then it
   records `handedOffStopped` on the predecessor and runs the successor's
   drain. The successor's wakes follow the same point. The notice the successor gets
   after five failed attempts says how to unblock it: stop that chat's agent
   process or its running tool, or restart Mast, which ends its turn.
4. Every path that ends a chat (the tool, the dialog, a standing-role rotation,
   an automatic hand-off, recovery) is covered, because the held successor's own
   drain asks for the stop when it finds the wait in the registry. The startup
   sweep also asks for every handed-off chat whose stop is not recorded.
5. A restart between the commit and the dispatch finds the same wait in the
   registry. The engine re-checks the predecessor (nothing runs it after a
   restart), records the stop, and dispatches the pending first turn once. The
   marker keeps the predecessor from resuming.
6. After takeover, a successor's first turn whose command is rejected is issued
   again on the successor; the predecessor is never reactivated, whatever
   happens to the successor. Two drivers, so a restart cannot lose it: the
   launch task retries up to three times, and the startup sweep re-drives it
   from the session doc every round (for the 20 newest successors of completed
   hand-offs: a rejected or expired attempt whose message never landed and that
   has no newer attempt is issued again; the processed ledger keeps one run per
   command, so the turn runs once). A run that starts and then fails is the
   successor's own failed turn, shown and retried like any other.
7. A replay queues no second first turn and only repeats the idempotent
   confirmation.
8. Automatic context hand-offs take no in-memory guard (their source is idle at
   a quiet point, so there is nothing to end) but record the stop the same way.
   The stop is requested on its own task, so it waits for the source's drain
   lock that the launch holds instead of deadlocking on it.
9. A predecessor that does not stop is not silent: after five failed attempts
   the successor's transcript gets one notice saying its first turn waits for
   the previous chat to stop, and every attempt is logged. The escalation to
   killing the process group is the harness's own (see The fence below); the
   engine has no handle on the group, so it adds no second kill.

A predecessor from before this change (it has the marker but no
`handedOffStopped`) is the same registry state as a restart during the hold, so
`a_restart_during_the_hold_re_checks_the_predecessor_and_starts_the_successor_once`
also proves it heals instead of deadlocking. Not done: marking every historical
predecessor in one batch on the first boot after upgrade (each is confirmed on
its own, which is idle-fast but is one registry save per chat).

Another device: `only_the_predecessors_host_may_confirm_the_stop_so_another_device_never_releases_the_successor`
moves the chat's host while the stop is stalled and asserts nothing is recorded,
the predecessor is untouched and the successor stays held.

Ordering and hold tests (same file as above):
`the_predecessors_turn_has_ended_before_the_successors_first_turn_starts` (a gate
on the shutdown, no sleeps; it also queues a row for the held successor),
`a_hand_off_whose_predecessor_cannot_be_stopped_keeps_the_successor_held_past_any_timeout`,
`the_shutdown_of_the_predecessor_is_retried_until_it_takes_effect`,
`a_restart_during_the_hold_re_checks_the_predecessor_and_starts_the_successor_once`,
`a_successor_failure_before_takeover_leaves_the_original_usable` and
`a_successor_first_turn_failure_after_takeover_stays_on_the_successor_and_the_predecessor_stays_ended`
(a run that fails at start, `[fail-before-start]`).

The fence. A harness run ends only when its child is reaped. On interrupt the
harness sends its protocol interrupt, then SIGTERM to the child's process group
after `interrupt_grace`, then SIGKILL to the group after `kill_grace` (Claude:
`claude/mod.rs`; the others use `shutdown_child`, which also kills what is left
of the group). SIGKILL cannot be ignored, so a process that traps INT and TERM
dies with its group by that last step, and only then does the run settle and the
successor start. That is the "equivalent fence": killing the group after the
grace period. It lives in the harness and runs from the first interrupt, so the
engine's loop does not add a second kill: it has no handle on the group, and a
run that does not settle even after SIGKILL is a harness bug that the engine can
only keep retrying and report (the one notice after five attempts).

Only `ClaudeHarness` escalates at interrupt time (protocol interrupt, then
SIGTERM, then SIGKILL, each to the group). The other harnesses (Codex, ACP,
OpenCode, Cursor) run `shutdown_child` only when their run loop exits, so for
them the fence depends on that loop ending after the cancel; a loop that does
not end keeps the successor held, with the notice, until the user stops the
process or restarts Mast.

What the two tests below prove is not that a kill signal was sent but that the
writer is gone before the successor acts: a test hook (`command_execute`, fired
when a command is about to execute, so the successor's first turn starts right
after it) samples the world at that moment. It lists the processes of the
fixture's process group with `ps` (a zombie, which has exited and only awaits
reaping, does not count) and reads the length of the file the fixture appends
to. The test asserts the live group is empty at that moment, that the group is
still empty afterwards, and that the file's length is unchanged 400 ms after the
successor acted (so nothing wrote after the fence). The long-grace test also
asserts, at every look over 9 seconds (longer than the 8 second release an
earlier design had), that the writer is running and still writing, no successor
command has executed and the successor is held, before the group is fenced.

Tests for this: `a_process_that_ignores_the_interrupt_is_killed_with_its_group_before_the_successor_starts`
(real process group, short graces: the successor starts once, after the group
was killed, and nothing writes after that) and
`a_live_process_that_ignores_the_interrupt_keeps_the_successor_held_until_it_is_fenced`
(long graces: while the process keeps writing after the commit the successor is
held and the predecessor refused; the test then SIGKILLs the group itself, and
the successor starts exactly once with no further writes). Outcome 7 now counts
the terminal `Done { interrupted }` entries in the run journal (exactly one),
and the credit-limit hand-off is checked in
`credit_fallback::a_codex_credits_error_yields_one_sonnet_successor_through_a_restart`
(no marker on the stalled chat, the successor is not held).

Retry tests: `a_rejected_first_turn_is_issued_again_on_the_successor_and_runs_once`
(a hook rejects the successor's first command once; a fresh attempt runs; one
turn) and `a_restart_during_the_retry_of_a_rejected_first_turn_still_runs_it_once`
(a hook rejects it and holds the launch task's retry, the engine restarts, and the
sweep issues it again: one turn).

Still not covered: a harness whose run task itself never settles (the stall hook
stands in for it); an orphaned child of a crashed engine is the process-group watchdog's job
(`harness/src/process.rs`), not re-verified here. A crash between queueing the
successor's turn and the commit leaves no marker, so no hold: that is the
existing pending-intent recovery.

## The MCP-native mutations are fenced (Manager's ruling: build)

The Manager ruled that the seven MCP-native mutations (`create_chat`,
`send_message`, `report_to_parent`, `interrupt_chat`, `respond_to_input`,
`archive_chat`, `peer_push_branch`) get the same guarantee as the engine tools:
a stale predecessor's request is rejected, and an admitted one is counted
through to completion before the successor is released. Two mechanisms, chosen by
where the mutation runs:

- **A server on the same device as the engine** (the common case). With a Run
  token, `Mast::call` sends each write the native tools make (`Mutate`,
  `QueueCommand`, `QueueMessage`, `ReportToParent`) as an engine `agent_rpc`
  tool call carrying `{ method, params }`. The engine admits it at
  `AgentTools::context` (a handed-off chat is refused, so a request sent before
  the commit and arriving after it is rejected), counts it, runs the named call
  through the normal `handle` (so a send or launch that reaches a chat on another
  device is counted until it is forwarded and answered), and drops the count only
  after the reply. `agent_rpc` accepts only those four methods. Tokenless users
  and the successor's own token are unaffected. This changes `rpc.rs`
  (`EngineRpc::handle` gets an `agent_rpc` branch, behind a boxed-future fn like
  `launch_peer_lead`), so the workspace gate applies.
- **A server for a paired device** (`peer_push_branch`, `peer_fetch_branch`, and
  the native tools when the server proxies a peer). The write runs against the
  peer, not the local engine, so `Mast::call` admits each one at the local
  engine just before it sends it (`call_admit`, with the Run token the server is
  given for this) and releases it (`call_release`) when the reply comes. That
  covers the writes (`Mutate`, `QueueCommand`, `QueueMessage`,
  `ReportToParent`) and the bundle calls (`PeerGitPut`, `PeerGitApply`,
  `PeerGitBundle`); a push therefore stops at its next chunk once the chat is
  handed off, a wait (`send_message` with `wait`) is never counted, and a lease
  never has to outlast one call. A handed-off chat is refused at admission.
  `call_release` is deliberately allowed for a handed-off chat: the call it
  guards was admitted before the hand-off.

  **Unresolved, needs the Manager.** The server only admits when it holds the Run
  token (`McpConfig.local_token`, read from `MAST_AGENT_TOKEN`). The engine
  injects that token only into the `mast-agent` server it starts. Peer servers
  are registered by the user (`mast mcp --peer NAME`) and do not receive it, so in
  a real setup `admit` has nothing to send and the paired-device writes are
  NOT fenced. Closing it means either the engine giving peer servers the token
  (the harness scrubs an inherited `MAST_AGENT_TOKEN` on purpose, and a user
  registered server may not inherit the agent's environment at all), or routing
  the peer tools through the local `mast-agent` server. Until one is chosen the
  paired-device path is built but inert; making a peer server refuse native writes
  when it cannot admit would turn it off for everyone, so this branch does not.

Which engine owns the check and the count, per path:

- Local server, engine call on this device: the check and the count are one step
  in `AgentTools::context` (`begin_call` first, then `refuse_superseded`), on the
  engine that owns the chat, and the count is held until the call's reply.
- Local server, send or launch to a chat on another device: admitted and counted
  here, where the predecessor's grant lives, and held until the forwarded call is
  answered. The peer does not check; it never needs to, because the stale party
  is stopped here.
- Paired-device server (`peer_push_branch`, the native tools against a peer):
  admitted and counted at the local engine by lease before the tool starts; the
  peer is not asked.

Identity comes from the Run token, which the owning engine resolves to the grant;
mast-mcp is never trusted to say who it is. Calls that carry no token (the UI,
user RPCs, a human running the MCP server by hand) behave exactly as before, and
the successor's own token passes. An older `mast-mcp` that sends these writes
without the token is indistinguishable from a user call and is not refused; nobody
runs old builds (see the project note on old versions), and the hand-off only
needs the current build, which wraps them.

The `rpc.rs` change, for the workspace gate: a new branch in the
`TOOL_CALL_METHOD` arm of `EngineRpc::handle` for the `agent_rpc` tool
(`boxed_future(|| self.agent_rpc(p)).await`, like the `assistant_manage` arm
beside it, which the release tip 06ca62ae4 moved behind `boxed_future`), and two
new functions beside `launch_peer_lead`: `agent_rpc` (itself a plain fn returning
a boxed future, so the arm boxes it a second time, which is harmless) and
`agent_rpc_inner` (admit, test seam, dispatch through `handle`, drop the count).
Nothing else in `rpc.rs` changed.
The lease tools (`call_admit`, `call_release`) are handled in
`AgentToolsService::call`, not in `rpc.rs`.

Limit of the lease: it expires after 2 minutes if its server never releases it
(the server died with its run), so a dead server delays the successor by at most
that long. A lease covers one call, so no single call has to outlast it. A request the
peer has already received before the local engine saw the commit is on the peer
and out of this engine's reach.

Tests (same file as above):
`a_mutation_sent_after_the_commit_is_refused_for_the_predecessor_and_works_for_the_successor_and_users`
(local and lease admission refused after the commit; the successor and a user
still work), `a_mutation_paused_after_admission_holds_the_successor_until_it_completes`
(a hook holds an admitted `agent_rpc`; the stop is not recorded; after release the
successor starts and its first command saw count 0; the request's effect landed),
`a_lease_admitted_before_the_commit_holds_the_successor_until_it_is_released` (a
late admission is refused, the predecessor can still release) and
`a_replay_and_a_restart_with_an_admitted_mutation_pending_start_the_successor_once`
(a replay of the hand-off while a request and a lease are pending changes nothing;
after a restart the registry hold is re-checked, the successor starts once, and
the request that died with the engine did not run).

## Known gaps in the call fence

Outside the Manager's ruling, so left as they were:

- `final_handback`: its durable write happens inside the counted prepare step;
  only the wake delivery that follows runs apart from the count.
- `mast_manage` and `quota_status`, which the RPC layer executes itself for the
  personal assistant and for Managers and Leads.

Two limits of the launch count: a prepared launch is dropped from the count
after 30 seconds, so a launch still running after that is no longer fenced; and
the count is released by `launch_chat_for_work_item_locked`, which a Lead launch
on a paired device (executed by the peer) and a hand-off whose operation id the
retry path rewrote never reach, so each of those holds the stop for the full 30
seconds instead of being released when its launch ends.

## Not in scope

- Commands the predecessor started with `run_command` keep running. Their exit
  already wakes the successor through the recorded hand-off.
- A credit-limit hand-off (not terminal, see Terms).
- Showing the predecessor's state in the UI. The sidebar already shows it as
  archived.
