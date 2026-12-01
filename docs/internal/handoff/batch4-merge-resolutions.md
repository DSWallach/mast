# Batch 4 merge resolutions

Three heads merged into `origin/v0.3.0` (94eb7f74a) with `--no-ff`, in this order: cached usage-reading, approved-build recovery, IS-T3. Each note says what both sides wanted and what was kept.

## Usage-reading

`crates/engine/src/agent_accounts.rs`: both sides added a test at the same spot in `mod tests`. The branch added `a_cached_list_serves_the_last_reading_across_a_restart`; v0.3.0 added `a_managed_probe_never_serves_a_stale_rate_limited_reading_as_current`. Kept both, each with its own `#[tokio::test]`. The struct fields (`claude_quota_account` from v0.3.0, `last_readings` from the branch) merged without conflict.

## Approved-build recovery

`crates/proto/src/agent.rs`: the Worker usage-text test builds a list of tool names. The branch added `tools::APPROVED_BUILDS`; v0.3.0 added `tools::SWAP_WORKER` to the list of named tools. Kept both.

## IS-T3

`crates/proto/src/workspace.rs`: v0.3.0 added `PEER_KEYED_CALL_V1`, the branch added `DIRECTIVE_RETIRE_V1`. Kept both constants, both entries in the advertised list, and both strings in the pinned capability test, with `peer-keyed-call-v1` first.

`crates/proto/src/work_outline_instructions/tests.rs`: both sides appended tests at the end of the file, so the hunks interleaved. Kept v0.3.0's budget-meter Manager role tests, then the branch's envelope version 2 and directive tests, unchanged.

`crates/engine/src/doc_host.rs`: both sides appended a test module at the end of the file. Kept `held_release_decision_tests` from v0.3.0 and `DirectiveDelivery` with `directive_delivery_tests` from the branch. The `source_chat_id` parameter of `queue_message_inner` (v0.3.0) and the `queue_message_core` split (branch) merged without conflict.

`crates/engine/tests/work_outline_launch.rs`: five interleaved hunks of tests appended by both sides. Kept all v0.3.0 tests first, then all branch tests, each side's items in their original order, with the shared closing lines repeated.

`crates/ui/src/snapshot.rs`: kept the branch's `ModelsEditor` preview call and v0.3.0's `MAST_PREVIEW_RESYNC=questions` variant ahead of the existing re-sync preview.

`crates/ui/src/work_outline/details_panel.rs`: the branch moved the Re-sync section out of this file into `details_resync.rs`, and v0.3.0 had edited it in place. Took the branch's removal and re-applied the v0.3.0 edit in `details_resync.rs`: the `needsDecision` headline, status word and attention tone, and the list of questions and sources shown for `readyForReview` and `needsDecision`.

`crates/ui/src/work_outline/details_instructions.rs`: the branch turned the Effective section into a collapsible `section(...)` returning `Option<AnyElement>`; v0.3.0 had changed it in place. Took the branch's structure and re-applied v0.3.0's two edits: it reads `snapshot.budgeted_instructions` (so the Manager role counts toward the meter), and a Manager role entry is not a clickable link to an item. `edited_rule_provenance` from v0.3.0 merged cleanly.
