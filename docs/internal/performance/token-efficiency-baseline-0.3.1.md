# Mast v0.3.1 Token-Efficiency Baseline (M0)

Captured **2026-12-01 (~16:14–16:22 EST)** against `origin/v0.3.0` (`6e265f59ef83be46835760bc49f8d9b567602a1b`, where `v0.3.1` was branched) prior to any v0.3.1 token-efficiency feature landing.

All numbers below are **aggregates only** produced by the read-only, stdlib-only measuring instrument [`scripts/analytics/token-efficiency-report.py`](../../../scripts/analytics/token-efficiency-report.py). Raw analytics bundles remain outside git (`~/Work/stash/v031-baseline/laptop` and `desktop:~/Work/stash/v031-baseline/desktop`) because they contain private workspace metadata.

### Reproducibility Scope (Frozen vs Capture-Time Only)

- **Frozen, bit-for-bit reproducible inputs:** the two immutable `mast analytics export` bundles (`~/Work/stash/v031-baseline/laptop`, `exported_at_ms = 1796159657901`; `desktop:~/Work/stash/v031-baseline/desktop`, `exported_at_ms = 1796159662673`), verified by `SHA256SUMS`. Bundle-only token totals, cache splits, harness breakdowns, `build_revision` provenance, and recorded-role (`implementer`) metrics reproduce byte-for-byte from these frozen directories.
- **Capture-time-only live enrichment inputs:** figures derived from the live `~/.mast/profiles/local/token-usage.sqlite3` ledger (SQLite turn counts in §1, `agent:*` role attribution in §3–4, §5 requests/task, §6 context percentiles & starting load, §7 Mast tool payloads) and live `~/.claude/projects` transcripts (§8) reflect the machine state at capture time (**2026-12-01 ~16:14–16:22 EST**). Re-running against live stores later will include subsequent turns and sessions unless pointed at a saved read-only SQLite `.backup` and archived transcript snapshot.

Every metric is labelled **`measured`**, **`measured (partial)`**, **`capture-time`**, **`gap`**, or **`defect`**.

---

## 1. Snapshot Inventory & `build_revision` Release Defect

| Host | Instance ID | Frozen Bundle Path (out of git) | `exported_at_ms` | Exporter Version | Exporter Revision | Work Items | Chats | Measurements | Outcomes | Status |
|---|---|---|---:|---|---|---:|---:|---:|---:|---|
| Laptop (`fedora`) | `7db75667-93f0-436d-8922-fcd0d80d7d3d` | `~/Work/stash/v031-baseline/laptop` | `1796159657901` | `0.3.0` | `092c05ab05028e0a77c73f7ec5e078b23683eba0` | 389 | 610 | 5,108 | 8 | `measured` (frozen) |
| Desktop (`fedora-desktop`) | `41fe37c6-e91a-49da-b965-8c5c13ac5a69` | `desktop:~/Work/stash/v031-baseline/desktop` | `1796159662673` | `0.3.0` | `unknown` | 89 | 99 | 938 | 0 | `defect` (exporter rev `unknown`, frozen) |

### Release Defect: `build_revision` is `unknown` on All Recorded Runs

| Host | Store / Export | Scope | Build `0.2.82` Rows | Build `0.3.0` Rows | Non-`unknown` Revision Rows | Status |
|---|---|---|---:|---:|---:|---|
| Laptop | Bundle `turns` (measurements) | frozen bundle | 4,266 (`unknown`) | 842 (`unknown`) | 0 / 5,108 | `defect` |
| Laptop | Bundle `outcomes` | frozen bundle | 0 | 8 (`null`) | 0 / 8 | `defect` |
| Laptop | `token-usage.sqlite3` `turns` | capture-time | 3,441 (`unknown`) | 516 (`unknown`) | 0 / 3,957 | `defect` |
| Laptop | `model-fit.sqlite3` `run_records` | capture-time | 0 | 15 (`unknown`) | 0 / 15 | `defect` |
| Desktop | Bundle `turns` (measurements) | frozen bundle | 788 (`unknown`) | 150 (`unknown`) | 0 / 938 | `defect` |
| Desktop | `token-usage.sqlite3` `turns` | capture-time | 488 (`unknown`) | 145 (`unknown`) | 0 / 633 | `defect` |

**Diagnosis.** `crates/engine/build.rs` sets `MAST_USAGE_BUILD_REVISION=unknown` whenever the `MAST_USAGE_BUILD_REVISION` environment variable is not supplied at build time.
1. On **laptop**, the installed CLI binary `~/.local/bin/mast` (built 2026-12-01 16:00) embeds `092c05ab05028e0a77c73f7ec5e078b23683eba0` (visible in `manifest.json`), but at capture time the running `mast headless` daemon (started at 13:14, before the 16:00 install) predated that build and wrote `buildRevision: "unknown"` into every turn and `model-fit.sqlite3` run record. *(Post-capture note: the laptop engine was restarted at ~16:37 EST to pick up the stamped binary for subsequent runs.)*
2. On **desktop**, both the installed binary `~/.local/bin/mast` (2026-11-30 12:14) and its running `mast headless` daemon were built without `MAST_USAGE_BUILD_REVISION`, so both `exporter_build.revision` and all recorded turns carry `unknown`.

