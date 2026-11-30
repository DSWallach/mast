# W5-T12b acceptance page: item page redesign, Models section, Tracker adoption

Status: **PROPOSED**. This page becomes **AGREED** only when the independent reviewer's sign-off is recorded in section 13. No code is written before that.

Item: Mast work item `87000c0e` under `48d36367` (Rev 7 section W5-T12, bullet W5-T12b and its "Approved Tracker and sidebar scope (2026-11-29)" sub-bullet). Base: `origin/v0.3.0` at `06ca62ae4`, which already contains W5-T12a (the proto types, `resolve`, `SetRoleModelDefault`, capability `role-model-defaults-v1`). W5-T12c (recommendations) comes later, so suggestions use a stub.

Design inputs, all read in full: Astra's proposal and preservation inventory (rev 3, `mast-artifact:9384a36d`), the Mast light study (rev 3, `mast-artifact:02605ef5`, one PNG), Option A (`2a8b9fb5`) and the scoping doc (`dabfa4ef`). Words below that say "must" are acceptance criteria.

## 1. Scope and slices

One task, landed as ordered commits on `work/v030-w5t12b`. Each slice builds and has its tests before the next starts.

| Slice | Content | Needs Fedora |
|---|---|---|
| S1 | `detail_section` component, section registry, open-state store | unit tests |
| S2 | Move every block of `render()` and `render_space_root()` into `details_*.rs` and wrap each in `detail_section`. No behaviour change | unit tests, light preview |
| S3 | `details_models.rs` (replaces `details_role_models.rs`): role table, source badges, chip editor popover, suggestion stub, Undo toast, Manager chip, price chip | unit tests, light preview, ui-flow |
| S4 | Start Chat prefill and source label | unit tests |
| S5 | Tracker adoption: `detail_section` for Attention, Queue, Not queued, Cleanup, Runs and Wake settings. The meter, chips and rows do not change | unit tests, light preview, existing ui-flows |
| S6 | Sidebar: a labeled Needs You row and a Settings entry beside the account menu | unit tests, light preview, existing ui-flows |

Out of scope, per Astra's integration order ("scheduled separately by the coordinator"): the Settings index regrouping, the Accounts page rework, the Inbox, Pull requests and Scheduled tasks layout changes. S6 is the last slice and is dropped first if the coordinator asks for that. Also out of scope: the recommendations engine (W5-T12c), the price fetch and its RPC (W5-T11), changing `CHEAPEST_CLAUDE_MODEL`, and any engine or proto change. If a proto or engine change turns out to be needed it is reported to the coordinator, not made here.

## 2. Section list and each section's module

Every block of the item page uses one collapsible `detail_section`. A section's rendering lives in its own `details_*.rs` module. `render()` only composes: header, action bar, then the groups below. Section ids are stable strings; they are the persistence key.

Groups follow Option A: Work, Models, Context, Project. The status row becomes header chips plus an action bar, outside the groups.

