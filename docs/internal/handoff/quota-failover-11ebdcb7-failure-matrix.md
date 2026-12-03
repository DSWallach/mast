# Quota Failover Explanations & Reviewer Stay-Put (`11ebdcb7`, landed `1a83f6597`) — Failure Matrix & Post-Rebuild Smoke Checklist

Retrospective failure matrix and post-rebuild smoke checklist closing the verification gaps for item `11ebdcb7` (covering `cb2a5a9f`), landed on `origin/v0.3.1` at `1a83f6597`.

Touched files:
- `crates/engine/src/quota_broker.rs` (`preview_launch_scoped`, `RerouteWhy`, directed rounding / cap-edge inequalities, `status_payload` `current` + `win` fields under 700 B)
- `crates/engine/src/quota_probes.rs` (`QuotaService::admit_launch`, `LaunchQuota::Reroute(HarnessId, RerouteWhy)`)
- `crates/engine/src/work_outline_launch.rs` (reviewer stay-put when `why.pinned_fits`, `Quota:` reroute detail note, refusal message)

## 1. State Inventory (Durable vs Ephemeral)

| State | Storage | Lifecycle |
|---|---|---|
| `BrokerConfig` (policy, soft/hard caps, per-provider caps) | Persisted in Space/engine settings | Loaded on start; validated before `set_config` |
| Chat `config.harness`, `config.model`, `launch_role`, `session_commands` | Durable in `docs.sqlite3` | Written atomically per `operationId`; never overwritten on replay |
| `QuotaBroker` provider readings (`last_polled`, `reading`, `needs_sign_in`), `current`, `rr_weight`, in-flight `reservations` | In-memory only | Cleared on engine restart; rebuilt from fresh probes + active turn permits |

## 2. Failure Matrix

Cases: **R** = replay of the same operation, **S** = engine restart, **X** = stale or missing reading / sign-in / cap edge, **C** = competing cancellation or concurrent admission.

### A. Launch Preview & Balanced Failover (`preview_launch_scoped` / `admit_launch`)

