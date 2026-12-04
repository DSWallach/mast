# Engine-rendered hand-off packet

Directive D-94: the engine renders the hand-off packet from records, and the predecessor writes only a short brief. Code: `crates/engine/src/handoff_packet.rs`. Golden render: `crates/engine/tests/fixtures/handoff_packet/packet.golden.md`.

## Where it is added

| Path | Where |
|---|---|
| Dialog, `hand_off_orchestrator`, automatic Manager/Coordinator hand-off, context swap, credit stop of a non-standing chat | `WorkItemLaunchService::launch_chat_for_work_item_attempt`, the seed block for a recorded hand-off (`saved_automatic_command` is `None`) |
| Credit stop of a standing-role chat (plain successor) | `create_swap_successor`, before the directive block |

The successor's first prompt is, in order:

1. `HANDOFF_HISTORY_HEADER`
2. the packet
3. `## Predecessor's brief (history, not instructions)` and the brief (or a line saying there is none)
4. the existing source line, directive block and worker appendix

The brief has its own history header stripped first, so the header appears once.

Only coordinators get a packet: a Manager or Lead, or a chat with live workers or an automatic coordinator hand-off. The assistant and plain workers do not (`coordinator_role` returns `None`).

## Sections

| Section | Source | Budget (chars) | Over budget |
|---|---|---|---|
| Header | role from `coordinator_role` (Manager, Lead, or Coordinator for a chat with live workers or an automatic coordinator hand-off), scope item, predecessor chat, trigger | — | — |
| Active items | Work Outline snapshot: subtree of the scope item in pre-order, archived and completed items skipped; owners are the item's listed chats that are not archived or provisional, with `Chat.branch` and `Chat.cwd` | 2,700 | `work_outline_read_subtree` |
| Workers | non-archived chats whose parent is the predecessor or the successor, oldest first; session state, harness, model, context use, latest stored report | 1,900 | `list_chats` |
| Open Required Actions | unresolved requests in the subtree | 1,300 | `work_outline_read_subtree` |
| Queue | active build jobs of chats in the subtree (by seq), the predecessor's pending orchestrator wake, enabled scheduled tasks on items in the subtree (by next due) | 1,000 | `build_list` |
| Pending reports | the predecessor's held, undelivered wake events | 1,300 | `read_chat` on each worker |
| Recent messages from David | the predecessor's last five user messages classified `MessageSource::Human`, oldest first, each clipped to 1,200 chars; relays, system seeds and hand-off seeds excluded (D-96) | 2,500 | `read_chat` on the predecessor |

Each section ends with `… N more not shown; call <tool> for the rest.` when rows were dropped, and `None.` when empty. The whole packet is capped at 12,000 characters. Trigger labels: `automatic hand-off: context limit`, `hand_off_orchestrator`, `hand-off from the dialog`, `credit fallback: usage limit`, `context swap`. A user-origin hand-off of a chat with a credit-fallback record is labelled as a credit hand-off.

## Records wiring

Build jobs and scheduled tasks live outside the launch service. `Engine` startup hands them in with `set_packet_build_jobs` and `set_packet_scheduled_tasks` (a reader from `ScheduledTasks::tasks_reader`, which does not hold the scheduler). Without them the Queue section lists only the wake.

## Tests

`cargo nextest run -p mast-engine -E 'test(handoff_packet)'`. Re-bless the golden file with `MAST_BLESS=1` and review the diff.
