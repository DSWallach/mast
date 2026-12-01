# IS-T4 acceptance and failure matrix

Retire directive copies everywhere, plus the import scanner (Rev 7 §9.8, §9.9 E2; design §5.3 and §9). This is the expected-outcomes record the reviewer agrees before any durable code lands. Re-review checks each changed path against these rows, not only the latest diff.

Base: `origin/v0.3.0` at `06ca62ae4` (IS-T1 landed). Status: **revision 6, awaiting re-review.** Revision 2 (`e91e85a8c`) answered the reviewer's 16 changes at `4217575df` and the coordinator's calls on Q1–Q5. Revision 3 (`c11a6c72a`) applied R1–R8. Revision 4 (`654ac83f5`) fixed three defects in D11's RPC text. Revision 5 (`7a43c4d72`) restated caller authorization as transport-based (R13) and added the touched routing files and the routing-completeness test (R14). Revision 6 closes the assistant `mast_manage` route and names the capability constant (R15). No production code exists yet.

## 1. What exists and what IS-T4 adds

IS-T1 gives the ledger: rows `directives`, `directiveCopies`, `directiveSetRevisions`, status derived at read time by `resolve_directives`, and `recordDirectiveCopy`. Four facts shape this task:

- **Status has no writer.** A directive turns `Superseded` or `Expired` because every device runs the resolver on synced rows. Nothing fires when that happens. Retirement is therefore **level-triggered**: a reconcile compares each copy's desired state with its recorded state and acts on the difference. An edge-triggered hook on approval would lose the case where the reply, the host or the sync was missing at that moment.
- **`DirectiveCopy.retired_at` is read but never written.** IS-T4 adds the write: a state-based `retireDirectiveCopy` op on `WorkOutlineMutate` and one additive `retirement` object on the copy row (D9).
- **A copy row is agent-supplied text.** `locator` (512 chars) and `deviceId` come from `directive_record_copy`, and the row syncs to every peer. It is a request, never an authority to touch a file.
- **The resolver can read a never-approved directive as `Expired`.** An agent-only proposal with `expiresWhen: At{at: 1}` resolves `Expired`, and `is_retired()` is then true. The reconcile must not trust `is_retired()` alone (D1).

IS-T4 adds:

| Piece | Where (planned) |
|---|---|
| Copy reconcile (retire and restore), per-kind writers, `retireDirectiveCopy` op, `retirement` object | `crates/engine/src/directives/retire.rs` (new), `crates/doc/src/registry/work_outline/directives.rs`, `crates/proto/src/directives.rs` (additive) |
| Memory writer behind an allowlist, home root injected | `retire.rs` |
| `OwedUpdate` rows and their clearers for artifacts, repo docs and files | `crates/engine/src/living_docs/{store.rs,summary.rs,mod.rs}`, `crates/proto/src/project_document_inventory.rs` (additive `key`) |
| Instruction edit and remove proposals paired with the review | `retire.rs`, a pairing helper in `review_directives` (D10) |
| Live-chat notice payload | `retire.rs`, delivered through IS-T2's entry point (§6) |
| Local hook that triggers the reconcile on peer connect | one call site, candidate `peer_link.rs`. **No peer forward and no `peer_outbound.rs` change.** |
| Three user-facing RPCs, which IS-T3's UI calls: `DismissDirectiveCopy`, `DismissOwedUpdate`, `ImportDirectives` | method constants in `crates/rpc/src/lib.rs`; names added to the existing directive arm in `crates/engine/src/rpc.rs`, to `rpc/directives.rs::directive_rpc` and to `forwardable` in `rpc/forwarding_policy.rs`; plus a capability gate (D11). Backend owns them; IS-T3 owns the buttons. |
| Import scanner | `crates/engine/src/directives/import.rs` (new) |
| Per-copy state and `conflictPairs` on `ListDirectivesReply` | `crates/proto/src/directives.rs` (additive), read side only |

## 2. Design decisions this matrix assumes

- **D1. One level-triggered `reconcile_copy`, ever-in-force only.**
  - **Function.** `reconcile_copy(copy)` resolves the directive's status fresh, compares desired and actual state (file marker, index line, row), applies one step, re-resolves before writing the row, and loops to a bounded fixpoint (at most 4 steps per copy per pass). Retire and restore are the same function, so they cannot interleave.
  - **Ever in force.** The desired state is "retired" only when the directive was ever in force: an `approval` is recorded, or the source is a verified `userMessage`, or the directive is `Superseded` by an in-force source **and its own source is not agent-created**. The third arm covers the C2 case: an imported, never-approved PM-007 that a user-cited directive replaces. It is allowed only for a target with an `approval`, a `userMessage` source, or an `import` or `instruction` source. A target whose source is `agent` or `unknown` with no approval never qualifies through it, because an agent could otherwise create D-a holding a file's text, record a copy of that file, then cite any real user message in a D-b that supersedes D-a; the relatedness check would pass because the agent controls both texts. An agent-only directive that resolves `Expired` (`expiresWhen: At`) or `Rejected (unreviewed)` never touches a copy. This is the filter IS-T2 adopted, narrowed.
  - **Relatedness.** A file is touched only if it relates to the directive: `copy.hash` equals the file's current sha256, or the §5.2 token matcher scores the file body against the directive's text at or above its existing threshold (0.35). Otherwise the copy is `refused: unrelated`. A forged locator therefore cannot get an unrelated memory file bannered.
  - **Triggers.** Local ledger change, startup, peer connect and a synced batch applying. Triggers are single-flight and coalesced per Space, so a reconnect storm runs one pass. A pass handles at most 64 copies and resumes on the next trigger.
  - **Clock margin.** An `At` expiry counts for the reconcile only once it is 10 minutes past on the local clock. The resolver's own status is unchanged. Residual skew between devices larger than that margin is accepted; the effect is a retirement or restore a few minutes late on one device, which the next trigger corrects, and it is never a flap because both directions use the same margin.
