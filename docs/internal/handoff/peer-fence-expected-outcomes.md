# Peer-bound agent mutations: expected outcomes

Release: v0.3.0. Work item 544dde15. The Manager's ruling on the paired-device
fence: option B, no waiver. This note is written before any code, like the
hand-off termination note it extends
(`handoff-termination-expected-outcomes.md`), and is agreed with the reviewer
first.

## The hole

An agent reaches a paired device (Fedora) through a stdio server the user
registered in the harness (`mast mcp --peer NAME`). That server dials the peer's
listener with the pairing bearer. It never holds the agent's Run token, so the
local engine, which owns the agent's hand-off state, is not involved: a
handed-off Mac chat's `send_message`, `create_chat` or `peer_push_branch` through
it runs on the peer unchecked.

## Requirements (the Manager's, in order)

1. Agent-initiated peer mutations go through the authenticated local `mast-agent`
   path.
2. A new route alone leaves the hole: existing `mast mcp --peer` registrations
   must not be able to write for a handed-off chat by themselves.
3. Legitimate user and successor peer operations keep working, and existing
   callers where feasible.
4. The Run token stays inside its trusted boundary: it is not exported to
   user-registered servers.
5. Real peer dispatch is verified through `Tools::call_value`, for a chat on
   Claude Code and for one on Codex, including delayed delivery and work already
   admitted at hand-off.
6. The successor is released only when peer effects have settled or are fenced at
   their owner.

## Design

**One engine tool, `peer_call`.** A token-authenticated agent tool with
`{ peer, method, params, snapshot? }`. The engine admits it exactly as
`agent_rpc` (`AgentTools::context`: count first, then refuse a handed-off chat),
looks the peer up by name in its saved links (`peer_outbound`), dials it, makes
the one call, and drops the count after the reply. `method` is limited to the
four writes (`Mutate`, `QueueCommand`, `QueueMessage`, `ReportToParent`), the
three bundle calls (`PeerGitPut`, `PeerGitApply`, `PeerGitBundle`) and, with
`snapshot: true`, the first frame of the watch calls the tools read with
(`WatchChats`, `WatchSessions`, `WatchSpaces`, `WatchDevices`, `WatchDocMessages`,
`WatchWorkOutline`) and the unary reads (`ListHarnesses`, `ListModels`, ...). The
engine makes the call; the agent never holds a link to the peer. The owning
engine for the check and the count is the local one, where the agent's grant and
the hand-off marker live.

**The route.** The local `mast-agent` server (which holds the token) gets an
optional `peer` argument on the tools that today need a peer server. With it, the
tool runs against a `Mast` view whose every call goes out as `peer_call` instead
of a direct dial. The tool code is unchanged; only the client behind it differs.
`peer_push_branch` and `peer_fetch_branch` become available on the local server
when `peer` is given. Claude Code and Codex get the same `mast-agent` server from
the same injection, so one path serves both.

**Requirement 2 (the direct registrations).** The peer listener tags each
connection with how it was opened: a connection from `mast mcp --peer` says so in
its handshake. On a connection tagged as an MCP server, the listener refuses the
mutation methods above and the bundle writes with an error that names the
route ("send peer writes through the mast-agent server's `peer` argument").
Reads and the non-mutating tools keep working there. The refusal is at the
owner of the mutation (the peer), does not depend on who calls, and so cannot be
bypassed by a stale predecessor; the only way to write is through the local
engine's `peer_call`, which checks the hand-off. User operations (the UI and the
engine's own peer link) are not tagged as MCP and are unchanged. Nobody runs old
builds: an older `mast mcp --peer` that does not tag itself is a registration to
update, and the peer-link guide says so.

**Requirement 4.** The token is only ever sent to the local engine by the local
`mast-agent` server. Nothing is added to the environment of user-registered
servers, and the harness still scrubs an inherited `MAST_AGENT_TOKEN`.

**Requirement 6.** The count is held until the peer replies, so the successor is
not released while a peer call is in flight. A peer that does not answer within
the call timeout (120 s) fails the call; the count is released then, the call's
result is an error that says the peer's effect is unknown, and the successor's
transcript gets a notice. That is the only point where a peer effect is not known
to have settled, and it is stated as a residual, not hidden.

The `call_admit`/`call_release` lease of the previous commit is removed: its
only user was the direct peer server, which no longer writes.

## Where each guarantee is enforced, path by path

