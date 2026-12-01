# Batch 5 merge resolutions

Integration branch `work/v030-batch5-integ`, started from origin/v0.3.0 at `21b581c411c9211dd8b71adaada5cf9b233aefb0`. Laptop heads came from `v030-laptop-batch5-return.bundle` (sha256 `22f6c38cff68daa553ca302dc4003ce9f79e0fbc1a744b1b139994554e78199b`).

| Order | Head | Laptop tip | Laptop base | AI trailers |
|---|---|---|---|---|
| 1 | w4t4 | `76ca99a40ddb05fa134e2a985b182040b9b93431` | `9e3ab231c` | 0 |
| 2 | p3 | `8381c43111b1c1e4a379c8885b983ed5bbc920a0` | `1f84213b5` | 0 |
| 3 | w3t2 | `1215a94610912f270782061a8736de84009803b2` | `9e3ab231c` | 0 |

| 4 | tray-popup-width | `7aa7ddb104f645d4c6a8082a079416f82613ab8c` | `6bc2c4899` (ancestor of origin/v0.3.0) | 0 |
| 5 | agy-model-quota | `997d0c824f0c31275920af5bdbccbee8da952025` | `6bc2c4899` | 0 |

Heads 4 and 5 were added to the batch after the first three were merged. Their refs are `refs/batch5/tray` and `refs/batch5/agy`.

## Rewrite of the p3 base merge

The laptop's p3 base merge `1f84213b5` (parents `337928362` and `9e3ab231c`) had an AI trailer in its message, and it was not on origin/v0.3.0. It was re-created with `git commit-tree` using the same tree and parents and a human-only message (`f28c6776d`). The two p3 commits were then cherry-picked onto it, giving `0518a4d87`. `git diff 8381c4311 0518a4d87` is empty, so the p3 tree is unchanged. The integration was then redone from origin/v0.3.0 in the same order, merging `0518a4d87` (`refs/batch5/p3-clean`) in place of `8381c4311`. The pre-rewrite integration commit `89476cd4b` is kept at `refs/batch5/integ-old-89476cd4b` for comparison only. Because the p3 side was re-created, the "p3" row's tip below is `0518a4d87`; the laptop's `8381c4311` has the same tree.

## Conflicts

None. All three merges were made by the ort strategy with no conflict markers.

- w4t4: new files under `crates/engine/src/living_docs/` plus edits in `automatic_manager_handoff.rs` and docs. No overlap with the other heads.
- p3: auto-merged `tool_catalog.rs` (one `autoApprove` description line in `hand_off_orchestrator`).
- w3t2: auto-merged `crates/engine/tests/agent_tools.rs`, `tool_catalog.rs` and `docs/mcp.md`. The `tool_catalog.rs` change is in `report_to_parent.completion`, on a different hunk from p3's.

- tray-popup-width: clean. It changes `crates/ui/src/menu_bar.rs` (2 lines) and `menu_bar/linux.rs`.
- agy-model-quota: auto-merged `work_outline_launch.rs` and `crates/ui/src/menu_bar.rs`. The `menu_bar.rs` merge is textual, with tray-popup-width on one side and agy's quota label changes on the other, so the UI tests and clippy in the gates must confirm the two still fit together. agy's first commit (`03374d539`) uses a different author email (david@cofactr.com) from the other two (d.s.t.wallach@gmail.com).

## Known interaction: autoApprove line against the Worker budget of 4100

`hand_off_orchestrator` is not in `WORKER_TOOL_NAMES` or `VERIFIER_TOOL_NAMES` (`crates/proto/src/context_slice.rs`), so the p3 description line should not count toward either budget. The w3t2 completion pointer fields do sit on `report_to_parent`, which is a Worker tool, and the laptop already trimmed that schema to fit. By inspection only. The 4100 and 2600 budget tests have not been run on the merged tree, so this needs confirming in the gates.

## Scope notes

- w4t4 puts the inventory, doc gate and dreaming pass under `living_docs/`, not in `project_document_inventory.rs` or `doc_drift.rs` as the hand-off listed. `docDeltaPaths` is a w3t2 field, and the idle-wait dreaming trigger was dropped. The Tier-A `doc_drift.rs` verifier is not in the diff.
- w3t2: the earlier 11 commits were already patch-equivalent on the base, so the head carries only the remaining work. `review_publish` stays in `WORKER_TOOL_NAMES`, which the laptop flagged as a question for David.
