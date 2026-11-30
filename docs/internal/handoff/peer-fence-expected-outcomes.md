# Peer-bound agent mutations: expected outcomes

Release: v0.3.0. Work item 544dde15. The Manager's ruling on the paired-device
fence: option B, no waiver. This note is written before any code, like the
hand-off termination note it extends
(`handoff-termination-expected-outcomes.md`), and is agreed with the reviewer
first. Second revision: it answers the reviewer's required changes on the first.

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
   their owner. (Ruling (c) of this item still holds: a timeout alone never
   releases the successor.)

## Design

### 1. `peer_call`: an engine tool that owns its count on a detached task

`peer_call { peer, method, params }` is a token-authenticated agent tool. The
engine admits it exactly as `agent_rpc` (`AgentTools::context`: count first,
then refuse a handed-off chat), looks the peer up in its saved links, and makes
the one call over the engine's own link. The agent never dials the peer, and the
Run token is not in what the engine sends (it dials with the pairing bearer it
already holds; the call carries only `method` and `params`).

The call runs on a **detached engine task that owns the count guard and the
durable record** (section 2). The RPC handler only awaits the task's result. If
the caller disconnects (the predecessor's harness is killed, so its `mast-agent`
process dies and its connection closes), the handler future may be dropped; the
task, the count and the record are not.

Allowed methods: the writes `Mutate`, `QueueCommand`, `QueueMessage`,
`ReportToParent`, and the bundle calls `PeerGitPut`, `PeerGitApply`,
`PeerGitBundle`. Reads for the tools (`WatchChats`, `WatchSessions`,
`WatchSpaces`, `WatchDevices`, `WatchDocMessages`, `WatchWorkOutline`,
`ListHarnesses`, `ListModels`) go through the same tool with `snapshot: true`:
the engine opens the watch, returns its first frame and closes it. **Snapshot
reads are admitted (a handed-off chat is refused) but not counted and not
recorded**: they have no effect to settle, and a watch is never held past its
first frame.

### What the fence covers: the owner's acceptance, not the recipient's next turn

The Manager's ruling: once a peer message is **durably accepted and deduplicated
at its owner**, the recipient's own subsequent turn is independent of the sender
and is not an effect this fence has to settle. So for `QueueMessage`,
`QueueCommand`, `ReportToParent` and `Mutate`, "applied" means B has stored the
enqueue or the change and keyed it in its ledger; a turn B later starts on the
recipient chat, or a worker it launches, is B's own work. What the fence must stop
is a **delayed predecessor enqueue** reaching B after the successor started, and it
does so at the owner: such a call is refused by B's tombstone, ledger or revoked
pairing, never by anything on A.

### 2. A durable in-flight record, and a keyed call the peer can answer for

Every write `peer_call` (`Mutate`, `QueueCommand`, `QueueMessage`,
`ReportToParent`, `PeerGitApply`) gets an engine-minted **call key** and a
record in a device-local store on A (`peer-calls.json`) written *before* anything
is sent: `{ key, peer, method, chat, startedAt }`. The hand-off hold counts an
unresolved record exactly like a call in flight
(`calls_in_flight(chat)` includes it), so the successor is held across a restart
too. `PeerGitPut` (staging chunks, no effect) and `PeerGitBundle` (a read of a
branch) are not recorded.

The write is sent to the peer as a **keyed call**: a new peer method
`PeerKeyedCall { key, method, params }` instead of the bare method. `params` must
not carry `targetDeviceId`: B refuses a keyed call that does, so the effect's owner
is always B and nothing is forwarded to a third device whose progress a B restart
would not stop.

The peer engine B keeps a durable **ledger** of keys, scoped by the calling pairing
(one device's keys never collide with or tombstone another's). A key is in one of
four states: `running`, `applied` (with the stored reply), `tombstoned` and
`settled`. All transitions happen **under one ledger lock, check-and-mark per key,
so a keyed call and an outcome query for the same key are linearized**:

