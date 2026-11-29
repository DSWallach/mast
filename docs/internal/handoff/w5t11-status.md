# W5-T11 status (model performance statistics)

Update this file in every push to `work/v030-model-stats`. See the
[laptop handoff plan](w5t11-model-stats-macbook.md).

- **Milestone:** (a) run-record schema and task capture stays open for production gate scoring. Milestones (b) through (d) stay queued.
- **Last synced v0.3.0 SHA:** `e6469146528639eb900b01bfb26b0ebcf0323def`, the original release base. Observed release tip `bb1d1ad292655e008ba47a7d23c78c94062ee143` has no changed paths in common with the candidate since that base. The release integration remains with the Manager.
- **Shared candidate and tested SHA:** `c0e96fe37abb37db74b2a3cbe5ebc0281a433607`.
- **Builds:** Fedora desktop slot e completed verification. No W5-T11 jobs are running. Slot f and the MacBook were unused for builds. The script came separately from `origin/david/cargo-slots-e-f` at `94ca40a612afa7ce90c0b8a2f4a1dbae353f0744`.
- **Proto and RPC changes:** None.
- **Capture hooks:** Completion in `orchestrator_wakes.rs`, successors in `credit_fallback.rs`, `context_usage.rs`, `work_outline_launch.rs`, and `automatic_manager_handoff.rs`. The engine opens the ledger at assembly, and `token_usage/query.rs` supplies attempt totals.
- **READY TO MERGE:** Pending production gate scoring.

## Verified terminal gate

David chose **Coordinate with W3-T5b** in Required Action
`95e90baccfbd8c4f4ce2b34ba3a1ef98`. The action is resolved and the decision was
relayed to the Manager for the W3-T5b owner.

**Request for the W3-T5b owner.** At the verified terminal gate in production,
provide the implementing chat and work item, the verified tested SHA, the typed
terminal result, and the routing provenance needed for attribution. Please confirm
the hook location and the integration order with W5-T11. The completion RPC
currently records the tested SHA and leaves its free-text evidence unscored.
When the production hook is in place, verify that it appends one outcome after a
retry, that an experiment-pinned item stays out of the outcome ledger, and that
an infrastructure result is excluded.

The price table is still undecided. The ledger leaves estimated cost empty.

## Fedora verification

All jobs used the exact branch revision named below. Logs are on the Fedora
desktop under `/tmp/<job>.log`.

| Revision | Job | Result |
| --- | --- | --- |
| `be3d72cc16bd3f372d2c785f8ff151058ad2efda` | `w5t11-a-baseline-be3d72cc` | `cargo nextest run -p mast-engine --lib model_fit`, 50 passed. |
| `c0e96fe37abb37db74b2a3cbe5ebc0281a433607` | `w5t11-a-final-c0e96fe3` | `cargo nextest run -p mast-engine --lib --test engine -E 'test(model_fit) \\| test(an_account_switch_pins_the_successor_to_that_account_through_a_retry) \\| test(a_completed_lead_report_digests_as_done)'`, 57 passed. |
| Same | `w5t11-a-engine-c0e96fe3` | `cargo nextest run -p mast-engine --test engine`, 1,234 passed, 3 failed, 24 skipped. |
| Same | `w5t11-a-rerun-c0e96fe3` | Three failures rerun serially, two passed and one hit `ENOSPC` again. |
| Same | `w5t11-a-workspace-isolated-c0e96fe3` | The remaining test passed with `TMPDIR` set to a disposable directory on `/dev/shm`. The rerun preserved test-home isolation. |

- `diff_targets_sync::set_chat_diff_target_rpc_round_trip_and_refusals` failed
  the latest-turn snapshot assertion in the full suite and passed alone.
- `workspace_files::search_index_tracks_file_changes` failed with `ENOSPC`
  while creating a test fixture and passed alone.
- `workspace_files::search_index_refreshes_on_subscription_when_watcher_exceeds_budget`
  failed with `ENOSPC` while creating test directories in both the full suite and
  the first isolated rerun. The fixture creates 8,001 directories and
  `/tmp` had fewer than 2,000 free inodes. It passed on the same SHA after the
  temporary directory change.

The reviewer cleared `c0e96fe37abb37db74b2a3cbe5ebc0281a433607` against the
original release base. The targeted suite covered schema upgrade, completion
replay after restart, revised SHAs, startup recovery of idle workers' pending
usage, and the real quota-fallback successor chain.