**Follow-up (Plan §3 M0).** Track as a child release-defect item under **W7** (not a Required Action): verify post-restart laptop turns record the non-`unknown` revision and ensure desktop installs always pass `MAST_USAGE_BUILD_REVISION` (via `scripts/build-revision.sh`) before evaluating v0.3.1 feature windows.

---

## 2. How to Re-Run & Input Contract

### Input Contract

- `--bundle <DIR>` reads `manifest.json` and `snapshot.json` after verifying `SHA256SUMS`; its `turns` rows are already filtered by Mast's billing `FILTER` (`crates/engine/src/token_usage/query.rs`).
- `--turns-csv <FILE>` is a standalone fallback for exports without a bundle directory; CSV rows **must already satisfy Mast's billing `FILTER`** (e.g., emitted by `mast analytics export` or the fallback `FILTER` SQL query). The script does **not** re-apply the SQL `FILTER` to raw `measurements` rows, and it **rejects overlapping inputs** (passing a bundle together with its own `turns.csv`, duplicate CSV paths, or any `turn_id` shared across `--bundle` / `--turns-csv` inputs) to prevent double-counting.

### Reproducing the Frozen Bundle Figures (Deterministic)

```sh
# Laptop frozen v0.3.0 bundle (reproduces published bundle totals and hashes verbatim)
python3 -I scripts/analytics/token-efficiency-report.py \
  --bundle ~/Work/stash/v031-baseline/laptop \
  --build 0.3.0 \
  --format markdown

# Desktop frozen v0.3.0 bundle (run over ssh on desktop)
ssh desktop 'python3 -I - --bundle ~/Work/stash/v031-baseline/desktop --build 0.3.0 --format markdown' \
  < scripts/analytics/token-efficiency-report.py

# Unit tests (including overlap rejection, omitted keys, incomplete cache telemetry, and determinism)
python3 -I scripts/tests/test-token-efficiency-report.py -v
```

Verified deterministic SHA-256 digests on two consecutive `python3 -I` runs over the frozen `0.3.0` bundles:
- Laptop frozen bundle (`--build 0.3.0`): JSON `5e67eeca6e4966b1...`, Markdown `ef6d9bf97c002b4c...`
- Desktop frozen bundle (`--build 0.3.0`): JSON `8d5e541b335fecc1...`, Markdown `91f86ab8cf8d06c4...`

### Capturing Live SQLite + Transcript Enrichment (New Point-in-Time Snapshot)

```sh
# 1. Export a fresh bundle (out of git)
mast analytics export --output ~/Work/stash/v031-baseline/<device>-<date>

# 2. Freeze a read-only copy of token-usage.sqlite3 beside the bundle (not inside the bundle dir)
sqlite3 -readonly ~/.mast/profiles/local/token-usage.sqlite3 \
  ".backup ~/Work/stash/v031-baseline/<device>-<date>-usage.sqlite3"

# 3. Generate a deterministic point-in-time report against the frozen bundle + frozen sqlite copy
python3 -I scripts/analytics/token-efficiency-report.py \
  --bundle ~/Work/stash/v031-baseline/<device>-<date> \
  --sqlite ~/Work/stash/v031-baseline/<device>-<date>-usage.sqlite3 \
  --claude-dir ~/.claude/projects \
  --claude-project-filter=Work-mast \
  --build 0.3.0 \
  --format markdown
```

---

## 3. Baseline Summary Table (Measured vs Gap)

