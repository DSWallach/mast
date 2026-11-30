# Claude session and weekly usage from CLI frames: feasibility (2026-11)

Status: design only, no code. Base `b2ae08f03`. Question: can Mast show the Claude 5-hour session and weekly utilization from data the CLI already hands us, instead of (or in front of) the OAuth usage poll?

## Conclusion

The installed CLI (2.1.329) does emit both readings on its stream-JSON `rate_limit_event` frame, even when nothing is rejected. It is not a documented or versioned contract, and the repo's own 2.1.228 fixture lacks the fields. So this is **a promising, undocumented source, not a supported one**. Recommendation: do not build it now. Ship it later as an opportunistic, schema-guarded *supplement* to the existing `/api/oauth/usage` poll, after the open questions below are answered. The OAuth endpoint stays the source of truth.

## Precise source

`crates/harness/src/claude/mod.rs` spawns `claude -p --output-format stream-json`; frames are parsed in `wire.rs` and normalised in `normalize.rs`. The only frame that can carry window state is `rate_limit_event`. Today `wire.rs::RateLimitInfo` reads just `status`, `rateLimitType` and `resetsAt`, and `normalize.rs` (`Frame::RateLimit`) drops everything except `status == "rejected"`, which becomes an `AgentEvent::Error` (`usage_5h`, `usage_weekly`, ...). `usage.rs` only handles token counts (`modelUsage`, assistant `usage`) and has no window data. Token counts cannot be converted to a plan percentage: the plan quota is not published.

## Evidence from real frames

One live run on this laptop (`claude -p --output-format stream-json --verbose --max-turns 1 "say ok"`, CLI 2.1.329). Frame types seen: `system`(init), `assistant`, `rate_limit_event`, `result`. The `rate_limit_event` carried (account data absent from the frame):

```json
{"type":"rate_limit_event","rate_limit_info":{
  "status":"allowed","rateLimitType":"five_hour","resetsAt":1796071200,
  "overageStatus":"rejected","overageDisabledReason":"org_level_disabled","isUsingOverage":false,
  "unifiedWindows":{
    "five_hour":{"utilization":0.38,"resetsAt":1796071200,"status":"allowed"},
    "seven_day":{"utilization":0.58,"resetsAt":1796367600,"status":"allowed"}}},
 "uuid":"...","session_id":"..."}
```

So both windows, with a utilization number and a reset time, arrive on an ordinary successful turn. Caveats, all unresolved:

- **Version drift.** The checked-in fixture `crates/harness/tests/fixtures/claude/live-2.1.228-background-subagent.jsonl` has a `rate_limit_event` with *no* `unifiedWindows`. The field appeared somewhere between 2.1.228 and 2.1.329. Nothing in `claude --help` mentions it.
- **Units.** 0.38 looks like a 0-1 fraction, while `/api/oauth/usage` uses 0-100 (`agent_accounts.rs::claude_usage_windows` divides by 100). I did not cross-check against the endpoint (that would mean calling the HTTP API directly, which was out of bounds), so the scale is an inference from one sample.
- **Sample size.** One frame, one account, one plan type. No data on whether the frame is emitted every turn, only on some turns, whether other `seven_day_*` buckets (Opus/Sonnet) appear, or what a non-subscription (API key / Bedrock) session emits.
- **Freshness.** The frame reflects whatever the CLI last learned from response headers; its age is unknown to us beyond receipt time.

## Account attribution

Frames contain no account id. Attribution has to come from Mast's side: a session is spawned with a managed account home (`crates/harness/src/claude/mod.rs` ~L164, `account_home::apply`), and `agent_accounts.rs` keys slots by `account_key`. A reading must be stored under the `account_key` of the home the session was spawned with, captured at spawn, never by "whichever account is active now" (the active login can change mid-session). Sessions on the unmanaged default home map to the detected active account. If the key is unknown, the reading is discarded. A resumed session under a different home must not inherit the prior reading.

## Security and privacy

