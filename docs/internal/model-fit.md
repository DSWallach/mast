# Model fit

`crates/engine/src/model_fit/` records how each model does on each kind of task
and picks the cheapest model that is still allowed to take one (design plan v3
§6.1 and §6.2). It is a library only: task launch and `swap_worker` do not call
it yet, floors are not synced between devices, and there is no UI.

## Task class

`TaskClass` (from `mast_proto`) is a role, a domain and a complexity. The domain
comes from the owned or changed paths (`classify_domain`). A glob reaches every
area that agrees with the text before its first wildcard, so `crates/**` counts
as engine code. A task that spans several areas takes the hardest one, in this
order from easiest: docs and config, mechanical refactor (any other path, or
none), MCP or CLI, GPUI, harness protocol, proto or doc schema, engine
concurrency state.

`ModelTier` `Small`, `Medium` and `Large` are the design's Tier 1, 2 and 3.

## What counts against a model

| Result | Effect |
| :--- | :--- |
| Clean pass | Counts as a passed trial. |
| Compile or test gate failure, contract or scope violation, loop or budget thrash, parent quality escalation | Counts as a failure. |
| Substantive review rejection | The first on a task is ignored; later ones by the same model on that task count, even if the task's class changed in between. |
| Quota or rate limit, auth expiry, disk hold, peer disconnect | Never counts. |
| A countable failure with peak context above the tier's ceiling | Context overload: the ticket or slice was too big. Does not count. |

The ceilings are the forced session-swap points used by context packets: 55% of
the window for Tier 1, 70% for Tier 2 and 78% for Tier 3. Unknown occupancy is not an
overload. Results that do not count leave the failure streak as it was.

## Demotion and floors

All state is per task class.

- A counted failure demotes the model when it is the second in a row, or when
  there are at least 3 trials and the failure rate is at least 0.45.
- Demotions last 7, 14, 28 and then 30 days. A demotion clears the evidence, and
  results that arrive while it runs are not collected, so the next one needs new
  failures.
- The failure rate is a plain average for the first trials, then an EWMA with
  weight 0.3. It halves every 14 days without new evidence.
- Other evidence expires after the same 14 days: only trials from that window
  count towards the 3, and a failure more than 14 days after the previous one
  starts a new streak.
- The first time a model shows a new version, its failure rate, trial count,
  demotion level and remaining demotion are halved, and its streak is cleared.
  Returning to a version seen before does nothing.
- Where that shortens a demotion that helped raise a floor, the floor's canary
  cooldown shrinks to match: it ends with the last such demotion, or at once if
  none is still running. The floor itself stays.
- Two models of one tier demoted at the same time raise the class's floor to the
  tier above.

## Routing

`ModelRouter::select` returns the cheapest `(tier, token cost)` candidate that is
at or above the floor, is not demoted, has the required capabilities, has quota
headroom and has a context window that holds the packet. `RouteRequest::min_tier`
raises the floor for one selection, for swapping a worker up a tier. When nothing
qualifies, the error gives a reason for every candidate.

Quota comes through the `Headroom` trait, and time and randomness through
`Clock` and `UniformRng`.

### Pins