| Metric (Plan §3 M0 / §5) | Laptop `v0.3.0` | Laptop All (`0.2.82+0.3.0`) | Desktop `v0.3.0` | Desktop All (`0.2.82+0.3.0`) | Scope & Label |
|---|---:|---:|---:|---:|---|
| Turns (billing-filtered) | 512 | 3,931 | 145 | 633 | frozen · `measured` |
| Total input tokens | 315,921,653 | 3,188,041,176 | 35,805,461 | 452,754,700 | frozen · `measured` |
| Cache-read tokens (% of cache-known input) | 299,565,911 (96.2%) | 3,095,619,548 (97.9%) | 35,460,425 (99.0%) | 441,018,440 (97.4%) | frozen · `measured` (laptop partial: Antigravity omitted) |
| Cache-write tokens (% of cache-known input) | 10,014,387 (3.2%) | 55,151,030 (1.7%) | 340,082 (0.9%) | 9,644,497 (2.1%) | frozen · `measured` (laptop partial: Antigravity omitted) |
| Uncached input tokens (% of cache-known input) | 1,672,164 (0.5%) | 11,172,348 (0.3%) | 4,954 (0.0%) | 2,091,763 (0.5%) | frozen · `measured` (laptop partial: Antigravity omitted) |
| Cache-unknown input tokens (Antigravity) | 4,669,191 | 26,098,250 | 0 | 0 | frozen · `gap` (harness telemetry) |
| Output tokens | 2,269,070 | 14,371,837 | 113,823 | 2,072,694 | frozen · `measured` |
| Tasks with turns / tracker-`done` tasks | 45 / 29 | 182 / 137 | 5 / 0 | 86 / 1 | frozen · `measured (partial)` |
| Outcome-confirmed landed tasks (`landed`/`accepted`) | 0 / 8 outcomes | 0 / 8 outcomes | 0 / 0 outcomes | 0 / 0 outcomes | frozen · `gap` |
| Recorded `chat.role` (`TaskRole`) coverage | 0 / 610 chats | 0 / 610 chats | 0 / 99 chats | 0 / 99 chats | frozen · `gap` |
| Recorded `work_item.class` (`TaskClass`) coverage | 0 / 389 items | 0 / 389 items | 0 / 89 items | 0 / 89 items | frozen · `gap` |
| Cache read / landed task, median (`implementer`, cov 4/4) | 22,326,538 | 22,326,538 | n/a | n/a | frozen · `measured (partial)` |
| Cache read / landed task, median (`unrecorded`, bundle-only, cov 24/25 · 107/133) | 2,134,054 | 4,151,987 | n/a | n/a | frozen · `measured (partial)` |
| Cache read / landed task, median (`agent:worker`, cov 24/25 · 106/132) | 2,134,054 | 4,254,552 | n/a | n/a | capture-time · `measured (partial)` |
| Requests / landed task, p50 / p90 (`agent:worker`) | 37 / 90 (n=24) | 56 / 223 (n=115) | n/a | n/a | capture-time · `measured (partial)` |
| Requests / landed task, p50 / p90 (`implementer`) | 213 / 265 (n=4) | 213 / 265 (n=4) | n/a | n/a | capture-time · `measured (partial)` |
| Fresh autonomous starting load p50 / p90 (`claude-sonnet-5-5`, worker) | 27,160 / 28,808 (n=57) | 26,431 / 28,047 (n=228) | n/a | 23,462 / 25,641 (n=12) | capture-time · `measured` |
| Worker context p50 / p90 (`claude-sonnet-5-5`) | 67,566 / 142,728 | 95,030 / 255,335 | n/a | 144,699 / 241,760 | capture-time · `measured` |
| Orchestrator context p50 / p90 (`claude-opus-5-5`) | 102,396 / 224,543 | 178,081 / 441,018 | n/a | 141,906 / 239,042 | capture-time · `measured` |
| Claude transcript carried byte-reqs (`Work-mast` corpus) | — | 3,802,845,420 (329 sessions) | — | 559,081,346 (71 sessions) | capture-time · `measured` |
| Claude transcript repeated `Read` calls / bytes | — | 168 calls / 2,876,358 B | — | 42 calls / 524,747 B | capture-time · `measured` |
| `artifact_render_check` raw payload mean / p90 / max | 0 calls in `0.3.0` | 430,837 / 680,483 / 2,359,368 B (n=22) | 0 calls | 0 calls | capture-time · `measured` |
| Feature-flag diagnostics rows (Plan §5 attribution) | 0 | 0 | 0 | 0 | capture-time · `gap` (expected pre-v0.3.1) |

Notes on `measured (partial)` and cache coverage:
- Landed tasks with missing or partial cache telemetry (e.g., Antigravity turns where `cache_read` / `cache_write` are `null`) are **excluded** from landed-task cache distributions (never counted as zero), and the coverage ratio (`covered/total`) is reported alongside each cohort and flagged in `gaps` (`landed_task_cache_coverage`).
- Because `0/610` laptop chats and `0/99` desktop chats have a recorded `TaskRole` in the exported snapshot (and `0/389` / `0/89` work items have a recorded `TaskClass`), bundle-only runs group non-`implementer` turns under `role = unrecorded`, while SQLite-enriched runs fall back to `turns.context.agentType` (`agent:worker`, `agent:orchestrator`, `agent:main`, `agent:title-generator`).
- Because outcome rows currently have `landed: null` and `accepted: null`, "landed tasks" below use Work Outline `status == "done"` (matching `crates/engine/src/analytics/report.rs` fallback). Sample sizes below 10 tasks (`implementer` n=4) remain below Plan §5's 10-task minimum for keep/revert verdicts.

---

## 4. Cached Input & Cache Split by Role, Task Class, and Harness

### 4.1 Laptop — `v0.3.0` (`agent:*` role enrichment is capture-time; `implementer` and bundle totals are frozen)

| Role | Task Class | Tasks (Landed) | Cache Coverage (Landed) | Cache Read / Landed Task (Median) | Cache Read / Landed Task (Mean) | Cache Write / Landed Task (Mean) | Uncached / Landed Task (Mean) | Cache Read % | Cache Write % | Uncached % | Label |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---|
| `implementer` | `unrecorded` | 8 (4) | 4/4 | 22,326,538 | 22,783,480 | 636,099 | 17,769 | 96.4% | 3.3% | 0.3% | frozen · `measured (partial)` |
| `agent:worker` | `unrecorded` | 34 (25) | 24/25 (gap) | 2,134,054 (partial) | 3,673,249 (partial) | 129,119 (partial) | 112 (partial) | 96.3% | 2.9% | 0.8% | capture-time · `measured (partial)` |
| `agent:orchestrator` | `unrecorded` | 1 (0) | 0/0 | gap | gap | gap | gap | 94.3% | 5.7% | 0.0% | `gap` (0 landed) |
| `agent:main` | `unrecorded` | 3 (0) | 0/0 | gap | gap | gap | gap | 86.0% | 14.0% | 0.0% | `gap` (0 landed) |
| `agent:title-generator` | `unrecorded` | 2 (0) | 0/0 | gap | gap | gap | gap | 0.0% | 0.0% | 100.0% | `gap` (0 landed) |

*(Frozen bundle-only without `--sqlite`: `implementer` matches the row above verbatim; all remaining 37 tasks (25 landed, cache coverage `24/25`) aggregate under `unrecorded/unrecorded` with median `2,134,054`, mean `3,673,249`, cache write mean `129,119`, uncached mean `112`.)*

