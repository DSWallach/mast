# W3 Autonomous swap thresholds — Failure Matrix

Closes verification rows REQ-14 and REQ-15. Change: `107b78d62`, `870a9bb30`, `d1f73cf68` tightened the soft-wrap and hard-swap fractions for autonomous workers in `crates/engine/src/context_usage.rs` and `context_slice.rs`. Only the numbers moved; the governor's state machine did not.

## 1. State inventory

| State | Storage | Lifecycle |
|---|---|---|
| `ContextSwapPolicy` thresholds and per-model overrides | In memory, built at engine start | Rebuilt on restart; never persisted |
| Governor record per chat (soft-wrap done, swap attempted, saved checkpoint) | In memory in `ContextSwapGovernor` | Lost on restart; the next reading decides again from the chat's own context fraction |
| `in_flight` set and `last_warned` map in `GovernedSwap` | In memory | One swap per chat at a time; a reading that arrives meanwhile is dropped |
| Successor chat and hand-off link | Durable (`docs.sqlite3`; swap operation id derives the successor id) | Written once per operation id; replays return the same successor |

## 2. Failure matrix

Cases: **R** replay of the same swap operation, **S** engine restart, **X** stale or unusable reading or eligibility, **C** concurrent readings or competing hand-off.

| Case | Required behaviour | Test |
|---|---|---|
| **R** reading arrives again after a swap | The governor records the chat as `Swapped` in memory and ignores further readings. (`continued_elsewhere` deliberately does not count the chat's own successor.) That record is lost on restart; see the S row. | `hard_swap_checkpoints_then_swaps_exactly_once`, `a_tier_one_worker_past_sixty_percent_checkpoints_and_swaps_once` |
| **R** swap fails part way | The retry reuses the saved checkpoint on fresh effects; a checkpoint that keeps failing is bounded, then the swap goes without it. | `a_failed_swap_retries_with_the_same_checkpoint_on_fresh_effects`, `a_checkpoint_that_keeps_failing_is_bounded_then_the_swap_goes_without_it` |
| **S** restart mid-conversation | The governor starts empty. A reading above the hard fraction swaps again; whatever stops the source chat on a swap is the only guard against a second successor, and this matrix does not verify it beyond the `continued_elsewhere` check, which ignores the chat's own successor. Readings below the hard fraction do nothing, because the live hook reports no clearing support (see the "cannot clear" row). | `continued_elsewhere` rule in `live_hook`; swap tests above (restart itself untested) |
| **X** window unknown, zero, or tokens missing | `prepare` returns `None`; nothing runs. | `an_ordinary_chat_or_an_unknown_window_does_nothing_and_prepares_nothing` |
| **X** interactive chat (no parent) | Never governed, at any fraction (C1). The tighter thresholds do not reach it. | `an_interactive_chat_never_swaps_however_full_its_window` |
| **X** standing-role chat (Manager, Lead) or already handed off or continued by credit fallback | Not governed; hand-off runs through its own path. | `is_governed_worker` (same test); `live_hook` returns early for parentless chats; existing standing-role and handed-off hook tests |
| **X** harness cannot clear tool results | Soft wrap waits for the hard swap. | `soft_wrap_without_harness_support_waits_for_the_hard_swap` |
| **X** override or invalid thresholds | A per-model override moves both fractions; an invalid pair (`soft >= hard`, outside 0..1) is refused. | `a_per_model_override_moves_both_thresholds`, `invalid_thresholds_are_refused` |
| **C** two readings at once | `in_flight` lets one run; the other returns `ContextAction::None`. | `GovernedSwap::run` guard |
| **C** warnings while swaps keep failing | At most one warning per chat per minute. | `warnings_are_rate_limited_per_chat` |
| **C** model-fit ceiling | The tighter swap fractions stay at or under each tier's fit ceiling. | `model_fit/tests.rs` ceiling tests (`870a9bb30`) |

## 3. Review record

Reviewer agreement for REQ-15 is recorded by the review of the branch that landed this document (`work/v031-missing-reqs`).
