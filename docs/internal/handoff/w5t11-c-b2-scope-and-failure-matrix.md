# W5-T11 (c) and (b2): scope and failure matrix (Rev 7 E2)

This is the agreed-before-code record for the durable state that milestones (c) `launch_role` and (b2) cached pricing add. A reviewer should agree it before implementation starts. Base: `origin/v0.3.0` at `af11e8e7e`, which already holds (a) the terminal gate and (b) the review records.

## Scope

In scope, in order:

1. **(c) `launch_role`.** A nullable `launch_role` column on `run_records`, written from the proto `LaunchRole` (`worker`, `reviewer`, `verifier`, `lead`, `manager`, `coordinator`, `assistant`). A role this build doesn't know is stored as `unknown`. A role the capture hook can't determine stays NULL and reads as a gap. The column is exposed in `model_fit_runs`, the stats JSON, and a per-role aggregation. A `model_stats` MCP tool and `mast stats` read it. `mast stats --bundle <dir> [--bundle <dir> ...]` dispatches to `analytics::report::compare_bundles` and prints its `ComparisonReport`.
2. **(b2) Cached pricing.** An anonymous fetch of LiteLLM `model_prices_and_context_window.json`, merged with a small model-id override table, cached under `~/.mast` with fetch time and source URL. A weekly sync and a first-use sync when no cache exists. A "Re-fetch pricing" button in the Space root's MODELS section, an RPC and MCP trigger, and a read-only "Prices synced <date>" chip on project and item pages. Cost is tokens times the price at record time, stored with a price snapshot version. Cost stays empty when a model has no price.

Out of scope: (d) router recommendations (wait for W4-T5c part 2), recomputing old records (optional, not done), any change to the W5-T13 bundle schema or comparison logic, the production land-plan resolver (E2), and the item-UI cost mockups (W5-T12b).

Shared paths. Before editing any of these, confirm with the W5-T13 owner (chat `8fb5c0b007c6ce779aca60c0613e206c`): the `mast stats` clap definition and dispatch in the CLI crate, `model_fit/stats.rs` (`OutcomeProjection` and its `cost_usd_micros` field), and `analytics/*`. W5-T11 owns the ledger schema, writers, pricing and the `--bundle` dispatch. W5-T13 owns the bundle schema, export and `compare_bundles`. Units: `est_cost_micros` and `cost_usd_micros` are integer millionths of USD; all time is milliseconds.

Persisted shapes this adds:

| Where | Shape |
| --- | --- |
| `run_records.launch_role` | TEXT NULL |
| `run_records.price_version` | TEXT NULL, the snapshot id the cost was computed with. `est_cost_micros` already exists and stays the cost column. |
| `~/.mast/pricing/prices.json` | Last good cache: `{schema, source_url, fetched_at_ms, snapshot_version, models{...}}`, plus the parsed override table |
| `~/.mast/pricing/status.json` | `{last_attempt_ms, last_success_ms, last_error}` |

`snapshot_version` is the hex SHA-256 of the canonical cache body (models and overrides), so identical content gives an identical version and a re-fetch with no change adds no new version.

Ledger schema becomes v6: `ALTER TABLE run_records ADD COLUMN launch_role TEXT; ALTER TABLE run_records ADD COLUMN price_version TEXT;`, the view `model_fit_runs` is dropped and rebuilt with both columns, and `user_version` is set to 6 in the same transaction.

## Failure matrix

### 1. Schema migration to v6 (`launch_role`, `price_version`)

| Case | Expected outcome |
| --- | --- |
| Replay | Running the upgrade on a v6 database does nothing (guarded by `version < 6`). The ALTER, the view rebuild and the version bump are one immediate transaction, so a database is never at v5 with one new column. A second `open` after a completed upgrade makes no change. |
| Restart | A crash mid-upgrade rolls back the whole transaction. The next `open` sees v5 and runs it again from the start. A crash after commit opens at v6. |
| Stale or missing ref | Rows written before v6 keep `launch_role` NULL and `price_version` NULL. They report `launch_role: null` and cost null with no invented value, and appear as a gap in aggregation, never as `worker`. A database already at a newer version than 6 is refused, as now. A read-only `mast stats` on a v5 ledger doesn't upgrade it and returns `launch_role: null` for every row. |
| Competing writers | Two connections racing to upgrade serialize on the immediate transaction. The second re-reads `user_version` inside it and skips. A capture write that arrives for an existing `record_id` leaves the first writer's `launch_role` intact (`ON CONFLICT DO NOTHING`), so a replayed completion never changes the role. A hand-off successor's role is its own record's, never copied from the source. |
| Unknown role | A `LaunchRole::Unknown` is stored as `unknown`. A later build that knows it doesn't rewrite old rows. |

### 2. Price cache (`~/.mast/pricing`)

