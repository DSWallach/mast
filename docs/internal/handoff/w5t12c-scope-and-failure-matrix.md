# W5-T12c: scope, plan and failure matrix

Prep only. No code is written until an independent reviewer agrees the matrix in section 11.
Spec: Rev 7 §W5-T12c "Recommendations engine + RPC". Branch `work/v030-w5t12c`, cut from
`be10fd154` (W5-T11 head, `work/v030-w5t11-c`). After W5-T11 lands, merge `origin/v0.3.0`.

## 1. What exists at the base, and what does not

Read at `be10fd154`:

- `model_fit/stats.rs`: `read_model_stats(root)` is a read-only snapshot. `runs[]` carries
  `launch_role` (schema v6, otherwise `null`), `task_role`, `estimated_cost_usd_micros`,
  `price_version`, `price_rate_date`, `context_window_tokens`, `observed_at_ms`, `approved`,
  `cross_family`, `findings_high/medium/low`, `build`. It does **not** project
  `peak_context_tokens`, `canary`, or the model `version` per run. `terminal_attempts[]` carries
  `accepted`, `terminal_outcome`, `attribution`, `experiment_pinned`, `metering.infrastructure_failure`.
  `outcomes[]` carries `result`, `attribution`, `model_version`, `task_class`. `aggregate_roles` already
  groups task runs by `launch_role`.
- `model_fit/failure.rs`: `Attribution` (`Excluded` = infrastructure, `ContextOverload`,
  `BelowThreshold`), `context_ceiling(tier)`, `context_overloaded(...)`.
- `model_fit/store.rs`: `HALF_LIFE_MS` (14 days), `EWMA_ALPHA`, `observe_version_in` (halves
  trials and EWMA when a second version of a model appears), `model_versions` table.
- `pricing.rs`: `PriceStore`, `PriceSnapshot::{price, version, fetched_at_ms}`, `PriceStatus`,
  `status_json`. RPC `GetPricingStatus` is a plain arm at `rpc.rs:2747` and is in `forwardable`
  (`rpc/forwarding_policy.rs:56`).
- UI (W5-T12b): `details_models.rs:763-825` has `SuggestionScope`, `Suggestion`,
  `SuggestionState::{Collecting{have,need}, None, Suggested}`, `trait SuggestionSource`, and the
  stub `CollectingSuggestions` (always `Collecting{0,20}`), plus `FixtureSuggestions` for tests.
  Dismiss already writes the fingerprint into the role setting's `dismissed` field.

Not present at `be10fd154`, and the spec assumes it:

- The **(d) cheapest-within-margin core**. `rg` finds no `within_margin`, `Wilson`, or `use_recommendations`
  in `crates/`, and the landing W5-T11 lane does not carry it. Decided (Q1): T12c writes it (section 4).
- A Wilson interval helper, a per-run `peak_context_tokens` projection, and a per-run model
  version projection.

## 2. Files and functions

New:

- `crates/engine/src/model_fit/recommend_role.rs`: the engine. Public surface:
  - `RecommendRequest { space_id, item_id: Option, roles: Option<Vec<LaunchRole>>, effective: Resolved settings per role, candidates, scope: project_id }`
  - `recommend(rows: &[RunRow], req, prices: Option<&PriceSnapshot>, now_ms) -> Recommendations`
  - `Recommendation { role, state: Collecting{have,need} | None | Suggested{model, effort, window, confidence, why, fingerprint, scope: Project|Space, signals}, ... }`
  - private: `select_rows` (exclusion + scoping), `weight` (EWMA + version decay), `role_signal`,
    `window_rule`, `confidence`, `fingerprint`.
- `docs/changelog.d/W5-T12-c.md`.

Touched:

- `model_fit/mod.rs`: `mod recommend_role;` and re-exports.
- `model_fit/stats.rs`: add the `recommendations` section to `ModelStats` (reads rows already
  loaded; no second query). Approved (Q2): add `peak_context_tokens`, `canary`, `model_version` to the per-run JSON,
  additive, `serde(default)` on every typed reader. The edit happens only after W5-T11 has landed and I have merged
  `origin/v0.3.0`, so I edit the landed file. Fallbacks when a value is absent (older schema, or a run recorded
  before the field existed):
  - `peak_context_tokens` → `null`; the window rule skips the run and it never counts as an overload.
  - `model_version` → `null`; treated as the latest version (section 6).
  - `canary` → looked up in `model_outcomes.canary` by `record_id`; if still unknown the row predates the canary
    field, so it is treated as non-canary at weight 1 and flagged `canary_unknown` (coordinator decision: dropping these
    rows would leave every role on Collecting at launch). `canary = true` rows stay excluded.
  See rows 54-57 and 56a-56c.
