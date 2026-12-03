# Quota turn costs

The quota broker reserves each admitted turn's expected cost until a provider
reading includes it. Before this change every turn reserved a flat 2% of the
provider's 5-hour window, scaled down for longer windows by their length. A
flat 2% missed a Fable turn by a factor of seven or more and overstated a Haiku
turn, and the length scaling counted a weekly window as 33.6 five-hour windows,
while a plan's week holds only about 7.3 of them.

The tables live in `crates/engine/src/quota_costs.rs`, one row per turn kind,
model family and provider.

## How a cost is computed

```
turn cost (share of the 5h window) = kind_usd × model_factor / capacity.reference
window share                       = turn cost × reference / capacity(window)
```

- `kind_usd` is the turn's Sonnet-equivalent list-price spend at p85.
- `model_factor` scales it to the model the turn runs on.
- `capacity.reference` is the list-price spend that fills the provider's 5-hour
  window. `capacity(window)` is the same for the window being checked: the
  week, the month (taken as the week × 720/168), or a length in between
  (interpolated). The Fable weekly window divides further by its allowance.

## Turn kinds (Sonnet-equivalent USD per turn)

Data: 5,511 Claude turns on the desktop, 2026-11-16 to 2026-12-03. Each turn's
recorded tokens were repriced as if they ran on Sonnet 5.5.

| Kind | Source rows | n | p50 | p75 | p85 | p90 | Used |
|---|---|---:|---:|---:|---:|---:|---:|
| Worker | worker | 925 | 0.18 | 0.37 | 0.54 | 0.74 | 0.54 |
| Lead | lead | 150 | 0.16 | 0.31 | 0.41 | 0.48 | 0.41 |
| Coordinator | none (uses Lead) | – | | | | | 0.41 |
| Manager | manager | 202 | 0.13 | 0.24 | 0.43 | 0.55 | 0.43 |
| Reviewer | reviewer | 179 | 0.20 | 0.32 | 0.39 | 0.42 | 0.39 |
| Verifier | none (uses Reviewer) | – | | | | | 0.39 |
| User message | direct | 85 | 0.22 | 0.47 | 0.62 | 0.74 | 0.62 |
| Steer | every steer segment | 3,970 | 0.06 | 0.12 | 0.17 | 0.23 | 0.17 |
| Optional (title) | none | – | | | | | 0.02 |

p85 is the middle of the asked-for p75–p90 band. A turn above it is covered by
the next reading, which is at most a few minutes away.

## Model factors

The factors are list-price ratios against Sonnet. Fable also carries its quota
weight, which is larger than its price ratio.

| Provider | Model | Factor |
|---|---|---:|
| Claude | Haiku | 0.074 |
| Claude | Sonnet | 1 |
| Claude | Opus | 2 |
| Claude | Fable | 7.6 |
| Claude | unnamed or unknown | 2 (Opus, the usual default) |
| Codex | Luna | 0.05 |
| Codex | Terra | 0.5 |
| Codex | Sol | 1 |
| Codex | Astra | 4 |
| Others | any | 1 |

## Capacities (list USD per window)

| Provider | 5 hours | Week | Weeks per 5h | Notes |
|---|---:|---:|---:|---|
| Claude | 730 | 5,320 | 7.3 | Fable Week allowance 0.5 of the week |
| Codex | 6.9 | 50 | 7.2 | from `used_percent` against session-log spend |
| Antigravity | 27 | 270 | 10 | uncalibrated: keeps the old 2% per 5h and 0.2% per week |

Worked examples for a 2% turn: on Claude's week it is
0.02 × 730 / 5,320 = 0.27%. On the Fable Week it is twice that, 0.55%. On
Codex's week it is 0.02 × 6.9 / 50 = 0.28%. A Claude worker turn on an unnamed
model is 0.54 × 2 / 730 = 0.15% of the 5-hour window. On Fable it is
0.54 × 7.6 / 730 = 0.56%.

## Method

1. A copy of the desktop profile (`docs.sqlite3`, journals, wake and dispatch
   logs) was taken to `/var/tmp`, and only the copy was read.
2. Each chat's provider calls were grouped into turns and steer segments, and
   the chat's role gave the turn kind. The tokens were repriced with
   `~/.mast/pricing/prices.json` for each Claude model.
3. Claude's weekly capacity came from the week's `used_fraction` rise against
   the list-price spend in the same window.
4. Codex's capacity came from its session logs. Each `token_count` event
   carries the call's tokens and the account's 5-hour and weekly
   `used_percent`, so the rise in a window, divided by the spend in it, gives
   USD per percent.

## Caveats

- The data comes from the desktop only. Laptop chats are not in it.
- Claude's 5-hour capacity was not measured directly: it is the week divided
  by Codex's measured week-to-5h ratio.
- Fable's quota weight comes from a single window sample.
- Coordinator and Verifier turns have no separate data yet. They use Lead and
  Reviewer.
- Optional (title) is an estimate. A title turn is a few thousand tokens.
- Antigravity is not calibrated.
- A steer goes into an admitted turn and is never held. It is reserved after
  delivery, so the next admission counts it.

## Follow-ups

Deferred from the review of this change:

1. Sources without an account (no probe login) all share the pool `None`, so
   their reservations and aged-reading retention count together
   (`quota_broker.rs`, `pool_of`).
2. While a reading is rate-limited, "Earliest room" at `next_poll` leaves out
   the staleness margin.
3. In-flight is now shown as the window's share, rounded to 4 decimal places.
   Check each consumer of that figure (UI, receipts, the Manager's quota
   summary) still reads it as a share of the window and not of the 5-hour
   window.
4. In `SessionsEngine::send`, the `?` returns after the queued-recovery check
   (`checked_resume_for`, `harness_for_chat_account`, `doc_handle`) still drop a
   carried "sent anyway" claim. Keep it there with `keep_undelivered_claim`
   too, as the not-stopped and recovery returns do.
