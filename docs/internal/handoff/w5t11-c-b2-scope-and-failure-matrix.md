# W5-T11 (c) and (b2): scope and failure matrix (Rev 7 E2)

This is the agreed-before-code record for the durable state that milestones (c) `launch_role` and (b2) cached pricing add. A reviewer should agree it before implementation starts. Base: `origin/v0.3.0` at `af11e8e7e`, which already holds (a) the terminal gate and (b) the review records. Revision 2 answers review aa66c410.

## Scope

In scope, in order:

1. **(c) `launch_role`.** The launch role is persisted on the chat when the chat is launched, copied onto `run_records.launch_role` at capture, exposed in `model_fit_runs`, the stats JSON and a per-role aggregation, and read by a `model_stats` MCP tool and `mast stats`. `mast stats --bundle <dir> [--bundle <dir> ...]` dispatches to `analytics::report::compare_bundles` and prints its `ComparisonReport`, before auth or profile resolution.
2. **(b2) Cached pricing.** An anonymous fetch of LiteLLM `model_prices_and_context_window.json`, merged with a small model-id override table, cached under `~/.mast` with fetch time and source URL. A weekly sync and a first-use sync when no cache exists. A "Re-fetch pricing" button in the Space root's MODELS section, an RPC and MCP trigger, and a read-only "Prices synced <date>" chip on project and item pages. Cost is tokens times the price at record time, stored with a price snapshot version and the snapshot's fetch time.

Out of scope: (d) router recommendations (wait for W4-T5c part 2), recomputing old records (not done), any change to the W5-T13 bundle schema or comparison logic, the production land-plan resolver (E2), the item-UI cost mockups (W5-T12b).

Shared paths, agreed with the W5-T13 owner (chat 8fb5c0b0). W5-T11 owns the ledger schema, writers, pricing, `model_fit/stats.rs`, `apps/mast/src/stats_cli.rs` and the `Stats` clap and dispatch hunks in `apps/mast/src/main.rs`. W5-T13 owns `analytics/*` and the bundle schema; its `Analytics` variant in `main.rs` and `analytics_cli.rs` stay its own. The bundle v1 needs neither `launch_role` nor `price_version`. `ComparisonReport` has no `launch_role` cohort key. Units: `est_cost_micros` and `cost_usd_micros` are integer millionths of USD, all time is milliseconds, NULL is unknown and an explicit zero stays zero. The ledger writes `est_cost_micros` only when that record is the complete observation: the record's own insert when it carries usage, otherwise the `run_usage_snapshots` row that prices late usage. The pricing directory is fsynced after the rename. `compare_bundles` reconciles repeated totals and never sums per-run costs.

### Where `launch_role` comes from

Capture reads `chat_config`, which holds no role, so the role must be stored at launch.

- **Source of truth.** As built: an optional raw registry row field `launchRole` (set by `set_chat_launch_role_if_absent`, read by `chat_launch_role`), not a typed proto `Chat` field, so no proto lease or wire change was needed. Planned shape: a field `launchRole` (camelCase) on the proto `Chat`. It stores the proto `LaunchRole` wire name. It is additive, so older readers ignore it and older rows read as absent. It needs the proto lease; no wire version change.
- **Write.** It is written in the same registry mutation that creates the chat (`create_chat_for_work_item` and the reviewer launch path), so there is no window where the chat exists without it. The write is first-writer-wins: once set it is never overwritten, including by a retry of the launch under the same operation id, which reuses the recorded value.
- **Hand-off successors.** A successor gets its own role at creation: the value `hand_off_successor_role` already records (`coordinator`), or, for a standing-role successor, the source's standing role at hand-off time (`manager`, `lead` or `assistant`, from `standing_role_of_chat`). It is never copied from the source chat's field, and a retry keeps the first decision through the existing `handOffLaunchRole:<op>:...` ledger key.
- **Reviewers.** The review-dispatch launch sets `reviewer`; a reviewer launch that is refused creates no chat and so no role.
- **Re-roling.** A chat that later becomes a Manager or Lead, or whose standing role rotates, keeps its launch role. The launch role says how the chat was launched, not what it holds now. The standing role stays in its own registry state.
- **Capture.** `capture_task_run` copies the chat's `launchRole` into `run_records.launch_role` at the first insert. A chat with no field (launched before this change, or by a path that doesn't set one) records NULL. The role is never inferred from the task class or model.