### 4.2 Laptop — All Builds (`0.2.82 + 0.3.0`, larger pre-release sample)

| Role | Task Class | Tasks (Landed) | Cache Coverage (Landed) | Cache Read / Landed Task (Median) | Cache Read / Landed Task (Mean) | Cache Write / Landed Task (Mean) | Uncached / Landed Task (Mean) | Cache Read % | Cache Write % | Uncached % | Label |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---|
| `agent:worker` | `unrecorded` | 164 (132) | 106/132 (gap) | 4,254,552 (partial) | 11,418,488 (partial) | 195,223 (partial) | 32,783 (partial) | 98.2% | 1.5% | 0.3% | capture-time · `measured (partial)` |
| `implementer` | `unrecorded` | 8 (4) | 4/4 | 22,326,538 | 22,783,480 | 636,099 | 17,769 | 97.1% | 2.7% | 0.2% | frozen · `measured (partial)` |
| `agent:main` | `unrecorded` | 16 (4) | 4/4 | 381,690 | 606,365 | 78,549 | 8,748 | 97.1% | 2.4% | 0.6% | capture-time · `measured (partial)` |
| `agent:orchestrator` | `unrecorded` | 5 (0) | 0/0 | gap | gap | gap | gap | 98.0% | 1.1% | 0.8% | `gap` (0 landed) |
| `agent:title-generator` | `unrecorded` | 11 (2) | 2/2 | 0 | 0 | 0 | 974 | 14.9% | 0.0% | 85.1% | capture-time · `measured (partial)` |

*(Frozen bundle-only without `--sqlite`: `unrecorded/unrecorded` covers 174 tasks (133 landed, cache coverage `107/133`) with median `4,151,987`, mean `11,334,441`, cache write mean `196,335`, uncached mean `32,822`.)*

### 4.3 Desktop — `v0.3.0` and All Builds (`0.2.82 + 0.3.0`, `agent:*` enrichment is capture-time)

| Slice | Role | Task Class | Tasks (Landed) | Cache Coverage (Landed) | Cache Read / Landed Task (Median) | Total Input | Cache Read | Cache Write | Uncached Input | Cache Read % | Cache Write % | Uncached % | Label |
|---|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---|
| `0.3.0` | `agent:main` | `unrecorded` | 5 (0) | 0/0 | gap | 35,805,461 | 35,460,425 | 340,082 | 4,954 | 99.0% | 0.9% | 0.0% | `gap` (0 landed) |
| All | `agent:main` | `unrecorded` | 84 (1) | 1/1 | 2,825,856 | 357,702,970 | 349,558,334 | 6,074,767 | 2,069,869 | 97.7% | 1.7% | 0.6% | capture-time · `measured (partial)` |
| All | `agent:worker` | `unrecorded` | 2 (0) | 0/0 | gap | 62,222,444 | 59,386,550 | 2,819,592 | 16,302 | 95.4% | 4.5% | 0.0% | `gap` (0 landed) |
| All | `agent:orchestrator` | `unrecorded` | 2 (0) | 0/0 | gap | 32,824,206 | 32,073,556 | 750,138 | 512 | 97.7% | 2.3% | 0.0% | `gap` (0 landed) |
| All | `agent:title-generator` | `unrecorded` | 5 (0) | 0/0 | gap | 5,080 | 0 | 0 | 5,080 | 0.0% | 0.0% | 100.0% | `gap` (0 landed) |

### 4.4 By Harness (Frozen bundles · `measured`, except Antigravity cache split = `gap`)

| Host & Slice | Harness | Turns | Tasks (Landed) | Total Input | Cache Read | Cache Write | Uncached Input | Output | Cache Read % | Cache Write % | Uncached % |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| Laptop `0.3.0` | `ClaudeCode` | 403 | 38 (28) | 272,618,453 | 262,589,271 | 10,014,387 | 14,795 | 1,588,369 | 96.3% | 3.7% | 0.0% |
| Laptop `0.3.0` | `Codex` | 42 | 11 (2) | 38,634,009 | 36,976,640 | 0 | 1,657,369 | 150,936 | 95.7% | 0.0% | 4.3% |
| Laptop `0.3.0` | `Antigravity` | 67 | 6 (1) | 4,669,191 | gap | gap | gap | 529,765 | gap | gap | gap |
| Laptop All | `ClaudeCode` | 3,088 | 153 (117) | 2,627,049,530 | 2,571,287,132 | 55,151,030 | 611,368 | 10,743,146 | 97.9% | 2.1% | 0.0% |
| Laptop All | `Codex` | 579 | 47 (30) | 534,893,396 | 524,332,416 | 0 | 10,560,980 | 1,131,114 | 98.0% | 0.0% | 2.0% |
| Laptop All | `Antigravity` | 264 | 31 (22) | 26,098,250 | gap | gap | gap | 2,497,577 | gap | gap | gap |
| Desktop `0.3.0` | `ClaudeCode` | 145 | 5 (0) | 35,805,461 | 35,460,425 | 340,082 | 4,954 | 113,823 | 99.0% | 0.9% | 0.0% |
| Desktop All | `ClaudeCode` | 531 | 62 (0) | 368,805,555 | 359,122,888 | 9,644,497 | 38,170 | 1,784,829 | 97.4% | 2.6% | 0.0% |
| Desktop All | `Codex` | 102 | 24 (1) | 83,949,145 | 81,895,552 | 0 | 2,053,593 | 287,865 | 97.5% | 0.0% | 2.5% |

