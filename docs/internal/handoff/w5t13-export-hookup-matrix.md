W5-T13 export hookup (item 687a2a61): scope and failure matrix, step 1 (no code yet)

Base: 3fb295691 (includes ledger schema v6 `eeb2af973` and launch-role aggregation `9411da2e5`). Branch work/v030-w5t13-export. Rev 7 §9.6 B1, E6.

## What remains

Landed: bundle schema v1, exporter, report, `mast stats --bundle` (`337928362`). Open: `mast analytics export` passes `outcomes = None` (`apps/mast/src/analytics_cli.rs:34`), so every bundle carries an `OutcomeProjectionUnavailable` gap and no ledger outcomes. W5-T11 now exposes the read-only `model_fit::read_model_stats(root)` (opens `model-fit.sqlite3` read-only, handles older schemas, returns `runs` and `terminal_attempts`). The remaining piece is one pure mapping from that to `Vec<analytics::schema::OutcomeProjection>` plus the CLI call. No W5-T11 file changes and no schema change (bundle stays v1; it needs neither `launch_role` nor `price_version`).

## Inputs

- `read_model_stats(<profile_dir>)` where profile_dir is the same directory the exporter already uses for `docs.sqlite3` and `token-usage.sqlite3` (`profiles/local`, or `--profile-dir`).
- Ledger fields used. `runs` (one row per `record_id`): `record_id, kind, work_item_id, task_class.role, launch_role, build, build_revision, estimated_cost_usd_micros`. `terminal_attempts`: `attempt_id, work_item_id, branch, accepted, landed_sha, build, build_revision, metering.{task_role, acceptance_receipt, landing_receipt, retry, device_id}`.
- Not read: `model_outcomes` (scoring rows, not task outcomes), prices, quota percentages, tokens (tokens come from `token_usage`).

## Projection rule

One `OutcomeProjection` per (work item, build version, role), `source = Ledger`. This is the grain the report already reads (`report.rs` `task.role(version, role)`), and it takes a consensus across observations in the same sample, so two observations that disagree on a value become `ConflictingOutcome`. The projection therefore emits exactly one row per sample and resolves conflicts itself.

- Role: run `launch_role`, else `task_class.role`; review runs are `reviewer`; terminal attempt `metering.task_role` when `Known`. Missing is `None` (report gap `MissingRole`), never `unknown` text.
- Build: `build` and `build_revision` from the row; the literal `unknown` becomes `None` (report gap `MissingBuild`/`MissingRevision`).
- Task-level facts (accepted, landed, landing sha, branch, review rounds, repair rounds) are computed per (item, version) and copied onto each role row of that task.
- `accepted`: any attempt `Some(true)` or an acceptance receipt gives true; false only when every attempt is `Some(false)`; otherwise `None`. `landed`: true when any attempt has `landed_sha` or `landing_receipt`; false only when every attempt is rejected; otherwise `None`. Absent landing evidence alone never proves "not landed".
- `evidence.landing_sha`: the single distinct landed/receipt sha (lowercased); two distinct shas give `None` plus gap `ConflictingOutcome` on the item. `evidence.branch`: the single distinct non-empty branch; two distinct branches give `None` plus the same gap. The report carries bundle gaps through, so the conflict stays visible. The gap carries the work item id as its subject. `evidence.w_task`: from the work item title in the registry projection, so left `None` here and joined by `item_id` in the report.
- `review_rounds`: count of distinct `record_id` with `kind='review'` for the item and version, `None` when the item has no review runs and no acceptance receipt (unknown, not 0).
- `repair_rounds`: count of attempts whose `retry.cause = gate_failure`; infrastructure retries are excluded (E6 keeps them apart). `None` when no attempt has retry evidence recorded and any attempt lacks `metering`.
- `cost_usd_micros`: sum over distinct `record_id` of `estimated_cost_usd_micros` for runs of that (item, version, role). If any run in the group has no cost, the total is `None` (gap `MissingPricing`); a partial sum is never emitted. A `record_id` is counted once even if it appears in several observation links.
- `reopens`, `integrated_green_ms`, `stronger_model_escalations`, `quota`: no ledger evidence in v6, so `None` and the existing report gaps apply. Not guessed.
- `observation_id`: `ledger:<instance_id>:<item_id>:<version>:<role>`, deterministic from the inputs so a second export of the same snapshot yields identical ids. The instance prefix keeps rows from two hosts with colliding local ids from being dropped by the report's cross-bundle observation dedup.
- Rows are sorted by `observation_id` by the writer already. Ledger rows whose ids fail the bundle's opaque-id check are skipped; no gap is raised for them.