### Persisted shapes

| Where | Shape |
| --- | --- |
| registry chat `launchRole` | optional string, set once at creation |
| `run_records.launch_role` | TEXT NULL, written once at the first insert |
| `run_records.est_cost_micros` | existing INTEGER, now written at insert when usage and a price are both known |
| `run_records.price_version`, `run_records.price_fetched_ms` | TEXT NULL, INTEGER NULL |
| `run_usage_snapshots.est_cost_micros`, `.price_version`, `.price_fetched_ms` | same three columns, for late usage |
| `~/.mast/pricing/prices.json` | last good cache: `{schema, source_url, fetched_at_ms, snapshot_version, models{...}, overrides{...}}` |
| `~/.mast/pricing/status.json` | `{last_attempt_ms, last_success_ms, last_error}` |
| `~/.mast/pricing/fetch.lock` | lock file with the holder's PID and start time |

`snapshot_version` is the hex SHA-256 of the canonical cache body, so identical content gives an identical version.

### Late-usage cost: option (a)

A run that reports before its turn settles has no usage at insert (`turns IS NULL`), and `settle_task_usage` later inserts a `run_usage_snapshots` row. The cost goes on that snapshot row (option a), not into a gated `UPDATE` of `run_records` (option b). The view returns `COALESCE(usage.est_cost_micros, run.est_cost_micros)`, and the same for `price_version` and `price_fetched_ms`, so the snapshot wins exactly as it already wins for tokens. Reasons: `run_records` stays write-once and append-only, with no UPDATE to reason about on replay; the snapshot insert is already `ON CONFLICT DO NOTHING`, so a replay can't change the cost; and the two sources never both hold a cost for one record, because a snapshot is only written when the record's own usage is NULL.

### Schema migration (v6 only)

`SCHEMA_VERSION` becomes 6. The v6 block is the only place that builds the view: it adds the five new columns, runs `DROP VIEW IF EXISTS model_fit_runs`, creates the view from `RUNS_VIEW` (extended with the new columns and the snapshot COALESCE), and nothing before it builds it. The v5 block stops creating the view and no longer sets `user_version`. `user_version` is set once, to 6, after the last block, in the same immediate transaction. A fresh database and a v1 to v5 database both pass through the same chain. The existing `refuses_a_v6_model_fit_database` test moves to v7. New tests: a chain test that builds a database at each of v1 to v5 and upgrades each to v6, and a read-only `mast stats` on a v5 ledger that does not upgrade it.

## Failure matrix

### 1. Schema migration to v6 and `launch_role` capture

