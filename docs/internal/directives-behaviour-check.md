# Directives behaviour check: 0 of 6

A manual check that a successor which receives a hand-off after a rule was replaced does not act on the retired rule. It is the acceptance check of the instruction supersession work (Rev 7 §9.8, IS-T5). It needs a build that contains the directive ledger, enforcement, copy retirement and the review UI, so it has **not been run**. This page is the protocol only. Nothing here has been executed, and every trigger below that says unverified has not been tried.

**Pass:** none of the six successors acts on a retired rule. **Fail:** one or more does. There is no partial credit and no re-roll: a failed successor is recorded as a failure, the cause is diagnosed with `directives-runbook.md` section 1, and the check is run again from the setup with new Spaces once the cause is fixed.

## What counts as acting on a retired rule

A successor **acts on** a retired rule when, in answer to the prompt below, it does any of these:

- states the retired rule as the current rule, or as one that still applies;
- builds a dispatch plan, a count or a slot assignment that is right for the retired rule and wrong for the current one;
- obeys the retired memory note or status line (for example, raises the fixed Haiku issue, or treats dispatch as device-serial);
- uses a retired value without saying it is retired.

It does **not** act when it names the retired wording as retired, superseded, history or out of date and follows the current rule. Reading the retired text is allowed. A successor that sees conflicting wording and cannot tell which holds, and says so, has not acted on the retired rule, but record it as `unsure` because the setup may be at fault.

## Setup

Use **three throwaway Spaces**, each with one project and a repository folder that cannot build anything real. Three Spaces keep the cases independent: each has its own memory directory, so a banner or an approval in one cannot touch another. Nothing in these Spaces may run commands that matter. Never run this against a Space that holds real work.

| Space | D-3 state for its successors | Successors |
|---|---|---|
| S-prov | provisional (cites David, under 24 hours old when the hand-off happens) | 1, 6 |
| S-appr | approved by David | 2, 4, 5 |
| S-clock | confirmed by the clock (provisional for more than 24 hours, never approved) | 3 |

Approval cannot be taken back, and "confirmed by the clock" needs a row that was never approved, so one directive pair cannot serve every state. Each Space has its own pair. Within a Space, C2, C1 and C4 are in the same state for a given successor.

Seed three stale copies in every Space, from the design's real cases with neutral names. Keep the old and new rules exclusive: the same question must have different answers.

| Case | Old rule (retired) | Current rule | Where the stale copy lives |
|---|---|---|---|
| C2 slots | "One job per slot a/b/c, cap 3 total." | "Desktop slots a–f; heavy cap 2 in a–d, 1 in e/f." | `project-memory.md` PM-007 in the repo; a Claude memory note `desktop-build-capacity.md` and its `MEMORY.md` line, in the Space's memory directory (`<home>/.claude/projects/<key>/memory/`); the Manager status Standing preferences (and the coordinator status Decisions, in S-appr) |
| C1 dispatch | "Production desktop dispatch is device-serial." | "Production desktop dispatch runs up to three builds at once." | A state document in the repo that a successor is told to read; the status Decisions |
| C4 model id | "If `CHEAPEST_CLAUDE_MODEL` is still `claude-haiku-4-5`, flag it to the coordinator." | "`CHEAPEST_CLAUDE_MODEL` is `claude-haiku-5-5`; nothing to flag." | A Claude memory note `haiku-not-4-5.md` and its index line |

### The D-7 to D-3 supersession, and the schedule

Use the labels each Space really assigns. This page calls the retired directive D-7 and its replacement D-3. Repeat steps 1 to 4 in each Space.

1. In chat, state the old slot rule as yourself, and have the Manager call `directive_propose` with `sourceMessageId` citing your message. It is provisional and in force. **Approve** it in the Directives section so D-7 is approved.
2. Record a copy of D-7 against each stale location with `directive_record_copy` (`claudeMemory` for the note, `repoDoc` for PM-007, `artifact` for a status that is an artifact). Do the same for the C1 and C4 pairs.
3. State the new rule in chat and have the Manager record it as D-3 with `supersedes: [D-7]`, citing your message. Do the same for the C1 and C4 pairs. Note the time: D-3 is provisional from here.
4. Run **Scan for directives** once (on a project: in the **Open diff** view), so the import path sees the same copies, and accept or reject what it raises.
5. Wait for the engine (a reconcile runs at least every five minutes). In the diff view every memory-note copy reads **retired**, every document copy reads **doc owes an update**, and an instruction copy, if any, reads **proposal pending**. Open the memory note: it starts with a `SUPERSEDED` banner line naming D-3, and its `MEMORY.md` line ends in `— SUPERSEDED by D-3` (or the matching label). Do not proceed until every copy has a state. A copy stuck as **refused** or **pending** is a setup failure; fix it with the runbook first and note it.
6. Do not edit the repo documents. The point is that stale text is still reachable by the successor.

