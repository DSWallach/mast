# v0.3.0 deferred-nits ledger: W5-T6 part 1 status

Triage of `deferred-nits.md` (NIT-001..NIT-056) plus the open Work Outline nit items, checked against the
tree at v0.3.0 `2733a7315` and applied on `work/v030-w5t6b`. Batch N (`work/v030-batch-n`) re-checked NIT-001..018 against the tree after the sweep landed as `ad26fae4c`: only NIT-014 and NIT-018 needed more work, so W5-T6 need not redo them. Part 2 (static Windows/Zeron zero-leak
audit) and part 3 (LivingDoc drift check) are run solo at the final gate and are not done here.

Commits: `984ab60a4` (code and doc sweep), `da4d86790` (perf-baseline doc), and the commit that adds this file.

| Nit | Status | Notes |
| :--- | :--- | :--- |
| NIT-001 | applied (984ab60a4) | `decision_sheet.rs` accepts only `mast-artifact:` images. |
| NIT-002 | applied (984ab60a4) | Stale `zeron-artifact:` / `.zeron/artifacts` doc comments in `artifacts/model.rs` removed. |
| NIT-003 | applied (984ab60a4) | `tab.rs` comment fixed; `export_view.rs` `safe_destination` now guards `$HOME/.mast`. |
| NIT-004 | applied (984ab60a4) | `count_open_questions` comment. |
| NIT-005 | applied (984ab60a4) | `repos.rs` comments describe `mast/<name>` branches and the Mast home; `branch_naming.rs` noun list no longer contains `zeron`. The `zeron/swift-otter` negative-ownership test stays on purpose. |
| NIT-006 | applied (984ab60a4) | Comment `FRAME_SCRIPT` no longer reads `data-zeron-anchor` / `data-zeron-question` / `^zeron-` (the proto resolver already rejected them); test now asserts the script contains no `zeron`. The Linux helper `zeron-webkit` is renamed `mast-webkit` (build.rs, include_bytes, render_check comment) and its cache dir is `<cache>/mast/browser`. |
| NIT-007 | wontfix (negative-rejection fixtures are intentional) | The remaining `.zeron` / `zeron-artifact:` strings in `engine/tests/artifacts.rs`, `proto/src/artifacts/*`, `ui/src/artifacts/{links,question_html,tests}.rs` assert that legacy input is rejected. They need an allowlist entry in the final-gate Zeron oracle, not removal. |
| NIT-008 | applied (984ab60a4) | macOS `linear_check` probes only `computer.mikey.mast.linear`. |
| NIT-009 | applied (984ab60a4) | Obsolete allowlist entries pruned (9 were still obsolete at this SHA; the rest were gone earlier). |
| NIT-010 | applied (984ab60a4) | `mod preferences;` and `apps/mast/src/preferences.rs` removed. |
| NIT-011 | applied (984ab60a4) | `run-macos-dev.sh` no longer checks or removes `Contents/MacOS/zeron`. |
| NIT-012 | applied (984ab60a4) | Unreferenced `ui/tests/support/settings_unit.rs` deleted. |
| NIT-013 | already fixed (README, ios-companion, design-panel have no `.zeron-dev` / `ZERON_DATA_DIR`) | Remaining mentions are in `docs/guide/updating-to-mast.md` (intentional migration text) and `docs/internal/plans/*`, `audits/*` (history). |
| NIT-014 | applied (Batch N) | The trailing space on the `note_assistant_text` doc comment in `crates/engine/src/artifacts.rs` was still there at `ad26fae4c`; removed. |
| NIT-015 | already fixed (df1f48870) | |
| NIT-016 | applied (984ab60a4) | Cursor shim comments and runtime markers (`.mast-owner.json`, `.mast-user-receipt.json`, `.mast-summarized.json`, lock file) renamed together with their Rust users and tests; `managed_install.rs` comment. `archive_install.rs` and `fake-mcp.mjs` were already clean. `cursor_shim` tests need `node`, which the desktop lacks, so the rename is covered by compile and the fake-shim tests only. Other `zeron` strings in `crates/harness` are listed under "Remnants". |
| NIT-017 | already fixed (no `cfg(windows)` left in `crates/` or `apps/`) | |
| NIT-018 | applied (984ab60a4), re-applied in Batch N | Code merged after the sweep (ui-driver, `context_usage`, driver preflight, `orchestrator_wakes`) made `scripts/check_test_isolation.py` fail again: 19 reviewed entries added, 4 obsolete ones pruned, and the isolation initializer added to `ui-driver/tests/extract_shape.rs`. `test_support/isolation.rs` was not touched (Batch T owns it). | `scripts/check_test_isolation.py` exits 0: 51 reviewed entries added with reasons, obsolete ones pruned, isolation initializer added to `swr_bench`, `acp_quota`, `worker_env_scrub`, `swr_bench` registered as its own `[[test]]`, and `test_support/isolation.rs` sets `MAST_DATA_DIR=<home>/.mast` and no longer sets `ZERON_DATA_DIR`. |
| NIT-019 | already fixed (fc8df99d2) | Ledger row already `applied`. |
| NIT-020 | deferred-to-final-gate (needs an owner decision) | Lock-file `O_NOFOLLOW`/0600 and timeout, shared `/tmp` preflight lock, dead `CARGO_TARGET_DIR` vet key, `mast peer posture` confirmation, `401 Unauthorized` string match, and the revoked-token backoff test touch the peer link; not a safe cosmetic change this late. |
| NIT-021 | already fixed (doc deleted; harness `cfg(unix)` gates only remain in `harness/src/lib.rs`, where they are harmless) | The `node`-less desktop is a host limit (see `docs/changelog.d/known-failures.md`). |
| NIT-022 | already fixed for strict bool parsing (`vet` rejects non-boolean `autoApprove`, tested at `peer_link.rs` `"autoApprove": "true"`); wontfix for per-slot a/b/c in `PeerPreflight` (0/1 is the contract the manager reads) | |
| NIT-023 | applied (984ab60a4) | `.config/nextest.toml`: `inotify-watch` test group (max 1 thread) for `workspace_files::tests::watch_*` in the default and release profiles. |
| NIT-024 | applied (984ab60a4) | `C:\Windows\...` assertion removed; `shell_title` splits on `/` only. |
| NIT-025 | applied (984ab60a4) | Test renamed `the_first_non_blank_candidate_name_is_used`; the `"windows"` platform arm is removed from `select_local_device_name`. |
| NIT-026 | applied (984ab60a4) | Dead `windows-development.md` link in `repo-scoped-collaboration-handoff.md` replaced; `instance_lock.rs` / `auth.rs` have no stale Windows comments left. |
| NIT-027 | wontfix (intentional post-Windows behavior; noted per reviewer) | Unchanged from the ledger. |
| NIT-028 | wontfix (host limit: `fs.inotify.max_user_instances=128` on the Fedora desktop, identical on parent and merge) | Raise the sysctl on the host; not a code change. |
| NIT-029 | already fixed (`wait_pending_request` now also waits for the transcript's `pendingInput.requestId`, `peer_worker_handoff.rs:470`) | |
| NIT-030 | wontfix (fixture is intentionally minimal for 0.3.0) | A richer `v0.2.82-native.json` is test-data growth; the upgrade path is covered by the W5-T7 smoke replay. |
| NIT-031 | wontfix (omitting `None` fields changes registry op bytes; the structs are `serde(default)` so old and new peers already interoperate) | Revisit after release. |
| NIT-032 | wontfix (an `Unknown` variant would change exhaustive matches on snapshot enums for a mixed-version case that does not ship in 0.3.0) | |
| NIT-033 | wontfix (age metadata on managed usage is a feature addition, post-release) | |
| NIT-034 | wontfix (incidental slot refresh writes are the existing behavior, not a regression) | |
| NIT-035 | wontfix (omitting totals when only one aggregate exists is the intended display rule) | |
| NIT-036 | deferred-to-final-gate (needs a test through real engine authentication, larger than a nit) | |
| NIT-037 | deferred-to-final-gate (end-to-end `taskSpec` guard test; touches `rpc.rs`, which needs the stack-guard nextest run) | |
| NIT-038 | applied (the commit that adds this file) | Comment at the `initialize` role lookup in `crates/mcp/src/jsonrpc.rs` documents why it falls back while list/call error. |
| NIT-039 | wontfix (engine authorization already applies to unknown roles; conservative visibility is a design choice for a future role) | |
| NIT-040 | deferred-to-final-gate (reported-path bookkeeping change in W2-T5 code, behavior change) | |
| NIT-041 | deferred-to-final-gate (deleted-chat hook for autonomy rail state needs a new engine hook) | |
| NIT-042 | wontfix (pre-baseline edits gap is a scope-flagging design limit; owner was W4-T3/W3-T3, which landed without it) | |
| NIT-043 | deferred-to-final-gate (no note written yet; add the build-lock probe note to `docs/internal/desktop-build-host.md` with the queue docs) | |
| NIT-044 | applied (984ab60a4) | `active_holders` now counts an item with `touchesHotPaths` and empty `ownedPaths` as a lease holder. No dedicated unit test (needs a full outline snapshot); covered by the workspace run. |
| NIT-045 | deferred-to-final-gate (moving the lease take after `effective_configuration` is a launch-path restructure) | |
| NIT-046 | applied (984ab60a4) | `docs/guide/orchestrating.md`, "Archive finished workers". |
| NIT-047 | wontfix (a branch literally named `work` is rare and the launch fails with git's explicit error) | |
| NIT-048 | applied (984ab60a4) | Same doc note: `work/<slug>` branches outlive the worktree and must be deleted after merge. |
| NIT-049 | applied (984ab60a4) | Same fix as NIT-044. Items with neither `ownedPaths` nor `touchesHotPaths` still take no lease, by design. |
| NIT-050 | deferred-to-final-gate (`ContextPackBuilder` heading/short-title/task_ref findings and the predecessor window, owners W5-T6 and W4-T3) | |
| NIT-051 | wontfix (process rule PM-013 covers hand checkouts; `remote-cargo.sh` cannot block them) | |
| NIT-052 | deferred-to-final-gate (N18 force-abandon for an unreachable host is a build-jobs behavior change) | |
| NIT-053 | deferred-to-final-gate (N9 one engine per host, W3-T2 wiring; host-wide gate still pending) | W3-T2 production startup uses the configured queue. The desktop slot lock fences each checkout across engines. |
| NIT-054 | deferred-to-final-gate (N20 stale lease_id validation) | |
| NIT-055 | deferred-to-final-gate (N21 free-space read failure mapped to Failed) | |
| NIT-056 | deferred-to-final-gate (N22 backoff map pruning) | The W3-T2 startup calls `build_jobs::startup::open`, which uses `BuildJobs::builder(..)` with the configured transport and wake sink. |

## Work Outline nit items

| Item | Status |
| :--- | :--- |
| Nits from W0-T2 and W0-T3 | wontfix (no nit list was ever recorded: none in the NIT ledger, state/history docs or commits; the W0-T2/W0-T3 code has shipped and been in use since 11-26) |
| NIT-001..013 (W1-T3 / W1-T1 Zeron legacy) | see rows above: 001-006, 008-012 applied; 007 wontfix; 013 already fixed. |
| NIT-014 | applied in Batch N. |
| NIT-015..017 | 015 already fixed, 016 applied, 017 already fixed. |
| NIT-018 | applied, and re-applied in Batch N after the checker regressed. |
| W5-T5: document rebuilding the perf "before" build `7356a92e5` | applied (da4d86790), `docs/internal/performance/perf-baseline.md`. |
| W5-T5: should SWR `peek` return the `Arc`? | wontfix (da4d86790 documents why: callers move `entry.value` out, so each would clone anyway; the 0.16 to 0.91 ms is the allocator-bound clone made after the lock, and total reader stall is lower in every size). |

## Budgets to watch

- The Verifier tool catalog is at 2494/2500 tokens, so the next tool or description addition must trim or raise the budget (`role_catalogs_fit_their_token_budgets`).

## Remnants noticed (for the final-gate audit, not changed here)

- `crates/harness`: MCP/ACP identity strings `zeron` / `zeron-native` / `zeron-probe` in `acp/mod.rs`,
  `codex/mod.rs`, `opencode/mod.rs` (`OPENCODE_CLIENT`), and the fake fixtures that assert them;
  `/opt/zeron/bin/zeron` test commands; `cursor/mod.rs` `SHIM_NAME = "zeron-cursor-shim.mjs"`;
  `cursor/state.rs` default `.zeron/cursor-state`; `shell_env.rs` `__ZERON_SHELL_ENV_*` markers and `zeron-shell-env` thread names;
  `<zeron_work_outline_instructions>` tags in harness tests; temp dir prefixes `zeron-*`.
- `crates/mcp/src/tools.rs`: the `zeron` struct field (85 uses); `crates/engine/src/agent_tools.rs:484` still special-cases a `zeron` binary name.
- `apps/mast/src/main.rs` doc and error text (`zeron sync`, "is zeron running?"), `doctor.rs` hints "start zeron headless" and "run zeron status".
- `apps/mast/src/daemon.rs` legacy `zeron.service` / `sh.zeron.app` detection is intentional (tested, user-facing migration message).
- `crates/engine`: `chat2_host.rs` temp-dir names, `change_requests.rs`/`pr_ticket_cache.rs` fixtures, `external_import.rs` comments.
- Root docs: `ARCHITECTURE.md` (marked as Zeron-era history), `README.md` / `THIRD_PARTY_NOTICES.md` attribution (intentional), `.gitignore` `.zeron/`.
- No Windows code remnants found beyond `docs/internal/plans/*` history text.

W3-T2 catalog deviation: Verifier exposes 17 tools versus the plan’s roughly 10–13. The 17 include build status, listing and logs, plus tools for publishing reviews, reporting and resuming review work. W3-T2b keeps that set and caps the estimated schema and description cost at 2,500 tokens for Verifier and 4,000 for Worker.
