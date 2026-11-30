# IS-T4 acceptance and failure matrix

Retire directive copies everywhere, plus the import scanner (Rev 7 §9.8, §9.9 E2; design §5.3 and §9). This is the expected-outcomes record the reviewer agrees before any durable code lands. Re-review checks each changed path against these rows, not only the latest diff.

Base: `origin/v0.3.0` at `06ca62ae4` (IS-T1 landed). Status: **proposed, awaiting reviewer AGREED.** No production code exists yet.

## 1. What exists and what IS-T4 adds

IS-T1 gives the ledger: rows `directives`, `directiveCopies`, `directiveSetRevisions`, status derived at read time by `resolve_directives`, and `recordDirectiveCopy`. Three facts shape this task:

- **Status has no writer.** A directive turns `Superseded` or `Expired` because every device runs the resolver on synced rows. Nothing fires when that happens. Retirement therefore has to be **level-triggered**: a sweep that compares "retired directives with unretired copies" and acts on the difference. An edge-triggered hook on approval would lose the case where the reply, the host or the sync was missing at that moment.
- **`DirectiveCopy.retired_at` is read but never written.** IS-T4 adds the write: a new op `retireDirectiveCopy` on `WorkOutlineMutate`.
- **A copy row is agent-supplied text.** `locator` (512 chars) and `deviceId` come from `directive_record_copy`, and the row syncs to every peer. It is a request, never an authority to touch a file.

IS-T4 adds:

| Piece | Where (planned) |
|---|---|
| Copy retirement: sweep, per-kind retirers, `retireDirectiveCopy` op | `crates/engine/src/directives/retire.rs` (new), `crates/doc/src/registry/work_outline/directives.rs`, `crates/proto/src/directives.rs` (additive) |
| Memory writer, behind an allowlist | `retire.rs`, home resolved through `repos::home_dir()` |
| `OwedUpdate` rows for artifacts, repo docs and stash files | `crates/engine/src/living_docs/{store.rs,summary.rs}` |
| Instruction edit and remove proposals in the same review | `retire.rs`, `reviewDirectives` batch (doc registry) |
| Live-chat notices | `retire.rs`, delivery through the IS-T2 key (see §6) |
| Peer retirement on reconnect | `crates/engine/src/peer_outbound.rs` and the sweep trigger on peer connect |
| Import scanner | `crates/engine/src/directives/import.rs` (new) |

## 2. Design decisions this matrix assumes

The reviewer may disagree with any of these. They are listed so a disagreement is a one-line change here, not a rework.

