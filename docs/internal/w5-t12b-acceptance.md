# W5-T12b acceptance page: item page redesign, Models section, Tracker adoption

Status: **AGREED** @ `8d51fcd6e` (reviewer f14cea9b, section 15). Implementation follows this page; a change to it goes back to the reviewer.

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
| S5 | Tracker adoption: `detail_section` for a new Attention section, Queue, Not queued, Cleanup, Wake settings and Runs, under ATTENTION, WORK and MAINTENANCE labels. The meter, chips and rows do not change | unit tests, light preview, existing ui-flows |
| S6 | Sidebar: a labeled Needs You row and a Settings entry beside the account menu | unit tests, light preview, existing ui-flows |

Out of scope, per Astra's integration order ("scheduled separately by the coordinator"): the Settings index regrouping, the Accounts page rework, the Inbox, Pull requests and Scheduled tasks layout changes. S5 and S6 are both in scope (section 14, Q3); S6 is the last slice. Also out of scope: the recommendations engine (W5-T12c), the price fetch and its RPC (W5-T11), changing `CHEAPEST_CLAUDE_MODEL`, and any engine or proto change. If a proto or engine change turns out to be needed it is reported to the coordinator, not made here.

## 2. Section list and each section's module

Every block of the item page uses one collapsible `detail_section`. A section's rendering lives in its own `details_*.rs` module. `render()` only composes: header, action bar, then the groups below. Section ids are stable strings; they are the persistence key.

Groups follow Option A: Work, Models, Context, Project. The status row becomes header chips plus an action bar, outside the groups.

| Id | Title | Group | Module (new in bold) | Today | Default open |
|---|---|---|---|---|---|
| `required-actions` | Required actions | Work | `details_user_actions.rs` | `required_actions_open: Option<bool>`, auto-opens when requests exist | forced open while unresolved requests exist, else the stored choice (default closed) |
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

`render()` must not grow. The current body is 602 lines (`details_panel.rs:1876-2477`). After S2 it must be at most 150. The non-test part of `details_panel.rs` must also stay at most 1,700 lines after S2 (2,479 today), and no new helper over 80 lines may be added to it, so growth cannot move into helpers. A test enforces both by reading the file with `include_str!`.

## 3. The `detail_section` component