| Case | Invariant / Required Behaviour | Automated Test Coverage |
|---|---|---|
| **R** (Replay) | Retrying `create_chat_for_work_item` with the same `operationId` after a rerouted or stayed-put launch returns the existing chat without calling `gate.admit(...)`, taking a second reservation, or moving the harness. | `work_outline_launch::launch_quota_tests::the_quota_gate_refuses_reroutes_and_gives_back_a_failed_launch` (extended for stayed-put reviewer replay) |
| **R** (Partial failure replay) | If a launch fails after `LaunchStep::RegistryPersisted` (before the first command is queued), its reservation is released, the persisted `chat.config` is kept, and a retry requires a fresh admission before queueing the command. | `work_outline_launch::launch_quota_tests::the_quota_gate_refuses_reroutes_and_gives_back_a_failed_launch` |
| **S** (Restart) | After engine restart, `QuotaBroker` starts with `current = None`, empty readings, and empty reservations. Before any probe succeeds, `preview_launch_scoped` returns `(Decision::Freeze, None)`, which `admit_launch` maps to `Proceed` (it never invents a reroute), and send-time admission (`dispatch_exact_configured` / `TurnGate`) fails closed with `reservation = None` until a fresh reading arrives. Persisted chats keep their stored harness and `launch_role`. | `quota_broker::tests::fresh_broker_after_restart_fails_closed_until_polled_and_missing_pinned_never_stays_put`; `quota_probes::tests::unknown_usage_holds_a_launch_without_reserving` |
| **X** (Stale reading) | A reading past the stale threshold (or past its window reset) is excluded from `dispatchable_in_for_model`, sets `pinned_fits = false` even when `used + in_flight + cost < hard_cap`, and names `"reading is stale"` (never `"is capped"`). | `quota_broker::tests::a_stale_reading_is_called_stale_not_capped` |
| **X** (Missing reading / needs sign-in / unreadable) | Missing/empty readings set `pinned_fits = false` with `"has no usable reading"`; `ProbeError::NeedsSignIn` sets `pinned_fits = false` with `"needs sign-in"`; unreadable figures set `pinned_fits = false` with `"has an unreadable usage figure"`. None is mislabelled `"is capped"`. | `quota_broker::tests::fresh_broker_after_restart_fails_closed_until_polled_and_missing_pinned_never_stays_put`; `quota_broker::tests::needs_sign_in_pinned_provider_sets_pinned_fits_false_and_names_sign_in` |
| **X** (Cap edge & rounding) | Figures round in the direction of the verdict (up on refusal, down on fit), never print `-0%` or a blank window label, and show exact `>` / `>=` inequalities at the cap boundary so numbers never contradict the verdict. `status_payload()` stays `< 700` bytes even with worst-case escaped window labels. | `quota_broker::tests::a_refusal_shows_figures_rounded_the_way_the_verdict_leans`, `a_cap_edge_refusal_shows_the_inequality`, `a_model_less_launch_names_the_limiting_window_and_the_launch_cost`, `worst_case_payload_stays_under_700_bytes`; `quota_probes::tests::a_cost_edge_launch_is_not_held_for_being_over_the_cap` |
| **X** (Sticky current provider & eligibility) | When `current` is healthy under the soft cap, sticky failover explains why `current` was preferred and states that the pinned provider still fits (`pinned_fits = true`). When `current` leaves rotation (past soft cap, ineligible, or capped), the note names the exact reason. | `quota_probes::tests::a_sticky_reroute_says_the_pinned_provider_still_fits`; `quota_broker::tests::a_healthy_current_provider_outside_eligibility_is_not_called_past_the_soft_cap`, `leaving_a_current_provider_past_the_soft_cap_restricts_the_rotation`, `a_capped_current_provider_is_called_capped` |
| **C** (Competing cancellation & admission) | Send-time admissions serialize under the broker lock and never overshoot the hard cap. Releasing a cancelled launch's reservation immediately restores headroom for waiting launches; replaying `release(id)` twice is a no-op and never reduces another launch's reservation. | `quota_broker::tests::competing_cancellation_and_duplicate_release_preserve_other_reservations_and_unblock_waiting_launch`, `burst_reservations_stop_dispatch_overshooting_hard_cap`, `concurrent_dispatch_never_overshoots_the_hard_cap` |
| **X** (Quota override: `overridden`) | A launch under the quota override (ignore limits) runs on its assigned provider past the caps and reserves nothing; `preview_launch_scoped(.., overridden = true)` returns `(Dispatch(pinned), None)`, so `admit_launch` returns `Proceed`. The pin fails over only once the provider is truly exhausted. | `quota_broker::tests::overridden_launch_stays_pinned_until_exhausted_then_fails_over`, `override_skips_caps_and_reservations_only_for_its_scope`; the `admit_launch` mapping itself is untested (code path only) |
| **X** (`allow_reroute = false`) | `create_chat_for_work_item` sets `allow_reroute` only for a new chat with no pinned account (`existing.is_none() && account_id.is_none()`). With it false, `admit_launch` returns `Proceed` before building a broker, so replays and account-pinned launches never reroute. | Untested (code path only) |
| **X** (Poll or broker failure) | If the broker cannot be built or `poll_for_dispatch` fails, `admit_launch` returns `Proceed`; send-time `TurnGate` admission is the backstop that fails closed. | Untested (code path only) |
| **X** (`matches_account` filtering) | Only providers in `eligible` whose default account matches the broker's tracked account for that provider (`matches_account`) are passed to `preview_launch_scoped`; a provider on another login is never a reroute target. | Untested (code path only) |

### B. Reviewer Stay-Put (`work_outline_launch.rs`)

