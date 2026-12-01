# W4-T4 LivingDocManifest: failure matrix (rev 3, agreed in review 3465ffd4)

Base: origin/v0.3.0 `9e3ab231c`. Branch `laptop-b5/w4t4`.

## What the base already has (verified by reading code)

`crates/engine/src/living_docs/` already provides:

- `LivingDocRow` / `DocLedgerSummary` wire types (`mast_proto::project_document_inventory`): `watch_globs`, `owed_since_commit`, `pending_deltas`.
- `staleness.rs` + `land.rs`: `LivingDocStore::on_landed` marks rows `OwedUpdate`. `merge_queue_hook` (`land.rs:107`) is installed by `spec_orchestrator::open_merge_queue`, called at `lib.rs:1020`. `rules.rs` seeds `repo:docs/mcp.md` against `crates/mcp/src/tools/**`. Existing tests drive `apply_landed_commit` (`land.rs:188`), **not** the hook, and the hook logs and continues on failure.
- `drift.rs`: `check_markdown` / `check_drift`. `land.rs:227` already tests that renaming `mast daemon install` is `DriftDetected` / `UnknownCliSubcommand` (A2 is covered at the `check_drift` level).
- `summary.rs` + `automatic_manager_handoff.rs:684-697`: the hand-off section renders every non-fresh row (uncapped, `usize::MAX`) and at most 32 deltas per document (`MAX_DELTAS_PER_DOC`), then "N more deltas". The 1536 B cap applies only to `DocLedgerSummary.text`.
- `PendingHandoffs` (`handoff_roles.rs:136-224`) owns the `LivingDocStore`; all new code reaches it via `agent_tokens().pending_handoffs.living_docs()`.
- `SpecWorld::consolidate_docs(&Integrated)` (`spec_orchestrator.rs:217-220`, called at `:470`) is the wave-boundary seam. It has only a test stub; no production impl.
- `docs/internal/living-docs.md` is stale in two places: it says the engine does not construct a `MergeQueue` (it does, `lib.rs:1020`) and that no post-turn gate or flush calls the ledger.
- `docDeltaPaths` is not anywhere on the base (Task 3's `ReportCompletion` change).

## Remaining scope

1. **Repo-doc inventory** (`project_document_inventory.rs`): add `repo_doc_inventory(root)` listing `.mast/artifacts`, `ARCHITECTURE.md`, `CONTEXT.md`, `README.md`, `CHANGELOG.md`, `docs/**/*.md`. It is a read-only enumeration with a path allowlist. It creates no rows: `LivingDocStore` rows still come from `rules::seed_rows`. The allowlist reaches `seed_rows` by filtering the rules list before the call (`default_seed_rules()` entries whose `doc_path` is not in the inventory are skipped), so `seed_rows`' signature is unchanged and there is one row source. `.mast/artifacts` is an artifact tree: it is listed but yields no `repo:` rows.
2. **Post-turn `docRequirements` gate** (`living_docs/doc_gate.rs`): takes the changed paths and a `DocToolRunner` trait (runs `cargo doc --no-deps`, injectable in tests). "pub API change" = an added, removed or changed line that starts a `pub` item (not `pub(crate)`, `pub(super)`) in a non-test, non-`#[cfg(test)]` Rust file under `crates/*/src`, including `pub use`. Also a link check for `file:` (with optional `:line` suffix) and `mast-artifact:` links. Returns findings; never reports "passed" when the runner did not run.
3. **Tier-A drift entry point**: keep `living_docs/drift.rs` and add a 0-token `check_repo_docs(root, known)` that builds `KnownSymbols` from the repo and checks each inventoried doc. A one-line `doc_drift.rs` `pub use` shim only if the reviewer of the final branch asks. Callers: the doc gate, and the dreaming pass.
4. **Dreaming** (`living_docs/dreaming.rs`): `dream(trigger, inputs, verifier) -> DreamOutcome`.
   - Inputs are plain structs: `WorkerDocNote { work_item_id, provider, paths, claim }`, `CheckpointNote { work_item_id, provider, claim, tree_paths }`, `FrictionRecord { provider, tool_or_script, text, first_seen_sha }`. The input carries the provider so the cross-provider rule is testable now.
   - A `Verifier` trait supplies `changed_paths(base, tip)`, `build_log_for(job)`, `sha_exists(sha)` and `test_exists(name)`. Tests use a fake; production uses git and `build_jobs`.
   - Output: `project-memory.md` written atomically, and a list of proposals/`docDelta`s.
   - Wiring to `ReportCompletion.docDeltaPaths` is Task 3's field and is recorded as a follow-up in `docs/internal/living-docs.md`.
5. **Triggers**: wave boundary via the production `SpecWorld::consolidate_docs`; 80%-context flush at the automatic Manager hand-off point (the status checkpoint at 80%, where `manager_prompt` is built, `automatic_manager_handoff.rs:543`); **Idle build wait is dropped**: there is no engine-side seam where a Manager waits on a build (`build_wait` exists only as an MCP and agent-tool surface; `merge_queue/mod.rs:1113 wait` records why a request waits and does not block). It is recorded as a follow-up in `docs/internal/living-docs.md`. `dream()` takes a `Trigger` enum (`WaveBoundary`, `ContextFlush`, `IdleWait`) so a later caller needs no change. A per-project single-flight lock serialises the triggers that exist.
6. **Hand-off hydration**: the automatic Manager successor prompt (`manager_prompt`) also carries the dreaming outcome (rejected-note count, `project-memory.md` pointer). No manual hand-off path reads the ledger today; adding one is out of scope and recorded as a follow-up.
7. **Docs**: `docs/guide/plans-and-artifacts.md`, `docs/guide/orchestrating.md` (the `DocLedgerSummary` paragraph, line numbers re-checked), and `docs/internal/living-docs.md` (fix both stale claims, add the `docDeltaPaths` follow-up).

## Matrix

### Replay

| # | Case | Expected | Test |
|---|---|---|---|
| R1 | Same commit lands twice through `merge_queue_hook` on a real `MergeQueue` | One `OwedUpdate` row, `owed_since_commit` unchanged | new (hook-level) |
| R2 | Dreaming twice on identical inputs | `project-memory.md` byte-identical; no second proposal or `docDelta` | new |
| R3 | Input order shuffled | Output identical. `rule_id` = hash of `(scope_glob, rule_text)` | new |
| R4 | Doc gate twice on the same tree | Same findings, no side effects | new |
| R5 | Same cross-provider friction seen again after a proposal was recorded | No second proposal. The proposal key (`rule_id`) is persisted in `living-docs.json` | new |
| R6 | A `docDelta` for the same `(doc, rule_id)` emitted twice | One delta (reuses `owe_update`'s key dedupe) | new |

### Restart

| # | Case | Expected | Test |
|---|---|---|---|
| S1 | Reopen `LivingDocStore` | Rows, `owed_since_commit`, `pending_deltas`, proposal keys identical | exists (`the_ledger_survives_reopen`); extend for proposal keys |
| S2 | Manager hand-off with owed rows and deltas | Successor prompt holds every non-fresh row and all deltas up to 32 per doc, then "N more deltas". Document the 32 bound in the guide; A4 uses fewer than 32 | exists; extend with dreaming section |
| S3 | Restart after dreaming | `project-memory.md` is read back; entries whose `verified_by_sha_or_test` no longer verifies are dropped, the rest kept unchanged | new |
| S4 | Crash after the memory rename but before the proposal key is persisted | Next run produces the same memory bytes and records the proposal once | new (fault injection) |
| S5 | Restart between land and ledger write | The land is applied once on replay | new, at ledger and hook level (existing replay tests prove only a repeated commit, not a crash between land and write) |
| S6 | Two triggers fire at once (wave boundary and 80% flush) | Single-flight: one pass runs, the other waits or returns the cached outcome; output identical to one run | new |

### Stale ref

| # | Case | Expected | Test |
|---|---|---|---|
| T1 | Worker note names a path not in `git diff base..tip` | Discarded, counted rejected, never in memory | new (the seeded false note) |
| T2 | Note names some paths in the diff | Corrected to the intersection | new |
| T3 | Checkpoint note contradicts the checkpoint tree | Discarded or corrected the same way | new |
| T4 | "Tests passed" claim with no build log, or a failed log | Discarded | new |
| T5 | Watched glob matches a deleted or renamed file | Row marked, no panic | add rename case to existing deleted-file test |
| T6 | Inventory input is `.zeron/...`, a removed Windows doc path, `..`, or a symlink out of the root | Never inventoried | new |
| T7 | `verified_by_sha_or_test` names a commit gone after a rebase or force-push, or a test that no longer exists | Entry dropped on the next pass | new |
| T8 | Doc links to a missing or archived `mast-artifact:` id, or a `file:` path with a `:line` past the end | Reported broken | new |
| T9 | Input names an archived or deleted work item | Note ignored, not an error | new |
| T10 | Gate sees a change to `pub(crate)`, `#[cfg(test)]` code, or a doc comment only | No `cargo doc` requirement. A renamed `pub use` does require it | new |

### Cancellation

| # | Case | Expected | Test |
|---|---|---|---|
| C1 | Dreaming cancelled between the temp write and the rename (injected via a new `before_rename` callback on the memory writer; the ledger's own test only blocks the directory, which cannot hit this gap) | File is the old one or the complete new one | new |
| C2 | More than 200 lines or 8 KB of candidates | Both limits hold, whichever binds first; a multi-line entry counts all its lines; entries are dropped whole, ordered by (distinct providers desc, occurrences desc, `rule_id`) | new |
| C3 | Hand-off cancelled after the prompt was built | Rows stay on the source; a retry re-reads the ledger, not a cached snapshot | new |
| C4 | `cargo doc` runner cancelled or timed out | Gate reports "not run", never "passed" | new |
| C5 | Dreaming runs while the successor already started | No panic; outcome applies to the ledger, not the prompt already sent | new |
| C6 | Hook failure on land (failed blob lookup) | Rows unchanged (`on_landed` abandons the whole land) and a `warn` is logged. Known loss, recorded in `living-docs.md`: the owed doc stays unrecorded until the next land | new, asserts both |

### Cross-provider rule

| # | Case | Expected |
|---|---|---|
| X1 | One provider hits the friction twice | No proposal |
| X2 | Two providers, same MCP tool | One proposal |
| X3 | Two providers, different tools with similar text | No proposal |

## Acceptance

- A1 landing a commit under `crates/mcp/src/tools/**` without `docs/mcp.md` marks `repo:docs/mcp.md` `OwedUpdate`, driven through `merge_queue_hook` on a real queue.
- A2 renaming a backticked CLI subcommand is `DriftDetected` (exists, `land.rs:227`; also via `check_repo_docs`).
- A3 one fixture holds a seeded false note and a repeated cross-provider friction: the note is rejected and the rule is promoted at 200 lines or fewer.
- A4 a simulated Manager hand-off keeps all `OwedUpdate` rows and `pending_deltas` (under the 32 per document bound) in the successor prompt.