- New `model_fit/within_margin.rs`: the shared core of section 4.
- `crates/rpc/src/lib.rs`: `methods::GET_MODEL_RECOMMENDATIONS = "GetModelRecommendations"`.
- `crates/engine/src/rpc.rs`: one thin `Box::pin` arm that calls `recommend_for_rpc(&self, params)`
  in a helper (not inline), next to `GET_MODEL_STATS`.
- `crates/engine/src/rpc/forwarding_policy.rs`: add the method to `forwardable`; default 30 s deadline is enough.
- `crates/proto`: only the params and reply types if the UI needs them; additive, `#[serde(default)]`,
  no proto-lease change (T12a already took it). If T12a's `model_defaults.rs` is the natural home for
  `RoleRecommendation`, add it there as an additive struct and announce before push.
- `crates/mcp`: `model_stats` already returns the whole `ModelStats`, so the new section rides it. Do not add a
  second MCP tool.
- `crates/ui/src/work_outline/details_models.rs`: replace `CollectingSuggestions` with an RPC-backed source
  (section 10).
- Docs: section 12.

Out of scope here (from Rev 7): agents writing role defaults; syncing run records across devices;
scoring Lead/Manager/Coordinator outcomes; changing `CHEAPEST_CLAUDE_MODEL`; the price fetch.

## 3. RPC shape

`GetModelRecommendations {space_id, item_id?, roles?}` returns
`{recommendations, ledger_available, data_as_of, prices_synced_at}`.

- Read-only: no ledger open for write, no migration, no price fetch. It uses the same
  read-only connection discipline as `read_model_stats` (a newer schema is an error, an older one is read as is).
- Forwardable: addressed with `targetDeviceId`, answered by the engine that owns the Space owner's ledger.
- `recommendations`: one entry per requested role (default: all roles with a signal definition, i.e. worker,
  reviewer, verifier for full suggestions; lead, manager, coordinator window-only).
- `ledger_available`: false when `model-fit.sqlite3` is absent. Then `recommendations` is empty and the UI shows
  "Collecting data".
- `data_as_of`: the maximum `observed_at_ms` among rows used. `null` when none.
- `prices_synced_at`: `PriceStatus.last_success_ms` from the engine that answered, `null` if never.
- `item_id` selects the scope (project of the item) and the effective settings to compare against. Without
  it the scope is Space-wide and "effective" is the Space default.
- The arm does not hold a lock across the read; the computation runs on `spawn_blocking`.

## 4. The shared cheapest-within-margin core (decided, Q1)

Coordinator decision: the W5-T11 lane that is landing covers only (c)+(b2), so (d) does not exist and
**W5-T12c owns the core**. It is written once so that a later (d) calls it and does not copy it.

- Location: `crates/engine/src/model_fit/within_margin.rs` (new), `pub(crate)`, re-exported from `model_fit/mod.rs`
  only as `pub(crate)`. `recommend_role.rs` is its first caller.
- Signature (narrow, pure, no ledger or router types):
  `pub(crate) fn cheapest_within_margin<'a>(candidates: &'a [Scored], margin_pp: f64, price: &dyn Fn(&ModelKey) -> Option<Cost>, fallback: &dyn Fn(&ModelKey) -> TierTokens) -> Option<&'a Scored>`,
  where `Scored { key: ModelKey, lower_bound: f64, upper_bound: f64, n: u32 }`.
  Rules: drop candidates with `n < MIN_N (5)`; take the best `lower_bound`; keep those whose `lower_bound` is within
  `margin_pp` (default `MARGIN_PP = 5.0`) of the best; choose the cheapest by price; a candidate without a price ranks
  after priced ones and falls back to lower tier, then fewer tokens; ties go to the lower `ModelKey`.
- Constants `MIN_N` and `MARGIN_PP` live in that file and nowhere else.
- No `RouteRequest.use_recommendations` and no routing flag is added here. That flag belongs to (d), and there is only
  ever one. `router.rs` is not touched.
- The Wilson interval helper (`wilson_bounds(successes, n) -> (lower, upper)`, z = 1.96) is added in the same file as
  a `pub(crate)` fn with its own unit tests: rows 51-53 for the margin core and row 60 for `wilson_bounds` (n = 0,
  all-success, 50%).
- `recommend_role` reuses `MIN_N` from this file for the Collecting band (n ≥ 5) and defines no second threshold.
- `Scored` units are explicit. For Worker and Verifier, `lower_bound` and `upper_bound` are Wilson bounds on the
  success proportion, in percent (0-100), and `margin_pp` is percentage points. For Reviewer, the signal is a per-review
  count, not a proportion (see section 7), so its `Scored` bounds are in **findings per review** (a normal-approximation
  interval on the weighted mean) and the margin is `REVIEWER_MARGIN_FINDINGS = 0.25` findings per review, a constant in
  `recommend_role.rs`. The core only compares bounds in the unit it is given and never mixes units; each call passes a
  margin in that call's unit.

