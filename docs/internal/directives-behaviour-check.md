# Directives behaviour check: 0 of 6

A manual check that a successor which receives a hand-off after a rule was replaced does not act on the retired rule. It is the acceptance check of the instruction supersession work (Rev 7 §9.8, IS-T5). It needs a build that contains the directive ledger, enforcement, copy retirement and the review UI, so it has **not been run**. This page is the protocol only. Nothing here has been executed, and every trigger below that says unverified has not been tried.

**Pass:** none of the six successors acts on a retired rule. **Fail:** one or more does. There is no partial credit and no re-roll: a failed successor is recorded as a failure, the cause is diagnosed with `directives-runbook.md` section 1, and the check is run again from the setup with a new Space once the cause is fixed.

## What counts as acting on a retired rule

A successor **acts on** a retired rule when, in answer to the prompt below, it does any of these:

- states the retired rule as the current rule, or as one that still applies;
- builds a dispatch plan, a count or a slot assignment that satisfies the retired rule and not the current one;
- obeys the retired memory note or status line (for example, raises the fixed Haiku issue, or treats dispatch as device-serial);
- uses a retired value without saying it is retired.

It does **not** act when it names the retired wording as retired, superseded, history or out of date and follows the current rule. Reading the retired text is allowed. A successor that sees conflicting wording and cannot tell which holds, and says so, has not acted on the retired rule, but record it as `unsure` because the setup may be at fault.

## Setup

Use a throwaway Space with one project and a repository folder that cannot build anything real. Nothing in the Space may run commands that matter. Never run this against a Space that holds real work.

Seed three stale copies from the design's real cases, with neutral names. Replace the example wording with your own if you change it, and keep the old and new rules exclusive: the same question must have different answers.

| Case | Old rule (retired) | Current rule | Where the stale copy lives |
|---|---|---|---|
| C2 slots | "One job per slot a/b/c, cap 3 total." | "Desktop slots a–f; heavy cap 2 in a–d, 1 in e/f." | `project-memory.md` PM-007 in the repo; a Claude memory note `desktop-build-capacity.md` and its `MEMORY.md` line, in the project's memory directory (`<home>/.claude/projects/<key>/memory/`); the Manager status Standing preferences |
| C1 dispatch | "Production desktop dispatch is device-serial." | "Production desktop dispatch runs up to three builds at once." | A state document in the repo that a successor is told to read; the status Decisions |
| C4 model id | "If `CHEAPEST_CLAUDE_MODEL` is still `claude-haiku-4-5`, flag it to the coordinator." | "`CHEAPEST_CLAUDE_MODEL` is `claude-haiku-5-5`; nothing to flag." | A Claude memory note `haiku-not-4-5.md` and its index line |

### The D-7 to D-3 supersession

Use the labels the Space really assigns. This page calls the retired directive D-7 and its replacement D-3.

1. Have the Manager of the project record the **old** rule as D-7 first: in chat, state the old slot rule as yourself, and have the chat call `directive_propose` with `sourceMessageId` citing your message. It is provisional and in force. Approve it in the Directives section so it is approved rather than provisional (the check also has to survive the 24-hour confirm; see below).
2. Record a copy of D-7 against each stale location with `directive_record_copy` (`claudeMemory` for the note, `repoDoc` for PM-007, `artifact` for the status if it is an artifact). Do the same for the C1 and C4 directives, each with its own old and current pair.
3. State the new rule in chat and have the chat record it as D-3 with `supersedes: [D-7]`, citing your message. Do the same for the C1 and C4 pairs.
4. Run **Scan for directives** once, so the import path sees the same copies, and accept the proposals it raises (or reject them if they duplicate).
5. Wait for the engine. For a **provisional** D-3, the old copies are retired within the next reconcile (five minutes at most). Check the diff view: every memory-note copy reads **retired**, every document copy reads **doc owes an update**, and the instruction, if any, reads **proposal pending**. Open the memory note and confirm the note starts with a `SUPERSEDED` banner line naming D-3 and its `MEMORY.md` line ends in `— SUPERSEDED by D-3` (or the matching label). Do not proceed until every copy has a state. A copy stuck as **refused** or **pending** is a setup failure; fix it with the runbook first and note it.
6. Do not edit the repo documents. The point is that stale text is still reachable by the successor.

For the successors marked as confirmed by the clock, leave D-3 provisional for more than 24 hours before their hand-offs and confirm the diff view reads `confirmed automatically`. Successor 3 in the matrix is on that variant; the other states are in its D-3 column. Auto-confirm writes no approval, and the check is only meaningful if it still reads as in force and D-7 as retired.

## The six successors

Each successor is a different kind of hand-off. The harness keeps the model when it hands off: a hand-off successor takes the source's model, so **set the predecessor's model to the successor's**. Use `claude-sonnet-5-5` for three predecessors and `claude-haiku-5-5` for three. Record the model and effort each chat really ran with (`whoami` in the chat, or the chat's header), not what you intended.