## Gap handling

| Case | Result |
|---|---|
| `model-fit.sqlite3` absent or `ledger_available = false` | `outcomes = None`, gap `OutcomeProjectionUnavailable` (unchanged) |
| Ledger present, zero terminal attempts and zero runs | `Some(vec![])`, no gap; the report raises `MissingOutcome` per completed task |
| Ledger newer than this build | read error surfaces as the export error (W5-T11 behaviour); nothing is written |
| Pre-v3 ledger (no build columns) | build `unknown` becomes `None`; gaps `MissingBuild` |
| Run with no `launch_role` and no class role | `role = None`, gap `MissingRole` from the report |
| Unpriced run in a group | `cost_usd_micros = None` for the group |
| Two distinct landing shas or branches for one task and version | `landing_sha` or `branch = None`, gap `ConflictingOutcome` with the item id as subject |

## Idempotency and cross-host identity

Reading is one SQLite read transaction, so the projection of a snapshot is a pure function of that snapshot. Export twice from the same snapshot: identical `observation_id` set, identical per-row values, hence identical totals (E6 test). Ordering is the writer's sort. Instance id is in `observation_id`; work item ids stay local and are joined across bundles only through task code, branch and landing SHA as today. No peer reads, network or imports. Credentials, peer tokens and paths cannot enter: only the fields listed above are read, and the existing `sanitize` rejects unsafe labels.

## Files I will touch

- `crates/engine/src/analytics/ledger.rs` (new): `read_ledger(root, instance_id) -> Option<Ledger>` (read-only, `None` when no ledger) and the pure `project(&ModelStats, instance_id) -> Ledger { outcomes, gaps }`.
- `crates/engine/src/analytics/mod.rs`: `pub mod ledger;`.
- `crates/engine/src/analytics/export.rs`: one implementation, `export_local_with_gaps`, with `export_local` kept as a thin wrapper that passes no extra gaps. It keeps the `outcomes` parameter so W5-T11's existing call in `model_fit/tests.rs` is untouched, and fills `w_task` and `branch` from the registry evidence of the matching work item.
- `apps/mast/src/analytics_cli.rs`: reads the ledger from the profile dir and passes outcomes and gaps; replaces the `None`.
- `crates/engine/src/analytics/tests.rs`, `apps/mast/tests/offline_analytics.rs`: tests below.
- `docs/` analytics doc if one exists for the bundle (bundle README text only; schema stays v1).

Not touched (W5-T11 owned): `model_fit/*`, `stats_cli.rs`, the Stats clap/dispatch in `main.rs`, ledger writers, pricing.

## Tests that prove each row

| Row | Test |
|---|---|
| Projection grain and role resolution | `ledger.rs` unit: runs with launch_role, class role, review kind, and missing role |
| Cost summed once per `record_id`, never partial | unit: duplicate observation links, one unpriced run gives `None`, all priced gives exact sum |
| accepted / landed / landing sha / branch rules, including conflicting shas | unit table |
| review and repair rounds, infrastructure retry excluded | unit |
| `unknown` build or revision becomes `None` | unit, pre-v3 ledger fixture |
| Absent ledger gives the unavailable gap; empty ledger gives none | integration in `offline_analytics.rs` with a real `ModelFitLedger` file |
| Export twice from one snapshot: same outcomes, same totals, same distinct outcome set | integration: two exports, compare `outcomes` and the report cost totals |
| Cross-host colliding local ids not collapsed | unit: `observation_id` differs by instance prefix for the same item and run ids (no two-host integration test) |
| Report still joins the exported outcomes | integration through `compare_bundles` on one and two exports |
| Conflicting shas or branches raise the gap | unit: gap present for two shas, absent for one |
| No credential or path field reaches the bundle | not added; only the listed ledger fields are read and `sanitize` still applies |

## Gates (after approval)

Fedora desktop slot a only. Affected crate tests (`mast-engine analytics`, `mast` offline_analytics), then full workspace nextest, `check_test_isolation` (baseline 103 lines) and clippy with no added warnings against the coordinator's baseline.