---

## 5. Requests per Task (`capture-time` snapshot from `token-usage.sqlite3` `scope='request'`)

| Host & Slice | Role | Landed Tasks (w/ reqs) | Landed Mean | Landed p50 | Landed p90 | Landed Max | All Tasks (w/ reqs) | All p50 | All p90 | Label |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---|
| Laptop `0.3.0` | `implementer` | 4 | 215.2 | 213 | 265 | 265 | 8 | 213 | 286 | capture-time · `measured (partial)` |
| Laptop `0.3.0` | `agent:worker` | 24 | 50.9 | 37 | 90 | 261 | 32 | 37 | 90 | capture-time · `measured (partial)` |
| Laptop `0.3.0` | `agent:orchestrator` | 0 | gap | gap | gap | gap | 1 | 49 | 49 | `gap` (0 landed) |
| Laptop All | `agent:worker` | 115 | 94.5 | 56 | 223 | 529 | 145 | 56 | 200 | capture-time · `measured (partial)` |
| Laptop All | `agent:orchestrator` | 0 | gap | gap | gap | gap | 3 | 83 | 188 | `gap` (0 landed) |
| Desktop `0.3.0` | `agent:main` | 0 | gap | gap | gap | gap | 5 | 18 | 313 | `gap` (0 landed) |
| Desktop All | `agent:main` | 1 | 41.0 | 41 | 41 | 41 | 84 | 24 | 126 | capture-time · `measured (partial)` |

Note: Bundle-only mode (`turns.csv` / `snapshot.json` without `--sqlite`) cannot recover per-request counts for Claude Code turns where the billing filter replaces `request` rows with `turnIncludingChildren`.

---

## 6. Per-Request Context Percentiles & Fresh-Chat Starting Load (`capture-time` snapshot)

### 6.1 Per-Request Context Occupancy (`context_samples`, `role='main'`)

#### Laptop `v0.3.0` (top cohorts by sample count, capture-time 2026-12-01 ~16:22 EST)

| Role | Model | Window | Samples | p50 | p75 | p90 | p95 | p99 | Max | Label |
|---|---|---|---:|---:|---:|---:|---:|---:|---:|---|
| `agent:worker` | `claude-sonnet-5-5` | `unrecorded` | 3,230 | 67,566 | 101,013 | 142,728 | 158,828 | 183,401 | 198,518 | capture-time · `measured` (window `gap`) |
| `agent:worker` | `claude-opus-5-5` | `unrecorded` | 897 | 118,852 | 159,905 | 225,351 | 253,526 | 273,046 | 279,125 | capture-time · `measured` (window `gap`) |
| `agent:orchestrator` | `claude-opus-5-5` | `unrecorded` | 770 | 102,396 | 169,678 | 224,543 | 248,950 | 279,722 | 287,640 | capture-time · `measured` (window `gap`) |
| `agent:worker` | `Unknown model` | `190000` | 453 | 70,911 | 106,785 | 134,161 | 142,792 | 171,757 | 179,928 | capture-time · `measured` (model `gap`) |
| `agent:worker` | `claude-haiku-5-5` | `unrecorded` | 443 | 59,431 | 76,645 | 111,960 | 116,150 | 138,728 | 140,392 | capture-time · `measured` (window `gap`) |
| `agent:worker` | `claude-fable-5-1` | `unrecorded` | 200 | 172,672 | 202,819 | 232,572 | 247,483 | 254,216 | 256,024 | capture-time · `measured` (window `gap`) |
| `agent:orchestrator` | `gemini-4-neon` | `1048576` | 131 | 172,542 | 214,125 | 238,367 | 245,263 | 262,023 | 262,805 | capture-time · `measured` |
| `agent:worker` | `gemini-4-neon` | `1048576` | 130 | 131,697 | 258,038 | 282,892 | 298,089 | 305,155 | 305,360 | capture-time · `measured` |
| `agent:main` | `claude-opus-5-5` | `unrecorded` | 122 | 65,835 | 137,993 | 144,421 | 148,224 | 155,526 | 155,526 | capture-time · `measured` (window `gap`) |
| `agent:worker` | `gpt-6.1-terra` | `190000` | 47 | 51,484 | 64,163 | 69,185 | 71,191 | 73,453 | 73,453 | capture-time · `measured` |
| `agent:worker` | `gpt-6.1-terra` | `475000` | 46 | 26,031 | 33,181 | 34,744 | 43,642 | 44,854 | 44,854 | capture-time · `measured` |

#### Laptop All Builds (`0.2.82 + 0.3.0`, top cohorts) & Desktop (`0.3.0` + All, capture-time)

