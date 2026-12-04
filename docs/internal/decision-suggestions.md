# Decision-model suggestions (T6)

Three TypeSafe (System One, `jev-latest`) questions that help David decide.
None of them decides anything. Nothing they answer writes a placement, a
`supersedes` link or a directive. The code is `crates/engine/src/decision_suggestions.rs`,
and the wire types are in `crates/proto/src/decision_suggestions.rs`. D-95
allows sending instruction text, directive text and David's message to
TypeSafe.

| Feature | Question | Where it shows (`suggest`) | Local fallback |
|---|---|---|---|
| `importClassification` | `choice`: Mast-global instruction, Space instruction, directive (focus, task or decision), skill, hook or drop, for each text clause Import Agents Files reads | The import worker's prompt gets the suggested directive kind (only for a clause whose D-104 target is a directive). The proposal records `suggestedPlacement`. | The deterministic D-104 mapping, which always sets the target |
| `supersession` | `noul`: does the proposed (left) row of a "Which holds?" pair replace the right one? | `ConflictPair.mayReplacePercent` (≥ 50) → "may replace D-n" | The `conflicts.rs` candidates alone |
| `unrecordedDecision` | `noul`: does David's last message in a Manager or coordinating chat state a standing decision, rule or focus? | `ListDirectivesReply.unrecordedDecisions` (≥ 70): a row with the quote and **Record as directive** | The marker-word nudge (IS-T2) |

## Modes and settings

Each feature is `disabled`, `shadow` or `suggest`. An unset feature is
`shadow` when a key is configured and `disabled` otherwise. With no key,
every feature is off, whatever is set. A mode this build does not know
(`unknown`) is also off.

- `shadow`: asked, and the answer is logged with its outcome. Never shown.
- `suggest`: asked, logged and shown.

The key is `TYPESAFE_API_KEY`. Test processes never read it: when
`MAST_TEST_ORIGINAL_HOME` is set, the service has no key unless a test
configures one.

RPCs (device-addressable, forwarded like the agents-import RPCs):

- `GetDecisionSuggestionSettings {}` → `DecisionSuggestionStatus {settings,
  effective, health}`. `health.line` is the Settings health line: "TypeSafe key
  configured" or "TypeSafe key missing…".
- `SetDecisionSuggestionSettings DecisionSuggestionSettings` → the same reply.
  An `unknown` mode is refused.
- `DismissUnrecordedDecision {id}` → `{removed}`.

"Record as directive" is an ordinary `ProposeDirective` citing the flagged
message (`source: userMessage {chatId, messageId}`). Once a directive cites
the message, its row is gone.

## When each question is asked

- **Import.** `ImportAgentsFiles` classifies the run's fresh text clauses
  (capped like the worker's prompt; skills and hooks have only one
  placement) before it writes the prompt. In `suggest` mode it waits up to
  `IMPORT_DEADLINE` (6 s) and continues without the answers that are not back
  yet; late answers are still logged. In `shadow` mode it does not wait.
  The worker's `import_propose` records the proposal's outcome: the target or
  `directive:<kind>` it was written as.
- **Supersession.** `ListDirectives` annotates the pairs from the cache and
  starts scoring new pairs off the request. The answer is shown on the next
  read. A pair is scored once per pair of texts.
- **Unrecorded decision.** At the end of a Manager, Lead or coordinating chat's
  turn (the nudge site in `automatic_manager_handoff.rs`), David's last
  message is asked about off the turn. This is skipped when the turn already
  proposed a directive, when the message has fewer than four words, or when it
  is relayed or system text. Each message is asked once.

Every call goes through `crate::typesafe`: a 3 s bound per call and the
shared circuit breaker. Any failure means no suggestion.

## Storage and outcomes

These files live in `<store root>/decision-suggestions/` and are device-local:

- `settings.json`: the settings.
- `hits.json`: the flags shown in `suggest` mode, scoped by Space and by the
  chat role's work item. The Directive changes card of a project shows the
  flags whose scope is that project, an ancestor or a descendant.
- `log.jsonl`: rotated to `log.1.jsonl` past 4 MiB. It holds one
  `suggestion` record per answer and one `outcome` record when the
  suggestion settles. On load, both files are replayed to rebuild the cache:
  what was asked, scores, placements and pending suggestions.

| Feature | Outcomes |
|---|---|
| `importClassification` | The proposal's placement (`mastGlobal`, `directive:focus`, …) |
| `supersession` | `replaced` (the left row was approved and supersedes the right one), `kept` (approved, not replacing), `rejected`, `lapsed` |
| `unrecordedDecision` | `recorded` (a directive now cites the message), `dismissed`, `lapsed` |

A suggestion that is still pending after seven days lapses. A message the
model judges states nothing (`none`) is logged with no outcome to wait for.
Outcomes are settled when `ListDirectives` reads the Space's rows.

## Not yet

- UI: the Settings controls and health line, "may replace D-n" on the pair,
  the **Record as directive** rows and their Dismiss. All come with the UI
  overhaul (D-105). The Directive changes card is created from directive
  changes only: a flag alone does not raise a card.
- Hand-off packet reranking is out of scope.