| Case | Expected outcome |
| --- | --- |
| Replay | Running the upgrade on a v6 database does nothing (`version < 6` guard). The ALTERs, the view rebuild and the version bump are one transaction, so a database is never at v5 with some of the columns. A completion replayed for an existing `record_id` keeps the first `launch_role` (`ON CONFLICT DO NOTHING`). |
| Restart | A crash mid-upgrade rolls everything back and the next `open` runs it from v5 again. A crash after commit opens at v6. The registry `launchRole` field is durable and read the same after restart. |
| Stale or missing ref | Rows from before v6 keep NULL for the new columns and read as a gap, never as `worker`. A chat with no `launchRole`, or whose chat row is gone at capture time, records NULL. A `LaunchRole::Unknown` is stored as `unknown`. A database at a version above 6 is refused. A read-only `mast stats` on a v5 ledger doesn't upgrade it and returns `launch_role: null` for every run. |
| Competing writers | Two connections racing to upgrade serialize on the immediate transaction. The second re-reads `user_version` inside it and skips. Two launches creating the same chat id write one `launchRole`, the first. |
| Competing cancellation | A launch cancelled before its registry mutation commits creates no chat and no role. A chat cancelled after creation keeps its role; its run record, if any, carries it. |
| Re-role | A chat that becomes a Manager or Lead after launch, or hands off, keeps its launch role in the registry and in any run record already written. A successor's role is its own, as above. |
| Bundle schema | The extra `launch_role`, `price_version`, `price_fetched_ms` keys exist only in the ledger, the view and the stats JSON. `analytics::schema` has `deny_unknown_fields`, so a test builds the bundle projection from explicit columns and asserts that exporting a ledger that has all three populated succeeds and that the bundle contains none of them. The stats JSON `price_rate_date` is the snapshot's fetch date (`YYYY-MM-DD`, UTC) from `price_fetched_ms`, and stays `unknown` when the record has no price; `first_run.rs` is updated for that. |

### 2. Price cache (`~/.mast/pricing`)

| Case | Expected outcome |
| --- | --- |
| Replay | Fetching twice with identical content gives the same `snapshot_version`. Files are written to a temporary file in the same directory and renamed, so readers see the old or the new file. A manual trigger run twice replays safely. |
| Restart | Cache and status are read at start. A restart inside the week doesn't fetch. A restart a week or more after `last_success_ms` fetches once in the background. The schedule uses stored times, not uptime. |
| Missing cache | The first use with no cache starts one background fetch. Until it succeeds every model has no price and cost is empty. Nothing blocks. |
| Corrupt cache | A cache that fails to parse, has an unknown `schema` or is truncated is treated as missing, isn't deleted, and is replaced by rename on the next successful fetch. Cost is empty until then and the error is recorded. A corrupt `status.json` is rebuilt by the next attempt. |
| Failed fetch | A network error, timeout, non-200, oversize body, unparseable body or a body with zero usable models leaves the last good cache untouched and records `last_error` and `last_attempt_ms`; `last_success_ms` and `fetched_at_ms` don't move. Cost keeps using the stale snapshot and its `snapshot_version`. |
| Weekly timer after a failure | The next scheduled attempt is `max(last_success_ms, last_attempt_ms) + 7 days`, so a failed attempt delays the next scheduled one by a week, never a tight loop. A manual trigger ignores that floor and always tries. |
| Clock goes backwards | If `now` is earlier than `last_attempt_ms` or `last_success_ms`, or `fetched_at_ms` is in the future, the cache is treated as stale, one background fetch is tried, and a failed one keeps the cache. A future time is never trusted to postpone a sync. The backoff floor is ignored in that case so a bad clock can't suppress syncing for weeks. |
| Unknown model | A model with no LiteLLM key and no override has no price: cost NULL, `price_version` NULL. |
| Snapshot read once | The engine reads the price snapshot once per record write (and once per snapshot insert), into an immutable value, before opening the ledger transaction. A refresh landing mid-record never splits one cost between two versions. |
| Concurrent fetch | One fetch runs per profile: a single-flight guard in process and a lock file across processes. A scheduled sync and a manual trigger arriving together coalesce, and the second caller gets the in-flight result. A manual trigger while another process holds a live lock reports "already fetching" and changes nothing. |
| Stale lock | The lock file holds the PID and start time. A lock whose PID is not running, or whose mtime is older than the fetch timeout plus a margin, is stale and taken over. A live PID within the timeout is never taken. A PID reused by another process is caught by the mtime limit. |
| Crash during write | The cache and status are renamed from temporary files only after a full write and fsync, so a crash leaves the old files plus an orphaned temporary file. At engine start, temporary files in the pricing directory that are older than the fetch timeout, partial or oversize are deleted. A temporary file never gets read as the cache. |
| Cancellation | Shutting down or cancelling mid-fetch drops the request and its temporary file and leaves cache and status as they were. A cancelled fetch isn't recorded as an error. Shutdown never waits on a fetch. |
| Privacy | The request carries a fixed generic User-Agent and no device id, email, project, account or Space data in headers or the URL. A test asserts the headers. |