| Case | Expected outcome |
| --- | --- |
| Replay | Fetching twice in a row with identical content writes the same `snapshot_version`. The cache file is written to a temporary file in the same directory and renamed, so readers see the old or the new file, never a mix. The manual trigger run twice replays safely. |
| Restart | The cache and status files are read at start. A restart inside the week doesn't fetch. A restart past a week after `last_success_ms` fetches once, in the background, off the engine's critical path. The schedule uses the stored fetch time, not process uptime. |
| Missing cache | The first use with no cache starts one background fetch. Until it succeeds every model has no price and cost is empty. Nothing blocks or fails. |
| Corrupt or unreadable cache | A cache that fails to parse, has an unknown `schema` or is truncated is treated as missing, and it isn't deleted. A refetch replaces it by rename. Cost is empty until then. The error is recorded in `status.json`. A corrupt `status.json` is rebuilt from the next attempt and never blocks. |
| Failed fetch | A network error, timeout, non-200, oversize body or a body that doesn't parse leaves the last good cache untouched and records `last_error` and `last_attempt_ms`. `last_success_ms` and the cache's `fetched_at_ms` don't move. The next retry is after the normal weekly period, not a tight loop, except that a manual trigger always tries. Cost keeps using the stale snapshot and records that snapshot's `snapshot_version`. A fetch that yields zero usable models is a failure, so a bad upstream file can't wipe the table. |
| Unknown model | A model with no LiteLLM key and no override has no price. Cost is NULL and `price_version` is NULL. A model with a price missing for one token class (for example no cache-write price) leaves the whole cost NULL when that class has a nonzero count, since a partial sum would be a guess. A zero count needs no price. |
| Stale ref | A recorded `price_version` that the current cache no longer holds stays on the record. The old cost is not recomputed and not cleared. |
| Concurrent fetch | Only one fetch runs per profile at a time, in process (a single-flight guard) and across processes (a lock file, held for the fetch only, stale after the fetch timeout). A scheduled sync and a manual trigger arriving together coalesce: the second caller waits for or reuses the in-flight result and gets the same status. A manual trigger while another process holds the lock reports "already fetching" and leaves the files alone. |
| Cancellation | Shutting down or cancelling mid-fetch drops the request and the temporary file and leaves the cache and status as they were. A cancelled fetch isn't recorded as an error. An engine shutdown never waits on a fetch. |
| Privacy | The request carries a fixed generic User-Agent and no device id, email, project, account or Space data in headers or the URL. A test asserts the request's headers. |

### 3. Cost snapshot on the record

| Case | Expected outcome |
| --- | --- |
| Replay | Cost is computed once when the record is first written and stored with `price_version` in the same insert. A replayed completion, a retry under the same operation id or a duplicate observation does not recompute, so cost and `price_version` stay as first stored. |
| Restart | Both are in the row and survive a restart. Startup reconciliation that projects a missing observation uses the price snapshot current at that moment and says so by `price_version`. It never rewrites an existing row. |
| Late usage | A run whose usage is sampled when the turn settles (`run_usage_snapshots`) gets its cost when the snapshot lands, using the price that is current then, with its `price_version`. A snapshot replayed afterwards changes nothing. If no price exists then, cost stays NULL and doesn't fill in later. |
| Stale or missing ref | No cache, no price for the model, a model recorded with a NULL model or NULL usage counts: cost NULL, `price_version` NULL, reported as a `MissingPricing` gap and never as zero. An actual zero-token run with a priced model is a real zero. Rounding is applied once, to the total, to integer micros, with overflow saturating to NULL rather than wrapping. |
| Competing writes | A record that is replayed while a price refresh swaps the cache sees either the old or the new snapshot as a whole (atomic rename), and its `price_version` names the one it used. Two records written across a refresh may carry different versions, which is expected. |
| Cancellation | A completion that is cancelled before its transaction commits leaves no cost. Pricing never holds the ledger write transaction while it reads the cache. It reads the snapshot first, then writes. |
| Projection | `OutcomeProjection.cost_usd_micros` is the stored `est_cost_micros`, unchanged. Mixed price versions in one cohort are reported in the aggregation (`price_versions` seen), and don't raise an error. |

## Test plan the matrix implies

Schema: v5 to v6 upgrade preserves rows with NULL role and cost, replay of the upgrade, newer-version refusal, read-only stats on v5. Capture: role stored once, replay keeps the first role, unknown role. Pricing: fixture parse (no live fetch), override table, stale-cache fallback, weekly scheduling with a fake clock, first use with no cache, manual trigger, failed fetch records the error and keeps the cache, corrupt cache, concurrent trigger coalescing, request headers carry no identifying data. Cost: unknown model gives NULL, partial price gives NULL, zero tokens give zero, `price_version` stored and unchanged on replay. CLI and MCP: `mast stats` and `model_stats` split by role, `--bundle` dispatch.

## Decisions for David

None are open. The defaults chosen here: recomputing old records stays off (his decision says optional), and a failed fetch retries on the weekly period, not sooner, unless triggered by hand. Say if either should change.