Lives in `components/outline_parts.rs` (the plan's location), re-exported from `components`. Shape:

`detail_section(id, title, summary: Vec<SummaryChip>, open, on_toggle, body) -> Stateful<Div>`

- `id` is the section id, used as the element id and `debug_selector` `detail-section-<id>`; the header is `detail-section-<id>-toggle`. A caller can override the header selector with `.header_selector(..)`; the Tracker uses that to keep `tracker-section-{key}`. The component is stateless: the caller supplies `open` and `on_toggle`, so the Tracker keeps persisting through `UiSettings.tracker_sections`.
- `SummaryChip { label, tone }` with tone Neutral, Attention (blue outline), Success, Warning. Chips are text plus an optional outline, no icons.
- `on_toggle` is a listener the caller builds from `cx.listener`, as `outline_section_header` callers do today.
- `body` is a closure called only when `open`. A closed section therefore does no body work (this keeps Swarm's "nothing is read until opened" rule and the model catalog load lazy).
- The header reuses `outline_section_header`'s chevron and label and adds the chips right-aligned. Long titles and chips wrap beneath the title on a narrow pane; the header is never truncated to nothing, so a closed section always shows a readable name and state.
- Sections replace both ad hoc patterns, `outline_section_header` + manual `*_open` flags and bare `outline_list_heading` blocks. `outline_section_header` stays for other callers.

Open state resolution: `effective_open = forced_open || stored.unwrap_or(default)`. `forced_open` is the existing "keep it open while a draft exists" rule (`description_open || editing_description`, `instructions_open || instruction_draft`, `execution_open || execution_draft`, `references_open || adding_reference`). A forced open never writes the preference, and closing is ignored while forced (as today).

## 4. Open-state persistence

Key: **(item kind, section id)**. Item kind is one of `space-root`, `project` (an item with `is_project`), `item`. A section a user collapses stays collapsed on every item of that kind, which is what the plan asks for.

Storage: a per-device file `overview-details-sections.json` in the engine data dir, beside the other overview UI-state files. It is local UI state, not synced workspace data. It uses `overview_positions::load_string_set` and an atomic write, the same convention as `overview-linear-panel.json` (`linear/prefs.rs`). It is a separate file, not `UI_FLAGS_FILE`, for the reason `OUTLINE_COLLAPSED_FILE` gives: that file is rewritten on every view toggle.

Entries are strings `open:<kind>:<id>` or `closed:<kind>:<id>`. Absence means "use the default". Storing both directions means a later change of a default never flips a choice the user made. A toggle writes its own entry and removes the opposite one. If a file somehow holds both for one section (two writers), `open` wins on read, so a conflicting entry never hides a section.

Needs You opens on entry when something needs an answer (design rule), so `required-actions` is **forced open while unresolved requests exist**, whatever is stored. With none, the stored choice applies. The Tracker's Attention section follows the same rule (section 10).

| Case | Behaviour |
|---|---|
| Unknown or retired section id, or an id valid for another kind | Ignored on read and **kept on write**. Two builds can share a data dir, and each would otherwise erase the other's ids. Retired ids are harmless leftovers. The file is capped at 512 entries; past the cap the writer drops unknown entries first, then the lexicographically last ones. An id re-added to the registry later takes its stored entry back. |
| Unknown entry prefix (a future format) | Ignored on read, kept on write, same cap rule. |
| Restart | Loaded once when `data_dir` is known (it is `None` until engine bootstrap ends, so the load is retried each render until then). A toggle made before the load is held in memory, wins over the older file (as `view_prefs_touched` does) and is **flushed in one read-modify-write the first time `data_dir` exists**, so it is not lost on a restart that comes before the load. |
| Missing or corrupt file | Reads as empty (defaults), logs a warning, never blocks rendering. The next toggle rewrites a valid file. |
| Save failure | Logs a warning. The in-memory state still applies for the session. No error is shown in the item page. |
| Stale entry | An entry whose section does not apply to the current item (for example `manager` on an `item`) is never read for it. |
| Concurrent windows or processes | Writes inside one process are serialized on the main thread. Each toggle reads the file at write time, changes only its own entry and renames atomically, so two windows or two stores toggling different sections both persist. A cross-process read-modify-write still has a small lost-update window, between the read and the rename; the worst case is one lost toggle, never a corrupt file. Two toggles of the same section: last writer wins. A window does not live-refresh from the other; it picks changes up when it next loads. The temp file name carries the process id and a counter so two writers never interleave bytes in one temp file (the shared `.json.tmp` name in `write_json_atomic` could); a small `save_string_set_unique` is added for this file only. |
| Expand all / Collapse all | One read-modify-write that sets an explicit entry for every section in the registry for the current kind. Forced-open sections stay open. |
| Swarm | It reads on open. A persisted open therefore loads it on every project page; that is the user's explicit choice. Default stays closed. |
| Tracker | Not in this file. The Tracker already persists its section state in `UiSettings.tracker_sections` (true means collapsed) with its own keys (`queue`, `not-queued`, `cleanup`, `runs`, `stage-*`, `stale`, `other-chats`, `pr-details-unavailable`). S5 keeps that store, its polarity and its defaults, including the Done group's "collapsed above 5 rows" default, and adds the keys `attention` and `wake` (section 10). The two key spaces cannot collide. |

## 5. Models section

Module `details_models.rs`; `details_role_models.rs` is deleted in S3. Its four tests are rewritten against the new module, and so are the `role-model-*` assertions in `pr_sync_tests.rs:303-324`. The old catalog "Reload models" button and the catalog error line are kept in the new editor (`models-reload`, with the error shown beside a Retry that runs the same reload).

Table: one row per role from `LaunchRole::ALL`. The Space root shows seven rows; a project or item shows six (no Assistant, which `SetRoleModelDefault` rejects for items). Columns: Role, Model chip, Effort chip, Window chip, source badge per chip, suggestion cell. Clicking any of the three chips opens the same single popover for that role (one popover per item and role), focused on the clicked field.

- Values come from `mast_proto::resolve(snapshot, item_id, role, &ExplicitChoice::default())`. For the Space root the item id is `SPACE_ROOT_ITEM_ID` (`""`), for which `layers_for` returns only the Space layer. The UI does not reimplement precedence.
- Source badge, from `FieldSource`: `Item{id}` equal to this item reads "This item", another id reads "From <item title>"; `Project{id}` reads "Project" (or "From project" on a descendant); `Space` reads "Space"; `Auto` reads "Auto"; `BuiltIn` reads "Built-in". `Explicit` and `ExperimentPin` do not occur in the table; they matter only in Start Chat.
- A `None` value with source `BuiltIn` shows the built-in name where it is known (Worker, Reviewer and Verifier show the worker default; Lead, Manager and Assistant show the default Claude model; Coordinator shows "Same as its chat") and "Default" for effort and window. A `None` value with `Auto` shows "Auto (router picks)".
- **Window chip says "Codex only".** The engine applies a resolved window only on a Codex launch (`engine/model_defaults.rs`: any other harness drops it with a note, or silently when it came from the Space layer). The chip therefore always reads like "200K · Codex only", with the same words in its tooltip. The sizes it offers are the ones the host accepts (`WORKER_CONTEXT_WINDOW_SIZES`); when the selected model's catalog lists `contextWindow` choices, only the accepted sizes that match a listed choice are offered.
- Suggestion cell: the stub (section 9) returns "Collecting data" for every role, so no Accept appears at release. The cell reserves the dashed chip with Why / Accept / Dismiss for T12c, using the design's styling: dashed chips and these four controls appear only for model recommendations, never for status.
- Prices. A "Prices synced <date>" chip sits in the section's summary row on every page. On the Space root a "Re-fetch pricing" button sits beside it. The button is not rendered, and is not reserved as a disabled control, until W5-T11's RPC exists; it is gated by one constant, `PRICE_REFETCH_AVAILABLE = false`, that the T11 integration flips. With no price data the chip reads "Prices: not synced". On project and item pages the chip is read-only and links to the Space root. The per-model empty state: once a price table is synced, a model that the table does not list shows a "no price" tag on its row in the popover's model list. Cost figures themselves arrive with T12c's suggestions; T12b shows no cost. The price table is read through a small `PriceLookup` stub that returns "not synced" until W5-T11.
- Archived items: editors are disabled and the table is read-only. This is the only guard, because the host accepts a write to an archived item (it checks only that the row exists); an archive made on another device after the popover opened still lands.
- Capability: editors are enabled only when the owning device advertises `role-model-defaults-v1` (`device_supports(space_row.device_id, ...)`); otherwise the table is read-only with one note. A missing device row counts as unsupported.
- **Manager chip.** `details_manager.rs:59-70` reads the Manager's `workerModel` and falls back to the built-in Manager worker model, ignoring the Space default, and prints "harness, model". It is replaced. The chip is fed from `resolve(snapshot, project_id, Worker, ..)`, so it always agrees with the Worker row, and it carries the same source badge. The text keeps the "harness, model" form and the selector `project-manager-worker-model`; its "Open source" jumps to the Models Worker row. The assertion in `project_ui_tests.rs:219` is updated. `ManagerView.worker_model` is removed or derived from the resolver so there is one source.
- Rev 7 lists External references inside Integrations. This page keeps it a separate section because it was separately collapsible and has its own key; the Integrations section holds Linear and PR.

## 6. Chip editor write path

A chip click opens one popover per (item, role) with three fields, each Inherit / Auto / Value:

- Model: harness rail plus model list, from the `ManagerModels` cache keyed by (device, harness) and loaded on open with `list_models(harness, target_device, false)` as the old section did.
- Effort: the model's own ladder (`Model.reasoning_levels`, falling back to the harness's); an effort the model does not offer is not listed.
- Window: as in section 5 (accepted sizes, "Codex only").
- Inherit's label states what it would inherit: it is `resolve_layers(&layers[1..])` where `layers = layers_for(...)`, because layer 0 is always the level being edited. For the Space root that is empty, so it reads "Built-in".
- Auto is shown but disabled, with the text "Available when the router is wired (W4-T5c)", behind one constant `AUTO_SELECTABLE = false`. An Auto stored by another device still displays as "Auto" and can be changed to Inherit or a value.
- Picker note: the plan names `HarnessModelPicker` and `TraitsPicker` in `pickers.rs`. They do not exist as types; `pickers.rs` has one `Pickers` entity with no change callback. The popover is built on `popover::Popup<T>`, `anchored_menu_*` and `popover_card` (the pattern `Pickers` itself uses) and on the same pure helpers (`trait_ladder`, `clamp_reasoning`, `normalize_model_rows`). It does not reuse the `Pickers` entity.

**Reading the current setting.** Every place that needs a level's current setting (the popover's open snapshot, Undo's `before` and `after`, the "changed since" check, the "No change" check) reads `layers_for(snapshot, item, role)[0].setting`, never the raw stored cell. That layer already folds in the legacy cells (the Space's manager and worker model and worker window, and a project Manager's `workerModel`), which is where those values actually live (`role_model_defaults.rs` `patch_space`, `set_item_role_default`). A test covers a project Worker model, a Space Worker model and a Space Worker window.

**Save sends exactly one `SetRoleModelDefault`, with only the fields the user touched.**
- A field is *touched* when its draft differs from the value in the snapshot taken when the popover opened. A touched field is sent (`Inherit` clears it). An untouched field is sent as `None`, which the host leaves unchanged. This replaces any rule that compares the draft with the newest stored value: a second device that sets Effort while this popover edits only Model must keep its Effort.
- `space_id`; `work_item_id` is `None` on the Space root and `Some(item)` otherwise; `role`; `dismissed` unchanged.
- No touched field: nothing is sent and the popover just closes.
- A model Value needs the catalog loaded and the id listed (the old `validated_role_model` rule); otherwise Save shows the reason and stays open. Saving Inherit or Auto needs no catalog.

**Operation ids, retry and replay.** Each (item, role) has a pending record that holds an `OperationSlot` (`work_outline/actions.rs:48`), the repo's convention for a user retry (`start_chat_ui` does the same with `dialog.op`). The inputs are the serialized params without the id.
- Same inputs give the same id; changed inputs (the draft changed) give a new id. A user's retry after a definitive error mints a new id, because the slot is reset on a definitive error. **The slot is also reset on success** of Save, Accept, Dismiss and Undo, as `details_linear.rs:431` and `details_pr_sync.rs:84` do on `Ok`. Otherwise a later identical edit reuses the id: Save Model=X succeeds, another device sets Model=Y, the user picks X again, the inputs match, and the host finds the id in its last-16 ring and silently applies nothing.
- The actions facade already retries transient transport failures four times with the same serialized params. If those are exhausted, the error is marked as a transport failure (`is_transport_failure`); the pending record is kept, the popover shows "Couldn't reach the host" with a Retry, and Retry re-sends the same inputs with the **same operation id**. The host keeps the last 16 operation ids per row, so a write that did land unseen applies once, even after a later change.
- A second Save, Accept, Dismiss or Undo on the same (item, role) while one is in flight is ignored. This guard is per (item, role), so different roles stay independent; each role is a separate stored cell (`modelDefault:<role>`).
- Restart while a write is in flight: the pending record is lost, nothing is re-sent, and the UI shows whatever the snapshot says.
- Two devices editing the same role: only touched fields are sent, so another device's change to a different field survives. The same field is last writer wins. The UI compares only against its local snapshot; the host offers no compare-and-set, so a remote edit that has not synced yet can still be overwritten. This limit is accepted.
- A definitive host error (the item or Space no longer exists, an unknown role, an invalid size) is shown as one line under the section; the popover stays open with the draft intact. An archived item is not a host error (section 5).

**Accept and Dismiss** (live from T12c; exercised now by a test-fixture source). Accept writes the suggested fields as one mutation at the scope being viewed; all of them count as touched. Dismiss writes `dismissed` with the suggestion's fingerprint.

**Undo**, through a toast (`models-undo-toast`, `models-undo`, `models-undo-close`, six second lifetime like the outline move toast; no generic Undo toast exists, so this is a small new component in `outline_parts.rs`):
- Before sending Accept or Dismiss the UI captures, for each field the action touches, `before` from `layers_for(...)[0].setting` (or the stored `dismissed`), and `after`, what it will write.
- The toast appears only after the host reply succeeds and the snapshot shows `after`. While the reply or the snapshot is pending the row reads "Saving…", and there is no Undo. A fast click therefore never compares against a lagging snapshot. The wait for the snapshot is bounded at about five seconds; if the snapshot still does not show `after` (normalization, lag), the row reads "Saved" and offers no Undo.
- Undo re-reads the current snapshot. If every touched field of `layers_for(...)[0].setting` still equals `after`, it sends one mutation restoring `before` (`Inherit` restores an unset field), through its own `OperationSlot` and the same in-flight guard as Save. Otherwise it sends nothing and the toast reads "Can't undo: this default changed since. The current setting was kept."
- Cases that count as "changed since": the user or another device edited the field, the role entry was cleared, the item was deleted, or the item is no longer in the snapshot. The compare is against the local snapshot, so a remote edit that has not synced can still be overwritten; the host has no compare-and-set.
- The toast's button is disabled after one click, so a double click sends once. A retried Undo after a transport failure reuses its operation id.
- The toast is dropped when the user selects another item, closes the panel, or the six seconds pass. It does not survive a restart.

## 7. Cancelling a popover mid-edit

- Escape, a click outside, or Cancel discards the draft. Nothing is sent and nothing asks for confirmation (the draft is at most three choices; nothing typed is lost).
- Escape closes the popover before any other Escape handling. The details panel's Escape chain (`details_panel.rs:1882-1915`: instruction draft, proposal review, execution draft, title, description, reference, then close) is unchanged and runs only when no popover is open.
- Opening a different chip's popover for another role discards the first one's draft.
- Selecting another item or closing the panel closes the popover and discards the draft.
- A snapshot update for the same item while the popover is open keeps the draft. The touched set stays what the user changed, so Save sends only that.
- Once Save has been sent the write cannot be cancelled. Closing the popover after that only hides it. The outcome shows in the table or as the one-line error.
- A catalog load that is still in flight when the popover closes is dropped by the existing generation counter.

## 8. Start Chat prefill

Code: `shell/start_chat_ui.rs`, in `open_start_chat_as` right after the picker is built (about `:327`), which already holds the snapshot.

- Role: `LaunchRole::of_standing_role(kind)` for a Manager, Lead or Assistant start; `Worker` for an ordinary chat started on an item (decided by the coordinator).
- Resolve with `resolve(&snapshot, item_id, role, &ExplicitChoice::default())` and seed the picker: harness and model through `seed_launch_model`; effort through `clamp_reasoning`; the window by matching the token count to the model's `contextWindow` option choice. A value that cannot be matched is not seeded, and the label says so ("window not offered by this model").
- `Pickers` gains one method, `seed_resolved(...)`, that seeds model, effort and the window option.
- **The prefill never becomes the composer's sticky default.** After a successful start, `submit_start_chat` calls `adopt_new_chat_picks` unconditionally (`start_chat_ui.rs:~1195`), which would turn a seeded Worker default into the user's next-chat default. The dialog gets a `prefill_seeded` flag, set when the prefill seeded anything and mirroring `review_model_seeded` (`:110`, `:676`, `:756`). Adoption is skipped while `prefill_seeded` is true. When the user changes a pick, the flag clears and adoption happens as it does today for a user's own picks. A test covers both.
- The review dialogs (`open_start_chat_for_review`, `seed_review_pick`, `review_model_seeded`) are untouched.
- Launch request: `launch_role` stays `None` and `standing_role` is unchanged (`:1171`). The engine treats no parent and no role as a user start with no defaults of its own (`engine/model_defaults.rs:18-26`), so the picker's concrete seeded config is what launches. With nothing changed that config equals the resolved defaults, which is what launch rule E3 (Rev 7 section 9.9) expects to record. No engine change.
- Label under the `start-chat-agent` row, selector `start-chat-model-source`: "from project default" when all seeded fields share one source; "model from project default · effort from Space default" when they differ; "Chosen here" once the user changes any seeded pick; "Built-in default" when nothing is set; "Auto" is never seeded.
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

The meter and the filter chips are not inside any disclosure and are not rebuilt. The Tracker gains three group labels from the light study: ATTENTION (the new Attention section), WORK (Queue, Not queued and the stage groups) and MAINTENANCE (Cleanup, Wake settings, Runs, then the archive block). Every converted heading keeps its existing `tracker-section-{key}` selector, `tracker-not-queued`, its key and its polarity in `UiSettings.tracker_sections` (true means collapsed). Existing section defaults are kept.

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
| Runs and capacity header | `team_ui/runs.rs` | unchanged; heading becomes `detail_section`, key `runs`, default open, moved under MAINTENANCE |
| Wake settings: the nine toggles, held reason and count, Deliver now, unseen summary | `wake_ui.rs`, chip `tracker-wake-settings`, popover `tracker-wake-menu` | becomes a MAINTENANCE section like the study ("View rules" when closed): key `wake`, selector `tracker-section-wake`, default closed. When held events exist the closed section carries an "N held" summary chip. The body is the same content, kept under `tracker-wake-menu`; the chip `tracker-wake-settings` stays and toggles the section. `wake_settings_open` (in-memory) is replaced by the persisted `wake` key. Every toggle, the held chip, Deliver now and the unseen summary behave as today |
| Review progress: viewed and draft counts with the PR or its existing fallback; viewed-file credit belongs to the matching head | `tracker-review-progress-{id}` | unchanged, including head-change behaviour |
| Opening a disclosure, filtering or reading a report never reorders work | queue order is the saved order | unchanged, and tested |
| Source header, Refresh, Link Linear project and its picker states, source notices, archived-coordinator notice, No tickets yet, Archive finished, Show archived, Unarchive | `team_ui.rs:1887-1951`, `2685`, `2773` | unchanged |
| Stage groups, Stale, Other chats, PR details unavailable and their section keys and defaults, the Done group collapsing above 5 rows | `UiSettings.tracker_sections`, `team_ui/sections.rs` | unchanged keys and defaults; headings may use `detail_section` |
| Tab, tab count, activity dot, shortcut (`mod-alt-t`, `t`), expand and restore | `right-surface-team-tab`, `right-surface-team-dot` | unchanged |
| Attention (new section): the open question, its item, and Answer, shown only when something needs an answer. Source and device are shown when the request has them. Key `attention`, selector `tracker-section-attention`, default open and forced open while anything needs an answer. It does not follow the stage filter: it shows whenever something needs an answer, whichever chip is selected | `tracker-attention-{id}` | new, above the Queue. It is a summary, not a second row, so no row appears twice. Its button has its own selector `tracker-attention-answer-{id}` and calls the same handler as `tracker-answer-{id}`, which opens the affected chat where the native approval or question responder already lives. Both the row and the card call one extracted predicate for eligibility, `needs_you && (group == NeedsYou || stage == Done)` (`team_ui.rs:~2258`). **Deferral D1, accepted by the coordinator on 2026-11-30 on two conditions:** the card only opens the chat (no inline reply), and the design gap (the design says "keep a failed reply visible for retry") is logged to `v030-followups`. The Tracker holds no reply state, and a failed reply already stays visible in Required actions (with an Open chat link) and in the chat |

### Sidebar (S6)

| Behaviour | After |
|---|---|
| Existing Required actions pill and its Needs You count | promoted to a labeled "Needs You" row. The element id `outline-required-actions` and the count source (`pending_native_inputs`, `RequestScope::Global`) are kept; the selector `outline-required-actions-{label}` keeps its prefix with the new label. Same target, same count |
| Running and needs-interaction chat filters | unchanged, still in View, still count chats |
| Account menu, sync state, sign-in/out, recovery, update and restart notices | unchanged |
| Settings | one new "Settings" entry beside the account menu. It calls the same handler as the account-menu row `user-menu-settings` (which opens `SettingsSection::Devices`); that menu row stays. No change to the 13 route labels or their visibility rules |
| Space picker, search, outline, List, Inbox, PR dashboard, Scheduled, shortcuts, drag targets, pins | unchanged |

## 11. Failure matrix (replay, restart, stale ref, cancellation)

| Case | Open-state store | Chip editor Save | Undo / Dismiss | Start Chat prefill |
|---|---|---|---|---|
| Replay | A toggle is idempotent: it sets an explicit value | `OperationSlot`: same inputs, same id, until the write succeeds or fails definitively, when the slot resets; the facade retries four times; after a transport failure the user's Retry re-sends the same id; the host applies once | Undo has its own slot; same id on retry; disabled after one click | No write |
| Restart | Reloaded from the file; a pre-load toggle is flushed when `data_dir` appears | Pending record lost, nothing re-sent, snapshot shows truth | Toast gone; no Undo after restart | Re-resolved on each open from the snapshot |
| Stale or missing ref | Stale entries ignored | Deleted item or unknown role: host error shown, popover kept open. Archived item or missing capability: editors disabled by the UI (the host would accept an archived write, and a concurrent archive from another device still lands) | Undo refused when any touched field of `layers_for(..)[0]` changed, the role entry was cleared, or the item is gone | Missing item: the dialog behaves as today with no prefill and no label |
| Cancellation | n/a | Esc, outside click, Cancel discard the draft; an already-sent write cannot be cancelled | Toast expiry, item switch or close drops it; a sent Undo cannot be cancelled | Cancelling the dialog sends nothing and adopts nothing |
| Concurrent writers | Read-modify-write at write time, unique temp file; small cross-process lost-update window | Only touched fields are sent; another device's change to an untouched field survives; same field last writer wins; no compare-and-set | Compared with the local snapshot only; an unsynced remote edit can be overwritten | Reads the snapshot at open time |

## 12. Tests

Names are the test function names to add or keep. All run on Fedora; this Mac has no Cargo.

Component and store (`outline_parts`, `details_sections`):
- `section_registry_lists_each_block_once_per_kind` (walks the tables in section 2: unique ids, a module, a default per kind)
- `every_rendered_section_of_a_project_a_plain_item_and_the_space_root_uses_detail_section_and_toggles` (renders each fixture with every section reachable, asserts each section's `detail-section-<id>` header exists and a click flips it)
- `summary_chips_show_the_counts_listed_in_section_2`
- `section_defaults_match_pre_change_visibility`
- `required_actions_is_forced_open_while_requests_exist_even_if_stored_closed`
- `a_toggle_persists_per_kind_and_applies_to_every_item_of_that_kind`
- `open_state_survives_a_restart` (write, then a fresh store loads the same file)
- `a_toggle_removes_the_opposite_entry_and_open_wins_a_conflict`
- `a_forced_open_for_a_draft_never_writes_the_preference`
- `unknown_and_retired_ids_and_prefixes_are_ignored_and_kept_until_the_cap`
- `a_missing_or_corrupt_file_reads_as_defaults_and_a_failed_save_keeps_session_state`
- `a_toggle_before_the_data_dir_exists_wins_over_the_file_and_is_flushed_when_it_appears`
- `two_stores_toggling_different_sections_both_persist` (store A loads, store B loads, A toggles and writes, B toggles and writes; both entries are on disk, which proves the write re-reads the file)
- `expand_all_and_collapse_all_set_every_section_of_the_kind`
- `a_closed_section_does_not_build_its_body`
- `render_stays_under_the_line_budget` (`fn render` at most 150 lines; non-test `details_panel.rs` at most 1,700 lines after S2, against 2,479 today; no new helper over 80 lines in that file)
- `swarm_reads_only_when_its_section_is_open`

Models (`details_models`):
- `role_rows_by_scope_have_seven_on_the_space_root_and_six_elsewhere`
- `source_badges_name_item_project_space_auto_and_built_in`
- `inherit_label_names_the_next_level_up`
- `the_editor_sends_only_touched_fields_and_nothing_when_unchanged`
- `a_remote_change_to_an_untouched_field_survives_a_save`
- `current_setting_reads_the_composed_layer_for_a_project_worker_model_a_space_worker_model_and_a_space_worker_window`
- `a_save_keeps_one_operation_id_for_the_same_inputs_across_facade_retries_and_a_user_retry_after_a_transport_failure`
- `a_changed_draft_or_a_definitive_error_gets_a_new_operation_id`
- `the_same_edit_repeated_after_a_success_gets_a_new_operation_id` (for Save, Accept, Dismiss and Undo)
- `a_snapshot_that_never_shows_the_new_value_ends_saving_after_about_five_seconds_with_no_undo`
- `a_second_save_accept_dismiss_or_undo_on_the_same_role_is_ignored_while_one_is_in_flight`
- `window_choices_are_accepted_sizes_narrowed_to_the_models_listed_choices_and_say_codex_only`
- `effort_choices_come_from_the_models_own_ladder`
- `a_model_value_needs_a_loaded_catalog_but_inherit_and_auto_do_not`
- `a_catalog_error_offers_retry_and_reload_reloads`
- `auto_is_disabled_while_the_router_is_not_wired`
- `editors_are_read_only_without_the_capability_and_for_archived_items`
- `a_definitive_host_error_keeps_the_popover_and_the_draft`
- `escape_outside_click_and_cancel_discard_without_sending`
- `opening_another_roles_popover_or_selecting_another_item_discards_the_draft`
- `a_sent_save_survives_closing_the_popover`
- `escape_closes_the_popover_before_the_details_escape_chain`
- `accept_writes_one_mutation_at_the_viewed_scope`
- `the_undo_toast_appears_only_after_the_reply_and_a_snapshot_showing_the_new_value`
- `undo_restores_the_previous_fields_with_a_new_operation_id`
- `undo_is_refused_when_the_field_was_edited_elsewhere_the_role_was_cleared_or_the_item_is_gone`
- `a_double_click_on_undo_sends_once`
- `the_toast_expires_and_is_dropped_on_item_switch`
- `dismiss_writes_the_fingerprint_and_undo_clears_it`
- `dismiss_hides_a_suggestion_until_its_fingerprint_changes`
- `the_stub_source_reports_collecting_and_shows_no_accept`
- `a_model_the_synced_price_table_lacks_shows_no_price_and_an_unsynced_table_shows_none`
- `the_manager_worker_model_chip_matches_the_worker_row_including_a_space_default`
- `the_refetch_button_is_hidden_until_the_rpc_flag_is_on_and_the_prices_chip_is_read_only_off_the_space_root`
- Rewritten from the old section: the four tests in `details_role_models.rs` and the `role-model-*` assertions in `pr_sync_tests.rs:303-324`; `project_ui_tests.rs:219` for the Manager chip.

Start Chat (`start_chat_ui` tests):
- `start_chat_seeds_the_picker_from_resolve_and_labels_one_shared_source`
- `mixed_sources_are_named_per_field`
- `changing_a_pick_flips_the_label_to_chosen_here`
- `auto_and_built_in_are_not_seeded`
- `an_unsupported_effort_is_clamped_and_an_unmatched_window_is_not_seeded`
- `a_standing_role_start_resolves_its_own_role`
- `an_untouched_launch_config_equals_the_resolved_defaults_and_launch_role_stays_none`
- `a_prefilled_start_does_not_adopt_the_composers_sticky_picks_until_the_user_changes_one`
- `the_review_dialogs_are_unchanged`

Tracker and sidebar (extend, not replace):
- Keep passing, run unchanged: `stage_track_uses_theme_colors`, `tracker_filters_by_lifecycle_and_needs_you`, `tracker_filters_workers_by_rollup`, `tracker_queue_follows_the_stage_filter`, `tracker_keeps_its_groups_and_pause_toggle_for_a_paused_empty_queue`, `a_pr_cache_update_refetches_the_chats_link_status_and_moves_its_stage`, `tracker_does_not_rebuild_on_unchanged_frames`, `tracker_sections_collapse_one_at_a_time_and_stay_that_way`, `tracker_collapses_a_large_done_group`, `tracker_lifecycle_groups_collapse_independently`, `tracker_cleanup_heading_keeps_its_open_state_across_tabs_and_restart`, `tracker_shows_state_specific_actions`, `tracker_review_marks_require_the_current_head`, the cleanup and wake tests in the code map.
- New: `the_stage_bar_and_all_six_filter_chips_stay_outside_every_disclosure` (nonzero segment widths, zero-count chips present), `the_meter_and_all_six_filters_render_docked_and_expanded_at_narrow_and_wide_widths`, `a_stage_filter_toggled_twice_restores_all_with_sections_converted`, `checklist_progress_shows_3_of_7_then_4_of_7_then_nothing_on_one_worker_only`, `review_viewed_and_draft_counts_use_the_current_head_and_fall_back_without_a_pr_line`, `opening_a_disclosure_filtering_or_reading_a_report_never_reorders_the_queue`, `converted_tracker_headings_keep_their_selectors_keys_polarity_and_defaults` (asserts `tracker-section-{key}`, `tracker-not-queued` and that `tracker_sections` true still means collapsed), `the_attention_section_has_an_explicit_default_and_is_forced_open_while_something_needs_an_answer`, `the_attention_section_ignores_the_stage_filter`, `the_attention_card_and_the_row_share_one_eligibility_predicate`, `the_attention_card_uses_its_own_answer_selector_and_adds_no_row`, `the_attention_card_shows_source_and_device_when_present`, `wake_settings_keeps_its_nine_toggles_held_reason_count_deliver_now_and_unseen_summary_inside_the_maintenance_section`, `a_zero_count_appears_only_after_its_source_loaded`, `an_existing_profile_with_pins_custom_shortcuts_and_saved_tracker_sections_upgrades_with_defaults_for_the_new_sections`, keyboard-path and pointer-path variants of the converted headings.
- Sidebar: `the_needs_you_row_keeps_the_outline_required_actions_id_and_counts_native_inputs`, `the_settings_entry_calls_the_account_menus_handler_and_the_menu_row_stays`, `running_and_needs_interaction_filters_still_count_chats`.

Preservation walk:
- `every_inventoried_item_page_selector_is_present` renders project, plain item, archived item and Space root fixtures and asserts every selector in section 10 appears, with sections open.

## 13. Light previews and ui-flows (captured on Fedora later)

Light theme only, one legible candidate image per scene, published by the preview script, plus a native light render of the same scene at the merge base so baseline and candidate can be compared internally. New scenes registered in `crates/ui/tests/ui_preview.rs`:
- `details` (existing, updated): a plain item, mixed open and closed sections with summary chips.
- `details-project`: a project with the Manager chip, Queue, Documentation inventory loaded, and Models with Item, Project and Space sources and a stub "Collecting data" suggestion.
- `details-models-space`: the Space root, all seven roles, "Prices synced" chip, no Re-fetch button.
- `details-models-editor`: a popover open on the Worker model chip.
- `details-collapsed`: every section closed, showing summary chips only.
- `tracker-expanded` (existing, updated): meter, six filters, ATTENTION, WORK and MAINTENANCE group labels, the Attention card, Queue open, Cleanup and Wake settings closed.
- `tracker-docked-narrow` (new): the docked Tracker pane at its narrow width, to show that badges and commands wrap beneath the item title and nothing covers the meter.
- `overview` (existing, updated): the labeled Needs You row and the Settings entry.
- A Start Chat scene showing the source label (`start-chat-prefill`).
Existing `details-manager` and `details-swarm` are updated, not removed.

ui-flow `crates/ui-driver/scenarios/item-model-defaults.yaml` (new): open a project's details; open Models; click the Worker model chip; open the popover; pick another model; Save; the chip and its "This item" badge read the new model; reopen and press Escape (nothing changes); set Inherit; the badge reads "Project" or "Space" again; start a chat from the item and read `#start-chat-model-source`. Accept and Undo are covered by unit tests with the fixture source, because the production source is the stub.

Existing flows that must still pass on the same SHA: `medium-tracker`, `medium-overview`, `scheduled-pins`, `settings-accounts`, `handoff-model-options`. `medium-tracker` checks `#tracker-stage-bar` and the six filter selectors but never clicks a chip or checks widths; the new unit tests above cover those gaps.

Fedora runs, by the owner of the Fedora slot under the release rules: one job per slot, a fresh Cargo invocation, admitted with `--admit` (owner `macbook`). Every job uses this wrapper, with the host, remote worktree, slot and job name the owner picks for that job:

`scripts/remote-cargo.sh start --admit --owner macbook --checkout <repo> <candidate sha> <target dir> 0 <host> <remote worktree> <slot> <name> -- cargo <args>`

and is followed by `scripts/remote-cargo.sh wait <host> <name> <minutes>`. For each job, first run the same filter as a listing (`cargo test -p mast-ui --lib -- --list <filters>`, which prints one line per selected test), check that the selected count is the expected non-zero number, and only then run it. The jobs and their `<args>`:
1. Item page, Models, Manager chip, section store: `test -p mast-ui --lib -- work_outline:: --test-threads=1`.
2. Start Chat: `test -p mast-ui --lib -- shell::start_chat_ui:: shell::start_chat_prefill::`.
3. Tracker: `test -p mast-ui --lib -- shell::chat_item_tests:: shell::team_ui::` (both filters in one invocation, so the selected count is one number).
4. Sidebar and account menu: `test -p mast-ui --lib -- overview:: shell::sidebar_settings_tests:: shell::account_synchronization::`.
5. Components and store files: `test -p mast-ui --lib -- components:: overview_positions::`.
6. Lint: `clippy -p mast-ui --all-targets -- -D warnings`, and the same command at the merge base `06ca62ae4` (matched-base lint differences).
7. Previews: `scripts/ui-preview.sh --light-only` with the scene list of this section, at the candidate SHA and at the merge base.
8. ui-flows, one per run: `scripts/ui-drive run crates/ui-driver/scenarios/<name>.yaml --flow` for `medium-tracker`, `medium-overview`, `scheduled-pins`, `settings-accounts`, `handoff-model-options`, then `item-model-defaults` once it exists (section 16).
The reviewer and the coordinator get the actual executed test names, counts (selected, passed, failed, skipped), the PID, slot and target, and the candidate SHA.

## 14. Decisions I made and open questions

Decided here (change them in review):
- The Tracker section state stays in `UiSettings.tracker_sections`; the new item-page store is a separate file.
- Defaults mean "what was visible stays visible".
- Attention is an additive card, not a new group of rows.
- Undo covers Accept and Dismiss, not a manual Save (a manual edit is undone by editing again).
- Legacy "Default models" chips and their `SetRoleDefaultModel` UI path are retired; Models writes the same cells through `SetRoleModelDefault`. A host without `role-model-defaults-v1` gets a read-only table.

Decided by the coordinator (2026-11-30), recorded here:
- **Q1.** The window chip offers only sizes that pass the host's validation (`WORKER_CONTEXT_WINDOW_SIZES`: 64K, 128K, 200K, 272K, 500K). A Claude 1M default cannot be set until validation widens. The coordinator logs that as a W5-T12a follow-up; this task makes no proto or engine change for it.
- **Q2.** Start Chat prefills the `Worker` role for an ordinary chat a user starts on an item. Accepted.
- **Q3.** Tracker (S5) and sidebar (S6) are both in scope. Rev 7 keeps W5-T12b one task. The Settings index regrouping, the Accounts page rework, the Inbox, Pull requests and Scheduled tasks layout changes stay out, as section 1 says.
- **Q4.** The popover is built from the `Popup` pattern plus the `manager_models` catalogs and the shared pure helpers. Accepted. The plan's `HarnessModelPicker` and `TraitsPicker` do not exist as types.

Review round 2 (reviewer f14cea9b, `Matrix gate: CHANGES @ ae9f93b21`): all 12 round-1 changes accepted; D1 accepted (conditions above). One blocking fix is folded in: the operation slot resets on success (section 6, section 11, test `the_same_edit_repeated_after_a_success_gets_a_new_operation_id`). Five nits are folded in: a bounded wait for the snapshot, the cap wording in section 4, single-invocation filters in section 13, the Attention section ignoring the stage filter, and an "N held" chip on the closed Wake section. The coordinator's precedent is `crates/ui/src/shell/instructions_ui.rs:690-691` (`keep_op = OperationSlot::default()` on success; it lives under `shell/`, not `work_outline/`); the same reset is at `details_linear.rs:431` and `details_pr_sync.rs:84`.

Review round 1 (reviewer f14cea9b, `Matrix gate: CHANGES @ 13a683852`, 12 changes). Each is folded in; the coordinator's calls are marked.
1. Send only touched fields (coordinator call 1): section 6, sections 7 and 12.
2. Undo reads `layers_for(...)[0]`; the toast appears after the reply and a matching snapshot (call 2); Undo shares the in-flight guard; the unsynced-remote-edit limit is stated: section 6.
3. A retry reuses its `OperationSlot` id; the UI refuses archived items itself, and an archive from another device still lands (call 3): sections 5, 6 and 11.
4. The prefill is gated by `prefill_seeded` like `review_model_seeded` and never sets sticky picks (call 4); `launch_role` stays `None`; review dialogs untouched: section 8.
5. The window chip says "Codex only" (call 5); sizes are narrowed to the model's listed choices: section 5.
6. The Manager chip shows the resolver's Worker value (call 6): section 5.
7. Wake settings becomes a MAINTENANCE section (call 7), with ATTENTION, WORK and MAINTENANCE labels, every `tracker-section-*` selector and polarity kept, and an explicit default for `attention`: sections 1 and 10.
8. Review viewed/draft counts, the no-reorder rule, the Attention card's source and device, the shared eligibility predicate and its own selector are in section 10; the failed-reply retry is the one explicit deferral D1, accepted by the coordinator on two conditions: the card only opens the chat, and the gap is logged to `v030-followups`.
9. The test list gains the missing tests (every-section walk, summary chips, restart, no-price, dismiss, Tracker widths and checklist, review head, profile upgrade, keyboard and pointer); section 13 gains `tracker-docked-narrow`, the merge-base render, clippy, and exact filters with a selected-count check; the old Models section has four tests, and `pr_sync_tests.rs:303-324` is listed for rewrite: sections 12 and 13.
10. Store details: required-actions forced open, open/closed conflict rule, unknown ids kept with a cap, pre-load toggles flushed, honest concurrency wording and an interleaving test: section 4.
11. Sidebar: `outline-required-actions` id and count source kept; the Settings entry calls the `user-menu-settings` handler and that row stays: section 10.
12. Minor: the section reference is fixed to 15, External references stays its own section and the page says why, one popover per role opened from any of its three chips, and a size ceiling for all of `details_panel.rs`: sections 2, 3, 5 and 12.

## 15. Sign-off

| Role | Name | Date | Verdict |
|---|---|---|---|
| Author | W5-T12b owner (Sonnet) | 2026-11-30 | proposed, revised through 8d51fcd6e |
| Independent reviewer | f14cea9b (Sonnet) | 2026-11-30 | **AGREED** @ 8d51fcd6e (`Matrix gate: AGREED`) |

Rule: the verdict cell reads **AGREED** only after the reviewer has checked sections 4, 6, 7, 11 and 12 against the code and against this page's own failure matrix, and any changes the review asked for are in this file. Implementation starts after that.

## 16. Implementation record (static work, no Cargo; nothing below has been compiled or run)

Where the code departs from this page or does not yet meet it. Each item is also reported to the coordinator.

Departures
- Start Chat seeds the harness, model and effort. The context window is seeded only for a Codex model, in a launcher-only field that is never written to the composer's remembered options (`7d9628e57`); for any other harness the label states "context window not prefilled (Codex only)". Section 8's label "window not offered by this model" is not implemented: the label is built before the model catalog loads, so a window the catalog does not list is silently not applied. The reviewer accepted not seeding a window at all; the Codex seed goes beyond that and needs its own review.
- After a successful Start Chat, the composer adopts nothing while the picks are the seeded ones, everything when nothing was seeded, and only the changed fields otherwise (`ChangedPicks`, `ComposerDefaults::adopting`). A seeded effort is clamped to the model's ladder when the catalog is loaded.
- The Models editor is an inline expanding card inside the role's row block, closed by Escape, an outside click on that block, or Cancel. It is not the `Popup` / anchored popover that Q4 decided (no overlay, no exit phase). Sections 5 to 7 describe the editor's behaviour and hold for the card; where they say popover, read the card. The editor's effort fallback uses the harness descriptor levels, loaded with the model catalog through a new `list_harnesses` call on the actions facade.
- Retired item-page selectors, replaced by `detail-section-<id>-toggle`: `swarm-toggle`, `work-item-artifacts-header`, `work-item-execution-toggle`, `work-item-required-actions-toggle`, `work-item-instructions-toggle`, `work-item-effective-toggle`, `work-item-proposals-toggle`, `work-item-description-toggle`, `work-item-references-toggle`. No test or ui-flow used them.
- Attention cards cover workers (live workers and other chats) only. Today `tracker-answer-{id}` exists only on worker rows (`render_tracker_worker`), and the inventory's action-priority row says "Answer opens the affected chat when the current row qualifies"; an unassigned item row carries only the `tracker-needs-you-{id}` chip and has no chat to open. The design's card is "the precise open question, its item and Answer". Neither the inventory nor the design asks for non-worker cards, so none are added. The Attention section's count chip counts workers only, while the "N need you" filter chip also counts unassigned items, so the two numbers can differ.
- The sidebar "Needs You" row is the existing Required actions pill relabeled (`Needs You (N)`); the element id `outline-required-actions` and the count source are kept. The Settings entry is a new `sidebar-settings` control beside the account menu.
- Closed Tracker and item-page sections keep a few controls visible under the header (the Queue pause toggle and notices, Cleanup's Clean all and its confirmation, the Space-root handoff toggle), so closing a section never hides an action the Tracker showed before.
- Tracker section frames use the ids `detail-section-{key}`; a test that renders the item page and the Tracker together would see both id families. `SectionStore::reveal` is session-only; a later load re-applies it.
- The Tracker's converted headings are plain clickable elements with no focus handle or key handler, as the old headings were, so there is no keyboard variant of the heading test (the pointer variant is written).
- `tracker_checklist` has no selector, so the checklist test asserts the stored progress and its label (3/7, 4/7, none) and that the progress line stays present, not the dots themselves. Review-chip counts are read from `review_progress`, since chip text is not observable.
- The Tracker has no zero-count gate today; `a_zero_count_appears_only_after_its_source_loaded` covers the closest real behaviour (a ticket whose PR has not loaded is counted in no stage and shows `tracker-pr-pending`).
- Many selectors in section 10's item-page table have no `debug_selector` in the code (for example `waiting-week`, `waiting-clear`, `work-item-child`, the reference buttons, `work-item-archive`), so `every_inventoried_item_page_selector_is_present` asserts only those a fixture can draw; the rest are covered by the behaviour tests of their modules.

Preview scenes and ui-flow (written, never rendered or run)
- Scenes added: `details-project`, `details-models-space`, `details-models-editor`, `details-collapsed`, `tracker-docked-narrow`, `start-chat-prefill`, registered in `ui_preview.rs` and `ui_preview/render.rs`. The docked-narrow scene narrows the window, not the pane. `details-project` has no Documentation inventory (its state is private to `details_panel`) and shows Project, Space and Built-in sources (an "Item" badge cannot appear on a project's own page). `details-models-space` shows "Prices: not synced" (the test-only price fixture is unreachable). The merge-base render comparison is a Fedora job.
- `crates/ui-driver/scenarios/item-model-defaults.yaml` and the preset `item-model-defaults` (item 3 made a project, a Space Worker model and effort) are new. Steps marked `# UNVERIFIED: needs a run on Fedora`: the project breadcrumb selector `#chat-header-crumb-1`; `key: mod-i` opening the details; the model row `#models-edit-model-claude-opus-4-8` existing in the sandbox catalog; every chip-text and badge `expect` (the details page may expose no text to the driver; the fix would be to carry the value in the selector, as `#composer-model-chip:<model>|<traits>` does); the `not_text` checks, which pass trivially if no text is exposed; and marking the item a project through `updateWorkItem` from the driver's client.