`RouteRequest::item_pin` and `project_pin` (the item's wins) name a model the
router must use. A pinned selection returns that candidate as is: the floor,
demotions, quota headroom, `min_tier`, `critical` and the canary dice are all
ignored, and the ledger is neither read nor written, so a pin is never demoted,
escalated or probed. A pin missing from the candidates is
`RouteError::PinnedModelUnavailable`; the router never substitutes. The caller
supplies the pins; the work-item proto has no model-pin field yet.

`RouteRequest::experiment_pinned` mirrors `WorkItemTaskSpec::experiment_pinned`
(the `S`/`V` scorecard items). Such a request needs a pin
(`RouteError::ExperimentWithoutPin` otherwise), so it never gets a canary, an
auto-escalation or a model change. Recording its outcomes into the ledger is the
caller's to skip.

### Canary probes

Floors come down only through canaries. A selection may probe one tier below the
floor when the demotions that raised it have run out, the task is not critical,
and an otherwise eligible model there has used less than half its quota cap. One
such selection in ten is a probe. The caller records its outcome with `canary`
set. Two clean probes in a row lower the floor one tier. A probe is clean when it
passes on a task that review never rejected. Any other result restarts the count,
including a context overload or a first review rejection, except an
infrastructure failure, which changes nothing.

## Storage

`<profile_store>/model-fit.sqlite3`:

- `model_outcomes`: append-only, one row per observation. `outcome_id` is unique,
  so recording an observation twice has no further effect.
- `model_fit_aggregates`: current state per task class and model.
- `task_class_floors`: floor, canary cooldown and clean-probe count.
- `floor_raisers`: the demotions behind each floor's cooldown.
- `model_versions`: versions each model has been seen running.
- `run_records`: local task and review records. A review records its full
  reviewed SHA, reviewer harness, model and effort, cross-family status,
  implementing run, and approval. It also records counts from the matching
  immutable review snapshot when available. Finding severities are trimmed and
  matched case-insensitively. Both `med` and `medium` count as medium, and
  unrecognized values count as other.
- `run_observations`: separate completion, interruption and verified gate
  observations. Completion reports deduplicate by tested SHA. A later distinct
  SHA becomes the current completion for that run. Hand-offs deduplicate by
  source and successor chat. They keep the original completion operation ID
  when recorded and leave usage on the source run.
- `run_usage_snapshots`: final totals for attempts captured during an active turn.
- `model_fit_runs`: joins those records and resolves predecessor links even
  if the successor reported first. Timing and token totals cover the window
  through the first recorded observation.
- `run_terminal_attempts`: one row per merge-queue attempt with its terminal
  result, attribution, tested SHA, and full landing SHA when present. Accepted
  and landed are separate observations. An explicit retry from the same chat
  gets a separate attempt and can earn its own outcome.

Schema v2 adds run storage. Schema v3 adds terminal attempts and `build` and
`build_revision` provenance. Schema v4 adds terminal metering evidence.
Schema v5 gives hand-offs a separate observation keyed by successor and
rebuilds the run view. Schema v6 adds `launch_role` and the cost columns
(`est_cost_micros`, `price_version`, `price_fetched_ms`) to runs and usage
snapshots and rebuilds the view again. Upgrades preserve existing outcomes, receipts and floors. Older rows have
gaps in the new evidence. Missing provenance is `unknown`. Build revision
identifies the Mast build that observed the event. The tested and landing
SHAs identify commits in the project's repository.

Task runs are captured on completion reports, credit or context successors,
and orchestration hand-offs. The merge queue saves terminal transitions and
review verdicts before the ledger writer receives them. Startup projects
missing observations by queue attempt and by attempt, reviewer chat, and
reviewed SHA for verdicts. Verified gate results and queue outcomes share one
score key per attempt. Pinned and infrastructure attempts stay visible with
`excluded` attribution. Their results do not change model scores.

Token totals use the local token-usage ledger and its existing measurement
precedence. If the chat is still running when it reports, usage is sampled
when that turn settles. Cost is null when no estimate is available.

### Cost and launch role

`launch_role` is how the chat was launched (`worker`, `reviewer`, `coordinator`
and so on), stored once on the registry chat row as the raw field `launchRole`
(first writer wins, not a typed `Chat` field) and copied into
`run_records.launch_role` at the first insert. A chat launched without one
records NULL; the role is never inferred.

Cost is tokens times the cached price at record time, in integer millionths of
a US dollar, stored with the `price_version` and `price_fetched_ms` it used.
A NULL token count gives a NULL cost. A zero count for a priced model is a real
zero. Rounding is half up, applied once to the sum. Reasoning tokens are not
billed separately. An unpriced model, or no price cache yet, leaves cost empty.
A later price refresh never rewrites a stored cost.

The record that prices is the complete observation: the run's own insert when
it carries usage, otherwise the `run_usage_snapshots` row written when the turn
settles. The view takes the snapshot's cost over the run's, the same way it
takes its tokens. A record is priced at most once.

Prices come from LiteLLM's public price list, fetched anonymously, with a small
model-id override table, and cached under `<data dir>/pricing` (`prices.json`,
`status.json`, `fetch.lock`). The cache is written to a temp file, synced,
renamed, and the directory synced. The engine syncs on first use and weekly; a
failed fetch keeps the last good cache and backs off. `MAST_PRICE_SYNC=off`
disables the background sync. `RefetchPricing` (the Space root's "Re-fetch
pricing" button, the `refetch_pricing` MCP tool) fetches now, and
`GetPricingStatus` reports the cached version and last outcome.

`mast stats` and the `model_stats` MCP tool also return `roles`: task runs
grouped by `launch_role` (null for none) with run counts, summed known tokens
(`*_known_runs` say how many runs each covers), summed cost over `priced_runs`,
`unpriced_runs`, and the `price_versions` involved. `mast stats --bundle <dir>...`
compares exported analytics bundles without resolving a profile. Bundles carry
no cost, price or role data.

`mast stats --format json` reads the active profile's ledger without upgrading
it. The report includes `ledger_available`, `runs` (task runs and review
records), `terminal_attempts`, and `outcomes`. An absent ledger returns
`ledger_available: false` with empty arrays. Reading a frozen ledger twice
returns the same report, including usage totals and outcome IDs.

Each run also reports `successor_chat_id`, `link_kind` and
`handoff_operation_id`. The first two name the chat that took over and how
(`credit_fallback`, `context_swap` or `handoff`), and are null for a run with no
successor. `handoff_operation_id` is set only when `link_kind` is `handoff`. It
is the operation ID the hand-off was recorded under, or `unknown` when the
ledger has no evidence of one, for example a hand-off recorded before schema v5.
Replaying or restarting a hand-off to the same successor adds no second
observation, so a source run has one hand-off per successor.

The stats view joins only the newest hand-off observation for each source run
(`stats.rs:133-158`, `runs.rs:114`). If one source run handed off to more than
one successor, only the latest successor appears on that run's row. The earlier
observations stay in `run_observations` and still link their successors back to
this run through `predecessor_record_id`.

Runs expose the recorded task-class role, context window, elapsed milliseconds
and observation time. The terminal marker saves the owning device and, when
the completion created the attempt, its operation ID. An older terminal marker
without these fields leaves them `unknown`. A later binding to an
existing attempt leaves the original evidence intact. Package identity remains
`unknown` until the producer supplies it. Elapsed values and receipt times
are in milliseconds. The rate date is the day the price list was fetched, and
stays `unknown` when the run has no price.

The acceptance receipt references the active approved review and its exact
reviewed SHA. A rebuild can reuse approval of the tested commit. A review of
a discarded candidate remains in the review records. Landing has its own
receipt with the target ref, full landing SHA and recorded time. A cancelled
attempt can retain its acceptance. When the queue verifies that the candidate
already reached the target, it records a landing. A force-cancel with an
unreadable repository stays cancelled and unscored after the repository
becomes accessible again.

An explicit same-commit resubmission can identify a prior gate failure or
infrastructure failure by its typed terminal outcome. The gate failure
identifies a tested rerun. Code repair needs independent evidence. Automatic
target requeues are counted separately.

A database written by a newer schema version is refused.

## Context swap

A chat that fills its context window is swapped for a fresh session before it
fails. The code is `context_usage::swap`.

The fractions below are of the limit in force, not the model's native window.
A Claude work-item launch that chooses no `contextWindow` runs at 200K
(`model_defaults::CLAUDE_DEFAULT_CONTEXT_WINDOW`, 250K before the Nov 29–30
2026 token spike; see the plan artifact `f83291625e62efb0613c4ca8352ea0c9`). A
larger window is an explicit choice: `contextWindow` on `create_chat` or
`hand_off_orchestrator`, or the composer's Context Window picker.

| Tier | Soft wrap | Hard swap |
| --- | --- | --- |
| Tier 1 (small) | 0.40 | 0.55 |
| Tier 2 | 0.55 | 0.70 |
| Tier 3 | 0.65 | 0.78 |

- At the soft-wrap fraction the governor clears old tool results (or swaps in
  replay references) in place, once per chat. A harness that cannot do that is
  left alone until the hard swap.
- At the hard-swap fraction it saves a task checkpoint, then starts the
  successor through the hand-off path. Each step runs once per chat; a failed
  step is retried by the next reading, and a saved checkpoint is not saved again.
- A swap changes the session, never the model. An experiment-pinned item is
  swapped like any other and keeps its model.
- Thresholds can be overridden per model with `ContextSwapPolicy::set_override`.
- Overload stays separate from the model: the governor never writes to the
  ledger, and a failure above the tier ceiling is `ContextOverload`.

`LiveContextSwap` is the real effect: it saves the checkpoint with
`task_checkpoint::save`, then continues through `create_credit_successor`, the
successor path credit fallback uses (it keeps the chat's model and options,
moves workers and wakes, and keeps the old chat). The successor's operation id
comes from the chat, so a repeat after a restart replays. No harness exposes
in-place clearing yet (`harness_supports_clearing` is false), so today the hard
swap does the work.

The governor is called from the sessions engine on every context-usage update
(`SessionsEngine::set_context_swap`, installed at assembly). Only orchestration
workers (chats with a parent, not standing roles) are governed, and only in a Space with a `modelFitPolicies` row (read by Space id;
its `minTier` sets the tier). Every other chat is untouched, and so is a Space
whose policy has not been synced to this device.

Assumed row convention (nothing writes these rows yet; the per-Space policy
sync must match it or change `live_hook`): kind `modelFitPolicies`, row id =
the Space id, and a camelCase `minTier` field (`small`, `medium` or `large`)
that sets the tier. A missing or unreadable `minTier` reads as `small`.

A swap also stops the source chat (`SessionsEngine::interrupt`), so two agents
never share a worktree, and the source is recorded as handed off. Skipped
entirely: a chat that is already handed off, one credit fallback already
continued (its `credit-fallback-succ` ledger key), and standing-role chats
(Managers and Leads). The swap writes the same key, so a later credit fallback
on the source makes no third chat. A failed checkpoint is retried a few times;
after that the swap goes ahead without one and the successor's prompt says so.
A replay of the same operation after a restart accepts a prompt that differs
from the first.

Not done yet: reading the overrides from the Space's model-fit policy (the
policy has no threshold fields, which need proto, and is not synced between
devices). The ceiling used for attribution is still the tier's, not a
per-model override. Follow-up: a test that dropping `EngineCore` frees the
engine graph.

## Recommendations

`model_fit::recommend_role` turns the ledger into one suggestion per launch
role. It is a read-time projection over the rows `read_model_stats` already
loads: the schema stays at version 6 and nothing is written.

- Scope: the project's rows first; when they are too few, the whole Space,
  labelled "from all projects".
- Weights: a 14-day half-life, and rows from an older model version count
  half. Canary and pinned runs and duplicate rows do not count.
- Worker and Verifier: the Wilson lower bound of the success rate; among
  models within `MARGIN_PP` (5 points) of the best, the cheapest wins.
  Reviewer ranks by yield (high and medium findings), cross-family first,
  with a 0.25 margin. Lead, Manager and Coordinator get window advice only.
- Escalation guard: a model whose runs escalate more than 20% is dropped;
  exactly 20% stays.
- Confidence: Low under 15 weighted runs, Medium from 15, High from 30 with
  at least half of them recent and 10 on the current version.
- Window: the smallest window whose p90 peak context, over at least 5 peaks,
  stays under the ceiling. With 10% or more overloads only larger windows are
  considered. No catalog exposes offered windows, so the windows the model's
  own rows ran with are used. "Latest version" is likewise derived from the
  rows' own versions.

`model_stats.recommendations` holds at most one entry per role, at most three
runner-ups each, a `why` of at most 240 characters, and stays under 8 KB.
`get_model_recommendations` takes a Space, an optional item (whose project and
effective settings choose the scope) and optional roles; it is forwardable to
a peer like `model_stats`. A suggestion equal to the current setting is
absent, and a dismissed one stays hidden until its fingerprint changes.

The UI keeps its current suggestion source when the fetch fails, including
`unknown method` from an older peer, and asks again when the scope or target
device changes and after any successful settings write (Accept, Dismiss or a
chip edit). The UI test filter is `models_section`.

A run's Space is read from its own terminal attempt, or, for a review run
(which has none), from the newest attempt of the task it reviewed; a run whose
Space cannot be found is not counted for any Space.

Known gap: window advice for Lead, Manager and Coordinator needs a peak context
and a scored attribution, and both exist only on a scored outcome, which is
written only for a landing terminal attempt of a task (`capture.rs`, `kind='task'`).
Roles that never land stay `Collecting` with no runs. A follow-up should record
the peak for those roles directly.

## Subagents

Every Claude run starts with `CLAUDE_CODE_MAX_CONCURRENT_SUBAGENTS=2` and
`CLAUDE_CODE_MAX_SUBAGENTS_PER_SESSION=8` (`harness::claude::subagent_limit_env`).
A subagent runs on its parent's model and window and re-reads its own context on
every call, so fan-out multiplies spend: on Nov 30 2026 subagents used 1.10B
tokens, 19 times the Nov 25 level, one worker 373M across 15 of them (plan
artifact `f83291625e62efb0613c4ca8352ea0c9`). Set either variable in the
engine's environment (for example the service unit or the shell that starts
`mast`) to override it; a value already there is passed through unchanged.

Review prompts Mast writes (PR reviews and review dispatch) also carry
`pr_review_launch::REVIEW_NO_SUBAGENTS_NOTE`: the reviewer reads the diff itself
and starts no subagents.
