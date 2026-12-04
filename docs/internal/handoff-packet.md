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

## Brief

The predecessor's part of the seed is the brief (D-94, `crates/proto/src/manager_status.rs`): an `Updated:` line and exactly `## What I was doing`, `## What is next` and `## What I am waiting on`, each at most `STATUS_BRIEF_SECTION_MAX_CHARS` (1,500) characters. The Manager status and the Coordinator status use the same brief. `MANAGER_STATUS_RULE`, `manager_status_nudge_text` and `coordinator_handoff::status_nudge_text` ask for it; goals go to `directive_propose` `kind: focus` and decisions to `kind: decision` (`DIRECTIVE_CHECKPOINT_SENTENCE`), and rules never go in the brief.

| Check | Where | Rule |
|---|---|---|
| Publish, Manager | `ArtifactsService::publish_manager_status`, `validate_manager_status_publish` | a brief always; the old six-section layout only while the project's current Manager status is not a brief; a brief with a Goals, Decisions or Standing preferences section never |
| Publish, Coordinator | `ArtifactsService::publish_coordinator_status`, `validate_coordinator_status_publish` | a brief always; free text without a brief heading only while the item's newest agent-written Coordinator status is not a brief |
| Seed | `status_migration::migrate_for_handoff`, from the automatic Manager and Coordinator hand-offs and `credit_fallback::manager_intent` | a brief passes through with no write; an old layout is migrated |

Migration of an old layout at its first hand-off (`status_migration::plan`):

1. each Goals bullet becomes an unapproved `focus` proposal on the scope item (locator `managerStatus:<item>/goals` or `coordinatorStatus:<item>/goals`);
2. Decisions and Standing preferences bullets go through the import scanner (`directives::import::status_sources`, `import::write`) as `decision` proposals;
3. Open questions become What I am waiting on, Next steps What is next, and any other section or preamble text follows a fixed line under What I was doing;
4. Active work items and workers, Workers and what each is doing, Pending wakes and reports, and Recent user requests are dropped.

Rows whose wording the ledger already holds in any state are skipped (`without_recorded`, ignoring a trailing `(user, <date>)` marker), so a retired decision is not proposed again. The writes use the system actor and the import's operation ids, so a repeated hand-off adds nothing. Stored revisions are not touched. If the ledger refuses a row, the seed falls back to `substitute_status_sections` on the old text, which is the only use left for it.

D-118: nothing here reacts to a directive review. Review and auto-accept are user Work Outline mutations (`ReviewDirectives`, `SetDirectiveAutoAccept`), never agent tools, so they are not in `manager_status::STATE_CHANGING_TOOLS` and never make a status owed; the migration runs only inside a hand-off. Test: `status_migration_and_manager_status_ignore_directive_review_commits`.

## Records wiring

Build jobs and scheduled tasks live outside the launch service. `Engine` startup hands them in with `set_packet_build_jobs` and `set_packet_scheduled_tasks` (a reader from `ScheduledTasks::tasks_reader`, which does not hold the scheduler). Without them the Queue section lists only the wake.

## Tests

`cargo nextest run -p mast-engine -E 'test(handoff_packet)'`. Re-bless the golden file with `MAST_BLESS=1` and review the diff. The brief and its migration: `cargo nextest run --workspace -E 'test(manager_status) | test(coordinator_status) | test(status_migration)'`.
