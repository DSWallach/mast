# W5-T11 status (model performance statistics)

Update this file in every push to `work/v030-model-stats`. See the
[laptop handoff plan](w5t11-model-stats-macbook.md).

## Rev 7 takeover

- The MacBook worker bound `work/v030-model-stats-rev7` and rebased the
  prior branch from `6856be1bc` onto release base `6d41242db`. The
  rebased implementation tip is `f502f9542`. The credit fallback conflict
  retained both stalled-chat settlement and attempt capture.
- The landed W3-T5b base exposes the typed terminal sink and the
  `MergeQueue::record_verdict` entry point. Batch E2 owns the production
  land-plan resolver, tick driver and verdict caller. The coordinator has
  the proposed durable replay and `mast stats` upgrade acceptance case
  for reviewer agreement.
- Rev 7 A1 derivatives are in the private desktop release stash at
  `macbook-takeover-20261129/token-spend-versioned-v1/{laptop,desktop}`.
  Both checksums pass. The laptop derivative preserves 4,039 measurements
  across 3,244 turns. Eleven turns have unknown build. The desktop
  derivative preserves 765 measurements across 480 turns, all from
  0.2.82. Both sources report unknown revision throughout.
- The coordinator agreed the first release covers milestones (a) and (b)
  plus read-only `mast stats --format json`. The schema upgrade retains old
  outcomes and task runs. The merge queue commits terminal observations and
  review verdicts before the ledger writer sees them. Startup reconciles
  committed observations by attempt and verdicts by attempt, reviewer chat,
  and reviewed SHA. Pinned and infrastructure attempts stay visible without
  updating model scores. Unavailable provenance stays unknown and unavailable
  cost stays null.
- The range passes `git diff --check`. Cargo verification awaits a Fedora GO.
  E2 supplies the production resolver and verdict caller.

## Prior handoff and verification

- **Milestone:** (a) run-record schema and task capture stays open for production gate scoring. Milestones (b) through (d) stay queued.
- **Ownership:** The MacBook stopped at `05a47b8e3283e12bd073699618da50dc8d97caef` after updating the desktop runner instructions. The Fedora laptop now owns W5-T11, starting with the pending verified terminal gate integration for milestone (a).
- **Last synced v0.3.0 SHA:** `af581b02227de8992f5eb30adf702043a5823c98`, merged by the Manager at `208aaa45aa5ae50d4dd9f7787acffc7144bf1122`.
- **Tested code and review SHA:** `c0e96fe37abb37db74b2a3cbe5ebc0281a433607`. The test results below cover that candidate and the original baseline. The release merge received script help and syntax checks only.
- **Builds:** Fedora desktop slot e completed verification. No W5-T11 jobs are running. Slot f and the MacBook were unused for builds.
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

## Desktop build command

Use `scripts/remote-cargo.sh` from this branch. Homebrew Bash 5.3 printed the
usage with `bash scripts/remote-cargo.sh --help` (exit 2) and passed
`bash -n scripts/remote-cargo.sh`. Before starting, check the recorded jobs for
both reserved slots and confirm that the desktop meets the build limits in the
[laptop handoff plan](w5t11-model-stats-macbook.md#desktop-slots-e-and-f-macbook-only).

Use `--admit` for normal concurrent admission and `--quiet-window` when a
job requires an idle host. Start on `desktop` with `--owner macbook` and slot
`e` or `f`. Run one heavy job across those slots at a time. Use `--checkout`
to select an exact SHA under the slot lock, with paths relative to the remote
home and `0` for one-off, non-incremental verification. Set `tested_sha` and a unique `job_name` before running:

```sh
bash scripts/remote-cargo.sh start --admit --owner macbook \
  --checkout Work/mast "$tested_sha" Work/mast-target-e 0 \
  desktop Work/mast-wt-build-e e "$job_name" -- \
  cargo nextest run -p mast-engine --lib model_fit
```

For slot f, use `Work/mast-target-f`, `Work/mast-wt-build-f`, and `f`.

## Fedora verification

All jobs used the exact branch revision named below. Logs are on the Fedora
desktop under `/tmp/<job>.log`. These earlier runs used the separately
extracted script at `94ca40a612afa7ce90c0b8a2f4a1dbae353f0744`.

| Revision | Job | Result |
| --- | --- | --- |
| `be3d72cc16bd3f372d2c785f8ff151058ad2efda` | `w5t11-a-baseline-be3d72cc` | `cargo nextest run -p mast-engine --lib model_fit`, 50 passed. |
| `c0e96fe37abb37db74b2a3cbe5ebc0281a433607` | `w5t11-a-final-c0e96fe3` | `cargo nextest run -p mast-engine --lib --test engine -E 'test(model_fit) \| test(an_account_switch_pins_the_successor_to_that_account_through_a_retry) \| test(a_completed_lead_report_digests_as_done)'`, 57 passed. |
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

## Decision: token prices and estimated cost (2026-11-29, user decision)

This is a separate milestone, (b2), after (b). It must not hold up landing (a)+(b).

- **Source:** fetch prices from the internet and cache them locally under `~/.mast`, with the fetch time and source URL. Use LiteLLM's public `model_prices_and_context_window.json`, which is machine-readable and covers Anthropic, OpenAI and Google. Map Mast model ids to its keys, with a small override table for ids it lacks. The request is anonymous: no device id, email or project data in headers or the URL, and a generic User-Agent.
- **Sync:** automatic, once a week, and on first use when no cache exists. A failed fetch keeps the last good cache and records the error. The engine never blocks on a fetch.
- **Manual:** a "Re-fetch pricing" button in the Space root's **Models** section, next to the Space role defaults, fetches at once and shows the last-synced time, the source and any error. It is backed by an RPC/MCP trigger. Project and item pages show a read-only "Prices synced <date>" chip that links there. This matches the approved item-UI design (option A, item 48d36367). It replaces an earlier note that put the button under Settings → accounts/quota.
- **Cost:** estimated cost = input, output, cache-read and cache-write tokens × the cached price at record time. The price snapshot version is stored on the record. Cost stays empty when a model has no price; it is never guessed. Recomputing old records is optional.
- **Tests:** parsing a JSON fixture (no live fetch), the stale-cache fallback, the weekly schedule, the manual trigger, and an unknown model giving an empty cost.

Ownership: W5-T11 moved to the laptop-side coordinator on 2026-11-29. The MacBook has stopped work on this branch.

## Inputs from the item-UI scoping work (2026-11-29, before part (c))

From the item-UI scoping (item 48d36367; plan `mast-artifact:dabfa4ef04c9d6a053e93e8fee4ef3be`):

- **(c):** add a `launch_role` column to `run_records`, so statistics can be split by task role (worker, coordinator, manager, reviewer, build runner, and so on).
- **(d):** expose `RouteRequest.use_recommendations` rather than a separate Space flag.
- **Known gap:** an auto-dispatched reviewer launches with config `None`, so it gets the worker default model (`review_dispatch.rs:770`). The scoping work's T1 fixes this, tied to Batch E2's reviewer role assignment (705a987d). Fix it once and keep the two consistent; until then, reviewer rows may show the worker default model.
- **Model rule:** where a Haiku model is used (defaults, fixtures, prompts), use Haiku 5.5 (`claude-haiku-5-5`), never Haiku 4.5.