| Host & Slice | Role | Model | Window | Samples | p50 | p75 | p90 | p95 | p99 | Max |
|---|---|---|---|---:|---:|---:|---:|---:|---:|---:|
| Laptop All | `agent:worker` | `claude-sonnet-5-5` | `unrecorded` | 18,895 | 95,030 | 159,956 | 255,335 | 317,193 | 454,269 | 537,662 |
| Laptop All | `agent:worker` | `claude-opus-5-5` | `unrecorded` | 6,593 | 146,256 | 252,614 | 363,497 | 488,244 | 656,167 | 704,105 |
| Laptop All | `agent:orchestrator` | `claude-opus-5-5` | `unrecorded` | 2,600 | 178,081 | 270,491 | 441,018 | 506,368 | 590,967 | 615,550 |
| Laptop All | `agent:worker` | `claude-haiku-5-5` | `unrecorded` | 1,291 | 111,960 | 274,860 | 376,532 | 405,028 | 425,053 | 431,215 |
| Laptop All | `agent:worker` | `gpt-6.2-sol` | `190000` | 567 | 96,208 | 120,710 | 136,807 | 160,992 | 175,135 | 180,075 |
| Laptop All | `agent:worker` | `gpt-6.2-sol` | `475000` | 509 | 177,517 | 239,282 | 283,508 | 297,525 | 303,985 | 310,948 |
| Desktop `0.3.0` | `agent:main` | `claude-haiku-4-5-20251001` | `unrecorded` | 846 | 81,803 | 142,671 | 184,320 | 188,888 | 193,381 | 194,815 |
| Desktop `0.3.0` | `agent:main` | `claude-haiku-5-5` | `unrecorded` | 78 | 41,646 | 52,613 | 57,128 | 58,930 | 60,674 | 60,674 |
| Desktop All | `agent:main` | `claude-sonnet-5-5` | `unrecorded` | 2,094 | 167,317 | 309,864 | 423,909 | 524,832 | 596,000 | 607,012 |
| Desktop All | `agent:worker` | `claude-sonnet-5-5` | `unrecorded` | 990 | 144,699 | 187,222 | 241,760 | 270,630 | 284,626 | 288,350 |
| Desktop All | `agent:orchestrator` | `claude-opus-5-5` | `unrecorded` | 476 | 141,906 | 188,891 | 239,042 | 259,618 | 272,220 | 274,064 |

### 6.2 Fresh Autonomous Chat Starting Load (W9 / W10 Baseline, `capture-time` snapshot)

Earliest positive `context_samples.tokens` on chats with `sessionStart == "fresh"` and `parentChatId IS NOT NULL` (skips 0-token Antigravity init placeholders):

| Host & Slice | Role | Model | Window | Fresh Autonomous Chats | p50 | p90 | Max |
|---|---|---|---|---:|---:|---:|---:|
| Laptop `0.3.0` | `agent:worker` | `claude-sonnet-5-5` | `unrecorded` | 57 | 27,160 | 28,808 | 30,623 |
| Laptop `0.3.0` | `agent:worker` | `Unknown model` (Codex) | `190000` | 12 | 21,344 | 21,837 | 21,909 |
| Laptop `0.3.0` | `agent:worker` | `gpt-6.1-terra` | `475000` | 9 | 20,203 | 21,275 | 21,275 |
| Laptop `0.3.0` | `agent:worker` | `claude-haiku-5-5` | `unrecorded` | 5 | 27,794 | 29,654 | 29,654 |
| Laptop `0.3.0` | `agent:worker` | `claude-opus-5-5` | `unrecorded` | 5 | 27,463 | 29,211 | 29,211 |
| Laptop `0.3.0` | `agent:worker` | `gemini-4-neon` | `1048576` | 5 | 31,688 | 33,312 | 33,312 |
| Laptop All | `agent:worker` | `claude-sonnet-5-5` | `unrecorded` | 228 | 26,431 | 28,047 | 30,623 |
| Laptop All | `agent:worker` | `claude-opus-5-5` | `unrecorded` | 30 | 26,883 | 28,544 | 29,211 |
| Laptop All | `agent:worker` | `gemini-4-neon` | `1048576` | 11 | 30,115 | 31,911 | 33,312 |
| Desktop All | `agent:worker` | `claude-sonnet-5-5` | `unrecorded` | 12 | 23,462 | 25,641 | 25,923 |

---

## 7. Mast Tool Payload Sizes (`capture-time` snapshot, W1 / W5 Baseline)

From `token-usage.sqlite3` `diagnostics` (`toolResult`, `retainedToolResult`, `toolArguments`) at capture time (2026-12-01 ~16:22 EST).

### 7.1 Laptop — `v0.3.0` (Top 12 by Raw Result Bytes)

| Tool | Calls | Raw Result Bytes | Raw Mean | Raw p50 | Raw p90 | Raw Max | Retained Bytes | Arg Bytes | Repeated |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `mast-agent/list_friction` | 2 | 699,066 | 349,533 | 327,280 | 371,786 | 371,786 | 0 | 50 | 0 |
| `mast-agent/read_chat` | 62 | 570,828 | 9,207 | 6,788 | 18,878 | 46,419 | 173,146 | 3,681 | 0 |
| `mast-agent/list_chats` | 24 | 272,191 | 11,341 | 2,246 | 40,031 | 136,294 | 62,898 | 1,015 | 0 |
| `mast-agent/wait_for_turn` | 38 | 240,923 | 6,340 | 4,864 | 15,048 | 24,527 | 132,976 | 2,152 | 4 |
| `mast-agent/work_outline_read_current` | 20 | 149,604 | 7,480 | 5,677 | 14,586 | 17,913 | 67,942 | 40 | 0 |
| `mast-agent/artifact_get_plan` | 21 | 128,630 | 6,125 | 418 | 418 | 109,032 | 12,492 | 368 | 6 |
| `mast-agent/create_chat` | 100 | 126,202 | 1,262 | 640 | 1,676 | 16,825 | 101,925 | 300,198 | 2 |
| `mast-desktop/read_chat` | 9 | 111,250 | 12,361 | 10,762 | 26,346 | 26,346 | 0 | 758 | 0 |
| `mast-agent/get_chat` | 25 | 93,014 | 3,721 | 2,911 | 10,931 | 16,429 | 60,939 | 1,031 | 1 |
| `mast-agent/report_friction` | 33 | 64,710 | 1,961 | 2,164 | 2,516 | 2,644 | 26,166 | 18,483 | 0 |
| `mast-agent/send_message` | 116 | 43,517 | 375 | 207 | 711 | 3,960 | 34,492 | 73,342 | 8 |
| `mast-agent/report_to_parent` | 120 | 41,051 | 342 | 179 | 586 | 1,279 | 28,517 | 98,149 | 6 |