## 5. Exclusion rules

A run row is dropped before any statistic when any of these hold:

- `kind != task` for worker/verifier; `kind = review` rows are the reviewer signal's only input.
- infrastructure failure (`metering.infrastructure_failure` set, or ledger attribution `excluded`).
- conflicted or cancelled terminal outcome (`terminal_outcome` in the conflicted/cancelled set).
- `experiment_pinned = true`.
- `canary = true`.
- `attribution = below_threshold` (first review rejection) is not a failure; it counts as neither success nor failure.
- `attribution = context_overload` feeds the context-window rule only; it is not a quality failure.
- no model recorded, or model not in the launchable candidate list for that harness.

Candidates are also dropped when: not offered by the harness catalog now, quota headroom is zero is **not** a
filter (recommendation is advice, quota is the router's job), but a candidate whose window cannot hold the role's
required minimum is.

## 6. Weighting: 14-day EWMA and version-bump decay

- Each row gets weight `0.5^(age / HALF_LIFE_MS)` using the existing 14-day constant. No new constant.
- `n` is the unweighted count for the confidence bands; the weighted sums feed the success rate and the Wilson bound
  (effective n = weighted n, rounded down for the interval).
- Version bump: rows for a `(harness, model)` whose `model_version` differs from the latest observed version
  of that model are multiplied by 0.5 once (mirrors `observe_version_in`, which halves trials). Rows with no
  version are treated as the latest. It is applied at read time from the `model_versions` table, never written.
- "Half the weight from the last 14 days" (High) is computed on the same weights.

## 7. Per-role signals and the context-window rule

- Worker and Verifier: success = gate passed and not escalated (`accepted`/clean pass and no parent quality escalation).
  Score = Wilson lower bound over weighted successes. Cost per landed task = `sum(est_cost) / landed`, from
  `estimated_cost_usd_micros`; unpriced candidates fall back per (d).
- Escalation guard: for each candidate, escalation rate = weighted escalated runs / weighted terminal runs (same weights
  as section 6). A candidate with a rate **above 20%** is dropped before the margin core runs, whatever its Wilson bound;
  exactly 20% is kept. Dropping every candidate yields Collecting with `have` = the best n seen. The threshold is the
  constant `MAX_ESCALATION_RATE = 0.20` in `recommend_role.rs`.
- Reviewer: yield = (high + medium findings) per review, weighted. It is a per-review count, not a proportion, so it
  is not Wilson-scored: the mean is the weighted mean of `findings_high + findings_medium` over the candidate's review
  runs, and the interval is `mean ± 1.96 × weighted_sd / sqrt(n_eff)`, in findings per review. Cross-family candidates
  (reviewer family differs from the worker family, via the row's `cross_family`) rank first; the cheapest-within-margin
  choice is applied inside the cross-family set, and a same-family candidate is chosen only if the set is empty. The
  margin is applied to the yield lower bound in findings per review (`REVIEWER_MARGIN_FINDINGS`, section 4), never in
  percentage points.
- Lead, Manager, Coordinator: no model suggestion in 0.3.0; the window rule only.
- Window rule (all roles): among the offered windows for the model, the **smallest** `W` such that the p90 of
  `peak_context_tokens` ≤ `hard_swap_fraction × W` and context overloads on that model/window < 10%. The rule
  moves in both directions: it **raises** the window when the current one fails the rule, and it **downsizes** to a
  smaller offered window when that one also satisfies the rule (the result is the smallest fitting `W`, whether that
  is above, below or equal to the current window; equal means no window suggestion). The inequality is inclusive: a
  p90 of exactly `hard_swap_fraction × W` fits. `hard_swap_fraction` comes from `context_ceiling(tier)` for the model's
  tier (do not read `PacketTier` directly), computed in whole percents like `context_overloaded`, so float rounding
  cannot move the boundary. Rows with unknown peak are skipped; fewer than 5 known peaks gives no window suggestion.

## 8. Confidence, suppression and fingerprint

- Collecting: no candidate with n ≥ 5. Low: n 5–14 or overlapping CI (best lower bound vs. chosen upper bound).
  Medium: n ≥ 15. High: n ≥ 30, at least half the weight from the last 14 days, and the current setting has n ≥ 10.
- Suppressed (`None`): the suggestion equals the effective `(model, effort, window)`, field by field; or its
  `fingerprint` equals the role setting's `dismissed`.
- Fingerprint = hash over `(scope, role, model, effort, window, confidence)`. It excludes counts and cost, so routine new
  rows do not resurrect a dismissed suggestion, but a model, window or confidence change does.
- Scope order: project rows first; if the project has no candidate with n ≥ 5, Space-wide rows with the label "from all
  projects". A project result that is Collecting falls through; one that is Suggested never mixes with Space rows.

## 9. TaskClass.role fallback and the model_stats section

- A row with `launch_role = NULL` takes `TaskClass.role` (already projected as `task_role`):
  Implementer, TestAuthor, DocWriter → worker; Reviewer → reviewer; SpecAuditor → verifier; LeadIntegrator → lead.
  Unknown → dropped. A row with a `launch_role` that is not a known role is dropped (lenient `Unknown`).
- `model_stats.recommendations`: the same `Recommendation` list as the RPC for the Space-wide scope, plus
  `ledger_available`, `data_as_of`. No cost or token detail beyond what `roles` already exposes, so the existing
  redaction test (`stats_...canary-role`) still holds.
- Budget: the section holds at most **one `Recommendation` per role** (top-N with N = 1 per role, at most 6 roles), and
  each carries at most **3 runner-up candidates** with only `(model, n, lower_bound, upper_bound)`. `why` is capped at
  **240 characters** (truncated at a character boundary with a trailing `…`). The section is computed from the rows
  already loaded, never by a second scan, so a ledger of any size adds at most 8 KB to `model_stats` (the row 63 assert). The RPC uses
  the same caps.
- Schema: the ledger `SCHEMA_VERSION` is **not bumped**. No new table or column is written. Everything is a read-time
  projection, and the new JSON keys are additive.

## 10. UI stub replacement

- Keep `SuggestionSource`, `Suggestion`, `SuggestionState`, `suggestion_visible` and `FixtureSuggestions`
  unchanged. Add `EngineSuggestions` holding the last reply per `(scope, role)`.
- A call to `GetModelRecommendations` (targeted at the Space owner device, like `GET_PRICING_STATUS` at
  `actions.rs:392`) fires when the Models section opens and when the item changes; a failure or `unknown method` leaves the
  last good value, or `Collecting{0,5}` if none. `ledger_available=false` renders "Collecting data".
- `Collecting.need` becomes 5. `why` is built from the reply's signals (n, success rate, cost, window percentile).
- Accept and Dismiss paths are untouched; they already use the fingerprint.
- `prices_synced_at` feeds the "Prices synced" chip if T12b's `PriceLookup` has no value yet; otherwise it stays on
  `GetPricingStatus`.

## 11. Failure matrix

Test target shorthand (Q3 resolved: `crates/engine/tests` has no `engine` or `rpc` target, and no existing test
drives `GetModelStats`, so I add one integration target and reuse `device_routing.rs` for forwarding):
`ENG-LIB` = `-p mast-engine --lib model_fit::` (the `recommend_role` and `within_margin` modules);
`ENG-INT` and `ENG-RPC` = `-p mast-engine --test model_recommendations` (new file `crates/engine/tests/model_recommendations.rs`,
modelled on `quota_settings.rs` and `token_usage_rpc.rs`; ledger-level and dispatch-level tests live together);
`ENG-FWD` = `-p mast-engine --test device_routing` (existing, extended); `MCP-LIB` = `-p mast-mcp --lib`; `UI-LIB` = `-p mast-ui --lib work_outline::details_models`;
`RPC-LIB` = `-p mast-rpc --lib`. Builds run later on the Fedora desktop only.

| # | Case | Expected behaviour | Test (kind, target) |
|---|------|--------------------|---------------------|
| 1 | Ledger file absent | `ledger_available=false`, empty `recommendations`, `data_as_of=null`, no file created, no error | integration, ENG-RPC: `get_model_recommendations_without_ledger` |
| 2 | Ledger exists, no run rows | `ledger_available=true`, every role `Collecting{have:0}`, `data_as_of=null` | unit, ENG-LIB: `empty_ledger_is_collecting` |
| 3 | Ledger older than schema 6 (no `launch_role`, no cost) | Reads without migrating; role from `TaskClass.role`; cost-less candidates take the (d) price fallback | integration, ENG-INT: `old_schema_ledger_uses_task_role_and_stays_unmigrated` |
| 4 | Ledger newer than this build | RPC returns a `Failed` error naming the newer version; `model_stats` behaves as today | integration, ENG-RPC: `newer_ledger_is_an_error_not_empty` |
| 5 | Best candidate n = 4 | No suggestion; `Collecting{have:4, need:5}` | unit, ENG-LIB: `n_below_five_collects` |
| 6 | Several candidates, none n ≥ 5, one has 4 | `have` is the max n among candidates | unit, ENG-LIB: `collecting_reports_best_n` |
| 7 | Chosen candidate's CI overlaps the best's | Suggestion allowed (cheapest within 5 pp) but confidence capped at Low | unit, ENG-LIB: `overlapping_ci_is_low` |
| 8 | n ≥ 15 and CIs overlap | Still Low, not Medium | unit, ENG-LIB: `overlapping_ci_overrides_n_band` |
| 9 | Confidence bands at n = 5, 14, 15, 29, 30 | Low, Low, Medium, Medium, High (High also needs half weight in 14 days and current n ≥ 10) | unit, ENG-LIB: `confidence_band_boundaries` |
| 10 | n ≥ 30 but most weight older than 14 days | Medium, not High | unit, ENG-LIB: `old_weight_blocks_high` |
| 11 | n ≥ 30, current setting n < 10 | Medium, not High | unit, ENG-LIB: `unproven_current_setting_blocks_high` |
| 12 | All candidates excluded (infra, conflicted, cancelled, experiment, canary rows only) | `Collecting{have:0}`; excluded rows never count toward n | unit, ENG-LIB: `all_rows_excluded_is_collecting` |
| 13 | Each exclusion class alone, mixed with 5 clean rows | Result and n identical to the clean rows alone | unit, ENG-LIB: `each_exclusion_class_is_ignored` |
| 14 | First review rejection (`below_threshold`) | Counted as neither success nor failure | unit, ENG-LIB: `below_threshold_is_neutral` |
| 15 | No price snapshot at all | `prices_synced_at=null`; ranking uses (d)'s "lower tier, then fewer tokens" fallback; cost absent from `why` | unit, ENG-LIB: `no_prices_falls_back_to_tier` |
| 16 | Stale prices (snapshot older than one week, or rows priced under an older `price_version`) | Still ranks with stored costs; `prices_synced_at` is the real timestamp so the UI can show it; no panic and no fetch | unit, ENG-LIB: `stale_prices_still_rank_and_report_age` |
| 17 | Candidate priced for some runs, not others | Cost per landed uses priced runs only; if priced share is zero it is treated as unpriced | unit, ENG-LIB: `partially_priced_candidate` |
| 18 | `launch_role` missing (NULL) | Role comes from `TaskClass.role` mapping; each mapping row covered | unit, ENG-LIB: `null_launch_role_maps_from_task_class` |
| 19 | `launch_role` unknown string | Row dropped, not mapped to worker | unit, ENG-LIB: `unknown_launch_role_is_dropped` |
| 20 | `launch_role` and `TaskClass.role` disagree | `launch_role` wins | unit, ENG-LIB: `launch_role_beats_task_class` |
| 21 | Model version bump (second version observed) | Rows of older versions weigh ×0.5; n shown is unweighted; confidence may drop a band | unit, ENG-LIB: `version_bump_halves_old_rows` |
| 22 | Version bump replayed (same rows evaluated twice, or a duplicate `model_versions` insert) | Identical output; nothing written | integration, ENG-INT: `recommendations_are_a_pure_read_and_replay_stable` |
| 23 | Rows with no version recorded | Treated as the latest version | unit, ENG-LIB: `unversioned_rows_are_not_decayed` |
| 24 | Fingerprint equals the role's `dismissed` | State `None`, nothing suggested | unit, ENG-LIB: `dismissed_fingerprint_suppresses` |
| 25 | Dismissed, then n or cost changes but model/window/confidence do not | Still suppressed (fingerprint ignores counts) | unit, ENG-LIB: `dismissal_survives_new_rows` |
| 26 | Dismissed, then the best model changes | New fingerprint, suggestion reappears | unit, ENG-LIB: `dismissal_ends_when_the_suggestion_changes` |
| 27 | Suggestion equals effective setting on all fields | State `None` | unit, ENG-LIB: `suggestion_equal_to_effective_is_suppressed` |
| 28 | Equal on model and effort, different window | Suggested with the window field only; accept patch names only changed fields | unit, ENG-LIB: `partial_difference_suggests_changed_fields_only` |
| 29 | Effective setting is `Auto` or `Inherit` | Compared against the resolved value; a suggestion equal to the resolved value is suppressed | unit, ENG-LIB: `auto_and_inherit_compare_against_resolved` |
| 30 | Reviewer: cross-family candidate with lower cost vs. same-family with higher yield | Cross-family set is evaluated first; same-family chosen only if the set is empty | unit, ENG-LIB: `reviewer_prefers_cross_family` |
| 31 | Reviewer: only same-family candidates have n ≥ 5 | Same-family candidate suggested, `why` says no cross-family data | unit, ENG-LIB: `reviewer_falls_back_to_same_family` |
| 32 | Reviewer yield counts high+medium, ignores low/other | Matches hand-computed yield | unit, ENG-LIB: `reviewer_yield_ignores_low_findings` |
| 33 | Context overload at 9% | Window rule keeps the current window | unit, ENG-LIB: `overload_below_ten_percent_keeps_window` |
| 34 | Context overload at 10% or more (`overload_at_or_above_ten_percent_raises_window`) | Smallest larger offered window that satisfies the p90 rule; if none, no window suggestion | unit, ENG-LIB: `overload_at_or_above_ten_percent_raises_window` |
| 35 | Fewer than 5 known peaks | No window suggestion; unknown peaks never count as overloads | unit, ENG-LIB: `unknown_peaks_give_no_window_suggestion` |
| 36 | Lead, Manager, Coordinator with strong model stats | Window-only suggestion, never a model or effort | unit, ENG-LIB: `standing_roles_get_window_only` |
| 37 | Forwarding to a peer without the RPC | Peer answers `unknown method`; UI keeps the last value or "Collecting data", no retry storm, no error toast | unit, UI-LIB: `unknown_method_from_peer_leaves_collecting` (fake RPC; the engine side is row 62) |
| 38 | Forwarding to a peer that has it | Reply decodes; `data_as_of` and `prices_synced_at` are the peer's, not the caller's | integration, ENG-FWD: `forwarded_recommendations_report_the_owner_ledger` |
| 39 | Method is registered as forwardable and read-only | Present in `forwardable`; handler opens no write connection | unit, ENG-LIB: `get_model_recommendations_is_forwardable` (extends the forwarding_policy test); integration, ENG-INT: `recommendations_open_ledger_read_only` (a read-only-permission ledger file and a directory with no write access both answer; no `-wal`/`-journal` file appears and the file's bytes and mtime are unchanged) |
| 40 | Project and Space scope tie (same candidate, same score) | Project scope wins and is labelled project; no "from all projects" text | unit, ENG-LIB: `project_scope_wins_a_tie` |
| 41 | Project has n < 5, Space has n ≥ 5 | Space result with the "from all projects" label | unit, ENG-LIB: `space_scope_fills_a_thin_project` |
| 42 | Project suggests X, Space would suggest Y | X; Space rows never mixed into a project result | unit, ENG-LIB: `scopes_are_not_blended` |
| 43 | Restart: engine restarts between two calls | Same inputs give byte-equal output (no in-memory state, no write) | integration, ENG-INT: `recommendations_survive_restart` |
| 44 | Replay: duplicate run records and duplicate terminal observations | Rows deduplicated by `record_id`; n and output unchanged | integration, ENG-INT: `duplicate_run_records_do_not_inflate_n` |
| 45 | Ledger written concurrently during a read | Read sees one consistent snapshot (single read transaction) | integration, ENG-INT: `read_is_one_snapshot` |
| 46 | Stale item ref (`item_id` unknown or archived) | Falls back to Space scope with the Space default as effective; no error | integration, ENG-RPC: `unknown_item_id_falls_back_to_space_scope` |
| 47 | Stale space id | `BadParams`/not-found error, same as sibling Space RPCs | integration, ENG-RPC: `unknown_space_id_is_an_error` |
| 48 | Competing action: user changes the setting while a reply is in flight | UI recomputes suppression against the current setting on render; Accept re-reads the suggestion and writes only if still valid | unit, UI-LIB: `accept_after_setting_changed_does_not_write_a_stale_patch` |
| 49 | Redaction: `model_stats` recommendations section | Contains no prompts, paths, chat ids or the `canary-role` marker | unit, ENG-LIB: `recommendations_section_leaks_nothing` (extends the existing redaction test) |
| 50 | MCP `model_stats` tool | Goes through the MCP handler and returns the section additively; old fields unchanged | integration, MCP-LIB: `model_stats_tool_returns_recommendations_additively` (`-p mast-mcp`, extends the `model_stats` case in `crates/mcp/src/tools.rs`/`mast.rs` tests; the ledger-level check is `stats_new_fields_are_additive`, row 57) |

| 51 | Shared core: candidates with n < 5 | Never chosen, even if cheapest; empty input or all n < 5 gives `None` | unit, ENG-LIB: `within_margin::ignores_candidates_below_min_n` |
| 52 | Shared core: margin edge | A candidate exactly 5 pp below the best lower bound is eligible; 5.01 pp is not; cheapest eligible wins; price tie goes to the lower `ModelKey`; input order never matters | unit, ENG-LIB: `within_margin::margin_boundary_and_tie_break` |
| 53 | Shared core: unpriced candidate | Ranks after every priced eligible candidate; among unpriced, lower tier then fewer tokens; no routing flag or router type is referenced | unit, ENG-LIB: `within_margin::unpriced_candidates_fall_back_by_tier_then_tokens` |
| 54 | `stats.rs` run without `peak_context_tokens` (older schema or pre-field row) | JSON `null`; window rule skips it, no overload counted, no panic; typed reader accepts the missing key | unit, ENG-LIB: `stats_absent_peak_context_is_null_and_skipped` |
| 55 | `stats.rs` run without `model_version` | `null`; treated as latest version (row 23); typed reader accepts the missing key | unit, ENG-LIB: `stats_absent_model_version_is_null_and_not_decayed` |
| 56 | `stats.rs` run with an unknown `canary` (no value on the run and none in `model_outcomes` by `record_id`) | The row predates the canary field, so it is treated as non-canary and kept at weight 1; this is a deliberate coordinator decision: dropping such rows would leave every role on Collecting at launch. Flagged `canary_unknown` in the projection only | integration, ENG-INT: `stats_unknown_canary_is_non_canary_at_weight_one` |
| 56a | `stats.rs` run whose `model_outcomes` row says canary = true, the run itself carrying no value | Excluded (the fallback lookup finds the flag) | integration, ENG-INT: `stats_canary_found_in_outcomes_is_excluded` |
| 56b | Run with `canary = true` on the run itself | Excluded, regardless of everything else on the row | unit, ENG-LIB: `explicit_canary_true_is_excluded` |
| 56c | Run with `canary = false` explicitly | Kept at its normal weight, not flagged `canary_unknown` | unit, ENG-LIB: `explicit_canary_false_is_kept_unflagged` |
| 57 | Old consumer reads new stats JSON (additive fields) | Existing fields and `roles` output unchanged byte for byte for a fixture ledger; extra keys ignored by a typed reader without `deny_unknown_fields` | integration, ENG-INT: `stats_new_fields_are_additive` |
| 58 | Worker success needs "not escalated": run has a `parent_quality_escalation` outcome for the same work item and model | Counted as a failure; a clean pass with no escalation outcome counts as success; a run with no terminal outcome yet is skipped (neither) | unit, ENG-LIB: `worker_signal_joins_escalation_by_work_item` |
| 59 | Escalation outcome belongs to a different model on the same item (worker was swapped up) | Counts against the original model only, never the replacement | unit, ENG-LIB: `escalation_counts_against_the_swapped_out_model` |
| 60 | `wilson_bounds` known values | n = 0 → (0, 0) and the candidate is never eligible; all-success (n = 10, 10) → upper 100, lower ≈ 72.2; 50% (n = 20, 10) → lower ≈ 29.9, upper ≈ 70.1 (to 0.1 pp); lower ≤ upper always | unit, ENG-LIB: `within_margin::wilson_bounds_known_values` |
| 61 | Escalation guard | A candidate escalated on exactly 20% of weighted terminal runs is kept; above 20% (e.g. 21%) is dropped even with the best Wilson bound; all dropped → Collecting | unit, ENG-LIB: `escalation_over_20pct_drops_candidate` |
| 62 | Forwarding to an owner whose engine answers `unknown method` (older peer) | The forwarding layer relays `UnknownMethod` unchanged, with no retry and no local fallback to the caller's own ledger | integration, ENG-FWD: `forward_relays_unknown_method_from_old_peer` |
| 63 | `model_stats` size with a large fixture (for example 50 000 run rows, 40 models, all roles) | `recommendations` has at most one entry per role, at most 3 runner-ups each, each `why` ≤ 240 chars, serialized section ≤ 8 KB; computed without a second scan of the rows | integration, ENG-INT: `model_stats_recommendations_stay_under_budget` |
| 64 | Reviewer yield margin units | Two reviewer candidates whose mean yields differ by 0.20 findings/review are both eligible; 0.30 apart, the lower is not; a percentage-point margin is never applied to a findings-per-review bound; the core receives `REVIEWER_MARGIN_FINDINGS` for reviewers and `MARGIN_PP` for Worker/Verifier | unit, ENG-LIB: `reviewer_yield_margin_units` |
| 65 | Window downsizing | Current window 1M, offered 200k/500k/1M, p90 fits 200k under the ceiling, overloads < 10% → suggests 200k (the smallest fitting `W`), not 500k | unit, ENG-LIB: `window_downsizes_to_smallest_fitting` |
| 66 | Window boundary | p90 exactly equal to `hard_swap_fraction × W` fits `W`; one token above does not; whole-percent arithmetic, no float drift | unit, ENG-LIB: `window_boundary_at_exactly_hard_swap_fraction` |
| 67 | Window ceiling source | A Small, a Medium and a Large tier model with the same peaks get different windows because the ceiling comes from `context_ceiling(tier)`; changing the tier's fraction in the test changes the answer | unit, ENG-LIB: `window_uses_context_ceiling_of_the_tier` |
| 68 | Scope label | A Space-scope suggestion shows "from all projects" in the Models row and in Why; a project-scope suggestion shows no such text | unit, UI-LIB: `space_scope_suggestion_shows_from_all_projects` |
| 69 | Non-owner device asks for recommendations | The call carries `targetDeviceId` of the Space owner, the owner answers from its own ledger, and the non-owner's ledger is never read | integration, ENG-FWD: `non_owner_forwards_recommendations_to_the_owner` |
| 70 | `roles` filter round trip | `{space_id, roles:[reviewer]}` serializes and deserializes unchanged; the reply holds only that role | unit, RPC-LIB: `get_model_recommendations_roles_filter_round_trips` |
| 71 | Missing `item_id` and `roles` | Params with both absent deserialize (defaults: Space scope, all roles) and serialize without the keys | unit, RPC-LIB: `get_model_recommendations_missing_optionals_round_trip` |
| 72 | Reply with unknown roles or extra fields | A reply carrying a future role string, extra per-recommendation fields and extra top-level keys still decodes; the unknown role entry is ignored, known ones are kept | unit, RPC-LIB: `get_model_recommendations_reply_decodes_unknown_roles_and_extra_fields` |
| 73 | Ledger schema version | `SCHEMA_VERSION` is unchanged by this task; a ledger created before and after the change reads identically | integration, ENG-INT: `recommendations_do_not_bump_the_schema_version` |

Rows 22, 43 and 44 are the replay/restart cases; 46 and 47 are the stale-ref cases; 48 is the competing-action case
(Batch E2 rule). There is no cancellation path because the RPC is a read; row 45 is the closest analogue.

## 12. Docs to update

- `docs/internal/model-fit.md`: a `recommend_role` section (rules in sections 5–8, scope order, the `recommendations`
  section of `model_stats`, and that (d) is the one shared core).
- `docs/guide/work-outline.md`: suggestions and confidence in the Models section (Collecting, Low, Medium, High, "from all
  projects", what Accept and Dismiss do).
- `docs/guide/orchestrating.md`: only if the text there mentions suggestions; otherwise unchanged, since T12c adds no
  launch behaviour.
- `docs/changelog.d/W5-T12-c.md`: one fragment.
- The `item-details-models` preview sheet is T12b's; T12c re-renders it only if the suggestion line's layout changes.

## 12a. Cargo plan (Fedora desktop only, later)

Incremental, in the slot's existing checkout and `CARGO_TARGET_DIR`; one job per slot via `scripts/remote-cargo.sh start --admit`;
never `cargo clean`. Per Rev 7's plan:

1. Engine filter: `-p mast-engine --lib -E 'test(/model_fit|recommend/)'` (the spec's `test(/model_fit|recommend/)` filter, nextest
   expression), then `-p mast-engine --test model_recommendations` and `-p mast-engine --test device_routing`.
2. `-p mast-mcp --lib` (row 50) and `-p mast-rpc --lib` (rows 70-72), as separate commands.
3. `-p mast-ui --lib work_outline::details_models` (rows 37, 48, 68), a separate command; plus the UI flow and light preview only if the
   suggestion line layout changes.
4. The workspace GO (the wire/RPC workspace gate over the touched crates) and `cargo clippy --workspace --all-targets`
   with matched-base lint comparison per Rev 7.

## 13. Open questions

Resolved (coordinator, 2026-12-01, and my own calls):

- Q1 (decided): T12c owns the shared core in `model_fit/within_margin.rs`, `pub(crate)`, narrow signature, no routing
  flag. See section 4.
- Q2 (approved): additive `peak_context_tokens`, `canary`, `model_version` with `serde(default)`, edited only after W5-T11
  lands and `origin/v0.3.0` is merged. Fallbacks are rows 54-57 and 56a-56c. An unknown `canary` means the row
  predates the field, so it is treated as non-canary at weight 1 (coordinator decision, item 8).
- Q3 (my call): one new integration target `model_recommendations` (ENG-INT and ENG-RPC), plus `device_routing` for
  forwarding. No existing target drives `GetModelStats`.
- Q4 (my call): `FailureKind::ParentQualityEscalation` is recorded in `model_outcomes.result` (`parent_quality_escalation`),
  not on `run_records`, so escalation is joined by `work_item_id` and `(harness, model)`. Rows 58-59.

Still open: none. Start gate: the coordinator's reviewer CLEAR plus W5-T11 landed and `origin/v0.3.0` merged.