- Utilization and reset times are not credentials, but they are account-scoped usage data: store them only in the existing per-account store, log counts/keys at most, never the raw frame.
- No tokens are needed: the CLI already authenticated. This avoids reading the access token for this path, which is a plus over the OAuth poll (`claude_usage_request` sends the bearer token and the `anthropic-beta` header).
- No TLS interception and no header sniffing: the source is a frame the CLI itself prints.
- Parse defensively: the frame is untrusted JSON. Unknown keys ignored, non-finite or out-of-range numbers rejected (not clamped into plausibility), and never fabricate a window that is missing.
- My evidence frame is reproduced with ids redacted; the run contained no tokens or emails.

## Persistence and staleness

Existing state: `ClaudeUsageGate.last_good` in `agent_accounts.rs` is in memory only, keyed by *access token* (lost on restart, and on token rotation), with a 60 s reuse gap and a 30 min stale limit. `UsageSnapshot.stale_for` and `usage_notes` drive the "showing a reading Ns old" text.

Proposed: persist the last good per-window reading per `account_key` (value, `resetsAt`, observed-at wall clock, source = `session` | `oauth`). Display rules:

- Always show age ("as of 14 min ago") once older than about a minute; the source is shown in a tooltip.
- A window whose `resetsAt` is in the past is shown as "reset, unknown" rather than the old value (the real value is probably near 0, but that would be fabricated).
- Out-of-order: keep the reading with the newest observed-at *and* never let an older `resetsAt` replace a newer one for the same window; a decrease in utilization with an unchanged `resetsAt` is suspicious and is accepted only from the OAuth source.
- Partial frames (only `five_hour`): update that window only; the weekly stays at its own age.
- Persisted data must expire (suggest 7 days, the weekly window length) and be dropped on logout or slot removal.

## Fallback and backoff

Order: fresh session reading (younger than the 60 s gap) -> OAuth poll through the existing gate (60 s min gap, 2 min doubling to 30 min on 429, `Retry-After` honoured) -> persisted last good with explicit age -> "unavailable" with the reason. A session reading should *reduce* OAuth polling for that account (a young session reading satisfies the gap), which lowers 429 pressure; it must not reset or bypass an active 429 backoff on the OAuth gate. Frames arriving while the endpoint is rate-limited are exactly when this helps most.

## Tradeoffs

| | Session frames | OAuth poll (today) |
|---|---|---|
| Contract | undocumented, version-dependent | undocumented too (`anthropic-beta` header), but already shipped and tested |
| Auth | none | uses the stored access token |
| Freshness | only while a session runs a turn | on demand, 429-limited |
| Account attribution | by spawn home, indirect | by token, direct |
| Idle accounts | nothing | works |
| Units/shape | one sample | known, fixture-tested |

Both being undocumented means the safest design is to treat frames as an optimisation with schema guards, not a replacement. The cost of implementing is a new proto event, a persistence store, and a UI age/source state; `EngineRpc::handle` is touched, which per the repo rule needs the workspace nextest run.

## Not implemented: acceptance criteria and tests

Gate to start: capture at least a few live frames across turns, CLI versions and plan types, and confirm the units against the OAuth endpoint through Mast's existing poll (not by new HTTP calls). Then:

1. Fixture parsing: frames with both windows, only one, `unifiedWindows` absent (2.1.228 fixture), `null` window, string/negative/NaN/>1.0 utilization, extra unknown buckets, `resetsAt` in seconds vs milliseconds.
2. Existing `rejected` behaviour unchanged (`usage_5h` etc. error still emitted once).
3. Account isolation: two spawn homes, readings never cross; account switch mid-session; resume under another home.
4. Restart persistence: reading survives engine restart with age computed from wall clock; expired (>7 d) and past-`resetsAt` readings are not shown as current.
5. Out-of-order and partial frames per the rules above.
6. Fallback: session reading suppresses an OAuth call inside the gap; OAuth 429 still backs off per the existing doubling and serves the persisted reading marked stale; recovery after backoff.
7. Privacy: no raw frame or token in logs or persisted file; file mode 0600.
8. UI: age and source label, "reset, unknown" state.
Run targeted harness and engine tests, full suites of both touched crates, and `cargo nextest run --workspace` (`EngineRpc::handle`).

## Limitations of this document

One live frame from one account and one CLI version; the units, emission frequency and plan-type coverage are unverified. No code was run beyond that single CLI invocation, and no HTTP API was called.