### 7.2 Laptop — All Builds (`0.2.82 + 0.3.0`, Top 10 — includes `artifact_render_check`)

| Tool | Calls | Raw Result Bytes | Raw Mean | Raw p50 | Raw p90 | Raw Max | Retained Bytes | Arg Bytes | Repeated |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `mast-agent/artifact_render_check` | 22 | 9,478,407 | 430,837 | 367,263 | 680,483 | 2,359,368 | 34,077 | 3,046 | 3 |
| `mast-agent/artifact_get_plan` | 106 | 6,176,873 | 58,272 | 418 | 281,725 | 330,775 | 75,645 | 538 | 12 |
| `mast-agent/read_chat` | 445 | 5,179,001 | 11,638 | 6,279 | 24,964 | 125,820 | 858,494 | 25,425 | 16 |
| `mast-agent/mast_manage` | 83 | 5,064,352 | 61,016 | 104 | 40,845 | 1,048,598 | 29,167 | 29,614 | 44 |
| `mast-agent/work_outline_read_current` | 171 | 1,902,795 | 11,128 | 8,198 | 25,548 | 38,369 | 787,672 | 342 | 5 |
| `mast-agent/work_outline_read_subtree` | 140 | 1,542,111 | 11,015 | 5,700 | 25,087 | 98,958 | 588,356 | 7,242 | 0 |
| `mast-agent/get_chat` | 219 | 1,252,684 | 5,720 | 3,951 | 12,465 | 37,147 | 249,685 | 6,193 | 3 |
| `mast-agent/wait_for_turn` | 97 | 1,227,190 | 12,651 | 7,684 | 28,224 | 75,435 | 611,954 | 5,625 | 11 |
| `mast-agent/list_friction` | 10 | 777,161 | 77,716 | 1,367 | 327,280 | 371,786 | 39,443 | 277 | 1 |
| `mast-agent/send_message` | 1,643 | 520,945 | 317 | 220 | 600 | 4,467 | 311,385 | 1,243,485 | 297 |

Desktop `0.3.0` had only 8 Mast MCP calls (`mast-agent/report_to_parent`, 2,395 B raw); across all builds desktop's largest Mast MCP payload was `mast-agent/read_chat` (18 calls, 149,696 B raw, mean 8,316 B, max 50,235 B).

---

## 8. Local Claude Transcript Tool-Byte Breakdown (`capture-time` snapshot, W1 / W4 / W5 Baseline)

Scanned locally at capture time (**2026-12-01 ~16:22 EST**) with `--claude-dir ~/.claude/projects --claude-project-filter=Work-mast`. Because `~/.claude/projects` is live and grows with new sessions, these counts are capture-time-only unless re-run on an archived transcript copy. Carried byte-requests sum each tool result's UTF-8 byte length across every subsequent `api-request` in the same session up to the next `compact_boundary`.

### 8.1 Laptop (`329` sessions, `12` compaction boundaries, `17,942` tool results, `61,332,839` raw B, `3,802,845,420` carried byte-reqs)

| Tool | Command Head | Calls | Raw Bytes | Avg Bytes | Carried Byte-Reqs | Carried Share | Repeated Reads | Repeated Read Bytes |
|---|---|---:|---:|---:|---:|---:|---:|---:|
| `Read` | `-` | 607 | 18,242,714 | 30,054 | 936,878,004 | 24.64% | 168 | 2,876,358 |
| `mcp:mast-agent` | `artifact_render_check` | 27 | 11,101,927 | 411,182 | 812,549,895 | 21.37% | 0 | 0 |
| `Bash` | `sed` | 1,650 | 7,559,262 | 4,581 | 553,678,509 | 14.56% | 0 | 0 |
| `Bash` | `grep` | 1,838 | 4,454,588 | 2,424 | 302,134,380 | 7.94% | 0 | 0 |
| `Bash` | `git` | 2,007 | 5,644,496 | 2,812 | 198,751,946 | 5.23% | 0 | 0 |
| `mcp:mast-agent` | `read_chat` | 191 | 1,291,151 | 6,760 | 156,976,686 | 4.13% | 0 | 0 |
| `Bash` | `ssh` | 1,250 | 1,565,495 | 1,252 | 85,768,611 | 2.26% | 0 | 0 |
| `mcp:mast-agent` | `work_outline_read_subtree` | 123 | 740,164 | 6,018 | 70,441,535 | 1.85% | 0 | 0 |
| `mcp:mast-agent` | `wait_for_turn` | 75 | 744,586 | 9,928 | 66,158,195 | 1.74% | 0 | 0 |
| `Bash` | `python3` | 966 | 846,960 | 877 | 62,863,858 | 1.65% | 0 | 0 |
| `Bash` | `cat` | 400 | 875,488 | 2,189 | 58,620,410 | 1.54% | 0 | 0 |
| `mcp:mast-agent` | `work_outline_read_current` | 116 | 741,331 | 6,391 | 49,655,624 | 1.31% | 0 | 0 |
| `Bash` | `head` | 174 | 605,777 | 3,482 | 43,358,297 | 1.14% | 0 | 0 |
| `mcp:mast-agent` | `send_message` | 1,338 | 320,038 | 239 | 36,734,396 | 0.97% | 0 | 0 |
| `Bash` | `wc` | 50 | 300,071 | 6,001 | 31,289,038 | 0.82% | 0 | 0 |

