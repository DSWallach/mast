# W5-T11 hand-off: model performance statistics (MacBook)

This document is for an agent on the user's MacBook that has none of the context
of the v0.3.0 release work on the Linux laptop and desktop. Read all of it, then
read `docs/internal/model-fit.md`, before you change anything.

Work item: W5-T11 "Model performance statistics" (id `d4a6c4c109ea4b7d5bc1327ddf8a9d51`),
under "Mast v0.3.0 release build". Branch: `work/v030-model-stats`, cut from
`origin/v0.3.0` at `e64691465`. Progress and questions go in
[`w5t11-status.md`](w5t11-status.md) on the same branch.

## 1. Goal and scope

The user's goal, in their words: "A generalized feature so we can track, for
example, whether Haiku regularly failed at a task and it should be given to a
larger model. Collect general statistics I can use to intelligently determine
which models to use for which tasks, to get the best results with the fewest
tokens spent." Reviews count as tasks too: we want to know which reviewer model
and effort finds which severity of findings.

### What exists today (on origin/v0.3.0 at e64691465)

- `crates/proto/src/model_fit.rs`: `TaskClass { role: TaskRole, domain: TaskDomain, complexity: ComplexityTier }`,
  `ModelTier { Small, Medium, Large }` (the design's Tier 1/2/3) and `ModelFitPolicy`.
- `crates/engine/src/model_fit/`:
  - `classify.rs`: `classify_domain(paths)`, `task_class(role, complexity, paths)`.
  - `failure.rs`: `FailureKind`, `TaskResult`, `Attribution`, `attribute(...)`,
    `context_ceiling`, `context_overloaded`. This is the outcome table in
    model-fit.md ("What counts against a model"). Reuse it as is.
  - `store.rs`: `ModelFitLedger::open(root)` creates `<profile_store>/model-fit.sqlite3`
    (`SCHEMA_VERSION = 1`, tables `model_outcomes` (append-only, unique `outcome_id`),
    `model_fit_aggregates`, `task_class_floors`, `floor_raisers`, `model_versions`).
    `record(&Outcome, now_ms)` appends one row and updates demotions and floors.
    `Outcome` holds `outcome_id, task_id, task_class, model: ModelKey{harness, model},
    version, tier, result, canary, peak_context_tokens, context_window_tokens`.
  - `router.rs`: `ModelRouter::select(RouteRequest)` with `item_pin`/`project_pin`,
    `experiment_pinned`, `min_tier`, canary probes, `Headroom`, `Clock`, `UniformRng`.
- `crates/engine/src/context_usage.rs`: `swap::live_hook(...)` (line ~1030), installed
  from `crates/engine/src/lib.rs` (~842). It is the only production user of
  `model_fit`, and only uses `ModelKey`/tiers for the context swap. It never
  writes to the ledger.
- **Not wired yet** (verify before you rely on it): nothing in production calls
  `ModelFitLedger::open` or `record`, so the ledger is empty on every device;
  `ModelRouter` is not called from launch (that is W4-T5c part 2); `swap_worker`
  does not exist yet (W4-T3c); `QuotaBroker::new` appears only in its own tests
  (verify whether lib.rs builds one); nothing produces `ParentQualityEscalation`.
- Reviews: `crates/engine/src/review_dispatch.rs` has `select_reviewer(...)` returning
  `ReviewerChoice { harness, model, family, implementer_family, fallback_reason }`
  (`is_cross_family()`), and `ReviewDispatcher` keeps `DispatchRecord`s
  (`crates/proto/src/review_dispatch.rs`) keyed by (work item, commit).
  `ReviewDispatcher::dispatch` does not apply the choice yet.
  `crates/engine/src/merge_queue/mod.rs` `ReviewVerdict { approved, reviewed_sha,
  reviewer_chat_id, summary }` stores only the reviewer's chat id: no model, effort
  or findings. Findings with a `severity: String` exist in
  `crates/proto/src/review_sidecar.rs` (`ReviewHighlight`, `ReviewSuggestedComment`,
  published by the `review_publish` agent tool).
- Tokens: `crates/engine/src/token_usage.rs` (`TokenUsage::open` →
  `<profile_store>/token-usage.sqlite3`; tables `turns`, `measurements` with
  `input, output, cache_read, cache_write, reasoning` per turn and model,
  `context_samples`). `token_usage/query.rs` has `chat_totals(chat_id)` and
  `ChatDigestTokens`. There is no price table and no cost estimate anywhere.
- Quota: `crates/engine/src/quota_broker.rs` (`QuotaBroker`, `ProbeReading`,
  `BrokerConfig::hard_cap_for`), `quota_probes.rs`, and the `quota_status` agent tool.
- Escalation signals: `credit_fallback.rs` (successor on another login, one model
  down, or another harness; recorded as keys like `credit-fallback-succ` in the
  processed-command ledger), `context_usage::swap` (`create_credit_successor`),
  `automatic_manager_handoff.rs` (standing roles at 80%/92%), and
  `hand_off_orchestrator`.

### Design to build

**Extend the model_fit store. Do not build a parallel database.** All new tables
live in `model-fit.sqlite3`, added by a schema migration to `SCHEMA_VERSION = 2`
in `store.rs` (keep the "newer version is refused" check; old rows stay valid).

1. **Run record (append-only).** A new table `run_records`, one row per task
   attempt and one per review, with a unique `record_id` so a replay is a no-op:
   - `kind` (`task` | `review`), `work_item_id`, `chat_id`, `parent_chat_id`, `at_start`, `at_end`;
   - `task_class` (same JSON key as `model_outcomes.task_class`), `harness`, `model`,
     `version`, `effort` (reasoning level, nullable), `context_window_tokens`, `tier`;
   - tokens `input, output, cache_read, cache_write, reasoning` (summed from
     `token_usage` for the chat over the attempt), `est_cost_micros` (nullable;
     see the price note below), `quota_used_pct` at start and end (nullable);
   - `wall_ms`, `turns`, `tool_calls`;
   - `outcome` = the `TaskResult`/`FailureKind` string plus the `Attribution` from
     `attribute(...)`. Do not invent a second outcome taxonomy;
   - links: `successor_chat_id`, `link_kind` (`credit_fallback` | `context_swap` |
     `handoff` | `swap_worker` | `parent_escalation`), `predecessor_record_id`;
   - for reviews: `reviewed_sha`, `reviewer_harness/model/effort`, `cross_family`,
     `implementer_record_id`, `approved`, and findings counts per severity
     (`findings_high`, `findings_medium`, `findings_low`, `findings_other`; normalize
     the free-text `severity` strings, keep unknown ones in `other`).
   A task attempt that reaches a gate also writes the existing `model_outcomes`
   row through `ModelFitLedger::record` (same `outcome_id` = `record_id`), so
   demotions keep working. Experiment-pinned items write a run record but **no**
   `model_outcomes` row (model-fit.md "Pins").
2. **Capture points (event-driven, no polling).** Write rows from events that
   already happen: worker `report_to_parent` with `completion` (tested SHA) and
   the review it starts; `MergeQueue::record_verdict` (review result) and the
   land; credit-fallback successor creation; `LiveContextSwap` successor;
   `hand_off_orchestrator` / automatic hand-off; chat archive or error end. Each
   writer is a small function in a new `model_fit/runs.rs` called from the
   existing code path, or from a subscriber to an existing event stream. No
   timers, no periodic scans.
3. **Aggregation** (`model_fit/stats.rs`, pure SQL over `run_records` +
   `model_outcomes`, computed on request):
   - success rate per task class × harness/model × effort, with a minimum sample
     size (default 5; below it report `insufficient`), and a Wilson interval;
   - tokens and cost per **completed** task: total tokens of every attempt in the
     chain (including failed attempts and escalations) divided by tasks that
     finally landed;
   - escalation rate: share of attempts of class Y on model X that ended in a
     successor on a higher tier, or a `parent_escalation`. This is the "model X
     fails class Y, so start at a higher tier" signal;
   - reviewer yield: findings per review by severity, per reviewer model ×
     effort × cross-family, and the share of reviews that approved code that later
     failed a gate (verify whether this can be detected cheaply; else leave out).
4. **Recommendations.** `stats::recommend(task_class) -> Recommendation { tier,
   model, effort, evidence }`: the cheapest (tokens per completed task)
   model/effort with enough samples whose success rate is within a margin of the
   best. ModelRouter consumes it only behind a policy flag (milestone d), as a
   starting floor or candidate ordering. Pins and `experiment_pinned` always win.
5. **Surfaces.**
   - Agent tool `model_stats` (Manager/Lead only, read-only, compact: top rows and
     totals, a few hundred tokens), modelled on `quota_status` (W2-T3). The catalog
     is in `crates/proto/src/agent.rs` and the implementation in
     `crates/engine/src/agent_tools.rs`.
   - CLI: reachable through the existing `mast agent-tool model_stats ...`
     (`apps/mast/src/agent_tool_cli.rs`), plus `mast stats` with `--format
     table|json|csv` and `--since`, `--class`, `--model` filters
     (`apps/mast/src/main.rs`). Export is JSON and CSV.
   - UI: none in this item. A follow-up can add a panel.

Price note: there is no price table. Store raw tokens always; add a small
static price table (`model_fit/prices.rs`, per million tokens for input, output,
cache read, cache write) and leave `est_cost_micros` null for unknown models.
Ask the user before choosing prices (put the question in the status file).

### Non-goals

- No polling, sampling timers or background scans.
- No data leaves the device: no telemetry, no sync of run records to the
  server or peers in this item (floor sync is a separate open item).
- No new database file and no second outcome taxonomy.
- No changes to how routing works until milestone (d), and then only behind a flag.
- No UI beyond the agent tool and CLI.
- No changes to the merge queue, review dispatch, credit fallback or swap
  logic beyond adding a call to a capture function.

## 2. Milestones

Each milestone is one landable slice, merged on its own.

**(a) Run-record schema and task capture.**
`store.rs` migration to v2 with `run_records`; `runs.rs` with
`ModelFitLedger::record_run(&RunRecord)`; token totals from `token_usage` for a
chat between two times; capture at `report_to_parent` completion, credit-fallback
successor, context-swap successor and hand-off. Open the ledger once at engine
assembly in `lib.rs` (beside `TokenUsage::open`, ~line 414) if nothing else has by
then (check W4-T5c first).
Tests: v1 database migrates and keeps rows; a v3 database is refused; duplicate
`record_id` is a no-op; a credit-fallback chain gives two rows linked by
`predecessor_record_id`; an experiment-pinned item writes a run record and no
`model_outcomes` row; an infrastructure failure is stored with attribution
`excluded`.

**(b) Review records.**
Capture reviewer identity (harness, model, effort) when the reviewer is
dispatched and the verdict and finding counts when it reports. Join through
`DispatchRecord` / the reviewer chat id rather than widening `ReviewVerdict`; if a
proto field is unavoidable, it is additive (section 3).
Tests: a review with 2 high and 1 low findings records those counts; unknown
severity strings land in `other`; a duplicate verdict is a no-op; cross-family is
recorded from `ReviewerChoice::is_cross_family`.

**(c) Aggregation, CLI and agent tool.**
`stats.rs` queries, `model_stats` agent tool, `mast stats` with table/JSON/CSV.
Tests: fixture ledgers give exact success rates, `insufficient` below the sample
minimum, tokens per completed task counting failed attempts, escalation rate,
reviewer yield; JSON output is stable (snapshot); the tool's reply stays under a
token budget; non-Manager callers are refused.

**(d) Recommendations into ModelRouter, behind a policy flag.**
`stats::recommend` and a flag (default off) on the Space's model-fit policy that
lets `ModelRouter` use it. Coordinate with W4-T5c part 2 first: it owns
`router.rs` and launch wiring until it lands.
Tests: flag off gives identical selections to today; flag on raises the starting
tier for a class with a high escalation rate; pins and `experiment_pinned`
ignore it; too few samples means no change.

Each milestone adds a changelog fragment `docs/changelog.d/W5-T11-<a|b|c|d>.md`
(one or two lines, same style as `docs/changelog.d/W2-T3.md`) and updates
`docs/internal/model-fit.md`.

## 3. Owned paths and leases

The MacBook owns:

- `crates/engine/src/model_fit/runs.rs`, `stats.rs`, `prices.rs` (new), and the
  migration part of `model_fit/store.rs`; `model_fit/mod.rs` exports;
  `model_fit/tests.rs` or new test files under `crates/engine/src/model_fit/`.
- One-call capture hooks added to existing files (keep each to a few lines and
  list them in the status file): `credit_fallback.rs`, `context_usage.rs` (swap
  path), `automatic_manager_handoff.rs`, the `report_to_parent` completion path,
  `merge_queue/mod.rs` (`record_verdict` caller side).
- The `model_stats` entries in `crates/proto/src/agent.rs` and
  `crates/engine/src/agent_tools.rs`; `apps/mast/src/main.rs` (new `Stats`
  subcommand) and a new `apps/mast/src/stats_cli.rs`.
- `docs/internal/model-fit.md`, `docs/internal/handoff/w5t11-*`,
  `docs/changelog.d/W5-T11-*.md`.

Do not edit, beyond the one-call hooks above, the paths of these in-flight
v0.3.0 items (state as of 2026-11-28; re-check the status file and the work
outline after each sync):

| Item | Owns |
| --- | --- |
| W3-T5b MergeQueue wiring | `merge_queue/`, `review_dispatch.rs`, `crates/proto/src/work_queue.rs`, report_to_parent dispatch hook |
| W4-T5c part 2 ModelRouter→launch | `model_fit/router.rs`, launch code (`work_item_launch*`), Space model-fit policy sync |
| W4-T3c swap_worker | `swap_worker` tool, `quota_broker.rs` drain, `credit_fallback.rs` logic |
| W5-T8 coordinator auto hand-off | `automatic_manager_handoff.rs`, hand-off token budget |
| W5-T10 stale Needs You | notification / tray code |
| INT-U upstream merge | integration branch; any file (verify it is done or scheduled) |

If a hook would land in a file one of these is changing, write the hook against
the latest v0.3.0 after a sync, keep it minimal, and note it in the status file.

**Proto lease (shared).** `crates/proto` changes must be additive only: new
optional fields with `#[serde(default)]`, new types, no renames or removals.
Announce each one in the status file ("Proto/RPC changes announced") and push
that announcement **before** you push the change.

**`EngineRpc::handle`.** Any change to `crates/engine/src/rpc.rs` handling needs
`cargo nextest run --workspace` (it includes the `assistant_management_*` tests
that catch the 2 MiB stack guard; per-crate runs miss it). Prefer the agent-tool
path, which avoids touching `rpc.rs`.

## 4. Branch and sync protocol

- Branch `work/v030-model-stats` on `origin` (github.com/DSWallach/mast), cut from
  `origin/v0.3.0`.
- Before each milestone, and at least once a day while working, run
  `git fetch origin && git merge origin/v0.3.0` on the branch, fix conflicts, and
  record the merged SHA in the status file.
- Never force-push. Never push to `v0.3.0`, `main` or `david-rolling`. Never
  rebase shared history.
- Update `docs/internal/handoff/w5t11-status.md` in every push. It holds: current
  milestone, last synced v0.3.0 SHA, tested SHA with evidence (command, slot,
  result), proto/RPC changes announced, hooks added to non-owned files, open
  questions for the user, and `READY TO MERGE: <sha>` when a milestone is ready.
- The laptop/desktop side pulls the branch, runs an Opus medium review, and lands
  it into v0.3.0 through the merge queue. Review feedback comes back as commits on
  the branch or as notes in the status file. Fetch before you start each session.

## 5. Builds and tests

The MacBook has two kinds of build capacity: two dedicated slots on the desktop
build host, and one local Cargo build at a time on the MacBook itself. The
laptop is never used.

### Desktop slots e and f (MacBook only)

The user's rules for the MacBook (2026-11-28):

- The MacBook has two dedicated desktop slots, **e** and **f**. Each has its own
  worktree `~/Work/mast-wt-build-<e|f>` and target dir `~/Work/mast-target-<e|f>`.
- The MacBook must **never** use slots a, b, c or d. Those belong to the v0.3.0
  release work on the laptop/desktop side.
- At most **1 heavy job across e and f at a time**. A heavy job is an engine or
  UI build, a multi-crate clippy, or a workspace `nextest` for its whole run.
  The other slot can run a light check at the same time.
- Every heavy start still needs desktop load < 24 and at least 12 GB available.
  Disk: aim for ~50 GiB free on `/home`; below 15 GiB, hold new Cargo work.
- `EngineRpc::handle` changes need `cargo nextest run --workspace` (heavy).
- Never prune target directories without the user's approval.

`--owner` support and slots e/f are being added on branch
`david/cargo-slots-e-f` (not on origin yet when this was written: verify).
Until that branch lands in v0.3.0, merge it into `work/v030-model-stats`
(`git fetch origin && git merge origin/david/cargo-slots-e-f`), or run
`scripts/remote-cargo.sh` from a checkout of that branch. Record which you did in
the status file.

How to run a job:

1. Push your commit to the branch (the slot checkout comes from GitHub).
2. Check the host: `ssh desktop 'uptime; free -g; df -h /home; cat /tmp/remote-cargo-slot-e.job /tmp/remote-cargo-slot-f.job'`.
   Confirm load < 24, at least 12 GB available, and no other heavy job in e or f.
3. Start, moving the slot worktree to the tested SHA under the slot lock:
   `scripts/remote-cargo.sh start --admit --owner macbook --checkout Work/mast <sha> Work/mast-target-e 0 desktop ~/Work/mast-wt-build-e e w5t11-a-1 -- cargo nextest run -p mast-engine model_fit`
   The base form is `scripts/remote-cargo.sh start --admit --owner macbook desktop ~/Work/mast-wt-build-<e|f> <e|f> <name> -- cargo …`.
   With `--checkout`, `<repo>` and `<target dir>` are relative to `$HOME`, and the
   last `0` turns incremental off. Where `--checkout` goes relative to `--owner`
   follows the usage text at the top of the script on `david/cargo-slots-e-f`
   (verify). Names are single-use.
4. Wait with `scripts/remote-cargo.sh wait desktop w5t11-a-1 40` (through Mast
   `run_command` if you are in a Mast chat). `scripts/remote-cargo.sh status
   desktop <name>` reports one job. Record the result in the status file.

Prefer narrow targets (`-p mast-engine`, a test filter).

Reaching the desktop: it is the tailnet host `desktop` (plain sshd as `david`).
See `docs/internal/desktop-build-host.md` and, for Mast peer pairing over an SSH
tunnel, `docs/internal/peer-link.md`. The MacBook needs Tailscale up and an ssh
key the desktop accepts (verify; it was set up for the laptop). If `ssh desktop
true` fails, ask the user, and use the local build below meanwhile.

### Local builds on the MacBook

The MacBook may also run **one local Cargo build at a time** on itself. That is
in addition to the desktop slots, with no other limit. macOS-only tests (for
example the macOS parent watchdog in `mast-harness`) count as that one local
build. Before a local build, check `df -h .` with the same disk thresholds.

## 6. Working rules

- Model tiers: Claude Sonnet 5.5 or Codex Terra for workers; Opus 5.5 or Codex
  Sol for design, review and hard work. Never restart a running chat only to
  change its model.
- Quota caps: hold new Claude work at ≥ 85% of the session; Codex may go up to
  95% of its week.
- Reviewer tiering: Opus medium for risky full-range reviews (concurrency,
  hand-off, quota, merge, proto), Sonnet high for ordinary ones, Sonnet medium for
  deltas. Never low effort.
- Commits: no agent attribution: no `Co-Authored-By`, no "Generated with", no 🤖,
  no agent as author. Mentioning providers (Claude, Codex) as features is fine.
- A `docs/changelog.d/W5-T11-<milestone>.md` fragment per milestone.
- No polling designs, in the feature or in your own coordination.
- Coordinating chats (if you run workers) hand off at about 250k context, at a
  quiet point after updating the status file.
- Don't raise Required Actions just to wait for a build slot. Note it in the
  status file and carry on with code-only work or the local build.
- Every chat you start runs in Auto with auto-approve, and you pass that rule on.

## 7. Kick-off checklist

1. `git clone https://github.com/DSWallach/mast.git` (or `git fetch origin` in
   an existing clone), then `git checkout work/v030-model-stats`.
2. `git merge origin/v0.3.0` if v0.3.0 has moved; push.
3. `ssh desktop 'uptime; df -h /home'`. If it fails, ask the user; use the one
   local build meanwhile. Merge `origin/david/cargo-slots-e-f` (or check it out
   separately) for `--owner` and slots e/f until it lands in v0.3.0.
4. Read this document and `docs/internal/model-fit.md`. Skim `model_fit/store.rs`
   and `failure.rs`.
5. Fill in the status file (milestone (a) started, synced SHA, any questions,
   for example the price table), commit and push.
6. Start milestone (a).