### 3. Cost snapshot on the record

Cost rule. `cost = input × input_price + output × output_price + cache_read × cache_read_price + cache_write × cache_write_price`, using the snapshot's per-token USD prices, converted to integer micros with one rounding of the total (half up), and saturating to NULL on overflow. LiteLLM's field names are `input_cost_per_token`, `output_cost_per_token`, `cache_read_input_token_cost` and `cache_creation_input_token_cost`. Reasoning tokens are never added: providers report them inside output tokens, so billing them separately would double count, and the LiteLLM field `output_cost_per_reasoning_token` is ignored. A test fixes this.

| Case | Expected outcome |
| --- | --- |
| Zero tokens | A priced model with all four counts present and zero costs a real 0, with `price_version`. |
| NULL counts, partial usage | If any of the four counts is NULL (unmeasured), the cost is NULL even when the others are known, since a partial sum would be a guess. A count of 0 needs no price for its class. A count above 0 for a class whose price is missing in the snapshot makes the cost NULL. NULL cost has NULL `price_version` and `price_fetched_ms` and is a gap, never zero. |
| Replay | Cost is computed once at the first write and stored with `price_version` and `price_fetched_ms`. A replayed completion, a retry under the same operation id or a duplicate observation doesn't recompute. |
| Restart | The values live in the row and survive. Startup reconciliation that projects a missing observation uses the snapshot current then, and says so by `price_version`. It never rewrites a row. |
| Late usage | The cost goes on the `run_usage_snapshots` row (option a) with the snapshot current when it lands. A replay changes nothing. With no price then, cost stays NULL and doesn't fill in later. |
| Stale or missing ref | No cache, no price, a NULL model: cost NULL. A recorded `price_version` the current cache no longer holds stays on the record, old cost neither recomputed nor cleared; its `price_fetched_ms` keeps the rate date available. |
| Competing writes | A record written while a refresh swaps the cache sees the old or new snapshot as a whole and names the one it used. Two records across a refresh may carry different versions. |
| Cancellation | A completion cancelled before its transaction commits leaves no cost. Pricing never holds the ledger write transaction while reading the cache. |
| Projection | The bundle's `cost_usd_micros` is the stored `est_cost_micros`, for a record that is the complete observation, and NULL otherwise. It stays NULL for every run until the producer that writes `est_cost_micros` ships, which is out of scope here. Per-role aggregation reports the `price_versions` seen and doesn't fail on mixed versions. |

## Test plan the matrix implies

Schema: v1 to v6 chain, v5 read-only stats, v7 refusal, replay of the upgrade. Capture: `launchRole` written once at creation, retry keeps it, hand-off successor and reviewer roles, re-role keeps the original, missing field gives NULL. Pricing: fixture parse (no live fetch), overrides, stale-cache fallback, weekly scheduling with a fake clock including the failure backoff floor, clock going backwards and a future `fetched_at_ms`, first use with no cache, the manual trigger, concurrent trigger coalescing, stale lock takeover, temporary file cleanup, corrupt cache, headers carry no identifying data. Cost: unknown model gives NULL, partial counts give NULL, zero counts give 0, reasoning not added, `price_version` stored and unchanged on replay, late-usage snapshot cost with the COALESCE. CLI and MCP: `mast stats` and `model_stats` split by role, `--bundle` dispatch offline, bundle export ignoring the extra columns.

## Decisions for David

None. The defaults chosen: old records are not recomputed, and a failed fetch waits for the weekly retry unless triggered by hand.