| Id | Title | Group | Module (new in bold) | Today | Default open |
|---|---|---|---|---|---|
| `required-actions` | Required actions | Work | `details_user_actions.rs` | `required_actions_open: Option<bool>`, auto-opens when requests exist | open when unresolved requests exist, else closed (today's rule) |
| `chats` | Chats | Work | **`details_chats.rs`** | inline in `render()`, not collapsible | open |
| `items` | Items | Work | `details_chats.rs` | inline, shown only with children | open |
| `queue` | Queue | Work | **`details_queue.rs`** (moved from `render_queue_section`) | not collapsible, shown for project roots and queued descendants | open |
| `swarm` | Swarm | Work | `details_swarm.rs` | `swarm.open`, lazy read on open | closed |
| `waiting` | Waiting | Work | **`details_waiting.rs`** | inline, not collapsible | open |
| `models` | Models | Models | **`details_models.rs`** | Space root only, `details_role_models.rs` | open |
| `description` | Description | Context | **`details_description.rs`** | `description_open` | closed |
| `instructions` | Instructions | Context | `details_instructions.rs` | `instructions_open`, open on the Space root | closed on items, open on the Space root |
| `proposals` | Proposed instructions | Context | `details_user_actions.rs` | `proposals_open`, shown only with proposals | closed |
| `effective` | Effective instructions | Context | `details_instructions.rs` | `effective_open` | closed |
| `artifacts` | Artifacts | Context | `details_artifacts.rs` | has its own header | open |
| `documentation` | Documentation | Context | **`details_documentation.rs`** | raw key dump at `details_panel.rs:2411-2434`, only after a scan | open once an inventory exists |
| `references` | External references | Context | **`details_references.rs`** | `references_open` | closed |
| `integrations` | Integrations | Context | `details_linear.rs`, `details_pr_sync.rs` | Linear and PR blocks inline; Linear paste hint | open |
| `project` | Project | Project | **`details_project.rs`** (moved from `render_project_section`) | not collapsible | open |
| `manager` | Manager | Project | `details_manager.rs` | inside the project block, project items only | open |
| `execution` | Execution | Project | `details_execution.rs` | `execution_open` | closed |
| `container-template` | Container template | Project | `details_container_template.rs` | not collapsible | open |
| `resync` | Re-sync | Project | **`details_resync.rs`** (moved from `render_resync`) | inline, project only, while a run exists | open |

Rule for the defaults column: a section that was visible and not collapsible before opens by default, so the redesign hides nothing that was visible. A section that was collapsible keeps its default. A test pins every default to this table.

Space root variant (`render_space_root`, `details_instructions.rs:1140`) uses the same component and the kind `space-root`:

| Id | Title | Module | Default open |
|---|---|---|---|
| `approval-rules` | Approval rules | `details_instructions.rs` | open |
| `required-actions` | Required actions | `details_user_actions.rs` | as above |
| `friction` | Friction | `details_friction.rs` | open |
| `instructions` | Instructions | `details_instructions.rs` | open |
| `proposals` | Proposed instructions | `details_user_actions.rs` | closed |
| `execution` | Execution | `details_execution.rs` | closed |
| `templates` | Blueprints | `details_templates.rs` | open |
| `linear` | Linear | `details_linear.rs` | open |
| `pr-sync` | Pull request sync | `details_pr_sync.rs` | open |
| `pr-prompts` | Pull request prompts | `details_instructions.rs` | open |
| `worker-automation` | Worker automation | `details_linear.rs` | open |
| `worker-context-window` | Worker context window | `details_linear.rs` | open |
| `worker-call-nudge` | Worker call nudge | `details_linear.rs` | open |
| `models` | Models | `details_models.rs` | open |
| `review-launch` | Review launch | `details_instructions.rs` | open |

The Space root's legacy "Worker context window" section stays. It and the Models Worker window chip write the same stored cell (the proto doc says the two never disagree), so both always read the same value.

Header chips and action bar (module **`details_header.rs`**, new; the title edit, breadcrumbs, close button and footer stay in `details_panel.rs`):
- Chips: base status word, effective status when it differs, "N need you" (blue outline, from `rollup.unresolved_user_action_count`), "Waiting until <date>", "Archived", "Project", and the created-by line as a meta chip (replaces `render_created_by`'s separate line).
- The Pending / Active / Completed picker (`set_status`) stays beside the chips unchanged.
- Action bar: Open plan, View documentation inventory (project), Re-sync documentation (project), Review this work / Open review, Start Chat (hidden when archived), Expand all, Collapse all. Every existing button keeps its `debug_selector`.

Summary chips per section (shown on the closed row, computed without rendering the body): Required actions "N open"; Chats "N"; Items "N" and "N need you"; Queue "N queued" or "paused"; Swarm "N workers" once read; Waiting the date; Models "N custom" (roles with a setting at this level); Description first 40 characters or "none"; Instructions "N own, N inherited"; Proposed "N pending"; Artifacts "N"; Documentation "N documents, N pending"; References "N"; Integrations the Linear ticket id and PR number when present; Project "project" or "not a project"; Manager state word; Execution "custom" or "inherited"; Container template "follows" or "detached"; Re-sync its status word.

`render()` must not grow. The current body is 602 lines (`details_panel.rs:1876-2477`). After S2 it must be at most 150. A test enforces it by reading the file with `include_str!` and counting the lines of `fn render`.

## 3. The `detail_section` component

Lives in `components/outline_parts.rs` (the plan's location), re-exported from `components`. Shape:

`detail_section(id, title, summary: Vec<SummaryChip>, open, on_toggle, body) -> Stateful<Div>`

- `id` is the section id, used as the element id and `debug_selector` `detail-section-<id>`; the header is `detail-section-<id>-toggle`.
- `SummaryChip { label, tone }` with tone Neutral, Attention (blue outline), Success, Warning. Chips are text plus an optional outline, no icons.
- `on_toggle` is a listener the caller builds from `cx.listener`, as `outline_section_header` callers do today.
- `body` is a closure called only when `open`. A closed section therefore does no body work (this keeps Swarm's "nothing is read until opened" rule and the model catalog load lazy).
- The header reuses `outline_section_header`'s chevron and label and adds the chips right-aligned. Long titles and chips wrap beneath the title on a narrow pane; the header is never truncated to nothing, so a closed section always shows a readable name and state.
- Sections replace both ad hoc patterns, `outline_section_header` + manual `*_open` flags and bare `outline_list_heading` blocks. `outline_section_header` stays for other callers.

Open state resolution: `effective_open = forced_open || stored.unwrap_or(default)`. `forced_open` is the existing "keep it open while a draft exists" rule (`description_open || editing_description`, `instructions_open || instruction_draft`, `execution_open || execution_draft`, `references_open || adding_reference`). A forced open never writes the preference, and closing is ignored while forced (as today).

## 4. Open-state persistence

Key: **(item kind, section id)**. Item kind is one of `space-root`, `project` (an item with `is_project`), `item`. A section a user collapses stays collapsed on every item of that kind, which is what the plan asks for.

Storage: a per-device file `overview-details-sections.json` in the engine data dir, beside the other overview UI-state files. It is local UI state, not synced workspace data. It uses `overview_positions::load_string_set` and an atomic write, the same convention as `overview-linear-panel.json` (`linear/prefs.rs`). It is a separate file, not `UI_FLAGS_FILE`, for the reason `OUTLINE_COLLAPSED_FILE` gives: that file is rewritten on every view toggle.

Entries are strings `open:<kind>:<id>` or `closed:<kind>:<id>`. Absence means "use the default". Storing both directions means a later change of a default never flips a choice the user made.

| Case | Behaviour |
|---|---|
| Unknown or retired section id, or an id valid for another kind | Ignored on read. Dropped from the file the next time any toggle writes it, because the writer filters to the registry. An id that is later re-added to the registry starts at its default. |
| Unknown entry prefix (a future format) | Ignored on read and kept on write. |
| Restart | Loaded once when `data_dir` is known (it is `None` until engine bootstrap ends, so the load is retried each render until then). A toggle made before the load wins over the older file, the same rule as `view_prefs_touched`. |
| Missing or corrupt file | Reads as empty (defaults), logs a warning, never blocks rendering. The next toggle rewrites a valid file. |
| Save failure | Logs a warning. The in-memory state still applies for the session. No error is shown in the item page. |
| Stale entry | An entry whose section does not apply to the current item (for example `manager` on an `item`) is never read for it. |
| Concurrent windows or processes | Each toggle reads the file, changes only its own entry and writes atomically, so two windows toggling different sections both persist. Two toggles of the same section: last writer wins. A window does not live-refresh from the other; it picks the change up the next time it loads (a new window, a restart). The temp file name carries the process id and a counter so two writers never interleave bytes in one temp file (the shared `.json.tmp` name in `write_json_atomic` could; a small `save_string_set_unique` is added for this file only). |
| Expand all / Collapse all | One read-modify-write that sets an explicit entry for every section in the registry for the current kind. |
| Swarm | It reads on open. A persisted open therefore loads it on every project page; that is the user's explicit choice. Default stays closed. |
| Tracker | Not in this file. The Tracker already persists its section state in `UiSettings.tracker_sections` with its own keys (`queue`, `not-queued`, `cleanup`, `runs`, `stage-*`, `stale`, `other-chats`, `pr-details-unavailable`). S5 keeps that store and its defaults, including the Done group's "collapsed above 5 rows" default, so the two key spaces cannot collide. |

## 5. Models section

Module `details_models.rs`; `details_role_models.rs` is deleted in S3, and its five tests are rewritten against the new module.

Table: one row per role from `LaunchRole::ALL`. The Space root shows seven rows; a project or item shows six (no Assistant, which `SetRoleModelDefault` rejects for items). Columns: Role, Model chip, Effort chip, Window chip, source badge per chip, suggestion cell.

- Values come from `mast_proto::resolve(snapshot, item_id, role, &ExplicitChoice::default())`. For the Space root the item id is `SPACE_ROOT_ITEM_ID`, for which `layers_for` returns only the Space layer. The UI does not reimplement precedence.
- Source badge, from `FieldSource`: `Item{id}` equal to this item reads "This item", another id reads "From <item title>"; `Project{id}` reads "Project" (or "From project" on a descendant); `Space` reads "Space"; `Auto` reads "Auto"; `BuiltIn` reads "Built-in". `Explicit` and `ExperimentPin` do not occur in the table; they matter only in Start Chat.
- A `None` value with source `BuiltIn` shows the built-in name where it is known (Worker, Reviewer and Verifier show the worker default; Lead, Manager and Assistant show the default Claude model; Coordinator shows "Same as its chat") and "Default" for effort and window. A `None` value with `Auto` shows "Auto (router picks)".
- Suggestion cell: the stub (section 9) returns "Collecting data" for every role, so no Accept appears at release. The cell reserves the dashed chip with Why / Accept / Dismiss for T12c, using the design's styling: dashed chips and these four controls appear only for model recommendations, never for status.
- A "Prices synced <date>" chip sits in the section's summary row on every page. On the Space root a "Re-fetch pricing" button sits beside it. The button is not rendered, and is not reserved as a disabled control, until W5-T11's RPC exists; it is gated by one constant, `PRICE_REFETCH_AVAILABLE = false`, that the T11 integration flips. With no price data the chip reads "Prices: not synced". On project and item pages the chip is read-only and links to the Space root.
- Archived items: editors are disabled and the table is read-only.
- Capability: editors are enabled only when the owning device advertises `role-model-defaults-v1` (`device_supports(space_row.device_id, ...)`); otherwise the table is read-only with one note. A missing device row counts as unsupported.
- Manager line: `details_manager.rs:193` ("Worker model: claude-code, …") becomes a read-only model chip carrying the same text and the existing selector `project-manager-worker-model`, with "Open source" jumping to the Models row for the Worker role. The value is the same cell as the Models Worker row (the project's Worker model is the Manager's `workerModel`).

## 6. Chip editor write path

A chip click opens one popover per (item, role, field-group) with three fields, each Inherit / Auto / Value:

- Model: harness rail plus model list, from the `ManagerModels` cache keyed by (device, harness) and loaded on open with `list_models(harness, target_device, false)` as the old section did.
- Effort: the model's own ladder (`Model.reasoning_levels`, falling back to the harness's); an effort the model does not offer is not listed.
- Window: only the sizes the mutation accepts (`WORKER_CONTEXT_WINDOW_SIZES`, because `check_params` rejects any other size for every role). See open question Q1.
- Inherit's label states what it would inherit: it is `resolve_layers(&layers[1..])` where `layers = layers_for(...)`, because layer 0 is always the level being edited. For the Space root that is empty, so it reads "Built-in".
- Auto is shown but disabled, with the text "Available when the router is wired (W4-T5c)", behind one constant `AUTO_SELECTABLE = false`. An Auto stored by another device still displays as "Auto" and can be changed to Inherit or a value.
- Picker note: the plan names `HarnessModelPicker` and `TraitsPicker` in `pickers.rs`. They do not exist as types; `pickers.rs` has one `Pickers` entity with no change callback. The popover is built on `popover::Popup<T>`, `anchored_menu_*` and `popover_card` (the pattern `Pickers` itself uses) and on the same pure helpers (`trait_ladder`, `clamp_reasoning`, `normalize_model_rows`). It does not reuse the `Pickers` entity.

Save sends exactly one `SetRoleModelDefault`:
- `space_id`; `work_item_id` is `None` on the Space root and `Some(item)` otherwise; `role`.
- `model`, `effort` and `context_window` are `Some(..)` only for fields whose draft differs from this level's stored setting. An untouched field is `None`, which the host leaves unchanged. `Inherit` clears a field. `dismissed` is unchanged.
- No field differs: nothing is sent and the popover just closes.
- A model Value needs the catalog loaded and the id listed (the old `validated_role_model` rule); otherwise Save shows the reason and stays open. Saving Inherit or Auto needs no catalog.

Idempotency and replay:
- The operation id is created once per Save click with `new_operation_id()`, held with the params in a per-(item, role) `pending` record, and not regenerated.
- The actions facade retries transient transport failures with the same serialized params (same operation id). The host keeps the last 16 operation ids per row, so a replay applies once, even after a later change (the proto documents this). The UI never re-sends on its own after a definitive error; the user's next Save gets a new id.
- A second Save, Accept or Dismiss on the same (item, role) while one is in flight is ignored (the old section's `saving` rule, but per (item, role) so different roles stay independent; each role is a separate stored cell, `modelDefault:<role>`).
- Restart while a write is in flight: the pending record is lost, nothing is re-sent, and the UI shows whatever the snapshot says. Because the facade already retried within the session, the worst case is one write that landed unseen, which the snapshot then shows.
- Two devices editing the same role: the patch carries only the changed fields, so another device's change to a different field survives. The same field is last writer wins. The UI does not read-compare before writing (the host offers no compare-and-set).
- A definitive error (item archived, deleted, role unknown, invalid size) is shown as one line under the section and the popover stays open with the draft intact.

Accept (live from T12c; exercised now by a test fixture source) writes the suggested fields as one mutation at the scope being viewed. Dismiss writes `dismissed` with the suggestion's fingerprint.

Undo, after Accept or Dismiss, through a toast (`models-undo-toast`, `models-undo`, `models-undo-close`, six second lifetime like the outline move toast; no generic Undo toast exists, so this is a small new component in `outline_parts.rs`):
- At click time the UI captures, for each field the action touches, `before` (this level's stored `FieldSetting`, or the stored `dismissed`) and `after` (what it wrote).
- Undo re-reads the current snapshot. If every touched field still equals `after`, it sends one mutation restoring `before`, with a new operation id; `Inherit` restores an unset field. Otherwise it sends nothing and the toast reads "Can't undo: this default changed since. The current setting was kept."
- Cases that count as "changed since" and send nothing: the user or another device edited the field, the role entry was cleared, the item was archived or deleted, or the item is no longer visible in the snapshot.
- The toast's button is disabled after one click, so a double click sends once. A retried Undo reuses its operation id.
- The toast is dropped when the user selects another item, closes the panel, or the six seconds pass. It does not survive a restart.

## 7. Cancelling a popover mid-edit

- Escape, a click outside, or Cancel discards the draft. Nothing is sent and nothing asks for confirmation (the draft is at most three choices; nothing typed is lost).
- Escape closes the popover before any other Escape handling. The details panel's Escape chain (`details_panel.rs:1882-1915`: instruction draft, proposal review, execution draft, title, description, reference, then close) is unchanged and runs only when no popover is open.
- Opening a different chip's popover discards the first one's draft.
- Selecting another item or closing the panel closes the popover and discards the draft.
- A snapshot update for the same item while the popover is open keeps the draft; Save is a patch against the newest stored values.
- Once Save has been sent the write cannot be cancelled. Closing the popover after that only hides it. The outcome shows in the table or as the one-line error.
- A catalog load that is still in flight when the popover closes is dropped by the existing generation counter.

## 8. Start Chat prefill

Code: `shell/start_chat_ui.rs`, in `open_start_chat_as` right after the picker is built (about `:327`), which already holds the snapshot.

- Role: `LaunchRole::of_standing_role(kind)` for a Manager, Lead or Assistant start; `Worker` for an ordinary chat started on an item (see Q2).
- Resolve with `resolve(&snapshot, item_id, role, &ExplicitChoice::default())` and seed the picker: harness and model through `seed_launch_model`; effort through `clamp_reasoning`; the window by matching the token count to the model's `contextWindow` option choice. A value that cannot be matched is not seeded, and the label says so ("window not offered by this model").
- `Pickers` gains one method, `seed_resolved(...)`, that seeds model, effort and the window option without touching the sticky composer defaults.
- Label under the `start-chat-agent` row, selector `start-chat-model-source`: "from project default" when all seeded fields share one source; "model from project default · effort from Space default" when they differ; "Chosen here" once the user changes any seeded pick; "Built-in default" when nothing is set; "Auto" is never seeded.
- Launch is unchanged: the dialog still sends the picker's concrete config. With nothing changed that config equals the resolved defaults, which is what the engine's launch rule E3 expects to record. No engine change.
- No experiment pin is passed (the item page has no pin to read here); a pinned item is the router's concern.

## 9. Suggestions stub

`SuggestionSource` is a small trait in `details_models.rs`: `fn suggestion(&self, scope, role) -> SuggestionState` with `Collecting { have, need }`, `None`, and `Suggested(..)`. The production source returns `Collecting` for every role. A test source returns `Suggested` so Accept, Why, Dismiss and Undo are tested now. T12c replaces the production source and nothing else.

## 10. Preservation inventory

"Meter" and "all six filters" are untouched elements, not rebuilt. Selectors are the ones in the code today and must still be present.

### Item page (S2)

| Behaviour | Selector or entry | After |
|---|---|---|
| Breadcrumbs and Space root link, close, panel marks | `work-item-crumb-space-root`, `work-item-crumb` | `details_panel.rs`, header, unchanged |
| Title edit, Enter saves, Escape chain order | title input | `details_panel.rs`, unchanged |
| Linear title sync marker | `linear_sync_marker` | header, unchanged |
| Help card, skill source sync | `help_card("item-details")` | `details_panel.rs`, unchanged |
| Status picker Pending / Active / Completed | `set_status` | `details_header.rs` |
| Attention indicator | `outline_details_attention` | header chip "N need you" |
| Created-by line | `render_created_by` | header meta chip |
| Open plan | `work-item-open-plan` | action bar |
| View documentation inventory (project) | `project-document-inventory` | action bar; result in Documentation |
| Re-sync documentation (project) | `project-resync-start` | action bar; run in Re-sync |
| Review this work / Open review | `work-item-review-work` | action bar |
| Start Chat (hidden when archived) | `work-item-start-chat` | action bar |
| Documentation inventory list, recorded time, pending lines, multi-owner claims, Open inventory task | `project-document-task` | `details_documentation.rs`; no raw dump |
| Waiting: Tomorrow, 1 week, Clear, custom date | `waiting-tomorrow`, `waiting-week`, `waiting-clear`, `waiting-custom` | `details_waiting.rs` |
| Required actions, options, notes, artifact links, Reply & resolve | `required_actions_view.rs` | `details_user_actions.rs` section; the view itself unchanged |
| Swarm | `details_swarm.rs` | section, lazy read kept |
| Linear block, sync markers, paste hint | `details_linear.rs` | Integrations |
| PR block, status refresh on first open | `details_pr_sync.rs` | Integrations |
| Artifacts and their menus | `details_artifacts.rs` | section |
| Description toggle, editor, Save, Cancel | `work-item-description-toggle`, `work-item-description-editor`, `work-item-description-save`, `work-item-description-cancel` | `details_description.rs` |
| Instructions editor, drafts, discard confirm | `details_instructions.rs` | section |
| Proposals, template proposals, history | `details_user_actions.rs` | section |
| Effective instructions | `work-item-effective-toggle` | section |
| Execution view and editor | `details_execution.rs` | section |
| Chats list, open, Disassociate, Associate list | `work-item-chat-{ix}`, `work-item-chat-remove-{ix}`, `work-item-associate-toggle`, `work-item-associate-list` | `details_chats.rs` |
| Child items list and open | `work-item-child` | `details_chats.rs` |
| External references: toggle, open, Add, Remove | `work-item-references-toggle`, `work-item-reference-add`, `work-item-reference-save`, `work-item-reference-cancel`, `work-item-reference-remove` | `details_references.rs` |
| Project: mark / unmark, convert, save blueprint, forms | `work-item-project-toggle`, `work-item-convert-project`, `work-item-save-template` | `details_project.rs` |
| Template review, Manager, worker destination | `details_template_review.rs`, `details_manager.rs`, `set_worker_destination` | `details_project.rs` and the Manager section |
| Work queue: project queue, Add to / Remove from project queue | `render_queue_section` | `details_queue.rs` |
| Container template: rules, follow state, Apply | `details_container_template.rs` | section |
| Re-sync: diff fold, apply | `render_resync`, `fold_resync_diff` | `details_resync.rs` |
| Error line | `work-item-details-error` | bottom of the body, unchanged |
| Archive / Restore footer | `work-item-archive`, `work-item-restore` | footer, unchanged |
| Space root: every block in `render_space_root` | section 2, second table | same modules, wrapped |
| Space root "Default models" chips and Reload | `role-model-*` selectors | Models Manager and Worker model chips write the same cells; the legacy chip selectors are retired with the legacy section |

### Tracker (S5), baseline from `shell/team_ui.rs` (the Tracker is the "Team" tab in code)

The meter and the filter chips are not inside any disclosure and are not rebuilt. The Attention card is additive and links to the existing Answer path. Existing section keys and defaults are kept.

| Behaviour | Where (current) | After |
|---|---|---|
| Stage meter `tracker-stage-bar`: 5 px, six ordered stages, positive counts only, `flex_grow(count)` | `team_ui.rs:1950-1957` | unchanged, directly beneath the source, above the chips |
| Six stage chips plus Needs You, always drawn including 0; click selected chip restores All | `tracker-filter-Stage(..)`, `tracker-filter-NeedsYou`, `team_ui.rs:1958-1968` | unchanged |
| PR-details-unavailable and cleanup rollup chips | `tracker-pr-pending`, `tracker-cleanup-toggle` | unchanged; cleanup chip still toggles the `cleanup` section |
| Per-row lifecycle track with observed / not observed tooltip | `tracker_stage_track`, `team_ui.rs:307` | unchanged |
| Checklist dots (at most eight) and done/total, only when progress exists | `tracker_checklist`, `tracker-progress-{chat}` | unchanged |
| Needs-you chip on rows; Answer button; Asked line | `tracker-needs-you-{id}`, `tracker-answer-{id}` | unchanged. The Attention card's Answer calls the same handler |
| Queue: position and state text, Up / Down / Remove, Add, done-in-queue note, Pause / Resume (also on an empty paused queue), paused / pause-note / held notices, collapsed "N queued need you" | `team_ui/queue.rs`, `tracker-queue-*` | rows and controls unchanged; the Queue heading becomes `detail_section` with the same key `queue` |
| Not queued group and its eligibility rule | `tracker-not-queued`, `team_ui.rs:1993-2024` | unchanged; heading becomes `detail_section`, key `not-queued` |
| Row click opens chat; secondary click menu; ticket and PR links with modifier; Review PR, Merge…, Changes; every inner action stops propagation | `team-worker-{id}`, `tracker-review-*`, `tracker-merge-*`, `team-worker-changes-*` | unchanged |
| Additional chats, completion report, unseen explanations, status badges | `tracker-chats-*`, `team-worker-report-toggle-*` | unchanged |
| Cleanup: diagnosis, keep reasons, Move, Archive, Open chat, Mark completed, Resolve, Open Linear, Link issue, Link PR, pickers, Clean all and its confirm / cancel / result | `team_ui/cleanup.rs` | unchanged; heading becomes `detail_section`, key `cleanup`, default collapsed |
| Runs, capacity header, wake settings chip and popover with all nine toggles, held and Deliver now, unseen | `team_ui/runs.rs`, `wake_ui.rs` | unchanged; Runs heading becomes `detail_section`, key `runs` |
| Source header, Refresh, Link Linear project and its picker states, source notices, archived-coordinator notice, No tickets yet, Archive finished, Show archived, Unarchive | `team_ui.rs:1887-1951`, `2685`, `2773` | unchanged |
| Stage groups, Stale, Other chats, PR details unavailable and their section keys and defaults, the Done group collapsing above 5 rows | `UiSettings.tracker_sections`, `team_ui/sections.rs` | unchanged keys and defaults; headings may use `detail_section` |
| Tab, tab count, activity dot, shortcut (`mod-alt-t`, `t`), expand and restore | `right-surface-team-tab`, `right-surface-team-dot` | unchanged |
| Attention card (new): question, owning item, Answer, only when something needs an answer | `tracker-attention-{id}` | new, above the Queue; it is a summary, not a second row, so no row appears twice |

### Sidebar (S6)

| Behaviour | After |
|---|---|
| Existing Required actions entry and the Needs You count | promoted to a labeled "Needs You" row; same target, same count |
| Running and needs-interaction chat filters | unchanged, still in View, still count chats |
| Account menu, sync state, sign-in/out, recovery, update and restart notices | unchanged |
| Settings | one new "Settings" entry beside the account menu; it opens the existing settings route, with no change to the 13 route labels or their visibility rules |
| Space picker, search, outline, List, Inbox, PR dashboard, Scheduled, shortcuts, drag targets, pins | unchanged |

## 11. Failure matrix (replay, restart, stale ref, cancellation)

| Case | Open-state store | Chip editor Save | Undo / Dismiss | Start Chat prefill |
|---|---|---|---|---|
| Replay | A toggle is idempotent: it sets an explicit value | Same operation id on facade retry; host applies once | Undo has its own id; retried with the same id; disabled after one click | No write |
| Restart | Reloaded from the file; a toggle before load wins | Pending record lost, nothing re-sent, snapshot shows truth | Toast gone; no Undo after restart | Re-resolved on each open from the snapshot |
| Stale or missing ref (item archived, deleted, role cleared, device lacks capability, catalog unloaded) | Stale entries ignored | Archived or unsupported: editors disabled. Deleted or invalid: host error shown, popover kept open | Undo refused when any touched field changed or the item is gone | Missing item: dialog behaves as today with no prefill; unknown source: no label |
| Cancellation | n/a | Esc, outside click, Cancel discard the draft; an already-sent write cannot be cancelled | Toast expiry, item switch or close drops it; a sent Undo cannot be cancelled | Cancelling the dialog sends nothing |
| Concurrent writers | Per-entry read-modify-write, unique temp file | Patch of changed fields only; same field last writer wins | Refused if the field no longer equals what Accept wrote | Reads the snapshot at open time |

## 12. Tests

Names are the test function names to add or keep. All run on Fedora; this Mac has no Cargo.

Component and store (`outline_parts`, `details_sections`):
- `section_registry_lists_each_block_once_per_kind` (walks the table in section 2: unique ids, a module, a default per kind)
- `section_defaults_match_pre_change_visibility`
- `a_toggle_persists_per_kind_and_applies_to_every_item_of_that_kind`
- `a_forced_open_for_a_draft_never_writes_the_preference`
- `unknown_and_retired_ids_are_ignored_and_dropped_on_write`
- `unknown_entry_prefixes_survive_a_write`
- `a_missing_or_corrupt_file_reads_as_defaults_and_a_failed_save_keeps_session_state`
- `a_toggle_before_the_data_dir_exists_wins_over_the_file`
- `two_writers_toggling_different_sections_both_persist`
- `expand_all_and_collapse_all_set_every_section_of_the_kind`
- `a_closed_section_does_not_build_its_body`
- `render_stays_under_the_line_budget`
- `swarm_reads_only_when_its_section_is_open`

Models (`details_models`):
- `role_rows_by_scope_have_seven_on_the_space_root_and_six_elsewhere`
- `source_badges_name_item_project_space_auto_and_built_in`
- `inherit_label_names_the_next_level_up`
- `the_editor_sends_only_changed_fields_and_nothing_when_unchanged`
- `a_save_keeps_one_operation_id_across_facade_retries_and_a_new_one_per_save`
- `a_second_save_on_the_same_role_is_ignored_while_one_is_in_flight`
- `window_choices_are_the_sizes_the_mutation_accepts`
- `effort_choices_come_from_the_models_own_ladder`
- `a_model_value_needs_a_loaded_catalog_but_inherit_and_auto_do_not`
- `auto_is_disabled_while_the_router_is_not_wired`
- `editors_are_read_only_without_the_capability_and_for_archived_items`
- `a_definitive_host_error_keeps_the_popover_and_the_draft`
- `escape_outside_click_and_cancel_discard_without_sending`
- `opening_another_chip_or_selecting_another_item_discards_the_draft`
- `a_sent_save_survives_closing_the_popover`
- `escape_closes_the_popover_before_the_details_escape_chain`
- `accept_writes_one_mutation_at_the_viewed_scope`
- `undo_restores_the_previous_fields_with_a_new_operation_id`
- `undo_is_refused_when_the_field_was_edited_elsewhere_or_the_item_is_archived_deleted_or_cleared`
- `a_double_click_on_undo_sends_once`
- `the_toast_expires_and_is_dropped_on_item_switch`
- `dismiss_writes_the_fingerprint_and_undo_clears_it`
- `the_stub_source_reports_collecting_and_shows_no_accept`
- `the_manager_worker_model_is_a_chip_with_its_selector_and_an_open_source_link`
- `the_refetch_button_is_hidden_until_the_rpc_flag_is_on_and_the_prices_chip_is_read_only_off_the_space_root`

Start Chat (`start_chat_ui` tests):
- `start_chat_seeds_the_picker_from_resolve_and_labels_one_shared_source`
- `mixed_sources_are_named_per_field`
- `changing_a_pick_flips_the_label_to_chosen_here`
- `auto_and_built_in_are_not_seeded`
- `an_unsupported_effort_is_clamped_and_an_unmatched_window_is_not_seeded`
- `a_standing_role_start_resolves_its_own_role`
- `an_untouched_launch_config_equals_the_resolved_defaults`

Tracker and sidebar (extend, not replace):
- Keep passing: `stage_track_uses_theme_colors`, `tracker_filters_by_lifecycle_and_needs_you`, `tracker_filters_workers_by_rollup`, `tracker_queue_follows_the_stage_filter`, `tracker_keeps_its_groups_and_pause_toggle_for_a_paused_empty_queue`, `a_pr_cache_update_refetches_the_chats_link_status_and_moves_its_stage`, `tracker_does_not_rebuild_on_unchanged_frames`, `tracker_sections_collapse_one_at_a_time_and_stay_that_way`, `tracker_collapses_a_large_done_group`, `tracker_cleanup_heading_keeps_its_open_state_across_tabs_and_restart`, `tracker_shows_state_specific_actions`, the cleanup and wake tests listed in the code map.
- New: `the_stage_bar_and_all_six_filter_chips_stay_outside_every_disclosure` (nonzero segment widths, zero-count chips present), `a_stage_filter_toggled_twice_restores_all_with_sections_converted`, `the_attention_card_calls_the_existing_answer_path_and_adds_no_row`, `converted_tracker_headings_keep_their_section_keys_and_defaults`, `a_zero_count_appears_only_after_its_source_loaded`.
- Sidebar: `the_needs_you_row_opens_required_actions_with_the_same_count`, `the_settings_entry_opens_the_existing_route`, `running_and_needs_interaction_filters_still_count_chats`.

Preservation walk:
- `every_inventoried_item_page_selector_is_present` renders project, plain item, archived item and Space root fixtures and asserts every selector in section 10 appears, with sections open.

## 13. Light previews and ui-flows (captured on Fedora later)

Light theme only, one legible image per scene, published by the preview script. New scenes registered in `crates/ui/tests/ui_preview.rs`:
- `details` (existing, updated): a plain item, mixed open and closed sections with summary chips.
- `details-project`: a project with the Manager chip, Queue, Documentation inventory loaded, and Models with Item, Project and Space sources and a stub "Collecting data" suggestion.
- `details-models-space`: the Space root, all seven roles, "Prices synced" chip, no Re-fetch button.
- `details-models-editor`: a popover open on the Worker model chip.
- `details-collapsed`: every section closed, showing summary chips only.
- `tracker-expanded` (existing, updated): meter, six filters, Attention card, Queue open, Cleanup and Wake collapsed.
- `overview` (existing, updated): the labeled Needs You row and the Settings entry.
- A Start Chat scene showing the source label (`start-chat-prefill`).
Existing `details-manager` and `details-swarm` are updated, not removed.

ui-flow `crates/ui-driver/scenarios/item-model-defaults.yaml` (new): open a project's details; open Models; click the Worker model chip; open the popover; pick another model; Save; the chip and its "This item" badge read the new model; reopen and press Escape (nothing changes); set Inherit; the badge reads "Project" or "Space" again; start a chat from the item and read `#start-chat-model-source`. Accept and Undo are covered by unit tests with the fixture source, because the production source is the stub.

Existing flows that must still pass on the same SHA: `medium-tracker`, `medium-overview`, `scheduled-pins`, `settings-accounts`, `handoff-model-options`. The Tracker code map found that `medium-tracker` checks `#tracker-stage-bar` and the six filter selectors but never clicks a chip or checks widths; the new unit tests above cover those gaps.

Fedora runs (by the owner of the Fedora slot, per the release rules, one job per slot, admitted with `scripts/remote-cargo.sh start --admit`): `cargo test -p mast-ui --lib work_outline -- --test-threads=1`, then the Start Chat and Tracker test filters, then `scripts/ui-preview.sh --light-only`, then the five ui-flows. Heavy test selection is validated first. The reviewer and the coordinator get the actual executed test names, counts (selected, passed, failed, skipped) and the candidate SHA.

## 14. Decisions I made and open questions

Decided here (change them in review):
- The Tracker section state stays in `UiSettings.tracker_sections`; the new item-page store is a separate file.
- Defaults mean "what was visible stays visible".
- Attention is an additive card, not a new group of rows.
- Undo covers Accept and Dismiss, not a manual Save (a manual edit is undone by editing again).
- Legacy "Default models" chips and their `SetRoleDefaultModel` UI path are retired; Models writes the same cells through `SetRoleModelDefault`. A host without `role-model-defaults-v1` gets a read-only table.

Open for the reviewer or the coordinator:
- **Q1.** `check_params` (`role_model_defaults.rs:91`) rejects any window outside `WORKER_CONTEXT_WINDOW_SIZES` (64K, 128K, 200K, 272K, 500K) for every role, but Claude's window options are 250k, 500k, 750k and 1m. The window chip therefore cannot set a Claude 1M default. I proceed with the accepted sizes and report this as a W5-T12a follow-up. Is that acceptable for 0.3.0?
- **Q2.** Is `Worker` the right role to prefill for an ordinary chat a user starts on an item? Today a user start with no role gets no defaults at all, so this is a behaviour change.
- **Q3.** Are S5 (Tracker) and S6 (sidebar) in this task as written, with the Settings and Accounts regrouping left to the coordinator?
- **Q4.** The plan names `HarnessModelPicker` and `TraitsPicker`; neither exists. The popover is built from the `Popup` pattern and shared helpers instead.

## 15. Sign-off

| Role | Name | Date | Verdict |
|---|---|---|---|
| Author | W5-T12b owner (Sonnet) | 2026-11-30 | proposed |
| Independent reviewer | | | |

Rule: the verdict cell reads **AGREED** only after the reviewer has checked sections 4, 6, 7, 11 and 12 against the code and against this page's own failure matrix, and any changes the review asked for are in this file. Implementation starts after that.
