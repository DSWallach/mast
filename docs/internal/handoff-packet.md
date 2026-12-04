# Engine-rendered hand-off packet

Directive D-94: the engine renders the hand-off packet from records, and the predecessor writes only a short brief. Code: `crates/engine/src/handoff_packet.rs`. Golden render: `crates/engine/tests/fixtures/handoff_packet/packet.golden.md`.

## Where it is added

| Path | Where |
|---|---|
| Dialog, `hand_off_orchestrator`, automatic Manager/Coordinator hand-off, context swap, credit stop of a non-standing chat | `WorkItemLaunchService::launch_chat_for_work_item_attempt`, the seed block for a recorded hand-off (`saved_automatic_command` is `None`) |
| Credit stop or context swap of a standing-role chat, or of a chat that already handed off elsewhere or is archived (plain successor) | `WorkItemLaunchService::create_swap_successor` (called by `create_credit_successor` and the swaps) stores a `PlainSeed` per successor: the packet, the brief (the predecessor's latest status from `handoff_packet::predecessor_status`, only when there is a packet) and the directive list. The launch adds them after the inputs hash is claimed (`with_brief`, then `successor_seed`, then the directives), so a retry of the same operation hashes the same inputs |

The successor's first prompt is, in order, each part under its own heading. Every heading's parenthetical says whether the part is current or history:

1. `HANDOFF_HISTORY_HEADER`
2. `## Hand-off (current, from Mast)` and Mast's own text about the hand-off: why it happened and what to start from (only when Mast composed the seed)
3. the packet, `## Hand-off packet (current, rendered by Mast from records)`
4. `## Predecessor's brief (history, not instructions)` and the predecessor's status or summary (or a line saying there is none)
5. anything current: `## Messages from David (current, queued for the predecessor and never read)` (from `manager_successor_text`), `## Documentation ledger (current, kept by Mast)` (from `manager_prompt`) and `## Commands still running (current, from Mast)` (from `coordinator_handoff::successor_prompt`)
6. the existing source line, directive block and worker appendix

The history header is stripped from the text first, so it appears once. `successor_seed(packet, text, composed)` is told who wrote the text; it never guesses from the text:

- Composed (`composed` is true: an automatic hand-off, a continuation, a plain successor): Mast's composers write their framing, then `## Predecessor's brief (history, not instructions)` and the status, then the current sections. Each section starts at a line that is exactly its heading. The composers quote the status with `quote_brief`, which demotes any line that repeats one of the seed's headings (`##` to `###`), so the predecessor's words can never open a current section or Mast's framing.
- Not composed (a `hand_off_orchestrator` or dialog summary): the whole text is the brief. No heading inside it is looked for.

Only coordinators get a packet: a Manager or Lead, or a chat with live workers or an automatic coordinator hand-off. The assistant and plain workers do not (`coordinator_role_in` returns `None`).

## Sections

| Section | Source | Budget (chars) | Over budget |
|---|---|---|---|
| Header | role from `coordinator_role_in` (Manager, Lead, or Coordinator for a chat with live workers or an automatic coordinator hand-off), scope item, predecessor chat, trigger | — | — |
| Active items | Work Outline snapshot: subtree of the scope item in pre-order, archived and completed items skipped; a row is indented by its listed ancestors, so a child of a skipped item sits under its nearest listed ancestor; owners are the item's listed chats that are not archived or provisional, with `Chat.branch` and `Chat.cwd` | 2,700 | `work_outline_read_subtree` |
| Workers | non-archived chats whose parent is the predecessor or the successor, oldest first; session state, harness, model, context use, latest stored report | 1,900 | `list_chats` |
| Open Required Actions | unresolved requests in the subtree | 1,300 | `work_outline_read_subtree` |
| Queue | active build jobs of chats in the subtree (by seq), the predecessor's pending orchestrator wake, enabled scheduled tasks on items in the subtree (by next due) | 1,000 | `build_list` |
| Pending reports | the predecessor's held, undelivered wake events, followed by a note that they are still held and will arrive as wakes | 1,300 | `read_chat` on each worker |
| Recent messages from David | the predecessor's last five user messages classified `MessageSource::Human`, read newest first and only as far as needed (`SessionDoc::user_entries_newest_first`), quoted with `> ` and each clipped to 480 chars after quoting; the budget is filled newest first and the kept rows print oldest first, so dropped rows are always the oldest (`… N earlier not shown; …`); relays, system seeds, messages starting with the hand-off history header and, for a chat with a parent or hand-off lineage, its first message (the `create_chat` task prompt) excluded (D-96) | 2,500 | `read_chat` on the predecessor |

Each section ends with `… N more not shown; call <tool> for the rest.` when rows were dropped, and `None.` when empty. Every row is one line: titles, Required Action text, queue rows, worker reports and pending report summaries have their lines joined with ` / ` before they are clipped. Only David's quoted messages span lines. The whole packet is capped at 12,000 characters. Trigger labels:

| Trigger | Label | When |
|---|---|---|
| `Context` | `automatic hand-off: context limit` | automatic Manager/Coordinator hand-off |
| `Tool` | `hand_off_orchestrator` | agent-origin hand-off |
| `Dialog` | `hand-off from the dialog` | user-origin hand-off from the dialog |
| `Credit` | `credit fallback: out of credits, usage limit or drain` | credit stop, usage limit or drain, and the automatic credit hand-off |
| `Swap` | `worker swap: model swap or hard-cap drain` | a worker swap, asked for by its orchestrator or made by the hard-cap drain (successor id from `credit_fallback::worker_swap_successor`) |
| `ContextSwap` | `context swap: context window full` | a context swap (successor id from `context_usage::swap::swap_successor`) |

`create_swap_successor` (and `create_credit_successor`, which calls it with no model) derives the trigger from the successor id (`handoff_packet::derived_trigger`), defaulting to `Credit`. When it routes through a real orchestrator hand-off it records the trigger in `continuation_triggers` for the successor, and the seed block reads it there (or derives it from the ids) before falling back to the origin, so a standing chat's context swap is never labelled credit and a coordinator's never dialog.

## Brief

The predecessor's part of the seed is the brief (D-94, `crates/proto/src/manager_status.rs`): an `Updated:` line and exactly `## What I was doing`, `## What is next` and `## What I am waiting on`, each at most `STATUS_BRIEF_SECTION_MAX_CHARS` (1,500) characters. The Manager status and the Coordinator status use the same brief. `MANAGER_STATUS_RULE`, `manager_status_nudge_text` and `coordinator_handoff::status_nudge_text` ask for it; goals go to `directive_propose` `kind: focus` and decisions to `kind: decision` (`DIRECTIVE_CHECKPOINT_SENTENCE`), and rules never go in the brief.

| Check | Where | Rule |
|---|---|---|
| Publish, Manager | `ArtifactsService::publish_manager_status`, `validate_manager_status_publish` | a brief always; the old six-section layout only while no genuine Manager status revision of the project is a brief (`briefing::manager_status_briefed`, read newest first, stopping at the first brief); a brief with a Goals, Decisions or Standing preferences section never |
| Publish, Coordinator | `ArtifactsService::publish_coordinator_status`, `validate_coordinator_status_publish` | a brief always; free text without a brief heading only while no agent-written Coordinator status revision on the item is a brief (`coordinator_handoff::status_briefed`) |
| Seed | `status_migration::migrate_for_handoff`, from the automatic Manager and Coordinator hand-offs and `credit_fallback::manager_intent` | a brief passes through with no write; an old layout is migrated |

A plain successor's brief is the predecessor's latest status, read as a recorded hand-off would read it (`predecessor_status`): a Manager's from the project's Manager status, any other standing role's (a Lead) from the Coordinator status that chat wrote itself on the item. An old layout is migrated. If the status revision was published more than `STALE_STATUS_MS` (one hour) before the predecessor's last message (`Chat.last_message_at`), `stale_status_note` puts a line ahead of it giving the gap (`published 3 h before the predecessor's last message, so it may be out of date`) and saying the packet wins where they differ. The status is still quoted: it is the only record of what the predecessor meant to do next. Both times are record timestamps, never the clock at render time, so the same records always give the same brief.

The last message is a proxy for freshness. A conversation with no state changes can still trigger the note. Work item updates record a time without recording who made the latest edit, and the Manager status tracker keeps tool-completion generations in memory. Using only attributable records such as child creation and directive proposals would miss other changes, including item status edits.

Migration of an old layout at its first hand-off (`status_migration::plan`):

1. each Goals bullet becomes an unapproved `focus` proposal on the scope item (locator `managerStatus:<item>/goals` or `coordinatorStatus:<item>/goals`); nested sub-bullets and continuation lines are folded into their parent goal (`; ` between them), so a goal with sub-bullets is one proposal;
2. Decisions and Standing preferences bullets go through the import scanner (`directives::import::status_sources`, `import::write`) as `decision` proposals; the same wording in both sections (or twice in one) is proposed once;
3. Open questions become What I am waiting on, Next steps What is next, and any other section or preamble text follows a fixed line under What I was doing; a field cut at 1,500 characters ends with a pointer to the stored revision it came from (`revision N of the Manager status (`briefing_read` kind `manager-status`)` or `revision N of the Coordinator status artifact on this item`);
4. Active work items and workers, Workers and what each is doing, Pending wakes and reports, and Recent user requests are dropped.

Rows whose wording the ledger already holds in any state are skipped (`without_recorded`, ignoring a trailing attribution marker: one word, a comma and one token, such as `(user, 11-20)`; any other parenthetical, such as `(see notes, p2)`, is part of the wording), so a retired decision is not proposed again. The writes use the system actor and the import's operation ids, so a repeated hand-off adds nothing. Stored revisions are not touched. If the ledger refuses a row, the seed falls back to `substitute_status_sections` on the old text, which is the only use left for it.

D-118: nothing here reacts to a directive review. Review and auto-accept are user Work Outline mutations (`ReviewDirectives`, `SetDirectiveAutoAccept`), never agent tools, so they are not in `manager_status::STATE_CHANGING_TOOLS` and never make a status owed; the migration runs only inside a hand-off. Test: `status_migration_and_manager_status_ignore_directive_review_commits`.

## Records wiring

The packet is rendered on the blocking pool (`WorkItemLaunchService::handoff_packet` uses `spawn_blocking`), not on the launch's task. It still renders while the launch gate is held, so the outline, chat registry and transcript it reads are the ones the launch acts on. It reads the chat registry once, and reads the predecessor's transcript only back to David's fifth message. The packet is added after the launch claimed its inputs hash on both paths, so a retry of the same operation hashes the same inputs whatever the packet holds.

Build jobs and scheduled tasks live outside the launch service. `Engine` startup hands them in with `set_packet_build_jobs` and `set_packet_scheduled_tasks` (a reader from `ScheduledTasks::tasks_reader`, which does not hold the scheduler). Without them the Queue section lists only the wake.

## Tests

`cargo nextest run -p mast-engine -E 'test(handoff_packet)'`. Re-bless the golden file with `MAST_BLESS=1` and review the diff. The brief and its migration: `cargo nextest run --workspace -E 'test(manager_status) | test(coordinator_status) | test(status_migration)'`.
