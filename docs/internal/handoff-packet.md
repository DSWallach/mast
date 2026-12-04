# Engine-rendered hand-off packet

Directive D-94: the engine renders the hand-off packet from records, and the predecessor writes only a short brief. Code: `crates/engine/src/handoff_packet.rs`. Golden render: `crates/engine/tests/fixtures/handoff_packet/packet.golden.md`.

## Where it is added

| Path | Where |
|---|---|
| Dialog, `hand_off_orchestrator`, automatic Manager/Coordinator hand-off, context swap, credit stop of a non-standing chat | `WorkItemLaunchService::launch_chat_for_work_item_attempt`, the seed block for a recorded hand-off (`saved_automatic_command` is `None`) |
| Credit stop of a standing-role chat (plain successor) | `create_swap_successor` stores the packet and directives per successor; the launch adds them after the inputs hash is claimed, so a retry of the same operation hashes the same inputs |

The successor's first prompt is, in order:

1. `HANDOFF_HISTORY_HEADER`
2. the packet
3. `## Predecessor's brief (history, not instructions)` and the predecessor's status or brief (or a line saying there is none)
4. anything current, each under its own heading after the brief: `## Current messages from David (not history)` (messages David queued for the stalled chat, from `manager_successor_text`) and `## Documentation ledger (current, kept by Mast)` (from `manager_prompt`)
5. the existing source line, directive block and worker appendix

The brief has its own history header stripped first, so the header appears once. `successor_seed` splits the predecessor text at the first of the two current headings, so queued messages and the ledger never sit under the brief heading.

Only coordinators get a packet: a Manager or Lead, or a chat with live workers or an automatic coordinator hand-off. The assistant and plain workers do not (`coordinator_role` returns `None`).

## Sections

| Section | Source | Budget (chars) | Over budget |
|---|---|---|---|
| Header | role from `coordinator_role` (Manager, Lead, or Coordinator for a chat with live workers or an automatic coordinator hand-off), scope item, predecessor chat, trigger | — | — |
| Active items | Work Outline snapshot: subtree of the scope item in pre-order, archived and completed items skipped; owners are the item's listed chats that are not archived or provisional, with `Chat.branch` and `Chat.cwd` | 2,700 | `work_outline_read_subtree` |
| Workers | non-archived chats whose parent is the predecessor or the successor, oldest first; session state, harness, model, context use, latest stored report | 1,900 | `list_chats` |
| Open Required Actions | unresolved requests in the subtree | 1,300 | `work_outline_read_subtree` |
| Queue | active build jobs of chats in the subtree (by seq), the predecessor's pending orchestrator wake, enabled scheduled tasks on items in the subtree (by next due) | 1,000 | `build_list` |
| Pending reports | the predecessor's held, undelivered wake events, followed by a note that they are still held and will arrive as wakes | 1,300 | `read_chat` on each worker |
| Recent messages from David | the predecessor's last five user messages classified `MessageSource::Human`, quoted with `> ` and each clipped to 480 chars after quoting; the budget is filled newest first and the kept rows print oldest first, so dropped rows are always the oldest (`… N earlier not shown; …`); relays, system seeds, messages starting with the hand-off history header and, for a chat with a parent or hand-off lineage, its first message (the `create_chat` task prompt) excluded (D-96) | 2,500 | `read_chat` on the predecessor |

Each section ends with `… N more not shown; call <tool> for the rest.` when rows were dropped, and `None.` when empty. The whole packet is capped at 12,000 characters. Trigger labels:

| Trigger | Label | When |
|---|---|---|
| `Context` | `automatic hand-off: context limit` | automatic Manager/Coordinator hand-off |
| `Tool` | `hand_off_orchestrator` | agent-origin hand-off |
| `Dialog` | `hand-off from the dialog` | user-origin hand-off from the dialog |
| `Credit` | `credit fallback: usage limit` | credit stop, usage limit or drain, and the automatic credit hand-off |
| `Swap` | `worker model swap` | the worker model swap only (successor id from `credit_fallback::worker_swap_successor`) |
| `ContextSwap` | `context swap: context window full` | a context swap (successor id from `context_usage::swap::swap_successor`) |

`create_swap_successor` derives the trigger from the successor id (`handoff_packet::derived_trigger`), defaulting to `Credit`. When it routes through a real orchestrator hand-off it records the trigger in `continuation_triggers` for the successor, and the seed block reads it there (or derives it from the ids) before falling back to the origin, so a standing chat's context swap is never labelled credit and a coordinator's never dialog.

## Records wiring

Build jobs and scheduled tasks live outside the launch service. `Engine` startup hands them in with `set_packet_build_jobs` and `set_packet_scheduled_tasks` (a reader from `ScheduledTasks::tasks_reader`, which does not hold the scheduler). Without them the Queue section lists only the wake.

## Tests

`cargo nextest run -p mast-engine -E 'test(handoff_packet)'`. Re-bless the golden file with `MAST_BLESS=1` and review the diff.