- `PeerKeyedCall(K)`: under the lock, if K is `tombstoned` the call is refused; if
  `applied`, the stored reply is returned (a retry cannot apply twice); if
  `running`, the call is refused (a second copy); if unseen, K is written
  **`running` durably before `handle` is called**, the lock is released, `method`
  runs through B's normal `handle`, and on completion K becomes `applied` with the
  reply, which is returned.
- `PeerCallOutcome(K)`: under the same lock, `applied` answers `applied` + reply;
  `running` answers **`pending`** (the effect may still land, so A keeps asking);
  `tombstoned` or `settled` answer as stored; an unseen key is written
  **`tombstoned` and answered `refused`**. The tombstone is the fence: a late arrival
  of that call is refused, so `refused` is final.
- **B restart.** A key still `running` when B starts can no longer land: nothing on
  B is executing it. B marks it `settled` and answers it as `settled` ("the effect
  is unknown, and it is final"). A may release on `settled`. The fence is about "no
  late effect", not "known applied", so this is safe.

**Revocation is checked on every keyed call, atomically with admission.** The
pairing's state (`active`, `revoking`, `revoked`) lives in the same ledger and is read
**inside the same critical section** that checks the key and writes `running`: a call
of a `revoking` or `revoked` pairing is refused there, and a call that wrote
`running` did so while the pairing was `active`. So revocation's drain (which waits
for the pairing's `running` keys) sees every call that was ever admitted, and no
call can be admitted after the revocation began. A connection opened before the
revocation gets no exemption: its next keyed call finds the pairing `revoking`. **The `revoked` state is
permanent:** the 7-day prune never removes it, and re-pairing creates a new pairing
scope with fresh keys, so a revoked pairing can never admit a call again.

**Startup settlement comes before the listener accepts a connection.** When B
starts, it opens the ledger, marks every `running` key `settled` (and finishes any
pairing in `revoking`, because nothing is draining it), and only then binds the
listener. No handler or arrival can race the settlement. **One peer engine per data
folder:** B takes an exclusive lock on its data directory at start; a second engine
on the same folder refuses to start. Without that, a second engine's startup could
mark `settled` a key the first is still running.

**Old peers cannot accept a keyed call, even if A's capability detection is
stale.** A cached capability that says a peer supports `peer-keyed-call-v1` may be
out of date (the peer was downgraded or replaced). A never falls back to sending the
bare method for an agent write. An old B that receives `PeerKeyedCall` answers
method-not-found, which proves nothing was run (the inner method is only a
parameter, never dispatched); A clears the record as `refused`, drops its cached
capability, and fails the write with the upgrade message. Nothing is applied on an
old peer by an agent write under any detection state.

Either ordering of a racing call and query is safe: the call marks `running`
first (the query answers `pending`), or the tombstone lands first (the call is
refused). The unsound alternative, a tombstone written while a `running` handler is
still executing, cannot happen because `running` is written before `handle` and the
query reads it under the lock.

**Ledger hygiene.** After A clears a record it sends `PeerCallAck { key }`; B then
deletes the key **only if it is `applied` or `settled`**. A `tombstoned` key is
**kept for the full retention window** whatever the ack says, because a tombstone
exists to refuse a late arrival, and an unseen-key tombstone must outlive anything
that could still be delivered. Every key, tombstones included, is pruned after 7
days. Pruning is safe because a keyed call is bound to one connection and its
in-flight handler: once that connection is gone and the key has been answered, the
call cannot arrive later, and 7 days is far beyond any delivery delay a
connection-bound call can have.

Resolution of a record on A:

- **Clean reply** (an error reply from the peer's `handle` is also clean): the
  record clears and the count drops.
- **Anything after the send that is not a clean reply**: a call timeout (120 s),
  a dropped link, B restarting, an engine restart with the record still there.
  The record becomes `unknown` and stays on the count. The engine asks
  `PeerCallOutcome` with backoff (1 s doubling to 30 s). `pending` means keep
  asking; `applied`, `refused` or `settled` clears the record. The 120 s timeout is
  therefore only the point at which the engine stops waiting for the reply and
  starts asking, never a release.
- **Before the send**: not saved, link gone, refused at the dial (401, a pairing B
  has revoked), connection refused. Nothing reached B, no record is kept, the call
  fails and leaves no count.
- **B unreachable for a long time**: the record stays and the successor stays
  held. After five failed asks the successor's transcript gets one notice, and
  after ten the engine raises a **Required Action on the successor's work item**
  ("A peer write by the previous chat has an unknown outcome and the peer cannot
  be reached"). **The Required Action never releases anything.** A retry count, a
  notice and a manual acknowledgment do not prove a write is fenced, so the record
  clears only when the **owner** answers: `applied`, `refused` or `settled`. The
  Required Action offers one action, "Ask again now" (an immediate extra ask), and
  tells the user what makes the owner able to answer: bring the peer up, update it
  if it lacks keyed-call support, or **revoke the pairing on the peer**. Revocation
  is an owner-side fence, and it is a **two-phase operation on B**, because a 401
  alone proves nothing about a handler that is still running: (1) B marks the
  pairing `revoking`: it refuses every new call of that pairing and answers the
  retryable `pairing-revoking` to any ask; (2) B **drains** the pairing's `running`
  keys (each finishes to `applied`, or is marked `settled` if B restarts); (3) only
  when none is left does B mark the pairing `revoked` and answer the terminal
  `pairing-revoked`. The engine reads `pairing-revoking` as `pending` and
  `pairing-revoked` as `refused` for every record of that peer, so a caller can
  never read a terminal `refused` while a write is still running. A bare 401 (an
  unknown bearer) is not terminal: it is an unreachable peer until `pairing-revoked`
  is answered. A user with no other way to unblock therefore fences the write at
  its owner, not by clicking release.
- **Restart**: the startup sweep reloads `peer-calls.json` and resumes the
  outcome queries for every unresolved record (it does not resend the call).

### 3. The peer refuses writes by default

The pairing listener today accepts every method from any connection that holds
the bearer. It becomes **default-deny by allowlist**: a connection that does not
positively identify as a known writer (a handshake tag the client sends) may call
only these read methods, and **everything else is refused** with an error that
names the route, so a mutating peer method added later is closed by default:
`LocalDevice`, `EngineInfo`, `WatchDevices`, `WatchSpaces`, `WatchChats`,
`WatchSessions`, `WatchDocMessages`, `WatchWorkOutline`, `ListHarnesses`,
`ListModels`, `PeerGitBundle`, `PeerGitRead`, `PeerCommandStatus`. That list is
every read method `mast mcp --peer` sends today; a test asserts each read the MCP
server makes is on it, so a read added without being listed fails loudly. Known
writers, each of which keeps working, found by searching for every dial of the
listener, are allowed every method:

| Writer | Where it dials | Tag |
| --- | --- | --- |
| the engine's peer link for `peer_call` (new) | `rpc.rs` peer dispatch | `engine-link` |
| the engine's other outbound uses: Lead launch (`PeerLeadCreate`), report collection and ack, command status, polling | `rpc.rs:238`, `rpc.rs:375`, `agent_tools/command_run.rs:838`, `peer_outbound.rs:286` | `engine-link` |
| pairing (`mast peer add`) | `apps/mast/src/peer_cli.rs`, a pairing code, not the bearer | unchanged (not a bearer connection) |
| `mast mcp --peer NAME` | `crates/mcp/src/mast.rs` | `mcp` (allowlist only) |

The UI does not dial the pairing listener (it uses the engine's own socket), so
it is unaffected. An older client, a hand-rolled one, or a stock `mast mcp
--peer` that omits the tag is read-only. The tag is self-declared, which fits the
threat model: late writes by an agent through Mast's tools, not a hostile agent.

### 4. The route for agents

The local `mast-agent` server gets an optional `peer` argument on the tools that
need a peer server today; with it the tool runs against a `Mast` view whose
calls go out as `peer_call` (writes) or `peer_call` with `snapshot: true`
(reads). `peer_push_branch` and `peer_fetch_branch` are available on the local
server when `peer` is given. Claude Code and Codex get the same `mast-agent`
server from the same injection; the test asserts the injected server of each
(Claude Code's MCP JSON, Codex's `config.toml`) exposes the `peer` argument.

### 5. Migration, in the same release

- The `mast mcp --peer` server hides its write tools from its catalog and its
  tool text for the remaining tools says "peer writes go through the `peer`
  argument of the `mast-agent` server".
- The peer-link guide (`docs/internal/peer-link.md`) is rewritten: a direct
  registration is read-only; dispatch is `peer_push_branch` and `create_chat`
  with `peer` on the `mast-agent` server.
- `AGENTS.md` and the coordinator instructions that name the `mast-peer-*` write
  tools (this release's Managers use `mast-peer-fedora` `create_chat` and
  `send_message` today) are updated, and the coordinator is told before the change
  lands.
- Callers that break: a human running a writing tool through `mast mcp --peer` by
  hand (the same binary as an agent's, so they cannot be told apart); an agent that
  still calls the direct write tools. Reads, `list_devices`, `list_projects` and the
  non-mutating tools are unchanged, as are the UI and the engine's own link.

### Settlement argument, path by path

The claim: the successor is released only when no write the predecessor started can
still change B. For a write with a record on A, that holds on each way the record
can end:

| How the record ends | Why no write can still land |
| --- | --- |
| Clean reply from B | B's handler has returned; the effect is complete. |
| `applied` answer | B stored `applied` after `handle` returned; complete. |
| `refused` for an unseen key | Under B's ledger lock the tombstone was written with no `running` entry for the key; any later arrival of the call finds the tombstone and is refused. |
| `settled` after a B restart | A key `running` at B's start has no executor (the process that ran it is gone), so nothing can still apply it; the effect is final, though unknown. |
| `pending` | Not an end: A keeps asking; the count stays. |
| A restarts with a record | The record is on disk, counted by the hold; the sweep resumes the asks and never resends. A call B received before is answered `applied`, `pending` or `settled`; one B never saw is tombstoned. |
| The link is cut or the call times out | The record becomes `unknown`; only B's answer ends it, as above. |
| The pairing is revoked on B | New calls are refused at once (`revoking`); `running` keys drain first; only after the drain does B answer terminal `pairing-revoked`, which A reads as `refused` for the rest. A caller never reads a terminal outcome while a handler runs. |
| B is an older build | A refuses the write before sending (no capability); nothing is sent, so nothing can land. With a stale capability the keyed call is answered method-not-found, which dispatches nothing; the record clears as `refused` and there is no bare-method fallback. |
| A connection opened before a revocation | Its next keyed call checks the pairing under the ledger lock and is refused; calls admitted before the revocation are drained before any terminal answer. |
| B starts while keys are `running` | Startup marks them `settled` before the listener accepts any connection; a second engine on the data folder cannot start. |
| The recipient's later turn on B | Not an effect of the sender: once the enqueue is durably accepted and deduplicated at B, the recipient's own turn is independent (the Manager's ruling). |
| B is replaced or loses its ledger | A key B has no record of is unseen: it is tombstoned and refused. A write B applied before losing the ledger is the one case B cannot answer for; the ledger is durable, and its loss is a B data-loss event, stated as out of scope. |
| A user clicks anything | Nothing: the Required Action only asks again. |

Writes with no record (snapshot reads; `PeerGitPut`, `PeerGitBundle`) have no
effect to settle, so the successor is not held for them.

### Mixed versions

A peer advertises a capability, `peer-keyed-call-v1`, when it has `PeerKeyedCall`,
`PeerCallOutcome` and `PeerCallAck` and enforces the allowlist.

- **Old peer B, new A.** B serves the compatible reads. An agent write
  `peer_call` to it is **refused before anything is sent**, with an actionable
  message ("Update Mast on <peer> to run agent writes through this device; reads
  still work"), because B cannot answer an outcome query, so a write could not be
  fenced. Nothing is held and nothing is recorded. A legacy direct registration
  still reaches an old B (an old B enforces nothing), which is why the activation
  order below updates B first and resumes peer writes last.
- **New B, old direct registration** (an older `mast mcp --peer` that does not
  tag): it is untagged, so B gives it the read allowlist only. It cannot bypass the
  fence.
- **New B, old A.** An old A's engine links do not tag, so B treats them as readers
  and their writes (Lead launch, report ack) fail until A is updated. Update A in
  the same handover; the activation order covers it.
- **Durable tracking** is limited to agent mutations that can outlive takeover: the
  five recorded write methods. Local user operations keep their permissions and are
  not recorded.

### Threat model

The fence stops a predecessor's late writes through Mast's tools. An agent that
goes round them (raw shell, `curl` with the pairing secret) is out of scope.

## Activation runbook (for the quiet handover with a06200c6)

Peer writes stay off until every step is verified, in this order:

1. **Quiet point.** No chat is mid-write to a peer: no worker launch in flight, no
   `peer_push_branch`, and no hand-off pending. Stop dispatching to the peer.
2. **Update the peers (B first).** Install this build on each participating peer
   endpoint (the Fedora machines) and restart `mast headless`. On A,
   `mast peer list` shows each peer's capability; every peer must show
   `peer-keyed-call-v1`. An old peer keeps serving reads and refuses agent writes.
3. **Update A** (the Mac) to the same build and restart it, so its engine links
   tag as `engine-link`.
4. **Verify the authenticated path for active launchers, on both harnesses.** In a
   Claude Code chat and in a Codex chat on A: call `create_chat` with `peer:
   fedora` and `send_message` to that worker through the `mast-agent` server and see
   them land on B; confirm the same call from a handed-off chat is refused; confirm
   a write through the direct `mast-peer-fedora` registration is refused with the
   route message while its reads work.
5. **Migrate the callers.** The documents below are updated in this same change;
   running Managers re-read them at the handover, and the Work Outline coordinator
   instructions that name `mast-peer-*` write tools are updated by proposal
   (`work_outline_propose_instruction`) for the Manager and the user to accept.
   Direct `mast mcp --peer` registrations stay (reads) and need no re-registration.
6. **Resume peer writes.**

Documents changed in the same commit as the code: `docs/internal/peer-link.md`
(dispatch uses `peer_push_branch` and `create_chat` with `peer` on the `mast-agent`
server; a direct registration is read-only; the activation order) and
`docs/mcp.md` (the `peer` argument and the read-only direct server). There is no
`AGENTS.md` in this repository; the agent and coordinator instructions that name
the `mast-peer-*` write tools live in the Work Outline instructions and the
Managers' own configuration, and are covered by step 5.

## Where each guarantee is enforced, path by path

| Path | Who refuses a stale predecessor | What holds the successor |
| --- | --- | --- |
| `peer_call` write | the **local engine**, at admission, before anything is sent | the durable record and count, until a clean reply or an outcome answer from B (`applied`, or `refused` with a tombstone) or `settled`, never by a user's release |
| `peer_call` snapshot read | the local engine, at admission | nothing (no effect) |
| a stock `mast mcp --peer` registration writing directly | the **peer engine** (read-only for an untagged or MCP-tagged connection) | nothing is needed: no write is accepted |
| UI, the engine's own link | not refused (no agent identity) | n/a |

## Per-method keys

Every write is keyed by the engine-minted call key, so one mechanism covers them.
The method's own idempotency is the second line against duplicates from an
agent's own retry of a failed `peer_call` (a retry mints a new call key).

| Method | Call key | What B answers to `PeerCallOutcome` | The agent's own retry is safe because |
| --- | --- | --- | --- |
| `Mutate` (`createChat`, `setChatArchived`, `renameChat`, ...) | call key | applied + stored reply, or tombstone | `createChat` carries the chat id; the rest are set-state |
| `QueueCommand` | call key | applied + stored reply, or tombstone | the command id dedupes |
| `QueueMessage` | call key | applied + stored reply, or tombstone | the message id dedupes |
| `ReportToParent` | call key | applied + stored reply, or tombstone | the report's own id dedupes |
| `PeerGitApply` | call key | applied + stored reply (the applied ref), or tombstone | the transfer id: applying the same bundle twice is a no-op |
| `PeerGitPut`, `PeerGitBundle` | not recorded (no effect) | n/a | n/a |

## Cases and one named test each

Every test below runs twice, once with a chat configured for Claude Code and once
for Codex on engine A, through `Tools::call_value`. They use two real engines (A and
a peer B on a loopback listener, as in `crates/mcp/tests/peer_worker_handoff.rs`) and
gated hooks, not sleeps.

1. **Stale reference.** A predecessor's `peer_call` sent before the commit and
   arriving after it is refused by A: nothing reaches B. A peer that is not
   saved, a link that is gone, and a saved pairing B has revoked (401 at the dial)
   each fail with their own error, send nothing, record nothing and leave no
   count.
   Test: `a_stale_predecessor_peer_call_is_refused_locally_and_reaches_no_peer`.
2. **Direct registration cannot write.** A direct `mast mcp --peer` connection (a
   real `is_peer()` `Mast` through `Tools::call_value`) and an untagged client are
   refused by B for every mutating tool, for a chat that was handed off and for one
   that was not, while a user call over the engine's link and the successor's
   `peer_call` both work. Proves requirement 2.
   An untagged client is refused everything outside the allowlist, and a keyed call
   with `targetDeviceId` is refused. Test:
   `a_direct_peer_registration_cannot_write_while_users_and_the_successor_still_can`.
3. **Admitted work at hand-off, delayed delivery.** A `peer_call` held at the peer
   (hook in B's keyed-call handler) after A admitted it: the record stays, the stop
   is not recorded and the successor does not start until B has replied; the effect
   is on B once and the successor starts once.
   Test: `a_peer_call_admitted_before_the_commit_holds_the_successor_until_the_peer_replies`.
4. **Unknown outcomes.** (a) The link is cut after B received the call, with B's
   keyed-call handler held mid-execution by a hook: the record becomes `unknown`,
   A asks while B is still running, the answer is `pending` and **no tombstone is
   written**; when the hook is released the effect lands once, the next ask answers
   `applied`, and only then is the successor released. (a2) B restarts while the
   call was `running`: B marks the key `settled`, A's ask is answered `settled`, the
   successor is released and no effect lands later. (b) The call never reached B:
   the outcome query tombstones the key, B refuses a late arrival, and the
   successor is released. (c) The call timeout fires: the engine starts asking,
   nothing is released. (d) B is unreachable: the successor stays held, a notice
   after five asks, a Required Action after ten; "Ask again now" asks once more and
   releases nothing, and the record clears only when B answers. (e) The pairing is
   revoked on B: asks get `pairing-revoking` (read as `pending`) while the running
   keys drain, then `pairing-revoked`, which clears every record of that peer as
   `refused`. A bare 401 keeps the records held. (f) B is an older build without keyed-call support: see "Mixed
   versions".
   Tests: `a_link_cut_after_the_send_gets_pending_while_the_peer_still_runs_it_and_no_tombstone`,
   `a_peer_restart_while_a_call_was_running_answers_settled_and_nothing_lands_later`,
   `an_unseen_call_is_tombstoned_and_a_late_arrival_is_refused`,
   `a_call_timeout_starts_asking_and_never_releases_the_successor`,
   `an_unreachable_peer_keeps_the_successor_held_and_the_required_action_never_releases_it`,
   `a_revoked_pairing_clears_pending_writes_as_refused` and
   `a_peer_without_keyed_call_support_serves_reads_and_refuses_agent_writes_with_an_upgrade_message`.
4a. **Revocation, startup and stale capability.** An old connection (opened before the
   revocation) sends a keyed call after it: refused, and the calls admitted before it
   drain first; a keyed call racing a revocation is either admitted (and drained) or
   refused, never admitted afterwards; a restarted B settles `running` keys before it
   accepts the first connection; a second engine on the same data folder is refused;
   an old peer behind a stale capability answers method-not-found, nothing is
   applied and the record clears as `refused`. A `revoked` pairing is permanent:
   a prune run after the 7-day window still leaves it `revoked`, and a keyed call
   on it is refused; re-pairing the same two devices creates a new pairing scope,
   and a key used under the old scope is unseen under the new one (fresh keys, no
   tombstone or ledger entry carries over).
   Tests: `a_keyed_call_on_an_old_connection_after_revoking_is_refused`,
   `a_restarted_peer_settles_running_keys_before_it_accepts_a_connection`,
   `a_second_engine_on_the_same_data_folder_is_refused`,
   `an_old_peer_behind_a_stale_capability_answers_method_not_found_and_the_record_clears_as_refused`,
   `a_revoked_pairing_is_never_pruned_and_never_admits_a_call_again` and
   `re_pairing_after_a_revocation_creates_a_new_scope_with_fresh_keys`.
   Tests: `an_old_connection_cannot_write_after_a_revocation_and_running_keys_drain_first`,
   `a_keyed_call_racing_a_revocation_is_admitted_and_drained_or_refused`,
   `startup_settles_running_keys_before_the_listener_accepts_a_connection`,
   `a_second_peer_engine_on_the_same_data_folder_is_refused` and
   `a_stale_capability_on_an_old_peer_applies_nothing_and_clears_the_record_as_refused`.
5. **Replay.** A replay of the hand-off while a `peer_call` is pending changes
   nothing: same successor, no second turn, no second effect on B (the engine never
   retries a keyed call, and B returns the stored reply for a key it applied).
   Test: `a_hand_off_replay_with_a_peer_call_pending_changes_nothing_on_the_peer`.
6. **Restart.** The engine restarts with a `peer_call` in flight or `unknown`: the
   record survives, the successor stays held, the startup sweep resumes the outcome
   query (it does not resend), the record clears on B's answer, and the successor
   starts exactly once and the predecessor is not resumed.
   Test: `a_restart_with_a_peer_call_pending_holds_the_successor_until_the_peer_answers`.
7. **Cancellation and disconnect.** A user's Stop, the hand-off's interrupt, engine
   shutdown and the caller's connection closing (the calling MCP process killed
   mid-call) do not cancel an admitted `peer_call`: the task owns the count and the
   record, which stay held until B replies or answers.
   Tests: `a_stop_of_the_predecessor_does_not_cancel_an_admitted_peer_call` and
   `killing_the_calling_connection_mid_call_keeps_the_count_until_the_peer_replies`.
8. **Real dispatch through the real injection.** The `mast-agent` server injected
   for a Claude Code run (its MCP JSON) and for a Codex run (its `config.toml`)
   both expose the `peer` argument; `Tools::call_value` with `peer` performs
   `create_chat`, `send_message`, `report_to_parent`, `interrupt_chat`,
   `respond_to_input`, `archive_chat` and `peer_push_branch` on B through
   `peer_call`; the same call with a handed-off chat's token is refused.
   Test: `peer_dispatch_works_through_both_injections_and_is_refused_after_hand_off`.

## Not in scope

- Reads the peer server makes on its own (`list_devices`, `list_projects`) stay on
  the direct registration.
- The known gaps already accepted by the Manager (the `final_handback` wake,
  `mast_manage` and `quota_status`, the 30 second launch cap, the peer Lead
  hold).
- e670aa9d's three residuals.