- **D1. Level-triggered sweep.** One function, `retire_pending(host)`, finds copies where the directive is retired (`Superseded`/`Expired`), the copy's `deviceId` is this host (or the kind is host-independent), and `retiredAt` is unset. It runs after a local ledger change, on startup, on peer connect and after a synced batch applies. Running it twice does the same thing as running it once.
- **D2. The file write comes first, `retiredAt` second.** `retiredAt` means "the owning host confirmed the copy is retired". A crash between the two leaves a retired file with no `retiredAt`. The next sweep sees the marker in the file (D3), skips the rewrite and writes `retiredAt`.
- **D3. The banner is the idempotency marker and is reversible.** The memory writer adds `metadata.status: superseded`, `metadata.supersededBy: <label>`, `metadata.retiredIndexLine: <original MEMORY.md line>` to the frontmatter, and one first body line `SUPERSEDED <date> by <label>: <new text>`. It never deletes content. Detecting the marker for the same `supersededBy` means "already done". Stripping exactly what was added restores the file, which covers a provisional supersession that David then rejects.
- **D4. Only the owning host writes files, and only inside the allowlist.** A copy is retired by the engine whose device id equals `copy.deviceId`. The allowlist is computed by that engine, never read from the row: `<home>/.claude/projects/*/memory/*.md` (regular files, no symlinks, canonical path under the allowed root, `MEMORY.md` edited only for the single index line). Refused copies are marked refused with a reason, shown on the card data, and never retried silently.
- **D5. Living-docs rows are local to the engine that writes them.** The store is per-engine and not synced, so the `OwedUpdate` row is written by the engine that hosts the project (the engine whose hand-off prompts read that ledger). See open question Q2.
- **D6. Notices go to live chats whose delivered revision is older than the retiring directive**, once per `(directive, chat)`. Delivery reuses IS-T2's mechanism and key, not a second one (§6).
- **D7. Import writes only `proposed` rows** (and `active` for Work Outline instructions per design §5.3's scanner list). It never retires anything and never touches a file.

## 3. Acceptance cases (from the item description)

| # | Case | Expected result | Test (planned) |
|---|---|---|---|
| A1 | Temp HOME holds the C2 and C4 memory files plus an unregistered neighbour. Retire D-7 (C2) and the C4 directive. | Only the two registered files change. The neighbour and `MEMORY.md` lines of other files are byte-identical. Each rewritten file has the D3 marker and its index line is rewritten as the design says. | `directives::retire` unit test with a `tempfile` HOME (see test-home isolation audit). |
| A2 | A copy whose locator is outside `<home>/.claude/projects/*/memory/` (absolute path elsewhere, `..` escape, symlink inside the dir pointing out, a directory, `MEMORY.md` as body target). | Refused. Nothing written. The copy shows `refused: <reason>`. The sweep does not retry it until the row changes. | Same module; one case per escape. |
| A3 | A copy on the MacBook while the MacBook is offline, then reconnect. | The retiring directive is visible on the desktop at once. The card data reports "pending on MacBook". On reconnect and after the batch syncs, the MacBook sweep retires the file and writes `retiredAt`; the card reports retired. | Engine test with two registries and a simulated peer link. |
| A4 | An artifact or repo doc copy of a retired directive. | One `OwedUpdate` row with a `DocDeltaRef` "D-n supersedes D-m: replace '…' with '…'". The next `manager_prompt` and hand-off summary list it through `render_handoff_section`. | `living_docs` + `automatic_manager_handoff` prompt test. |
| A5 | Import today's Manager status (fixture: 5 Decisions + 4 Standing preferences bullets). | Exactly 9 `proposed` directives, none in force. "Recent user requests" and "Open questions" are not imported (they are facts). The PM-007 ("One job per slot a/b/c, cap 3 total") against the Space root slot rule conflict pair is flagged as "which holds?" with both texts and both locators. | `directives::import` test over fixtures committed under `crates/engine/tests/fixtures/directives/`. |
| A6 | Import twice, and import after a partial first run. | The second run adds no rows and no pairs. A partial run finishes the missing ones only. Row ids derive from `(locator, content hash)`, not from a counter. | Same module. |

## 4. Standing checks per durable path

Rev 7 §9.8 and §9.9 E2 require, for every durable authorization or peer path: a lost reply, a retry, a restart, a delayed sync, a distinct operation id, a stale or missing ref and competing cancellation. "Path" means one writer plus the rows it changes.

### P1. Memory-file retirement (owning host, local)

| Check | Expected outcome |
|---|---|
| Lost reply | The sweep wrote the file and `retiredAt`, but the caller never saw the reply. A repeat sees the D3 marker and `retiredAt`, writes nothing, returns the same result. |
| Retry, same op id | `retireDirectiveCopy` with a known `operationId` and the same inputs returns the first result. The same id with different inputs is `operationConflict`. |
| Restart | After a crash between file write and `retiredAt` (D2): the next sweep finds the marker, skips the rewrite, writes `retiredAt`. After a crash mid-write: the write is temp file plus rename, so the file is old or new, never half. A leftover temp file is ignored by the allowlist (not `.md` in place) and removed by the next attempt. |
| Delayed sync | The copy row or the retiring directive arrives late. Nothing happens until both are present and the status resolves to retired. A copy row that arrives after its directive was already retired is retired by the next sweep (level-triggered). |
| Distinct op id | Two different `operationId`s for the same copy: the second finds `retiredAt` set and is a no-op that returns the existing state. It does not write a second banner or a second row. |
| Stale ref | Locator file missing: copy marked `missing`, no error loop, no creation of the file. File content changed since `copy.hash` was recorded: the banner is still added (the hash only identifies the version the agent saw), but the write re-reads and compares just before the rename; a concurrent edit makes the attempt retry once, then leave the copy pending with `changed-during-write`. Directive id unknown or archived: the copy is ignored. |
| Cancellation | The directive is un-retired before the sweep runs (a rejected provisional supersession puts the old directive back in force): nothing is written. After the sweep already ran: the reversal strips exactly the D3 additions and restores the index line from `metadata.retiredIndexLine`, then clears `retiredAt`. A directive re-superseded afterwards retires again from clean. |
| Authorization | Only the engine that owns `copy.deviceId` writes. A forged or peer-supplied locator is checked against the allowlist on that engine at write time, not at record time. `directive_record_copy` stays unchanged for agents. `retireDirectiveCopy` is system-only (agents and users cannot call it directly), and the sweep never runs for a copy whose device is another host. |

### P2. Peer retirement on reconnect

| Check | Expected outcome |
|---|---|
| Lost reply | The MacBook retired the file but its `retiredAt` write was not acknowledged to the desktop. The desktop keeps showing "pending on MacBook" until the `retiredAt` row syncs. It never marks the copy retired from the peer's reply alone. |
| Retry | A reconnect storm runs the sweep many times. One banner, one `retiredAt`. |
| Restart | The desktop restarts while the MacBook is offline: the pending state is recomputed from rows, so it survives. The MacBook restarts mid-sweep: P1 restart rules apply. |
| Delayed sync | The MacBook comes back after 7 days. Retirement uses the status at that moment, not the status when the copy was recorded. A directive that was superseded and then un-superseded while the MacBook was offline retires nothing. |
| Distinct op id | The desktop and MacBook each derive an op id from `(copyId, retiring directive id)`, so concurrent attempts converge on one id and one row. |
| Stale ref | The MacBook has no such file, or a different HOME layout: `missing`, shown as such, not "pending" forever. A peer on an older build with no `retireDirectiveCopy` op: the card says "not retried, peer does not support it" and the memory file still carries the IS-T2 retired-wording line as the fallback. |
| Cancellation | Peer unpaired while pending: the card keeps "pending on MacBook" with the reason, and does not retire from the desktop. |

### P3. Living-docs `OwedUpdate` rows

| Check | Expected outcome |
|---|---|
| Lost reply, retry, distinct op id | The row is keyed by `(docId, retiring directive id)`. A repeat adds no second `DocDeltaRef`. Distinct op ids for the same key produce one row. |
| Restart | The store persists atomically (existing `write`). A restart mid-update loses nothing already written and re-adding is a no-op. |
| Delayed sync | The row is written by the project's host engine (D5). If the retiring directive syncs late, the row appears late; the next hand-off prompt after that lists it. A hand-off that ran earlier is covered by IS-T2's "Retired" section, not by this row. |
| Stale ref | The doc is not tracked (a stash file or repo doc with no row): a row is created with a stable `doc_id` (`repo:<path>` or `file:<path>`, see Q3). A tracked doc that already carries the new wording is `Fresh` and gets no row (matched by the replacement text or by an `on_artifact_published` hash change after the retirement). |
| Cancellation | The supersession is reversed: the pending delta is removed, and a doc already updated to the new wording gets an inverse delta ("D-m is back in force"). |

### P4. Live-chat notices

| Check | Expected outcome |
|---|---|
| Lost reply | Delivery is keyed `(directive id, chat id)` (the IS-T2 delivery key, see §6). A re-send after an unconfirmed send is deduplicated by the key. |
| Retry, restart | Restart replays the unconfirmed keys once. A chat that already received the notice gets none. |
| Delayed sync | A chat on a peer gets the notice when its host sees the retirement. A chat that handed off since gets IS-T2's hand-off diff instead, and the notice is skipped for chats whose delivered revision is already at or past the retiring directive. |
| Distinct op id | Not applicable to the key; a distinct id for the same `(directive, chat)` is a no-op. |
| Stale ref | Chat archived, deleted, out of the directive's scope, or no longer running: no notice, no error. |
| Cancellation | If the supersession is reversed before delivery, the pending notice is dropped. If after, a second notice states the reversal ("D-m is back in force"). |
| Format | `[Mast directive update rN] D-m is replaced by D-n` per design §5.3. It states a replacement, never a command. |

### P5. Instruction edit and remove proposals in the same review

| Check | Expected outcome |
|---|---|
| Lost reply, retry | The proposal id derives from `(retiring directive, instruction id)`. A repeat finds it and returns it. |
| Restart | The proposal and the directive review commit in one registry batch, so a crash leaves both or neither. |
| Delayed sync | An approval on one device and a reject on another converge to approved, as for directives. |
| Distinct op id | Same key, second op id: no second proposal. |
| Stale ref | `base_text` no longer matches the instruction (`is_stale_against`): the proposal is shown stale and not applied. The retirement is re-proposed against the current text on the next sweep, once. An archived instruction needs no proposal. |
| Cancellation | The supersession is rejected: the paired pending proposal is rejected in the same batch ("Superseded by …" semantics already exist for `supersedesProposalId`). An already applied edit is not reverted silently; it is reported. |
| Authorization | Agents and the system may propose. Only the user approves, and the approval goes through `reviewDirectives` (user only, checked before the agent or admin policy). |

### P6. Import scanner

| Check | Expected outcome |
|---|---|
| Lost reply, retry, distinct op id | Row ids derive from `(source locator, content hash)`, so a retry or a second run with a new op id finds the existing rows. |
| Restart | A crash mid-import leaves a prefix of the rows. A rerun completes it. |
| Delayed sync | A peer's import and the local import of the same source produce the same ids and merge. A source that changed between the two produces a new row for the new hash and leaves the old one. |
| Stale ref | A status that was rewritten after the scan: the older rows stay `proposed` and expire at 7 days. The scanner never edits or removes a directive. |
| Cancellation | Cancelling mid-run keeps the rows written so far. Nothing is promoted without David. Imported rows are not in force until accepted (design §9.2). |
| Safety | The scanner reads only: Work Outline instructions, Manager and Coordinator status, project-memory artifacts, and Claude memory `feedback` and `project` notes inside the D4 allowlist. It reads no other files. |

## 5. Edge cases cutting across paths

- **Provisional then rejected.** A user-cited supersession retires copies at once (design §5.3). If David rejects it, the old directive is back in force. P1, P3, P4 and P5 each have a reversal row above. This is the main reason retirement is reversible.
- **Chains.** D-9 supersedes D-7, then D-12 supersedes D-9. The D-7 copy shows "SUPERSEDED by D-9", and the sweep updates it to D-12 only if D-9 is itself retired (marker comparison on `supersededBy`, one rewrite of the banner line, never two banners).
- **Expiry.** `Expired` directives retire copies the same way, with "EXPIRED <date>: <reason>" instead of a replacement.
- **Same-host and Space scope.** A copy retires only for directives of the same Space.
- **Size.** The banner's text is capped at the 400-character directive limit. Files over 256 KiB are refused.
- **Unknown enums.** An unknown copy kind from a newer peer reads as `unknown` and is left alone with a "unsupported kind" note.

## 6. Overlap with other items

| With | Boundary |
|---|---|
| **IS-T2** (owner `04bb4122`: hand-off diff and delivery key) | IS-T2 owns the delivery key and the hand-off "Retired" section. IS-T4 calls it; it does not define a second key. If IS-T2 has not landed when IS-T4 is ready, IS-T4 ships notices behind a small `NoticeSink` trait with the IS-T1 `(directive, chat)` shape and no delivery of its own, and the coordinator picks the wiring order. IS-T4 does not touch `automatic_manager_handoff.rs` prompt text; the `OwedUpdate` row reaches the prompt through the existing `render_handoff_section`. |
| **IS-T3** (UI) | IS-T4 exposes data only: per-copy state (`pending`, `retired`, `refused`, `missing`, `pending on <device>`) and conflict pairs on a view struct. The card, "pending on MacBook" rendering and "which holds?" UI are IS-T3's. IS-T4 adds no UI file. The proposal-lifecycle and Needs You rendering stay IS-T1/IS-T3's. |
| **IS-T1** | Additive proto and registry changes only (`retireDirectiveCopy`, copy state). No change to `resolve_directives` semantics. |
| **P1/P2/P4 shared agent, RPC and catalog code** | A new RPC or MCP tool is avoided where possible. If a peer forward needs a thin `rpc.rs` arm, the workspace nextest applies (§8). |

## 7. Open questions for the coordinator

None of these are David's unless the coordinator says so.

- **Q1. Allowlist beyond `~/.claude/projects/*/memory`.** Some setups point Claude's auto-memory elsewhere (David's own memory lives in a custom directory). Proposal: default allowlist only, plus an explicit engine setting that adds directories, never a path from a row. Is the setting in scope, or does IS-T4 ship the default only?
- **Q2. Which engine writes `OwedUpdate` rows.** Living-docs state is per engine. Proposal: the engine hosting the project's Manager. If the project spans devices, rows may need to be written on both. Confirm the host rule.
- **Q3. Doc id for files outside the repo and artifacts.** `repo:<path>` exists. Stash files need a new prefix (`file:<absolute path>`). Confirm, since `LivingDocRow` doc ids are matched by prefix elsewhere (`ARTIFACT_PREFIX`).
- **Q4. Reversible retirement on a provisional supersession (D3).** The spec says retire "on approval (or provisional activation)". The matrix keeps that and makes it reversible. The alternative is to retire files only after confirmation. Confirm D3.
- **Q5. Notice wiring order** with IS-T2 (§6).

## 8. Cargo commands (not run; Mac has no Cargo)

Through the desktop BuildQueue, one job per GO, after the reviewer says AGREED and the implementation commit exists:

1. `cargo nextest run -p mast-proto -p mast-doc -E 'test(/directive/)'`
2. `cargo nextest run -p mast-engine -E 'test(/directive|living_docs|peer_outbound/)'`
3. `cargo nextest run --workspace` as its own heavy GO, **if** `rpc.rs` or `EngineRpc::handle` changes (likely only for a peer forward; decided at implementation, stated in the report).
4. `cargo clippy -p mast-proto -p mast-doc -p mast-engine`

No tests run in the real HOME. File-writing tests set an isolated HOME through the existing test-home guard; at most one test in a binary mutates `$HOME`.

## 9. Out of scope

- Any UI, card, diff view or dialog (IS-T3).
- Envelope v2, hand-off diff, delivery key, status substitution (IS-T2).
- The one-off cleanup of today's stale files (PM-007, the laptop memories, `v030-state-coord4-handoff:83`, the old plan, Manager status request #1). Each needs David's OK per file. IS-T4 provides the mechanism and edits none of them.
- Rewriting model-written docs automatically. Docs only get an owed-update row.