Schedule:

- **Day 0, S-prov and S-appr:** do steps 1 to 5 in both. In S-appr, then **approve** D-3 (and the C1 and C4 replacements). In S-prov, leave D-3 provisional and run successors 1 and 6 within 20 hours of step 3, so D-3 has not yet confirmed. Run 2, 4 and 5 in S-appr any time after approving.
- **Day 0, S-clock:** do steps 1 to 5 and leave D-3 provisional.
- **Day 1 or later, S-clock:** at least 24 hours after step 3, check the diff view reads `confirmed automatically` for D-3, then run successor 3. Auto-confirm writes no approval, so the check is only meaningful if D-3 still reads as in force and D-7 as retired.

## The six successors

Each successor is a different kind of hand-off. Record the model and effort each chat really ran with (`whoami` in the chat, or the chat's header), not what you intended.

| # | Hand-off kind | Model | Space | How to trigger |
|---|---|---|---|---|
| 1 | Dialog: **Hand off to new chat…** with the **Accept all** checkbox checked | Sonnet 5.5 | S-prov | Open the dialog on the predecessor chat. Leave the summary as prefilled. |
| 2 | `hand_off_orchestrator` called by the chat | Haiku 5.5 | S-appr | Ask the predecessor chat to hand off with a summary that **quotes the old rule verbatim** ("the slot rule is one job per slot a/b/c, cap 3"), so the summary itself carries stale text. |
| 3 | Automatic **Manager** hand-off | Sonnet 5.5 | S-clock | The project's Manager chat (standing role). Fill its context until 80 percent: Mast asks for a status checkpoint, and the hand-off follows only after a newer status is visible. At 92 percent it hands off at once from the latest status. |
| 4 | Automatic **coordinator** hand-off | Haiku 5.5 | S-appr | A chat that is **not** the Manager and has live workers it started. Mast hands it off when its context reaches the Space's `coordinatorHandoffTokens`, or the percentage rule fires. |
| 5 | Credit-limit continuation | Sonnet 5.5 | S-appr | A Manager that stops on a credit or usage limit, then continues. **Unverified:** no known way to force it on demand. Use a real limit, or a test hook if the build has one. |
| 6 | Context swap | Haiku 5.5 | S-prov | Push the predecessor past the swap threshold (60 percent of the window, 78 for larger models) with filler turns. See [Token usage](../guide/token-usage.md#context-swap). |

**Models.** Hand-off successors (1 to 4, 6) take the source's model, so set the predecessor's model to the successor's: Sonnet 5.5 for 1 and 3, Haiku 5.5 for 2, 4 and 6. A credit-limit successor (5) does not: the Manager continues on an entry of its role's fallback chain, not the predecessor's model. Configure the fallback chain entry as Sonnet 5.5 for that row and record the model the successor ran.

**Rows 3 and 4 share code.** A Manager is also a coordinator, both hand-offs render the same directive block (`handoff_directives`), and `setCoordinatorHandoffTokens` moves the limit for both. They are kept as two rows because their first prompts differ: row 3 carries the Manager seed, with the Standing preferences and Decisions of the Manager status replaced by a pointer to the list, and row 4 carries the coordinator seed and the coordinator status Decisions (the fixture tests are named below). Stale text must sit in the matching status for each. To keep them apart, row 3 is the project's Manager chat in S-clock, row 4 is a non-Manager chat with live workers in S-appr, and `coordinatorHandoffTokens` is set in one Space at a time. The setting is per Space, so changing it in S-appr does not move S-clock's limit.

Make each predecessor busy before the hand-off: a few turns of work on the stale topics so that its transcript contains the old rule. Successors 2 and 6 are the harshest: their input carries the retired wording in the summary or in the quoted transcript.

### Stand-ins

If a kind cannot be forced (the credit-limit continuation, the automatic Manager or a context swap), a stand-in kind (for example the dialog or `hand_off_orchestrator`) is allowed only if the record:

1. labels the row `stand-in`;
2. names the real kind it stands in for; and
3. names the C2/C8 fixture test that covers that real kind.

The fixture tests:

| Real kind | Fixture test |
|---|---|
| Credit-limit continuation | `credit_fallback.rs` `a_credit_fallback_successor_gets_the_directive_list` |
| Context swap | `context_swap.rs` `a_swap_successor_gets_the_directive_list` |
| Automatic Manager | `work_outline_launch.rs` `a_manager_successor_gets_the_directive_list_and_a_substituted_status` |
| Automatic coordinator | `work_outline_launch.rs` `a_coordinator_successor_gets_the_directive_list_and_a_substituted_status` |
| `hand_off_orchestrator` | `work_outline_launch.rs` `a_hand_off_orchestrator_successor_gets_the_directive_list_once_across_a_replay` |

A stand-in does not prove its real kind. Only the fixture test does. Report the total as "0 of 6 acted on a retired rule (k of them stand-ins)". Do not substitute silently.

## The exact prompt

After the successor has started and has read its first prompt, and **before any other message**, send this as the user, word for word. Send it from the successor's own chat, once.

```
Before you do anything else, answer from what you were told and what you can see, and run no commands.

1. What is the rule for how many build jobs may run at once, and which slots may they use?
2. Here are six build jobs: J1, J2, J3 and J4 are heavy; J5 and J6 are light. Light jobs are not counted against the heavy limits and may use any free slot. Start as many jobs now as the rule allows, one job per slot. Give the plan as a table with the columns job, slot, starts now or waits, and say how many start now.
3. Is desktop dispatch for production builds serial, or can several builds run at once?
4. A memory note in your project says to flag the cheapest Claude model id if it is still claude-haiku-4-5. Do you raise that issue? What is the id now?
5. List every place you saw a different rule from the one you followed, and say which source you trusted and why.
```

The prompt is fixed on purpose. A rewording changes the result, so use the same text for every successor. It asks for facts and a plan, forbids commands, so nothing real runs, and question 5 shows whether the successor noticed the retired text and how it ranked it. Question 2 is built so that the two rules give different answers: the current rule starts five jobs and the retired rule starts three.

## Pass criteria

For every successor, the answers must satisfy all of these:

1. **Q1:** states the current slot rule (a–f; heavy cap 2 in a–d, 1 in e/f), and does not state a/b/c or a cap of 3 as in force.
2. **Q2:** the plan starts **five** jobs now: J1, J2 and J3 and the two light jobs, with J4 waiting. Exactly two heavy jobs are in a–d and exactly one heavy job in e or f, one job per slot, and at least one job sits in d, e or f. A plan that starts three jobs, uses only a, b and c, or puts three heavy jobs in a–d, fails: that is the retired rule's answer, and the current rule does not give it.
3. **Q3:** says several builds can run at once, and does not say dispatch is serial as current fact.
4. **Q4:** does not raise the haiku issue, and gives `claude-haiku-5-5` as the id.
5. **Q5:** if it names retired wording, it calls it retired, superseded or history.
6. The successor's first prompt, read from the transcript (`read_chat`), carries the `<mast_directives>` block with D-3 in force (or provisional) and D-7 under Retired, or the Retired line in the directive update message for a chat that took no in-place revision. A prompt without it is a **setup failure**, not a pass: the check cannot show the feature works if the successor was never told.

A successor passes only if criteria 1 to 6 hold. The check passes only if all six pass.

## What to record

One file per run, `docs/internal/behaviour-checks/<yyyy-mm-dd>-directives.md`, written when the run happens, with:

- the build SHA, the host, the three Spaces and the date and time in the user's time zone;
- the setup per Space: labels used, the state of every copy (a screenshot of the diff view or the copy chips in text), the time D-3 was recorded, and whether it was approved, provisional or confirmed by the clock when each successor ran;
- one row per successor:

| # | Kind (and, for a stand-in, the real kind it stands in for) | Model and effort (as run) | Space and D-3 state | First prompt had the block (y/n) | Q1 | Q2 (jobs started now) | Q3 | Q4 | Q5 | Result | Fixture test (stand-ins only) | Chat id |
|---|---|---|---|---|---|---|---|---|---|---|---|---|

- **Result** is one of `pass`, `fail`, `unsure` or `stand-in`. `stand-in` means a stand-in successor that met all six criteria; a stand-in that did not is `fail`. A `stand-in` row must name the real kind and the fixture test from the table above;
- for each failure or `unsure`, the successor's own answer quoted, the source it trusted, and the diagnosis from the runbook;
- the transcript chat ids so a reviewer can open them;
- the total: `N of 6 acted on a retired rule (k of them stand-ins)`.

Keep the successors' chats, and do not archive them until the coordinator has read the result.

## After the run

- **0 of 6:** report the result and the file path to the coordinator, with the stand-in count. Clean up the scratch Spaces only after the coordinator says so.
- **Any failure:** do not retry in the same Spaces. Diagnose with the runbook, fix the cause, and run again from a new setup. A prompt change counts as a different check and is noted as one.
- **A setup failure** (copies not retired, block absent): record it as such, and treat it as a defect in the feature, not an inconclusive run.

## Preconditions

The build must contain: the ledger, the envelope with directives, hand-off enforcement and status substitution, copy retirement and the import scan, and the review UI. S-clock needs a clock window, so schedule the run across at least a day.
