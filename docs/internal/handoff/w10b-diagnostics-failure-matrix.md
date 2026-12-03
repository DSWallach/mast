# W10-B Context profile diagnostics — Failure Matrix

Closes verification row REQ-70. Durable state: `diagnostics` and `usage_agents` rows written by `TokenUsage::record_profile_diagnostics` (`crates/engine/src/token_usage.rs`) from the `artifact_get_plan` reply (`crates/engine/src/agent_tools.rs`). Also covers REQ-66 (unknown capability logs once).

## 1. State inventory

| State | Storage | Lifecycle |
|---|---|---|
| `diagnostics` rows, category `context_profile` | `token-usage.sqlite3`, keyed by turn id | Replaced as a set on each compile for the active turn; deleted with the chat's turns |
| `usage_agents` rows, kind `context_profile:*` | Same database | Replaced with the diagnostics, in the same transaction |
| Active run and its observed turn id | In memory (`inner.active`) | Cleared on restart; a write for a run that is no longer active is dropped |
| Warned-once set for unsupported capability names | In memory, per process (`first_unmapped`) | Resets on restart; one warning per harness and name per process |

## 2. Failure matrix

Cases: **R** replay (same compile arrives again, or tool call retried), **S** engine restart, **X** stale or bad input, **C** concurrent writers or a replacement run.

| Case | Required behaviour | Test |
|---|---|---|
| **R** recompile in the same turn | Rows for the turn are deleted and rewritten in one `BEGIN IMMEDIATE` transaction; the count after a retry equals the count after one compile. | `profile_recompile_replaces_only_the_current_turn_and_dedupes_retries` |
| **R** write fails | The transaction rolls back, `capture_failures` increments, one warning is logged. The old rows stay, never a mix. Not covered by a test (code path only). | `record_profile_diagnostics` error path |
| **S** restart | The active-run map is in memory only, so after a restart a late write for a pre-restart run is dropped. Rows already committed stay. The warned-once set is empty, so each unsupported name warns once more. | `an_unknown_capability_logs_once_and_never_fails_the_launch` (restart reset itself is code path only) |
| **X** unknown capability name | Parsed as `Capability::Unknown`, logged once per harness, maps to no tool, never fails the launch. | `an_unknown_capability_logs_once_and_never_fails_the_launch`, `an_unknown_capability_maps_to_no_tool_and_keeps_the_known_ones` |
| **X** bad `AGENTS.md` tags or `context.toml` keys | Reported in `profileDiagnostics`; the compile still returns what it can. | `bad_tags_are_reported_and_never_fail`, `a_bad_tag_and_bad_toml_are_reported_not_silent` |
| **X** slice left out of the packet | Rows are written with zero delivered bytes and stage `dropped:packet`. | `an_oversized_profile_slice_is_left_out_and_the_reply_says_so` |
| **C** late tool reply after a replacement run | The write carries the run id; it is dropped unless that run is the chat's active one, so a stale reply never lands on the replacement run. | Run-id guard in `record_profile_diagnostics` (code path only; the existing test uses one run id) |
| **C** other turns' rows | Deletion is scoped to the turn and to `category`/`kind GLOB 'context_profile:*'`; other categories and turns are untouched. | same test |
| **C** harness differences | The compile takes no harness input. The golden locks the compiled envelope text only; how each harness delivers it is not covered here. | `compiled_envelope_text_is_harness_independent_and_locks_compiled_text_only` |