### 8.2 Desktop (`71` sessions, `0` compaction boundaries, `3,027` tool results, `16,865,554` raw B, `559,081,346` carried byte-reqs)

| Tool | Command Head | Calls | Raw Bytes | Avg Bytes | Carried Byte-Reqs | Carried Share | Repeated Reads | Repeated Read Bytes |
|---|---|---:|---:|---:|---:|---:|---:|---:|
| `Read` | `-` | 180 | 9,610,055 | 53,389 | 235,169,006 | 42.06% | 42 | 524,747 |
| `Bash` | `sed` | 173 | 1,221,712 | 7,062 | 82,324,895 | 14.73% | 0 | 0 |
| `Bash` | `cat` | 160 | 679,637 | 4,248 | 43,817,910 | 7.84% | 0 | 0 |
| `Bash` | `head` | 108 | 788,872 | 7,304 | 34,872,680 | 6.24% | 0 | 0 |
| `Bash` | `git` | 301 | 1,047,794 | 3,481 | 32,551,054 | 5.82% | 0 | 0 |
| `Bash` | `grep` | 186 | 521,463 | 2,804 | 23,706,336 | 4.24% | 0 | 0 |
| `Bash` | `cd` | 59 | 573,575 | 9,722 | 21,769,646 | 3.89% | 0 | 0 |
| `Bash` | `rg` | 89 | 151,948 | 1,707 | 11,338,236 | 2.03% | 0 | 0 |
| `Bash` | `cargo` | 224 | 505,139 | 2,255 | 9,953,094 | 1.78% | 0 | 0 |
| `mcp:mast-agent` | `read_chat` | 16 | 99,213 | 6,201 | 5,748,486 | 1.03% | 0 | 0 |

**Key baseline signal:** `Read` (24.6% laptop / 42.1% desktop carried share; 168 + 42 repeated file reads), `artifact_render_check` (21.4% laptop carried share from just 27 calls, 411 KB/call), and shell text readers (`sed`, `grep`, `git`, `cat`, `head`: ~30% carried share) account for ~76% of all carried tool bytes on laptop.

---

## 9. Evidence Gaps & Defects Summary

| Item | Classification | Observed Evidence | Impact / Remediation |
|---|---|---|---|
| `build_revision` in runs/turns | `defect` | 5,108/5,108 laptop and 938/938 desktop frozen measurements carry `unknown` (plus 15/15 capture-time `model-fit` runs) | Raise as W7 child item; laptop engine restarted ~16:37 EST; rebuild desktop with `MAST_USAGE_BUILD_REVISION` |
| `landed_task_cache_coverage` | `gap` | Laptop `v0.3.0`: 24/25 `agent:worker` (24/25 bundle `unrecorded`) landed tasks have complete cache telemetry; All builds: 106/132 `agent:worker` (107/133 bundle `unrecorded`) | Incomplete tasks are excluded from landed-task cache distributions (never counted as zero) and flagged as `partial`/`gap` |
| `chat.role` (`TaskRole`) | `gap` | 0/610 laptop and 0/99 desktop chats carry recorded `TaskRole` (`mast stats --bundle` yields 0 cohorts) | Bundle-only uses `outcome.role` / `unrecorded`; SQLite enrichment falls back to `turns.context.agentType`; populate `taskSpec.taskClass` for v0.3.1 |
| `work_item.class` (`TaskClass`) | `gap` | 0/389 laptop and 0/89 desktop work items carry recorded `TaskClass` | All baseline cohorts are `task_class = unrecorded`; record `TaskClass` on v0.3.1 items for matched comparisons |
| Outcome-confirmed landings | `gap` | 0/8 laptop outcomes have `landed`/`accepted` set; desktop exported `outcome_projection_unavailable` | Report falls back to Work Outline `status = done`; merge-queue landing evidence will populate `outcomes` in v0.3.1 |
| Claude Code `context_samples.window` | `gap` | All Claude Code `context_samples` on laptop and desktop record `window = NULL` | W2 should record effective context window on Claude Code samples |
| Antigravity cache split | `gap` | `cache_read` and `cache_write` are `NULL` on all 264 Antigravity turns | Tracked separately as `cache_unknown_input` and reported as `gap` so cache-hit % and landed-task medians are never skewed |
| Feature-flag diagnostics rows | `gap` | 0 feature-flag diagnostics rows present on `v0.3.0` | Expected pre-v0.3.1; required by Plan §5 for overlapping feature measurement windows |
