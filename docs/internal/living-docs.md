# Living documents (engine core)

`crates/engine/src/living_docs/` tracks which documents a project keeps current,
which are owed an update and which no longer match the code. It calls no model.

**Partly wired.** Automatic Manager hand-offs read the ledger (`PendingHandoffs::living_docs`, opened beside the pending-hand-off file, keyed by the Manager's scope item id) and put every row owed work in the successor prompt. `land::merge_queue_hook(&queue, store)` returns the hook for `MergeQueue::set_land_hook` and wires the marker; each landed commit is applied and then checked for structural drift on a background worker; `spec_orchestrator::open_merge_queue` installs it (the engine calls it where it opens the merge queue in `lib.rs`), and the queue's `project_id` must equal that scope item id. The `merge_queue_arm` tool decides which Lead branches land on their own; every land the queue records reaches the hook. Landing is gated in two steps. `mark_landed` marks the land pending inside the merge queue's critical section: before the land is saved, into the ledger store's in-memory set (`LivingDocStore::mark_apply_pending`), and into the same sqlite transaction as the land (`doc_apply_pending`). Nothing there runs git. The land hook, on the delivery thread, only hands the land to one background worker (`living-docs-land`). The worker keeps one lane per project in landing order and works only on a lane's head: it applies the land's row changes (git and the store), runs the structural drift check, clears the durable marker, then the in-memory one, and moves on. While a project has any pending marker, the debt gate refuses with "a land is still being checked for doc debt; retry shortly" (`debt_gate::pending_refusal`: completion, `dispatch_spec_audit`, and the spec orchestrator's audit and closeout through `SpecWorld::doc_apply_block`). For the orchestrator that check is only as effective as the world behind it: `RealSpecWorld` (built by the `spec_loop` driver, `spec_loop_driver.rs`) answers it from the ledger store; a world that is not wired to the ledger would see nothing pending.

A failed apply (for example a failed blob lookup) fails closed: both markers stay, the lands of that project behind it are held, and it is retried with backoff (2 s doubling to 5 min, for ever). The gate then says "the doc-debt check failed for <sha>; retrying (Manager can exempt)". The way out (D-3) is `living_doc_register` `op: exempt` naming that commit (the full id, or a prefix of at least 7 characters) by a Manager or admin: it records the receipt for the named document, and the worker drops the stuck land WITHOUT applying it, clears its markers and releases the held lands in order. A failed clear of the durable marker is retried and never skipped; the in-memory marker stays until it works. At startup, `merge_queue_hook` rebuilds the in-memory set from the durable markers and queues them in landing order (save order) before any newer land, so a land held behind a failure, or a restart, never applies out of order. Install the hook before the queue runs. A durable marker that does not parse is logged and deleted. A failure of the drift check only logs. The `living_doc_register` tool and the `RegisterLivingDoc` RPC (see "Registering") add and link rows; no other tool or manual hand-off calls the ledger.

Added with W4-T4: `inventory.rs` (the repo-doc allowlist; filters the seed rules), `doc_gate.rs` (post-turn `cargo doc` and link check, library only), `dreaming.rs` (note verification, `project-memory.md`, proposals) and a dreaming line in `manager_prompt`. Follow-ups: nothing calls `doc_gate` after a turn yet (no engine post-turn seam); nothing calls `dream` yet, because `SpecWorld::consolidate_docs` has no production impl and the 80% status checkpoint does not run it; the worker `docDeltaPaths` field is Task 3's `ReportCompletion` change, so notes reach `dream` only once that lands; the idle build wait trigger (`Trigger::IdleWait`) has no engine seam; manual hand-offs do not carry the ledger; the matrix's `check_repo_docs(root, known)` drift pass over repo docs is not added (Tier-A drift stays in `drift.rs` over the existing rows). Rows are stored
engine-side only; syncing them into the project document inventory is deferred.
Rows, enums and the ledger snapshot are the contracts in
`mast_proto::project_document_inventory`.

## Proto follow-ups

- `LivingDocClass` and `DocDriftStatus` reject unknown values. The store
  replaces them while loading its file (unknown status reads as pending review,
  never fresh; unknown class as item), and the next write keeps the
  replacement. Syncing rows needs lenient enums on the wire types.
- `LivingDocRow` has no field for what the drift check found. Findings stay in
  the engine ledger, keyed by `docId`.
- Exempt receipts have no wire type and stay in the engine ledger.
- `DocumentationInventory` has no living-doc rows to sync into.
- `DocLedgerSummary` has no rendered text; `DocLedgerDigest` carries it beside
  the snapshot.

## Rows and storage

A row is one document, `repo:<path>` or `artifact:<id>`, with its class, owner
item, watch globs, last seen hash and status: fresh, owed update, drift
detected or pending review. `LivingDocStore::open(dir)` keeps every project's
rows, exempt receipts and drift findings in `dir/living-docs.json`. Writes are
atomic. A file that does not parse is reported and left in place.

`seed_rows` adds a row for each rule in `default_seed_rules` whose document
exists (this repository's code-to-doc rules, in `rules.rs`).
`merge_blast_radius` adds a plan's path-like blast-radius surfaces to the
plan's own row.

## Registering

`living_doc_register` (Manager, Lead of the project and admin catalogs; not Worker or Verifier) and the `RegisterLivingDoc` RPC share `living_docs::register::apply`. Arguments: `doc` (`repo:<path>`, a bare path, or `artifact:<id>`), `op` (`register` default, or `unregister`), `owner` (an item inside the project), `linkedReqIds`, `watchGlobs`, `projectId` (default: your project) and `idempotencyKey` (`operationId` on the RPC, which also takes `spaceId`).

- A row gets `registered: true` (additive, default false, omitted when false). Registering sets only that, the owner, `linkedReqIds` and any `watchGlobs`. It never touches the hash, status, existing watch globs or owed updates, and seeding and the land hook never touch the owner or links, so neither overwrites the other.
- `watchGlobs` are repo-relative globs merged into the row's own (deduplicated, never removed; `[]` or omitting the field adds none). A landed commit touching a matching path then owes the row an update, so an `artifact:` doc, which has no seed rule, can be owed by code. An absolute glob, an empty one, one with an empty, `.` or `..` segment, a backslash or a NUL, more than 64 globs, or globs on `unregister` is refused. The globs are part of the operation's replay inputs.
- `linkedReqIds` are checked against the `REQ` ids of the project's pinned plan (`Plan.requirements`). No pinned plan, no matrix, a plan stored on another device or one that does not parse refuses a non-empty list; `[]` clears and needs no plan. Omitting the field keeps the links. A REQ removed from the plan later stays stored: `GetLivingDocs` with `spaceId` adds `staleReqIds` (`{docId: [id]}`), and registering it again is refused.
- A repo path must exist inside the Space folder and an artifact must be live in the same Space, else the register is refused. A document deleted later leaves the row to the land hook (drifted); only `unregister` removes it.
- Idempotent: the same operation id with the same inputs answers the current row with `replayed: true`; the same id with other inputs is refused; a new id with unchanged fields writes nothing (`changed: false`). The operation ledger is the workspace's durable replay ledger, so it survives a restart.
- `unregister` of a row an automatic seed rule would recreate keeps the row without owner and links; any other registered row is removed unless it carries owed updates. An unregistered or unknown document changes nothing.
- The ledger lives on the Space's owning device. The tool on another device refuses with "this project's ledger is hosted on device X"; it does not forward. The RPC is forwardable with `targetDeviceId`.

## Reading the project's plan and docs from a Lead or Worker

`artifact_get_plan` (every role) falls back to the nearest ancestor's pinned plan when the caller's own item has none, so a Lead and its Workers read the project plan; the reply then carries `inheritedFromItemId`. A Worker's scope-fenced packet is still cut for its own item's task. The reply also carries `livingDocs: {projectId, rows}`, the project's ledger rows (freshness, owed or drifted status, `linkedReqIds`): every row for a Lead, Manager or admin, only the rows owned by its own item or an ancestor for any other role. The key is absent outside a project or on an engine that hosts no ledger. This is read only; registering stays with `living_doc_register`. A `mast-artifact:` link in the project is not yet readable from a Lead's chat; that is a follow-up.

## Staleness on land

The land step calls `LivingDocStore::on_landed(project, commit_sha,
changed_paths, parent_hash_of, blob_hash_of)` and gets the rows whose status
changed.

- `changed_paths` must hold both sides of every rename, over the whole landed
  range: `git diff --no-renames --name-only base..landed`.
- The two lookups give a repo path's blob id at `base` and at `landed`.
  `Ok(None)` means no file. A failed lookup must return `Err`, which abandons
  the land with nothing changed; it must never read as a deletion.
- A repo document the commit lists, whose two blobs differ, is verified fresh
  at that commit. The row's recorded hash plays no part, so seeding before or
  after the land gives the same answer.
- Otherwise, a changed path under a watch glob makes the row owed.
  `owedSinceCommit` keeps the earliest such commit. Detected drift keeps its
  status.
- A commit that deletes the document marks it drifted.
- Apply each land once, in landing order. Only an immediate replay of the
  commit that last verified a row is ignored; replaying an older land can
  restore debt and an old hash.

## Artifact revisions

No commit lists an artifact, so a land applies only the watch rule to artifact
rows. Call `on_artifact_published(project, doc_id, hash)` when a revision is
published: a new hash clears the debt owed up to then. Watched code that lands
afterwards owes it again.

## Exemptions

`record_exempt(project, doc_id, commit, reason)` suppresses the debt for one
tracked document and commit. Pass the SHA that lands (what `on_landed` gets),
not the one a worker tested, and record it **before** the land. It returns
`false` when that commit already landed (the last 512 are remembered). It does
not clear earlier debt. Receipts are not pruned.

Agents reach it through `living_doc_register` with `op: exempt` (`doc`,
`commit`, `reason`). Only the project's Manager or an admin chat may; a Lead or
any other caller is refused, and a blank reason is refused. A receipt is one
row per `(doc, commit)`, so a repeat overwrites the reason.

## Doc debt gate

While a project has a row owed an update or drifted (`blocking_rows` in
`living_docs/debt_gate.rs`), these are refused. The refusal is hard: no warning
mode, no override. Only clearing the debt lifts it.

- `SpecOrchestrator` S5 settle, S6 `audit` and S7 `closeout` return `Step::Blocked` with the refusal.
- `ReviewDispatcher::dispatch_spec_audit` (given the ledger by `with_living_docs`) returns `SpecAuditError::DocsOwed` and starts no auditor.
- Completing a work item, or creating one already completed (held like completing within its parent), is refused at one shared write path, `WorkspaceHost::work_outline_mutate_admin_with_receipt` (`debt_gate::completion_refusal`). Every caller goes through it: `work_outline_set_status`, the `work_outline_admin` `status` step, queue tools, merged-PR auto-completion and Linear sync. A project is held by any owed row; an item is held by a row it owns or that an item under it owns (so a container above the owning ticket is held, and an ownerless row holds only the project root).
- The automatic callers (merged-PR auto-completion, Linear sync) leave the item as it was and log the refusal text as a warning; they do not fail loudly.
- **Exemption:** the user's own status change from the UI or RPC (actor kind `user`) is NOT gated, for now. It is the single function `user_status_change_is_exempt` in `debt_gate.rs`; making the gate apply to the user is a one-line change there.
- `dispatch_spec_audit` carries only its function-level guard (`SpecAuditError::DocsOwed`); it has no second check at a lower layer.

`debt_gate::refusal(action, rows)` builds the text. It lists each document with
how long it has been owed and says how to clear it: update the repo document and
land it, publish a new revision of the artifact document (`on_artifact_published`
clears it), or a Manager or admin records `living_doc_register` `op: exempt` for
the commit **before it lands**. An exempt receipt does not clear debt already
owed. A document that is only pending review does not block.

## Structural drift check

`LivingDocStore::check_drift` (after `on_landed`) reads each Markdown row,
except changelogs, with `check_markdown`. It reads files while holding the
store lock, so call it off async threads. The caller supplies the known MCP
tool names and `mast` subcommands (`daemon install` form checks nested ones;
include hidden commands). An empty set skips that check and keeps what it
found earlier.

After every land the hook calls `land::process_landed`: `apply_landed_commit`,
then `land::check_drift_at_commit`, which reads the repo documents and the file
tree from git at the landed commit (a land's `repo` is a git directory, so
`GitRepoTree` stands in for a checkout). The names come from the process-wide
set `land::set_known_symbols`, which the `mast` binary fills at startup in
long-running modes (`apps/mast/src/drift_symbols.rs`) with the tools the MCP
server lists for a token and every `mast` subcommand, hidden ones included.
Until it is set, those two checks stay off. Artifact documents are not read,
and neither is a repo document deleted at the landed commit: that row stays
drifted from the land itself and keeps any findings it had.
It flags:

- a relative link, or a code span under a top-level repo directory, naming a
  file that is gone, or a line past its end;
- a snake_case span in one of the `TOOL_PREFIXES` families, or any
  `mcp__mast-agent__<tool>` span, that is not a known tool;
- a `mast <command>` span naming an unknown command.

Fenced blocks, prose, placeholders, globs and missing files under `build/`,
`target/` or `node_modules/` are ignored. A span naming a file in some other
checkout, under a directory this repo also has, is still reported: write such
examples with a placeholder. A test keeps the seeded docs free of findings.
A prefixed span naming a Rust module of the tree (`work_outline_launch`) is
not a tool, so a removed tool that shares a module's name is missed. So are
renamed tools outside the prefixes: broader prefixes match ordinary
identifiers. The config-key check of design §8.5.1 is not included.

Pass a `RepoTree` over the landed tree; `FsRepoTree` reads a checkout. A
drifted row that checks clean returns to owed or fresh. A pending review keeps
its status and still gets its findings stored. A document update clears drift
until the next check.

## Blast radius

`merge_blast_radius` only adds globs. A surface dropped from a later plan
revision stays watched.

## Owed updates from retired directives

A directive that is replaced or expires leaves its wording in documents that
copied it (`docs/internal/directives.md`, "Retiring copies"). The directive
reconcile records that as one delta per `(document, directive)`:
`LivingDocStore::owe_update(project, doc_id, owner_item, key, summary)` with
`key = directive:<directive id>` (`DocDeltaRef.key`, empty for a worker note),
so repeating the call changes nothing. An untracked document gets a bare row.
`clear_delta(project, doc_id, key)` removes it, and a row that only carried deltas
goes with its last one.

Three things clear a delta: the reconcile, when it can read the document and the
stale wording is gone; the supersession being reversed; and a user dismissal
(`DismissOwedUpdate`). The reconcile reads two kinds of row and nothing else. A
`repo:` row is read under the Space folder (no absolute path, `..` or escaping
symlink). An `artifact:` row is read through the artifact store
(`ArtifactsService::content`, the current revision), only when the artifact is in
the same Space and lives on this device, and only as UTF-8 text of at most 256 KiB;
the id in the locator is a key, never a path. `file:<deviceId>:<absolute path>`
rows (a file outside the repository on one device, parsed by splitting once after
the device id) are never read: land and drift checks skip them, and they clear only
by reversal or dismissal. An owed copy is read again on every pass, so a document
updated later clears its own delta.

The hand-off section lists at most 32 deltas per document and then "N more".

## Hand-off digest

`build_doc_ledger_summary(pins, rows, resync_job)` takes a `DocLedgerSummary`
holding the canonical pins. It returns a `DocLedgerDigest`: that snapshot with
every row that is not fresh or has pending deltas (drift first, then owed,
review and delta-only rows, each by id) and any re-sync job in flight, plus
text of at most 1536 bytes that counts any rows it leaves out.
Rows sharing a `doc_id` and status keep their input order; the store's seeding
never creates two rows with one id.

## Spec audit packet and verdict (S6)

`spec_audit.rs` and `ReviewDispatcher::dispatch_spec_audit_shards` build the audit the doc gate guards. An audit starts only when the Manager calls the dispatcher; nothing in the engine does (D-2, pinned by a source-scan test).

- **Packet.** Each auditor gets the spec verbatim with its `specSha256` (a spec that does not match `SpecAuditPacket.spec_sha256` is refused), the traceability matrix rows, the living-document manifest, the updated docs, the diff range, test logs and the `pr-review` evidence at the integrated commit. Auditors are read-only, cross-family and on the Verifier catalog (no tool added).
- **Budget.** A packet may use 40% of the auditor's window (`window_tokens`, which the caller must supply from the auditor model's real window; 0 fails closed; four bytes to a token). If spec, matrix, per-requirement diff size and logs exceed it, requirements are packed greedily, in subsystem order, into shards that fit (so one shard can split a subsystem or hold two), and one auditor starts per shard (operation id keyed by commit and shard, so repeats start none). Test logs are cut to the tail. A spec, or a single requirement, that alone exceeds the budget is refused. The rubric, `pr-review` text, manifest and updated-docs list count in the fixed cost.
- **Verdict.** `resolve_audit` is CLEAR only when every shard reports `VERDICT: CLEAR`, `pr-review` ends CLEAR, and no document is owed or drifted. A shard that never reported, a non-CLEAR `pr-review` and doc drift are each a gap. `SpecOrchestrator` loops gaps back to S3 at most 3 times (`MAX_AUDIT_REMEDIATIONS`) and then blocks; in production this runs on the wired port. Shard operation ids include the commit, the shard total and a hash of the shard's requirements, so a re-pack starts new auditors.
- **Wiring:** the engine runs `RealSpecWorld` on `ReviewerSpecAuditPort`; `audit_request` is filled from the project's merge-queue landings (Manager chat, implementer, other-family candidates, `pr-review` evidence, diff range) and sized for a 200,000-token window, with no matrix rows, manifest or logs yet (`docs/internal/spec-loop.md`, "S6 wiring"). While auditors have not all reported, the port answers `Pending`, the stage blocks and the driver stops: the Manager re-runs `spec_loop` start until the reports arrive.
- **Port.** `SpecAuditPort::audit(SpecAuditRequest) -> Result<AuditResult, String>` is what `SpecWorld::audit` forwards to. `ReviewerSpecAuditPort` dispatches the shards, reads each report through `AuditReportSource`, and answers `Pending` until all have reported, then `Verdict` (`resolve_audit`); `NoIndependentAuditor` and errors as in the trait docs.
- **Reports.** The production `AuditReportSource` is `chat_reports::ChatReportStore`, from `OrchestratorWakes::latest_reports()`. Every `report_to_parent` (including final hand-backs) of a known chat replaces that chat's file in `chat-reports/<chatId>.json` beside `orchestrator-wakes.json` (atomic write, survives restarts), whether or not the parent copy is delivered. It keeps the text as sent, not the parent's 4 KiB capped copy, bounded at 64 KiB with the tail kept so the final `VERDICT:` line survives. As an audit source, a report counts only when it has a `VERDICT:` line or was sent as a completion; a progress note leaves the shard `Pending`. A failed save is logged and the report is still delivered. Of two saves that arrive out of order, the one with the newer `recordedAtMs` stays. A retry of a final hand-back already delivered returns before anything is saved, so it never overwrites a newer report. An hourly sweep deletes the file of a deleted chat, and of an archived chat once its report is 30 days old (`REPORT_KEEP_AFTER_ARCHIVE_MS`), so an archived auditor's verdict can still be read. Reports a paired peer collects for a parent on its own device do not pass through this device's store.