| Path | Who refuses a stale predecessor | What holds the successor |
| --- | --- | --- |
| `peer_call` through the local `mast-agent` server | the **local engine**, at admission (`AgentTools::context`: count first, then refuse a handed-off chat), before anything is sent | the count, held until the peer replies or the 120 s call timeout |
| A stock `mast mcp --peer NAME` registration, writing directly | the **peer engine** (the owner of the mutation): it refuses the writes on any connection that tagged itself as an MCP server; nothing is checked at the peer server | nothing is needed: no write is accepted, so none can be in flight |
| User operations (UI, the engine's own peer link, `mast peer`) | not refused: they carry no agent identity and are not tagged | n/a |

**What decides "this is an agent's write" for a direct registration: nothing.**
The refusal does not depend on detecting an agent. Every `mast mcp --peer` server
sends the MCP tag in its handshake unconditionally, in code that has no switch, and
the peer engine refuses the writes on any tagged connection. A stock registration
cannot omit the tag, and a write that is not tagged is not a stock registration
(see the threat model). The price is that a human who runs `mast mcp --peer` by
hand can no longer write through it either: a human and an agent are the same
binary and cannot be told apart.

**Owner-side settle.** A write the peer had already received before the stop was
made by the local engine's `peer_call`, which is held until the peer replies, so
its effect has finished when the count drops. Nothing relies on the peer reading
the synced `handedOffTo` marker. The only exception is the 120 s call timeout: a
peer that has not answered fails the call with "effect unknown" and the count is
released with a notice to the successor.

**Credential boundary.** The Run token goes from the local `mast-agent` server to
the local engine only. `peer_call` strips it: the engine dials the peer with the
pairing bearer it already holds, and the call it sends carries only `method` and
`params`. The token is never in a peer RPC, the peer's logs or its friction, and
is not added to the environment of any user-registered server.

**Callers that break, listed.** A human using a writing tool through `mast mcp
--peer` by hand (create a chat, send a message, push a branch). They move to the
local server's `peer` argument or to the UI. Reads, `list_devices`,
`list_projects` and the non-mutating tools on a direct registration are unchanged;
so are the UI and the engine's own link.

**Threat model.** The fence stops a predecessor's late writes made through Mast's
tools. An agent that goes round them (raw shell, `curl` with the pairing secret) is
out of scope.

## Cases for the new path, one named test each

Each test runs twice, once with a chat configured for Claude Code and once for Codex
on engine A, through `Tools::call_value`. They use two real engines (a Mac-like
engine A and a peer B on a loopback listener, as in
`crates/mcp/tests/peer_worker_handoff.rs`) and gated hooks, not sleeps.

1. **Stale reference.** A predecessor's `peer_call` sent before the commit and
   arriving after it is refused by A: nothing reaches B. A `peer_call` naming a
   peer that is not saved, or whose link is gone, fails with its own error and
   leaves no count behind.
   Test: `a_stale_predecessor_peer_call_is_refused_locally_and_reaches_no_peer`.
2. **Direct registration cannot write.** A direct `mast mcp --peer` connection
   (a real `is_peer()` `Mast` through `Tools::call_value`) is refused by B for
   every mutating tool, for a chat that was handed off and for one that was not,
   while a user call over the engine's own link and the successor's `peer_call`
   both work. This is how requirement 2 is proven.
   Test: `a_direct_peer_registration_cannot_write_while_users_and_the_successor_still_can`.
3. **Admitted work at hand-off (delayed delivery).** A `peer_call` held after
   admission (hook) while the peer is slow: the stop is not recorded and the
   successor does not start until B has replied; after the reply the effect is on
   B once and the successor starts once.
   Test: `a_peer_call_admitted_before_the_commit_holds_the_successor_until_the_peer_replies`.
4. **Replay.** A replay of the hand-off while a `peer_call` is pending changes
   nothing: same successor, no second turn, no second effect on B (the engine
   never retries a peer call; a send carries its message id so a client retry is
   idempotent on B).
   Test: `a_hand_off_replay_with_a_peer_call_pending_changes_nothing_on_the_peer`.
5. **Restart.** The engine restarts with a `peer_call` in flight: it dies with
   the engine, the registry hold is re-checked, the successor starts exactly
   once, and the predecessor is not resumed. Whether B applied the call is
   unknown to A; B's effect is bounded by the message id idempotency, and the
   note says so.
   Test: `a_restart_with_a_peer_call_pending_starts_the_successor_once`.
6. **Cancellation.** A user's Stop of the predecessor, or its interrupt by the
   hand-off, does not cancel a `peer_call` already admitted: the call is the
   engine's, not the run's, and may already have an effect on B. It completes,
   is counted until it does, and the successor waits for it. A peer that does
   not answer within the timeout fails the call and releases the count with the
   "effect unknown" error and the notice.
   Tests: `a_stop_of_the_predecessor_does_not_cancel_an_admitted_peer_call` and
   `a_peer_that_never_answers_fails_the_call_and_releases_the_count_with_a_notice`.
7. **Real dispatch under both harnesses.** For a chat configured for Claude Code
   and one for Codex on A, `Tools::call_value` with the `peer` argument performs
   `create_chat`, `send_message`, `report_to_parent`, `interrupt_chat`,
   `respond_to_input`, `archive_chat` and `peer_push_branch` on B through
   `peer_call`; the same call with a handed-off chat's token is refused.
   Test: `peer_dispatch_through_the_local_server_works_for_claude_and_codex_chats_and_is_refused_after_hand_off`.

## Not in scope

- Reads the peer server makes on its own (`list_devices`, `list_projects`) stay on
  the direct registration.
- The known gaps already accepted by the Manager (the `final_handback` wake,
  `mast_manage` and `quota_status`, the 30 second launch cap, the peer Lead
  hold).
- e670aa9d's three residuals.