| Case | Invariant / Required Behaviour | Automated Test Coverage |
|---|---|---|
| **R** (Replay) | A reviewer that stayed put (`pinned_fits = true`) keeps its pinned harness and `launch_role = "reviewer"` on replay without a second admission or `Quota:` note. A reviewer refused with `LimitExceeded` (`pinned_fits = false`) creates no chat row; retrying the same `operationId` once room opens succeeds on the pinned harness. | `work_outline_launch::launch_quota_tests::the_quota_gate_refuses_reroutes_and_gives_back_a_failed_launch` |
| **S** (Restart) | After restart, before probes complete, `admit_launch` returns `Proceed` and send-time `TurnGate` holds the reviewer on its pinned harness until a fresh reading confirms headroom. | `quota_broker::tests::fresh_broker_after_restart_fails_closed_until_polled_and_missing_pinned_never_stays_put` (asserts the broker's `Freeze`); the `Proceed` mapping is `admit_launch`'s `_ =>` arm, untested at this layer (code path only) |
| **X** (Stale / capped pinned harness) | If the reviewer's pinned harness has a stale, missing, signed-out, or capped reading (`pinned_fits = false`), the launch is refused with `WorkOutlineErrorCode::LimitExceeded` carrying `why.detail` (naming `stale` / `capped` / `needs sign-in`), and no chat is created. | `work_outline_launch::launch_quota_tests::the_quota_gate_refuses_reroutes_and_gives_back_a_failed_launch` (stale reviewer refusal + retry) |
| **C** (TOCTOU between preview and send-time admission) | If `preview_launch_scoped` returns `pinned_fits = true` (reviewer stays put) and competing launches fill the harness before the reviewer's turn reaches `TurnGate`, send-time `dispatch_exact_configured` still holds (`Decision::Freeze`, `reservation = None`) and never overshoots the hard cap. | `quota_broker::tests::a_reviewer_told_to_stay_is_still_checked_at_admission` |

## 3. Post-Rebuild Live Smoke Checklist (Run After Desktop & Laptop Engine Restart)

Run this checklist **after** David restarts the Mast app / headless daemon on a build containing `origin/v0.3.1` (`>= 79f9bf612`) plus `work/v031-landed-verif`:

1. **Confirm running build & M0 `build_revision` (laptop & desktop):**
   - Trigger one normal turn on laptop and one on desktop.
   - Verify non-`unknown` 40-hex SHA in both ledgers:
     ```sh
     sqlite3 -readonly ~/.mast/profiles/local/token-usage.sqlite3 \
       "SELECT json_extract(context,'$.build'), json_extract(context,'$.buildRevision'), COUNT(*), MAX(at) FROM turns GROUP BY 1, 2 ORDER BY MAX(at) DESC LIMIT 5;"
     sqlite3 -readonly ~/.mast/profiles/local/model-fit.sqlite3 \
       "SELECT build, build_revision, COUNT(*) FROM run_records GROUP BY 1, 2;"
     ```
   - Expected: newest rows on both hosts show `0.3.1` (or `0.3.0` pre-bump) with the exact built commit SHA, never `unknown`.

2. **Inspect live `quota_status` payload:**
   - Call `quota_status` (or inspect `QuotaBroker::status_payload` via engine logs/UI).
   - Expected: serialized JSON `< 700` bytes; includes `"current"` (slug or `null`), per-provider `"used"`, `"win"` (limiting window label), and `"stale": true` only when a reading is genuinely stale.

3. **Verify Claude Code launches are no longer falsely refused under `BalancedFailover`:**
   - Ensure Claude Code usage is below its hard cap (e.g. `< 85%`) while Codex or Antigravity is near/over cap (or while Codex is `current` under the 78% soft cap).
   - Start a disposable autonomous worker chat targeting Claude Code.
   - Expected:
     - If Claude Code is selected: chat starts on `claude-code` with no `Quota:` reroute note.
     - If sticky `BalancedFailover` keeps another healthy `current` provider: chat starts on that provider AND the `Quota:` note explains the sticky rule with real percentages (`"Claude Code fits (...)"`) and **never** says `"was over its cap"`.
     - If Codex/Antigravity are capped while Claude Code has headroom: chat lands on `claude-code` (not Antigravity).

4. **Verify cross-family reviewer stay-put:**
   - While another provider is `current` (under soft cap) and Claude Code is healthy (`< 85%`), dispatch a reviewer chat pinned to Claude Code (`launchRole: "reviewer"`).
   - Expected: reviewer starts on `claude-code` (not refused with `LimitExceeded`, not moved to `current`, no `Quota:` reroute note).

5. **Verify accurate stale/capped wording (opportunistic or fault check):**
   - If any provider reading is stale or at cap during the smoke, confirm logs/refusal text says `"reading is stale"` vs `"is capped"` vs `"fits only without the launch cost"` accurately with directed-rounded numbers matching the verdict.

6. **Record evidence:**
   - Report the observed SHAs, `quota_status` byte length, and pass/fail of steps 1–5 to chat `395f815d` so the `quota fix 11ebdcb7` live-smoke row and `M0`/`W7` `build_revision` rows can be flipped to `✅`.