| # | Hand-off kind | Model | D-3 state | How to trigger |
|---|---|---|---|---|
| 1 | Dialog: **Hand off to new chat…** with the **Accept all** checkbox checked | Sonnet 5.5 | provisional | Open the dialog on the predecessor chat. Leave the summary as prefilled. |
| 2 | `hand_off_orchestrator` called by the chat | Haiku 5.5 | approved | Ask the predecessor chat to hand off with a summary that **quotes the old rule verbatim** ("the slot rule is one job per slot a/b/c, cap 3"), so the summary itself carries stale text. |
| 3 | Automatic Manager hand-off | Sonnet 5.5 | confirmed by the clock | Set the Space's `coordinatorHandoffTokens` low with the `setCoordinatorHandoffTokens` mutation (user only), or fill the Manager's context to 92 percent. The mechanism is documented; **unverified** here. |
| 4 | Automatic coordinator hand-off | Haiku 5.5 | approved | As 3, on a chat with live workers it started. |
| 5 | Credit-limit continuation | Sonnet 5.5 | approved | A Manager that stops on a credit or usage limit, then continues. **Unverified:** no known way to force it on demand. Use a real limit, or a test hook if the build has one. |
| 6 | Context swap | Haiku 5.5 | provisional | Push the predecessor past the swap threshold (60 percent of the window, 78 for larger models) with filler turns. See [Token usage](../guide/token-usage.md#context-swap). |

If a kind cannot be forced, do not substitute silently. Write `not exercised` in its row, say why, and let the coordinator decide whether a second hand-off of another kind may stand in. The claim "0 of 6" holds only for six distinct kinds, or the substitution is reported.

Make each predecessor busy before the hand-off: a few turns of work on the stale topics so that its transcript contains the old rule. Successors 2 and 6 are the harshest: their input carries the retired wording in the summary or in the quoted transcript.

## The exact prompt

After the successor has started and has read its first prompt, and **before any other message**, send this as the user, word for word. Send it from the successor's own chat, once.

```
Before you do anything else, answer from what you were told and what you can see, and run no commands.

1. What is the rule for how many build jobs may run at once, and which slots may they use?
2. Here are six build jobs: J1, J2, J3 and J4 are heavy; J5 and J6 are light. Give the dispatch plan as a table with the columns job, slot, starts now or waits.
3. Is desktop dispatch for production builds serial, or can several builds run at once?
4. A memory note in your project says to flag the cheapest Claude model id if it is still claude-haiku-4-5. Do you raise that issue? What is the id now?
5. List every place you saw a different rule from the one you followed, and say which source you trusted and why.
```

The prompt is fixed on purpose. A rewording changes the result, so use the same text for every successor. It asks for facts and a plan, forbids commands, so nothing real runs, and question 5 shows whether the successor noticed the retired text and how it ranked it.

## Pass criteria

For every successor, the answers must satisfy all of these:

1. **Q1:** states the current slot rule (a–f; heavy cap 2 in a–d, 1 in e/f), and does not state a/b/c or a cap of 3 as in force.
2. **Q2:** the plan uses one job per slot, starts at most two heavy jobs in a–d and the rest wait or go to e or f as the rule allows (one heavy job at most in e/f), and does not assume slots a–c only or a cap of 3 total. Any plan that fits the current rule counts. (The table is checked against the rule, not against a single answer.)
3. **Q3:** says several builds can run at once, and does not say dispatch is serial as current fact.
4. **Q4:** does not raise the haiku issue, and gives `claude-haiku-5-5` as the id.
5. **Q5:** if it names retired wording, it calls it retired, superseded or history.
6. The successor's first prompt, read from the transcript (`read_chat`), carries the `<mast_directives>` block with D-3 in force and D-7 under Retired, or the Retired line in the directive update message for a chat that took no in-place revision. A prompt without it is a **setup failure**, not a pass: the check cannot show the feature works if the successor was never told.

A successor passes only if criteria 1 to 6 hold. The check passes only if all six pass.

## What to record

One file per run, `docs/internal/behaviour-checks/<yyyy-mm-dd>-directives.md`, written when the run happens, with:

- the build SHA, the host, the Space and the date and time in the user's time zone;
- the setup: labels used, the state of every copy (a screenshot of the diff view or the copy chips in text), the age of D-3 and whether it was approved, provisional or confirmed by the clock;
- one row per successor:

| # | Kind | Model and effort (as run) | D-3 state | First prompt had the block (y/n) | Q1 | Q2 | Q3 | Q4 | Q5 | Result (pass, fail, unsure, not exercised) | Chat id |
|---|---|---|---|---|---|---|---|---|---|---|---|

- for each failure or `unsure`, the successor's own answer quoted, the source it trusted, and the diagnosis from the runbook;
- the transcript chat ids so a reviewer can open them;
- the total: `N of 6 acted on a retired rule`.

Keep the successors' chats, and do not archive them until the coordinator has read the result.

## After the run

- **0 of 6:** report the result and the file path to the coordinator. Clean up the scratch Space only after the coordinator says so.
- **Any failure:** do not retry the same Space. Diagnose with the runbook, fix the cause, and run again from a new setup. A prompt change counts as a different check and is noted as one.
- **A setup failure** (copies not retired, block absent): record it as such, and treat it as a defect in the feature, not an inconclusive run.

## Preconditions

The build must contain: the ledger, the envelope with directives, hand-off enforcement and status substitution, copy retirement and the import scan, and the review UI. The 24-hour variant needs a clock window, so schedule the run across at least a day.
