# Worker swap and hard-cap drain: failure matrix

Scope: `swap_worker` (an orchestrator moves one of its workers) and the
hard-cap drain (the engine moves a worker at a turn boundary when its provider
is at the hard cap). Both write one durable request per chat and run through
`CreditFallback::run_swap` in `crates/engine/src/credit_fallback.rs`. Tests live
in `crates/engine/tests/worker_swap.rs` unless noted.

## State that survives a restart

Per source chat, in the workspace ledger: the request (`first` slot for the
first swap, `manual` for one replacement after a cancelled first), the
transition (`started:<item>` or `cancelled`), then the progress marks `created`,
`checkpoint`, `settled`, `reported`, `failed`, and finally `terminal`. The
successor id is derived from the source id, never allocated, so every retry
lands on the same chat. The in-process `SwapClaim` only stops two tasks racing
in one process; replay never depends on it.

## Matrix

| Case | Swap path | Drain path | Covered by |
| --- | --- | --- | --- |
| Replay: same request again | Returns the recorded outcome with `replayed: true`; no second successor, no second checkpoint | A drain on a chat with a recorded first swap returns `Scheduled` and changes nothing | `a_swap_replays_provenance_and_settlement_without_starting_another_successor` |
| Replay: drain sees the same boundary twice | n/a | Boundary is a change of `last_completed_turn`; the second look finds the recorded request | `the_drain_moves_a_worker_at_its_turn_boundary_only_when_a_provider_has_room` |
| Restart after the request is acknowledged, before the turn ends | `pending_swaps` rereads unfinished request rows on boot and finishes them at the next boundary | Same record, same recovery | `an_acknowledged_after_turn_swap_recovers_on_a_fresh_host` |
| Restart after `started`, before checkpoint or launch | Transition says `started`, so recovery skips the eligibility claim, saves the checkpoint if its mark is missing, and starts the derived successor | Same | `a_swap_recovers_after_the_durable_start_before_checkpoint_or_launch` |
| Restart after the successor exists, before `settled` or `reported` | `created` mark found, so no second launch; settlement and the report are reapplied and `terminal` is written last | Same | `a_swap_replays_provenance_and_settlement_without_starting_another_successor` |
| Source starts a new turn while the swap is waiting | The swap stays `Scheduled`; `worker_swap_holds_turn` blocks new dispatches only once `started` is written, under the dispatch lock | Same | `a_swap_waits_for_the_turn_to_end_unless_asked_to_interrupt` |
| `when: now` on a running turn | Interrupts, waits up to 5 s for the turn to end, then runs | n/a | `when_now_interrupts_the_running_turn_first` |
| Queued message or command races the claim | Queue drains and `AutoMessage` or worker-work commands take a dispatch reservation; a held swap refuses with `WorkerSwapInProgress`, and `run_swap` stays `Scheduled` while a reservation is open | Same | `a_dispatch_reservation_holds_the_swap_start_until_its_turn_has_run` (reservation first: the swap waits, then starts after the queued turn), `a_queued_message_and_a_swap_racing_for_the_turn_boundary_never_both_start` (the source never starts a turn after the swap started), and the "source's next turn waits" check in `a_swap_recovers_after_the_durable_start_before_checkpoint_or_launch` (start first: the queued row waits, then goes to the successor) |
| Rows queued on, or sent to, the source after the swap started | Once the swap is `terminal` with `settled` and no `failed`, the source counts as handed off: the queue drain forwards its rows (ids kept, held notes still held) behind the successor's first command, and sends to the source follow `committed_handoff_chain` to the successor. A row the source already claimed is not forwarded. A refused, cancelled or failed swap forwards nothing and the source runs its own rows | Same | `a_row_queued_on_a_worker_during_its_swap_follows_the_work_to_the_successor`, `a_failed_swap_leaves_the_queue_on_the_worker_and_runs_it_there`, the single-run check in `a_dispatch_reservation_holds_the_swap_start_until_its_turn_has_run` |
| Missing source: chat gone, archived, on another device, no work item | Refused with a reason before any record is written | `drain_plan` returns nothing | `a_swap_can_choose_the_model_and_is_refused_outside_the_callers_scope` |
| Stale source: worker changed work item between claim and launch | `failed` and `terminal` are marked, the request is refused with "changed work items during the swap" | Same | gap, see below |
| Stale source: chat already continued by a hand-off, or an automatic hand-off is pending | Refused before the claim; after the claim the same check cancels the transition | Skipped by `drain_plan` | `swap_source_blocker` unit paths via the swap tests |
| Missing target: harness disabled or unknown managed account | Refused before the slot is claimed, so a bad request cannot use the chat's one swap | Drain only plans destinations with known positive headroom (`KnownHeadroom`) | `a_swap_can_choose_the_model_and_is_refused_outside_the_callers_scope` |
| Missing ref: no checkout, or the checkout is the home folder | The swap continues with `checkpoint: None`; the guide says the checkpoint can be absent | Same | `a_swap_saves_the_checkout_and_continues_on_the_other_harness_exactly_once` (present case); absent case is a gap |
| Competing cancellation: source becomes ineligible before `started` | `cancelled` is written once, `terminal` marked, the caller gets the blocker; the slot reopens for one explicit `manual` swap | The drain never writes `manual`; it returns `Scheduled` if a first request exists | `a_cancelled_drain_stays_cancelled_on_a_fresh_host_and_allows_an_explicit_swap` |
| Competing cancellation after `started` | Not cancellable: `started` is final, the blocker check after it either passes or marks `failed` | Same | gap, see below |
| Crash between writing `cancelled` and marking `terminal` | `pending_swaps` sees `cancelled` on an unfinished row, marks `terminal`, and skips it | Same | `a_cancelled_drain_stays_cancelled_on_a_fresh_host_and_allows_an_explicit_swap` |
| Two requests race for the slot | `ledger_claim` on the slot prefix is atomic under the launch gate; the loser reads the winner's record | A drain never replaces an existing first request | atomic claim is in the ledger; concurrent-request test is a gap |
| Target already over its cap when the swap is requested | Refused with "is at its usage cap" before the slot is claimed, so nothing is recorded and the chat keeps its one swap. Only a known reading counts: an unknown reading, and any managed account (the broker reads one login per provider), pass | `drain_plan` only plans destinations with known positive headroom | `a_swap_to_a_harness_already_over_its_cap_is_refused_before_it_claims_the_slot` |
| Target goes over its cap after `started` | `started` is final. The successor is created and its first turn stays queued behind the landed admission gate (`quota_admission::claim_submission`); `run_swap` sees the launch reply is not `Started` and returns `Scheduled`, retrying every two seconds without a second successor. The source stays blocked (`worker_swap_holds_turn`) until the reading drops, then the turn starts once and the swap completes | Same | `a_started_swap_to_a_harness_that_went_over_cap_holds_its_successor_until_the_reading_drops` |

## Known gaps

- A started swap cannot be cancelled. While the target's quota holds the
  successor, or while `create_swap_successor` keeps failing with an
  `OperationConflict` because the source's settings changed after the start,
  the source stays blocked. The over-cap refusal above narrows the quota case
  to a target that crosses its cap between the claim and the first turn; the
  configuration case has no fix yet.
- No dedicated integration test for a work item change after `started`, for an
  absent checkpoint, or for two concurrent swap requests on one chat.