- **D2. `retirement` is written last.** It means "the owning host confirmed every step". "Done" for a memory copy is: marker present **and** index line rewritten. Any prefix of the steps is finished or undone by the next reconcile, never repeated.
- **D3. The banner is the idempotency marker, and retire and restore are one operation.**
  - **Marker.** The writer adds frontmatter `metadata.status: superseded`, `metadata.supersededById: <directive id>`, `metadata.terminalState: inForce|expired|retired`, `metadata.supersededBy: <label, for people>`, `metadata.retiredIndexLine: <original MEMORY.md line, or empty>` and `metadata.retiredFrom: <sha256 of the pre-retire file>`. It adds one first body line `SUPERSEDED <date> by <label>: <new text>`. It never deletes content. Comparison uses `supersededById` **and `terminalState`**, never the label, because a label can change on a cross-peer collision (`D-n.xxxx`) and a suffix such as "(expired)" goes stale when the terminal's state changes. A mismatch on either rewrites the one banner line in place.
  - **Terminal replacement.** The banner names the terminal replacement. Follow `by` links until a directive that is not `Superseded`. With several `by` links or a diamond, take the earliest-created terminal for the id and list all terminals sorted in the text. If the terminal is `Expired` or explicitly retired, the old rule is **not** restored (links count whenever the source's base was approved or provisional), and the banner reads `superseded by D-9 (expired)`. A changed terminal rewrites the one banner line in place; there is never a second banner.
  - **Retire order (file, index, row).** (1) Write the file with the marker, which now holds the only copy of the original index line. (2) Rewrite the `MEMORY.md` index line. (3) Write `retirement`. A crash after (1) leaves a marker with an unrewritten index, and the reconcile finishes (2) and (3). A crash after (2) finishes (3). The original line is in the marker before the index changes, so no crash loses it.
  - **Index line form.** The retired line keeps the original link and replaces the hook: `- [Desktop build capacity](desktop-build-capacity.md) — 4 slots (a–d)` becomes `- [Desktop build capacity](desktop-build-capacity.md) — SUPERSEDED by D-3`. A line with no ` — ` hook gets ` — SUPERSEDED by D-3` appended. A file with no index line stores an empty `retiredIndexLine` and nothing is rewritten.
  - **Restore order (index, file, row).** (1) Restore the index line from `retiredIndexLine`. (2) Strip the marker and banner line. (3) Clear `retirement`. A crash after (1) leaves a marker whose index is already restored, and the reconcile finishes (2) and (3).
  - **Restore is conservative.** It strips only a marker and banner that still match what the writer produced. If either was edited afterwards it leaves the file alone and records `editedSinceRetire`. It never guesses.
  - **Restore can run at any time.** A user-cited source can be rejected even after the 24 hour auto-confirm, because auto-confirm writes no approval and a rejection is still accepted. The reconcile therefore has no "too late to restore" state.
  - **Race-free.** Each file's reconcile runs under a per-path mutex. `MEMORY.md` has a per-directory mutex, because two retirements in one directory read-modify-write it. The reconcile reads ledger state inside the lock, so a decision made before a rejection cannot be applied after it. Writes are temp file plus rename and only if the file's hash equals the hash read. A mismatch re-reads and decides once more, then leaves the copy pending as `changedDuringWrite`.
- **D4. Only the owning host writes files, only inside an engine-computed allowlist.**
  - **Who.** The engine whose device id equals `copy.deviceId`. A peer never writes another host's file.
  - **Default roots.** `<home>/.claude/projects/<key>/memory/` for project keys **bound to the Space**: the keys of the Space's project folders and their worktrees. It is never `projects/*`, so another project's private notes are neither rewritten nor read by the import scanner (which uses the same scope).
  - **Key encoding.** The external-import scanner has no folder-to-key function (it globs `projects/*/*.jsonl`), so IS-T4 defines one, matching how Claude Code names these directories: take the canonical absolute path and replace every character outside `A–Z a–z 0–9 -` with `-`. Fixtures, checked against real directory names on the Mac: `/Users/david/Work/mast` gives `-Users-david-Work-mast`; the worktree `/Users/david/Work/mast/.worktrees/v030-is-t4` gives `-Users-david-Work-mast--worktrees-v030-is-t4` (the `/` and the `.` each become `-`). A key is bound to the Space only if it equals the encoding of a project folder or worktree the Space knows. Characters beyond `/` and `.` are re-verified against real directories on each host at implementation, and a mismatch is a missing allowlist entry (a refusal), never a widened one.
  - **Setting (Q1, in scope).** One engine setting adds directories. Its roots go through the same canonical checks as the defaults and are re-checked at write time. A path never comes from a row, a tool argument or a peer.
  - **Home.** The home root is injected into `retire.rs`. A root of `/` (the fallback when HOME is unset) is refused.
  - **Refusals.** A refused copy records `refused` with a reason and is retried only when the row, the directive state or the allowlist setting changes.
- **D5. Each `OwedUpdate` row is written by the engine that hosts the doc (Q2),** idempotent on `(directive id, doc id)`. The store is per engine and not synced, so a doc on another device gets its row from that device's reconcile. A Space-root directive writes to the ledger of the project that owns the doc (`owner_scope_item_id`), or for an untracked doc the project of the chat that recorded the copy. The state a doc copy shows is `owed`, never `retired`, because the doc still holds the stale text until someone updates it.
- **D6. Notices (Q5).** IS-T4 defines the notice payload text and sends nothing itself. After IS-T2 lands it hands IS-T2's live-delivery entry point one message per (chat, revision) that carries every retirement in that revision. IS-T2 owns the delivery key. IS-T4 lands after IS-T2.
- **D7. Import writes only `proposed` rows.** Per design §9.2, everything imports as `proposed`, Work Outline instructions included (source `instruction {instructionId}`), because the unchanged resolver reads a row as in force only with a recorded user approval or a verified `userMessage` source, and only the user can approve.
  - **Import epoch.** A row's id derives from `(source locator, content hash, epoch)`. The epoch starts at 0. Re-import after the 7-day unreviewed expiry bumps the epoch **only** for rows that read `Rejected (unreviewed)`, never for a row with a recorded `rejection`, and writes a new row at epoch n+1. Parameters are deterministic so the same id always has the same `inputsHash`.
  - **Conflict pairs** are computed from the rows at read time (the §5.2 matcher over imported and existing rows and live instructions) and returned on `ListDirectivesReply`. Nothing stores them.
  - **Residual.** An accepted `instruction`-source row duplicates a live instruction (design §3.3 wants a rule stored once). IS-T3's card shows such a row as "already an instruction"; IS-T4 does not deduplicate.
- **D8. Doc ids for files outside the repository are `file:<deviceId>:<absolute path>` (Q3), and `file:` rows are never read.** One build/parse helper splits once after the device id, so a path with colons or a `C:\` path parses. Neither `repo:` (`strip_prefix`) nor `artifact:` (`starts_with`) matches. `file:` rows are inert to land and drift: `check_drift` excludes them so their id is never passed to `read_doc`, and the reconcile never reads them either. They clear only by reversal or a user dismissal.
  - **Read policy for the delta clearer.** The reconcile may read only: a `repo:<path>` doc, after normalising the path and refusing an absolute path, any `..` component or a symlink that leaves the repo, then joining it to the project's repo root; and an `artifact:` doc through the artifact store. Nothing else is read.
- **D9. One additive `retirement` object per copy.** `retirement {at, byDeviceId, outcome, reason, opId}` is a single last-writer-wins value, so the outcome and its time are never torn. `outcome` is a lenient enum: `retired`, `owed`, `refused`, `missing`, `unrelated`, `changedDuringWrite`, `editedSinceRetire`, `orphanedDevice`, `dismissed`, `unsupportedKind`, `overCap`. Copies of one directive are ordered by `(recordedAt, id)`; the first 32 are processed. Copy 33 and later are untouched and read `overCap`, which the data and the prompt's "N more" show. The existing `retiredAt` is set in the same upsert when the outcome is `retired` and cleared when restored. A new capability flag, `directive-retire-v1` (constant and advertisement in D11, R15 item 3), lets a view show "peer cannot retire" for a peer without it. A copy whose device is unknown or unpaired reads `orphanedDevice`, and the user can dismiss it, which writes `dismissed`.
- **D10. Authorization and the review pairing.**
  - `retireDirectiveCopy` is state-based: it re-resolves the directive's status at apply time and refuses unless the directive is retired and ever in force. It is accepted only from a system actor whose `device_id` equals `copy.device_id`. Agents and users cannot call it. `record_directive_copy` and the agent authorization helper do not check `device_id`; that is acceptable only because of the allowlist and relatedness checks (D1, D4).
  - `dismissDirectiveCopy` is a separate op that only a user actor may call. It writes `retirement.outcome = dismissed` for an `orphanedDevice` or `overCap` copy or an instruction copy the user chose to leave. It never touches a file.
  - Every new `WorkOutlineMutation` variant (`RetireDirectiveCopy`, `DismissDirectiveCopy`) carries **boxed** params, as the last two commits did for directive params, to keep `EngineRpc::handle`'s stack small.
  - IS-T1 and IS-T3 already share `review_directives`. IS-T4 adds only a pairing helper there that commits the paired instruction proposal in the same batch.
- **D11. Three user-facing RPCs (coordinator call).** `DismissDirectiveCopy`, `DismissOwedUpdate` (calls `clear_delta`) and `ImportDirectives` (starts the scanner) have no other entry point: the UI cannot call a per-engine store or a function. Backend owns them and IS-T3's UI calls them. IS-T4 adds **no new peer-forward code**: it uses the existing `targetDeviceId` forwarding.
  - **Stack rule.** The arms follow the STACK RULE at the top of `impl RpcService for EngineRpc`. `handle`'s future must not grow, so IS-T4 adds the three method names to the existing directive arm and to the match in `rpc/directives.rs::directive_rpc`, a plain fn that returns a boxed future (the pattern `launch_peer_lead` uses). No large future is awaited in `handle`'s own frame. The guard is `agent_tools::assistant_management_*`, which aborts with a stack overflow, and only under `cargo nextest run --workspace` (feature unification; see `docs/internal/testing/baseline-2026-11-28.md`). There is no separately named stack-size test, so the final workspace GO (§8) is the check, and its result is reported.
  - **Caller authorization is by transport.** `handle(method, params)` carries no caller identity, so a handler cannot check "is this the local user". Authorization is instead where the methods exist: only on the control RPC surface, which is reached by an authenticated user or relay session. Agent tokens reach only the agent-tool path (`AUTHENTICATE_METHOD` and the tool catalog), which does not expose these methods. A test asserts that no agent tool in any role catalog (Manager, Lead, coordinator, worker, Verifier) names a dismiss-copy, dismiss-owed-update or import-directives tool. The dismissals then write as the user actor and the import as the system actor (below).
  - **The assistant bridge is a second route, so it is closed separately (R15).** The personal-assistant `mast_manage` bridge acts as the user and re-enters `handle`, and it can also reach the mutation path through `WorkOutlineMutate`. Three one-line closures:
    1. A test asserts that `mast_management::operations()` (`crates/proto/src/mast_management.rs`) lists none of the three methods, by RPC name or by op tag.
    2. `is_directive_op` (`crates/doc/src/registry/work_outline/directives.rs`) lists `retireDirectiveCopy` and `dismissDirectiveCopy`, and `is_directive_mutation` matches the two new `WorkOutlineMutation` variants, so the dispatcher's directive-op authorization applies to both before agent or admin policy. `dismissDirectiveCopy` is then refused for an agent or an admin-granted assistant, as a non-user `reviewDirectives` is today, and `retireDirectiveCopy` is refused for anyone but the owning device's system actor. A test sends each op from the wrong actor kind through `WorkOutlineMutate` and expects the refusal.
    3. The capability constant `DIRECTIVE_RETIRE_V1: &str = "directive-retire-v1"` is named in `mast_proto::capabilities` (`crates/proto/src/workspace.rs`, beside `DIRECTIVE_LEDGER_V1`). Engines advertise it by listing it in `capabilities::CURRENT`, which `current()` stamps at boot, and the exact-list boot-stamp test in that file gains `"directive-retire-v1"`. The forwarding gate in D11 reads it with `device.supports(...)`.
  - **Touched files for routing.** The method constants go in `crates/rpc/src/lib.rs` (`methods`). The three names are added to `forwardable` in `crates/engine/src/rpc/forwarding_policy.rs` (used at `rpc.rs:2501`). They are added to the existing directive arm in `rpc.rs` and to `directive_rpc`, with the arm's pattern kept on one line, because the routing-completeness test reads arms line by line.
  - **Routing-completeness test.** The existing `every_rpc_method_has_a_route_and_consistent_forwarding_policy` (`rpc/routing_completeness_tests.rs`) reads every constant in `crates/rpc/src/lib.rs` and requires a route for it in `rpc.rs`, and a route for every route's constant. It therefore fails until the three constants, the arms and the `forwardable` entries all exist and agree, and IS-T4 relies on it. It also adds an assertion in `rpc/tests.rs`, next to `work_outline_methods_are_local_not_forwardable`, that the three methods are `forwardable` and are not stream methods.
  - **`ImportDirectives` writes as the system actor, never the user.** A user-actor `proposeDirective` is approved at creation (registry `propose_directive`), which would make every imported row in force. The RPC only authorizes and starts the scanner. The scanner issues its `proposeDirective` mutations with the **system actor**, whose only permitted sources are `import {locator}` and `instruction {instructionId}` (IS-T1's write table), so every row lands `proposed`, with no `approval`, whoever triggered it. A test calls the RPC as the user and asserts all rows are `proposed` with a system `createdBy` (A5, A9).
  - **`forwardable` classification.** The three methods are added to `forwardable`, because each acts on state that lives on a particular device, and the UI may be attached to another one:
    - `DismissOwedUpdate` changes the per-engine living-docs store of the engine that hosts the doc, which a peer's ledger does not share. The caller sets `targetDeviceId` to the hosting device (the device in a `file:<deviceId>:` id, or the project owner device). An engine that receives it for a doc it does not host refuses with a typed "not hosted here" error and changes nothing.
    - `ImportDirectives` reads the files and artifacts of the engine it runs on (D4's allowlist is per host), so it is addressed to the device to scan; the rows it writes are synced.
    - `DismissDirectiveCopy` writes one synced registry row and its precondition is re-resolved at apply time, so any replica may take it. It is forwardable for consistency with the other directive writes.
    - The forwarding block in `handle` gates a target that lacks the new capability `directive-retire-v1` (D9) with "Update Mast on that device", as it does for `PROJECT_DOCUMENT_INVENTORY`. The gate is a plain synchronous helper, not a new future in `handle`'s frame.
  - Because `rpc.rs` changes, the final workspace `nextest` GO returns (§8).

## 3. Acceptance cases (from the item description)

| # | Case | Expected result | Test (planned) |
|---|---|---|---|
| A1 | An injected temp home holds the C2 and C4 memory files (with their bound-key directory) plus an unregistered neighbour. Retire D-7 (C2) and the C4 directive. | Only the two registered files change. The neighbour and every other `MEMORY.md` line are byte-identical. Each rewritten file has the D3 marker. The rewritten index line is exactly `- [Desktop build capacity](desktop-build-capacity.md) — SUPERSEDED by D-3` for the C2 fixture. | `directives::retire` unit test. |
| A2 | A copy whose locator is outside the allowlist: absolute path elsewhere, `..` escape, a symlink inside the dir pointing out, a directory, `MEMORY.md` as the body target, another project key's memory dir, a non-UTF-8 or BOM or CRLF file. | Refused. Nothing written. The copy shows `refused` with a reason. Not retried until the row, the directive state or the setting changes. | Same module; one case per escape. |
| A3 | A copy on the MacBook while it is offline, then reconnect. | The retiring directive is visible on the desktop at once. The data reports the copy as pending on the MacBook. On reconnect the MacBook's local reconcile retires the file and writes `retirement`; the data then reports retired. | Engine test with two registries and a simulated connect hook (no RPC). |
| A4 | An artifact or repo doc copy of a retired directive. | One `OwedUpdate` row with a `DocDeltaRef` keyed `directive:<id>` and summary "D-n supersedes D-m: replace '…' with '…'". The next `manager_prompt` hand-off section lists it. The copy state is `owed`. | `living_docs` plus `automatic_manager_handoff` prompt test. |
| A5 | Import today's Manager status (fixture: 5 Decisions and 4 Standing preferences bullets). | Exactly 9 `proposed` directives, none in force, each with no `approval` and a system `createdBy` (the import runs as the system actor, D11). "Recent user requests" and "Open questions" are not imported. The PM-007 ("One job per slot a/b/c, cap 3 total") against the Space root slot rule pair is returned in `conflictPairs` with both texts and both locators, computed from the rows. | `directives::import` test over fixtures under `crates/engine/tests/fixtures/directives/`. |
| A6 | Import twice, after a partial run, and after the 7-day expiry. | The second run adds no rows. A partial run finishes only the missing ones. After expiry, rows reading `Rejected (unreviewed)` are re-imported at epoch 1; a row the user rejected is not; a row still proposed is not. | Same module. |
| A7 | An agent-only directive with `expiresWhen: At{at: 1}` and an agent-recorded `claudeMemory` copy of a real file. | It resolves `Expired`, yet the file and `MEMORY.md` are untouched and the copy shows no diagnostic (it was never in force, so any earlier diagnostic is cleared and `refused` is not shown). | `directives::retire`. |
| A8 | An agent creates D-a holding a real memory file's text, records a copy of that file, then cites a real user message in a D-b that supersedes D-a. | D-a resolves `Superseded` but its source is `agent` with no approval, so it is not ever in force. The file and `MEMORY.md` are untouched and the copy shows no diagnostic (never in force, so any earlier diagnostic is cleared and `refused` is not shown). The same chain with D-a imported (`import` source) retires normally. | `directives::retire`, next to A7. |
| A9 | The user dismisses a delta, dismisses an `orphanedDevice` copy, and starts an import, each through its RPC. | Each acts once and idempotently. No file is touched by a dismissal. The import RPC starts the scanner and returns its row ids, and every row is `proposed` with no `approval` and a system `createdBy`. No agent tool exposes any of the three (catalog test), agent tokens reach only the agent-tool path, `mast_management::operations()` lists none of them, and `dismissDirectiveCopy` or `retireDirectiveCopy` sent through `WorkOutlineMutate` by the wrong actor kind (agent, admin-granted assistant, or a user for the system-only op) is refused. The routing-completeness test and the `forwardable` assertion pass for the three constants. `DismissOwedUpdate` sent to an engine that does not host the doc changes nothing and returns "not hosted here". A forward to a device without `directive-retire-v1` fails with the update message. | RPC tests for the three arms, plus the workspace stack guard (D11). |
| A10 | 40 copies recorded for one directive. | The first 32 (by `recordedAt`, then id) are processed. Copies 33–40 read `overCap`, are untouched, and the prompt shows "8 more". | `directives::retire`, `living_docs::summary`. |

## 4. Standing checks per durable path

Rev 7 §9.8 and §9.9 E2 require, for every durable authorization or peer path: a lost reply, a retry, a restart, a delayed sync, a distinct operation id, a stale or missing ref and competing cancellation. "Path" means one writer plus the rows it changes. There is no stored operation-id memory in today's update ops, so "the same id with different inputs is a conflict" is **dropped** for the retire op; state comparison replaces it.

### P1. Memory-file retirement and restore (owning host, local)

| Check | Expected outcome |
|---|---|
| Lost reply | The reconcile wrote everything and the row, but the caller never saw the reply. A repeat finds the marker, the rewritten index line and `retirement`, writes nothing and returns the same state. |
| Retry | A retry of `retireDirectiveCopy` compares state: if the copy is already retired for the same terminal id, it is a no-op. |
| Restart | After (1) the file write: the next reconcile finishes the index line and the row. After (2): it finishes the row. A crash mid-write leaves the file old or new, never half (temp file plus rename). A leftover temp file is removed by the next attempt. A restart mid-restore resumes from the same ordered steps. |
| Delayed sync | The copy row or the retiring directive arrives late. Nothing happens until both are present and the directive resolves retired and ever in force. A copy that arrives after its directive was retired is handled by the next reconcile. |
| Distinct op id | A second op id for the same copy and terminal id finds `retirement` already set and is a no-op that returns the existing state. The no-op is keyed on `(copy, terminal retiring id, terminal state)`, not on "`retiredAt` is set", so a changed terminal, or the terminal turning `expired`, is a real update that rewrites the one banner line. |
| Stale ref | Missing file: `missing`, no error loop, the file is never created. File content changed since `copy.hash`: allowed if it still relates (D1), with the compare-before-rename guard. Unrelated: `refused: unrelated`. Directive unknown or archived: the copy is ignored. An unknown copy kind from a newer peer: `unsupportedKind`, left alone. |
| Cancellation | Un-retired before the reconcile runs (a rejected provisional supersession): nothing is written. After it ran: the same function restores in the D3 order. Restore works after the 24 hour auto-confirm. A late replay of the old retire op after a reversal does **not** re-retire, because the op re-resolves state and refuses (test). A directive re-superseded afterwards retires again from clean. |
| Authorization | Only the owning device's system actor writes (D10). The locator is checked against the allowlist at write time on that engine. Agents and users cannot call the op. |
| Filesystem safety | See §5. |

### P2. Peer retirement on reconnect (no peer forward)

Each host reconciles its own copies locally. There is no peer forward and no `peer_outbound.rs` change. (The three user RPCs of D11 are the only `rpc.rs` change, and none of them forwards.)

| Check | Expected outcome |
|---|---|
| Lost reply | There is no reply to lose. The MacBook's `retirement` row syncs when it syncs. The desktop shows "pending on MacBook" until then and never marks the copy retired from anything but that row. |
| Retry | A reconnect storm coalesces to one pass (D1). One banner, one `retirement`. |
| Restart | The desktop restarts while the MacBook is offline: pending is recomputed from rows. The MacBook restarts mid-reconcile: P1 restart rules apply. |
| Delayed sync | The MacBook returns after 7 days and uses the status at that moment. A directive superseded and then un-superseded while it was offline retires nothing. |
| Distinct op id | Not applicable: no op crosses devices. The row converges by last-writer-wins on the one `retirement` value. |
| Stale ref | A different home layout or missing file: `missing`, shown as such, not "pending" forever. A peer without `directive-retire-v1`: the data says "peer cannot retire" and the IS-T2 retired-wording line is the fallback. A device that is unpaired or unknown: `orphanedDevice`, which the user can dismiss. |
| Cancellation | Peer unpaired while pending: the copy reads `orphanedDevice`, and the desktop never retires it. |

### P3. Living-docs `OwedUpdate` rows

`DocDeltaRef` gains an additive `key` field (`directive:<directive id>`), because it holds only `{workItemId, summary}` today and "idempotent on (directive, doc id)" needs a key.

| Check | Expected outcome |
|---|---|
| Lost reply, retry, distinct op id | The row is keyed `(doc id)`, and the delta `(key)`. A repeat adds no second delta. Any op id for the same key yields one delta. |
| Restart | The store writes atomically. A restart mid-update loses nothing already written, and re-adding is a no-op. |
| Delayed sync | The row is written by the doc's host engine (D5). If the retiring directive syncs late, the row appears late and the next hand-off prompt lists it. An earlier hand-off is covered by IS-T2's "Retired" section. |
| Stale ref | Untracked doc: a row is created (`repo:<path>`, `artifact:<id>`, or `file:<deviceId>:<path>`). A doc that already holds the new wording and not the stale text gets no delta. |
| Who clears a delta | `apply_land` and `on_artifact_published` clear drift but never `pending_deltas`, and nothing writes or clears deltas today, so a delta would stay in every hand-off. IS-T4 adds a `clear_delta(project, doc id, key)` store operation, called by: (a) the reconcile, which re-hashes the doc and clears the delta when the hash changed and the stale wording is gone, **for `repo:` and `artifact:` rows only and under the D8 read policy** (a `file:` row is never read); (b) reversal of the supersession; (c) a user dismissal through the `DismissOwedUpdate` RPC (D11), which IS-T3 wires to a button. A `file:` row clears only by (b) or (c). |
| Cancellation | The supersession is reversed: the delta is cleared by key. A doc already updated to the new wording gets an inverse delta ("D-m is back in force"). |
| Caps | At most 32 copies per directive. The hand-off section shows the first rows and "N more". `render_handoff_section` stays bounded. |

### P4. Live-chat notices

IS-T2's design (§7.3) already sends "[Mast directive update rN]" on every new revision. IS-T4 must not duplicate it.

| Check | Expected outcome |
|---|---|
| Content | IS-T4 supplies payload text for the retirements in a revision: `D-m is replaced by D-n`, plus owed docs and pending peers. It states a replacement, never a command. |
| One message | One message per (chat, revision) carrying all retirements. A test sends exactly one per chat per revision across several retirements. |
| Lost reply, retry, restart | IS-T2's key deduplicates. A chat that already received the revision gets nothing. |
| Delayed sync | A peer-hosted chat gets the message when its host sees the revision. A chat whose delivered revision is already at or past it gets none. |
| Stale ref | Chat archived, deleted, out of scope or not running: no message, no error. |
| Cancellation | A reversal is just the next revision with the old directive back, so it arrives in the next one message. |

### P5. Instruction edit and remove proposals paired with the review

| Check | Expected outcome |
|---|---|
| Lost reply, retry | The proposal id derives from `(retiring directive id, instruction id, base_text hash)`. Two peers with different base text therefore get different ids and cannot collide on `inputsHash`. A repeat finds it. |
| Restart | The proposal and the directive review commit in one registry batch, so a crash leaves both or neither. |
| Delayed sync | An approval on one device and a reject on another converge to approved, as for directives. |
| Distinct op id | Same `(retiring id, instruction id, base_text hash)`: no second proposal. |
| Stale ref | `base_text` no longer matches (`is_stale_against`): shown stale, not applied. One new proposal against the current text on the next reconcile. An archived instruction needs none. |
| Instruction-copy state machine | While the directive is retired and ever in force: **no proposal** means create one, and the copy reads `owed`. **Approved and applied** reads `retired`. **Rejected by the user** reads `dismissed` at once and is never re-proposed. **Lapsed unreviewed** (proposal expiry is existing behaviour, unchanged) is re-proposed once, and if that one also lapses the copy reads `dismissed`. **Stale base text** gets one re-proposal. The expiry and stale causes each have their own single re-proposal, so the total is bounded at two. Without this a lapsed proposal would strand a live instruction forever. |
| 24 hour auto-confirm | **Proposed for the reviewer to judge.** Auto-confirm cannot approve an instruction proposal (only a user approves). So the paired proposal stays pending, and until the user approves it the instruction text and the retired directive are both visible to successors. IS-T4 makes that explicit: the pair carries one `owed` state, the retirement payload (D6) names the instruction as "still holds the old wording, awaiting approval", and IS-T3's card keeps the pair as one item with the instruction's old wording listed under Retired. IS-T4 does not add an automatic approval, does not change proposal expiry, and does not touch the precedence ladder. |
| Cancellation | Supersession rejected: the paired pending proposal is rejected in the same batch. An already applied edit is not silently reverted; it is reported. |
| Authorization | Agents and the system may propose. Only the user approves, through `reviewDirectives` (checked before agent or admin policy). |

### P6. Import scanner

| Check | Expected outcome |
|---|---|
| Lost reply, retry, distinct op id | Row ids derive from `(locator, content hash, epoch)`, so a retry or a second run with a new op id finds the existing rows. Parameters are deterministic, so `inputsHash` never conflicts for a same-id import. |
| Restart | A crash mid-import leaves a prefix. A rerun completes it. |
| Delayed sync | A peer's import and the local import of the same source produce the same ids and merge. A changed source produces a new row for the new hash and leaves the old. |
| Stale ref | A status rewritten after the scan: older rows stay `proposed` and read rejected-unreviewed at 7 days. The scanner never edits or removes a directive. |
| Re-import after expiry | See D7 and A6: epoch bump only for `Rejected (unreviewed)`, never for user-rejected rows. |
| Cancellation | Cancelling mid-run keeps the rows written. Nothing is promoted without David (design §9.2). |
| Safety | Reads only: Work Outline instructions, Manager and Coordinator status, project-memory artifacts, and Claude memory `feedback` and `project` notes inside the D4 allowlist. It reads no other files. |

## 5. Filesystem safety (memory writer)

- Canonicalize the root and the file. Require the parent to be a directory named `memory` under an allowed root.
- Create the temp file with `O_EXCL|O_NOFOLLOW` in the same directory. Re-canonicalize the parent just before the rename.
- Name temp files without a `.md` suffix and clean up only that exact name pattern.
- Edit frontmatter textually, not with a parse-and-reserialize. Refuse a file with a BOM, CRLF or non-UTF-8 content. A file with no frontmatter gets a new minimal block containing only the marker keys.
- Preserve the file mode. Refuse files over 256 KiB and symlinks.
- Edit `MEMORY.md` only for the single index line, under the per-directory mutex.
- Reversal handles an edited file by stripping only additions that still match, otherwise `editedSinceRetire`.

## 6. Overlap with other items

| With | Boundary |
|---|---|
| **IS-T2** (owner `04bb4122`: hand-off diff and delivery key) | IS-T2 owns the delivery key, the "[Mast directive update rN]" message and the hand-off "Retired" section. IS-T4 supplies the retirement payload text, one message per (chat, revision), and calls IS-T2's entry point after it lands. There is no fallback sink in IS-T4. IS-T4 does not touch `automatic_manager_handoff.rs` prompt text; owed rows reach the prompt through `render_handoff_section`. |
| **IS-T3** (UI) | IS-T4 exposes data only, as typed enums, not strings: per-copy state (with device id) and `conflictPairs`, as additive fields on `ListDirectivesReply`, so reads need no new RPC. The only new RPCs are the three user actions of D11, which IS-T3's buttons call. The cards, the "pending on MacBook" rendering, "which holds?" and the "Import N directives" card are IS-T3's. IS-T4 adds no UI file. |
| **IS-T1** | Additive proto and registry changes only. No change to `resolve_directives`. Both tasks share `review_directives`; IS-T4 adds only the pairing helper. |
| **Shared agent, RPC and catalog code** | One `rpc.rs` change: the three methods of D11 (no new future in `handle`'s frame), with boxed variant params (D10). No MCP tool, no peer forward, no other `EngineRpc::handle` change. Any further `rpc.rs` change stops work and revises this matrix first. The final workspace nextest GO covers it (§8). |

## 7. Resolved questions

The coordinator answered these; none are David's.

- **Q1.** In scope: a default allowlist plus one engine setting that adds directories, never a path from a row (D4).
- **Q2.** The engine that hosts the doc writes the `OwedUpdate` row, idempotent on `(directive, doc id)` (D5).
- **Q3.** `file:<deviceId>:<absolute path>`, with no prefix-matcher collision, an explicit clear, and a split after the device id (D8, P3).
- **Q4.** D3 stands: retire on approval or provisional activation, reversibly.
- **Q5.** IS-T4 defines the payload and wires to IS-T2's live delivery after IS-T2 lands. IS-T4 lands after IS-T2 (D6).

Agreed by the reviewer at `e91e85a8c`: the 24 hour auto-confirm leaves the paired instruction proposal pending as one `owed` item (P5), and D1's "superseded by an in-force source" arm, now narrowed by R1.

Coordinator calls on the round-two changes: R3 accepts an `rpc.rs` arm in IS-T4 for the three user RPCs (D11), still with no peer forward, and restores one final workspace nextest GO; R7 boxes the new variants' params and that GO covers the stack guard; R5 sets the instruction-copy state machine (P5).

## 7a. Deviations found during implementation

- **An explicit retirement reads as `expired`.** D3 and D9 name three terminal states (`inForce`, `expired`, `retired`). The resolver cannot tell an explicit `expireDirective` from an `expiresWhen` that fired: both read `Expired`. So `TerminalState` has two values, `inForce` and `expired`, and a replacement that was explicitly retired gets the banner "superseded by D-9 (expired)". Provisionally accepted by the coordinator; the code reviewer judges it against that banner rule.
- **The Space's memory roots** are its folder and `.worktrees/*` (accepted by the coordinator). Worktrees elsewhere are bound only through the extra-roots file (`directive-memory-roots.json` in the data directory).
- **The extra-roots setting is a data-directory JSON file**, with no UI.
- **The paired instruction proposal is level-triggered, not part of the `review_directives` batch (P5, D10).** The reconcile creates the edit or remove proposal when none exists and rejects the pending ones when the supersession is reversed. The proposal ids derive from `(retiring id, instruction id, base_text hash, generation)`, so a crash or a retry finds the same rows, and a crash between the review and the proposal is finished by the next pass. `review_directives` is unchanged. Accepted by the coordinator.
- **"Lapsed unreviewed" means a proposal pending for 7 days (`PROPOSAL_LAPSE_MS`).** The registry has no expiry for instruction proposals, so P5's "proposal expiry is existing behaviour" has nothing to read; the window matches the 7 days an unreviewed directive proposal lasts. Accepted by the coordinator.
- **The 64-copy pass cap rotates instead of retrying only on change (D1, D4).** D4 says a refused copy is retried only when the row, the directive state or the allowlist setting changes. The reconcile instead keeps a rotating cursor per Space and takes the next window of up to 64 copies that need work, so stuck copies cannot starve the ones behind them. Diagnostics (`refused`, `missing`, `unrelated`, `changedDuringWrite`, `editedSinceRetire`) and `owed` copies are therefore looked at again on every pass and tick; an unchanged result writes nothing. Accepted by the coordinator.
- **D1's bounded fixpoint of 4 steps per copy converges across passes.** One pass takes one step per copy. A copy that needs more is finished by the next pass, which the registry-change trigger (2 second debounce) and the 5 minute tick start. Accepted by the coordinator.
- **The inverse delta clears only by a re-retire or a dismissal (P3 Cancellation).** When a reversal finds a document already updated to the replacement's wording, the owning device owes it a delta keyed `directive-restored:<id>` ("D-m is back in force"). Nothing re-reads that document, because a restored copy needs no more work. The delta clears when the directive is retired again or the user dismisses it through `DismissOwedUpdate`. Accepted by the coordinator.
- **Known gap: a crash between the note write and the row write, with the directive reversed before the restart (P1 Restart).** A write the registry refuses is re-checked at once, but a process that dies after the note is bannered and before the row is written leaves no row. If the directive is reversed before the next start, `needs_work(None, None)` is false and the banner stays until someone edits the note by hand. Not fixed; accepted by the coordinator.
- **Known gap: restore-time index read errors are swallowed (D3).** A restore whose `MEMORY.md` cannot be read (CRLF, a BOM, a symlink, over the size cap) skips the index step and still restores the note, so the index line may keep its `SUPERSEDED` hook. Retire checks the index first and refuses; restore does not. Not fixed; accepted by the coordinator.
- **A chat that takes its revision in place gets no retirement payload message (P4, D6).** The payload text is appended to IS-T2's update message, which exists only on the message path (Codex, Cursor, a host that does not read envelope version 2). An in-place Claude chat is served by IS-T2's revision and its Retired section. One message per (chat, revision) holds on the message path. Accepted by the coordinator.

## 8. Cargo commands (not run; Mac has no Cargo)

Through the desktop BuildQueue, one job per GO, after the reviewer says AGREED and the implementation commit exists:

1. `cargo nextest run -p mast-proto -p mast-doc -E 'test(/directive|mast_management|capabilit/)'` (covers the `operations()` test, the wrong-actor `WorkOutlineMutate` tests and the capability boot-stamp list)
2. `cargo nextest run -p mast-engine -E 'test(/directive|living_docs|every_rpc_method|forwardable/)'`
3. `cargo nextest run -p mast-mcp -E 'test(/catalog/)'` (the agent-tool catalog has no dismiss or import tool)
4. `cargo clippy -p mast-proto -p mast-doc -p mast-engine -p mast-rpc -p mast-mcp`
5. `cargo nextest run --workspace` as its own final heavy GO. `rpc.rs` changes (D11), and this run is the stack guard: `agent_tools::assistant_management_*` aborts with a stack overflow only under the workspace run, so the boxed variants (D10) and the three arms are checked by it and its result is reported.

File-writing tests inject a temp home root into `retire.rs`, call `assert_test_home_isolated` at the writer entry, and **never mutate `$HOME`**. A negative test confirms the writer refuses the real home (the `MAST_TEST_ORIGINAL_HOME` marker) and a root of `/`.

## 9. Out of scope

- Any UI, card, diff view or dialog (IS-T3).
- Envelope v2, hand-off diff, delivery key, status substitution (IS-T2).
- The one-off cleanup of today's stale files (PM-007, the laptop memories, `v030-state-coord4-handoff:83`, the old plan, Manager status request #1). Each needs David's OK per file. IS-T4 provides the mechanism and edits none of them.
- Rewriting model-written docs automatically. Docs only get an owed-update row.
