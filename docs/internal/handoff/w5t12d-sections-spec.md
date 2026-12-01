# W5-T12d: collapsible sections on the project and Space-root pages (spec)

Status: SPEC ONLY, no code written. Base: origin/v0.3.0 at 19e805fbf. Branch `work/v030-w5t12d`.
W5-T11 (Models section, pricing) is not landed. Its current head is 821e5992a on `work/v030-w5t11-c`
(the brief said 21b581c41). Merge it here once it lands; never branch from it.

## 1. What is already true (read this first)

W5-T12b already did most of the original ask. This spec is about the remainder.

- `detail_section` (`crates/ui/src/components/outline_parts/sections.rs:69`) is stateless. The
  panel wrapper `WorkItemDetails::section` (`work_outline/details_sections.rs:55`) resolves open
  state, builds the body only while open, and persists a toggle.
- Every block on both pages renders through `self.section(...)`. The Space root has 16 sections,
  a project 21, a plain item 17 (`work_outline/section_state.rs` registry). The test
  `every_rendered_section_of_a_project_a_plain_item_and_the_space_root_uses_detail_section_and_toggles`
  (`project_ui_tests.rs:467`) already asserts that every registry id draws and toggles.
- Open state is stored per device in `overview-details-sections.json` as `open:<kind>:<id>` /
  `closed:<kind>:<id>`, with `<kind>` one of `space-root`, `project`, `item`.
- Expand all / Collapse all exist (`details_header.rs:155`, `set_all_sections`).

Unsectioned content on the two pages is chrome only: the breadcrumb header and close button, the
title, the status chips and action bar (project), the Space title (Space root), the error line and
the Archive/Restore footer. These stay always visible and are not sections.

What is NOT done, and is the scope of T12d:

1. **Space root has no grouping.** `render_space_root` (`details_instructions.rs:1157`) renders 16
   sections as one flat list. Item and project pages group sections under the labels Work, Models,
   Context and Project (`section_group`, `details_panel.rs:1137`, call sites at `:1357-1360`).
   The registry puts every Space-root section in the single `SectionGroup::SpaceRoot`.
2. **Defaults are mostly open.** Space root: 12 of 16 sections default open. Project: 12 of 21.
   A first visit is a long page, which is the navigation problem David described.
3. **Nested cards auto-expand** (section 5 lists each one).
4. **Section headers are not keyboard reachable.** The header in `detail_section_with_header`
   (`sections.rs:101`) is a click-only `div`: no `tab_stop`, no key handler.

## 2. Proposed section list

Group labels reuse `section_group` and `detail_group_label` (non-collapsible text labels, as on item
pages). Ids are the existing registry ids. No id is renamed, so stored choices survive.

### (a) Space root: 5 groups, 16 sections, in this render order

| Group (selector) | Sections (id: block) |
| --- | --- |
| Attention (`details-group-attention`) | `required-actions`: Required actions list; `friction`: friction reports; `proposals`: proposals |
| Instructions (`details-group-instructions`) | `instructions`: Space instructions; `directives`: Directives; `execution`: Execution; `templates`: Blueprints |
| Automation (`details-group-automation`) | `worker-automation`; `worker-context-window`; `worker-call-nudge`; `approval-rules` |
| Models and review (`details-group-models-review`) | `models`: Models, including the model dropdown and the W5-T11 Re-fetch pricing button and price chip; `review-launch`; `pr-prompts` |
| Integrations (`details-group-integrations`) | `linear`; `pr-sync` |

Space-root render order changes only for `approval-rules` (first today, moves to Automation) and
`proposals`/`execution` placement. Registry order must be updated to match, because Expand all and
the registry test walk it.

### (b) Project item: 4 groups, 21 sections (unchanged grouping, already shipped)

| Group | Sections |
| --- | --- |
| Work | `required-actions`, `chats`, `items`, `queue`, `swarm`, `waiting` |
| Models | `models` (W5-T11 content lands here) |
| Context | `description`, `instructions`, `directives`, `proposals`, `effective`, `artifacts`, `documentation`, `references`, `integrations` |
| Project | `project`, `manager`, `execution`, `container-template`, `resync` |

Project page work is therefore defaults, nested rule, keyboard and tests, not regrouping.

## 3. Default open or collapsed (first visit, no stored state)

Rule: a section is closed on first visit unless the user would otherwise have to open it to do the
page's main job. A section that needs the user (open Required actions, a draft being edited) is
`forced_open`, which already exists and never writes the preference.

- Space root: all 16 closed. Required actions opens through `forced_open` while it has open requests.
  Closed headers still show their summary chips (counts, state), so the page reads as a status list.
- Project: `chats` and `queue` open, the other 19 closed (same `forced_open` rule for Required actions,
  Description/Instructions drafts, Execution drafts, Container template and Project drafts).
- Plain item: unchanged by T12d, except nested rule fixes below.

Defaults live in `SectionSpec.default_open`. A stored choice always wins, so nobody who already
toggled a section sees it flip. Only people with no entry for an id get the new default.

## 4. Persistence: recommend device-wide per (kind, section id)

Keep W5-T12b's store unchanged: `open:<kind>:<id>` in `overview-details-sections.json`.

Why this and not per Space or per item:

- One mental model with item pages, no migration, no second store. A new key shape would need a
  reader that tolerates both.
- Space vs project independence is already given by `<kind>`: collapsing `instructions` on the
  Space root does not touch the project one, because `space-root:instructions` and
  `project:instructions` are different keys.
- Per item would grow with every project and hit the 512-entry cap (`MAX_ENTRIES`) that evicts the
  lexicographically last choices. Per Space adds `space_id` to every key for a benefit nobody has
  asked for (a user has few Spaces and wants the same layout in each).
- Cost accepted: two Spaces share one layout. If David wants per-Space later, the key becomes
  `open:space-root:<space_id>:<id>` and `entry_id` parsing needs a version bump. Out of scope.

A newly added section id has no entry, so it takes its registry default (closed unless listed).
`cap_entries` already keeps unknown/retired ids until the cap.

## 5. Nested rule

Rule: every nested group or card starts collapsed and opens only by its own click. Opening a parent
never opens a child. Parent-open and child-open are independent states.

Where children auto-expand today, found by reading the code:

| # | Where | Today | Change |
| --- | --- | --- | --- |
| N1 | `required_actions_view.rs:1534-1538` | `detail_default` is true when the request has options, when `single_open`, or when it is the `selected_request`. `info_open` is also always true for a rule proposal. So opening Required actions expands its cards. | `detail_default` becomes `false`. Rule proposals stop forcing `info_open` and read `info_visibility` like any card. An explicit click still sets `info_visibility`. A request that needs an answer keeps its Answer/Reply controls visible on the collapsed card, only the optional detail text is hidden. |
| N2 | `directive_card.rs:425` | `CardState { collapsed: false }`: the directive review card starts expanded. | `collapsed: true`. `set_card_collapsed` is unchanged. |
| N3 | `required_actions_view.rs:2587` | `selected_request` only moves the row to the top (and under a "Selected" heading in the global list). It opens the card through `detail_default` (N1). | Keep the reordering, drop the open with N1. Selecting (for example from a deep link) must not expand. |
| N4 | In-memory sets `templates.expanded`, `friction.expanded`, `instructions_expanded`, `models.why_open`, plus two more that the first draft missed: the directive card's per-project `CardState.collapsed` (`directive_card.rs:43`, set by `set_card_collapsed` at :580) and `RequiredActionsView.info_visibility` (`required_actions_view.rs:438`) | Default closed (after N1/N2), but they survive a parent collapse and reopen, so a reopened section can show a child open that the user opened a long time ago. `info_visibility` is a separate gpui entity (`WorkItemDetails.required_actions`), and today it is cleared only for resolved rows (:2584), never on a section collapse. The directive `collapsed` flag is never reset except by its own buttons. | Session-only. Collapsing a section (click, Collapse all) clears the nested state that belongs to it: for `directives`, set every `CardState.collapsed` back to `true`; for `required-actions`, clear `info_visibility` (cross-entity, see §6). Reopening always shows every child collapsed. Deterministic, easy to test. A section kept open by `forced_open` is not collapsing, so its nested state is left as the user has it. When the forcing rule ends and the section then draws closed without a toggle, the same clear runs once (`note_forced_open` in `details_sections.rs`), so reopening still shows children collapsed. |

Reveal (`reveal_section`, `SectionStore::reveal`, `section_state.rs:263`) is the selection- and
draft-driven open path. Callers: `details_directives.rs:454`, `details_user_actions.rs:72`, `:117`,
`:261`, `details_manager.rs:213` (`models`), `details_swarm.rs:515` (calls `self.sections.reveal(DetailKind::Project, "swarm")` directly, not `reveal_section`; same rules), `details_instructions.rs:101`,
`:399`, `:406`, `details_execution.rs:30`, `:148`. It writes an open entry to the in-memory map and
records the id in `revealed`. It never writes the file. Rules:

- R1. A reveal opens only the section. It never opens a child: no card, fold, "Why" row or template
  row changes. Whatever the caller is showing (a new proposal, a selected request, a result) is
  reached by its own click, or is already visible on its collapsed card. N3 applies here: a
  selection that reveals `required-actions` or `proposals` must not expand the selected card.
- R2. A user toggle on that section (`SectionStore::set`) and Expand/Collapse all (`set_all`) both
  remove the id from `revealed`, as they do today. So Collapse all clears reveals: every revealed
  section closes and writes an explicit closed entry, and the nested sets clear through N4. A later
  reveal can open it again.
- R3. Because a reveal looks like a stored open choice in memory only, a restart drops it and the
  section returns to its stored choice or default. `ensure_loaded` re-applies pending reveals after
  the file loads, as today.
- R4. Reveal does not clear nested state. Revealing an already-open section leaves the children as
  the user left them.

Out of scope on purpose: `forced_open` (a draft needs its section open). That opens the section, not
its children, and the editor inside is the draft the user started.

Expand all / Collapse all:

- Expand all sets every section of the current kind open (existing `SectionStore::set_all`). It
  never touches nested sets. After Expand all every card inside is still collapsed.
- Collapse all closes every section and clears all nested sets (N4), so a later reopen starts clean.
- Group labels are not collapsible, so they are not touched.
- Buttons stay `details-expand-all` / `details-collapse-all`.

## 6. Files and functions to change

Reuse `detail_section`, `detail_group_label`, `section_group` and `WorkItemDetails::section`. Do not
copy them.

| File | Change |
| --- | --- |
| `work_outline/section_state.rs` | Replace `SectionGroup::SpaceRoot` with `SpaceAttention`, `SpaceInstructions`, `SpaceAutomation`, `SpaceModels`, `SpaceIntegrations`. Reorder `SPACE_ROOT_SECTIONS` into the group order above. Flip `default_open` per section 3. Update `section_defaults_match_pre_change_visibility` (its name and asserts describe the old defaults). |
| `work_outline/details_instructions.rs` `render_space_root` (:1157) | Build five `Vec<Option<AnyElement>>` and render them through the existing `section_group`. Keep the 16 `render_*` calls. Move `section_group` to a place both pages reach (`details_sections.rs`), since it lives in `details_panel.rs` today and that file is at its line budget (`render_stays_under_the_line_budget`: 1700 lines). |
| `work_outline/details_sections.rs` | Add `collapse_nested(id, cx)` hook called from `toggle_section` when closing and, for every section that actually closes, from `set_all_sections(false)` (a `forced_open` section is skipped). It is a `match` on the section id: `directives` resets every `CardState.collapsed` to `true`; `required-actions` makes the cross-entity call `self.required_actions.update(cx, |view, cx| view.clear_info_visibility(cx))` (`info_visibility` lives on `RequiredActionsView`, a separate entity, not on `WorkItemDetails`); `templates`, `friction`, `instructions`, `models` clear their own sets. `reveal_section` and the direct `sections.reveal` in `details_swarm.rs:515` stay as they are (R1-R4). Add `focus handles` for header keys (see section 8). |
| `work_outline/required_actions_view.rs` | New `clear_info_visibility` method that empties `info_visibility`. The :2584 per-row removal for resolved rows stays. |
| `components/outline_parts/sections.rs` `detail_section_with_header` | Make the header focusable (`tab_stop(true)`), and activate on Enter and Space. The Tracker uses the same function, so Tracker headers gain the same behavior. |
| `work_outline/required_actions_view.rs` :1534, :1537 | N1 and N3 (the :2587 reordering stays). |
| `work_outline/directive_card.rs` :425 | N2. |
| `work_outline/details_templates.rs`, `details_friction.rs`, `details_instructions.rs`, `details_models.rs` (W5-T11) | Expose the nested-set clear used by N4. |
| `crates/ui/src/snapshot.rs` `preseed_detail_sections` (:1200) | Reuse for the preview (section 9). |

No wire or RPC change for the sections. No new persisted file. The context-window slice (section 6b)
does change the engine.

## 6b. Role context window on every harness (David, 2026-12-01, RA 3594121d)

David's decision: the role window applies to all providers (Claude, Codex, Antigravity, Cursor) and
to future ones. 200k is the default for every harness, not only Claude.

Today (`crates/engine/src/model_defaults.rs`):

- :272-290 applies a resolved window only when `config.harness == HarnessId::Codex`, pushes "applies to
  Codex only; ignored on <harness>" otherwise, then forces `CLAUDE_DEFAULT_CONTEXT_WINDOW` on Claude
  even when a role set another value.
- :14-21 holds `CLAUDE_DEFAULT_CONTEXT_WINDOW = "200k"`. Module doc :4-6 says Claude launches are capped.
- :230-234 copies a stored window onto a successor. That stays.
- Test `a_context_window_reaches_codex_only` (~:500) encodes the old rule.
- UI: `details_models.rs:43-44` (`CODEX_ONLY`, tooltip) and :220 (the badge text on every window cell).

Change:

1. Engine. Replace the block with one generic path, no provider list:
   - wanted = explicit launch window, else the resolved role window (its built-in is the proto 200k).
   - offered = the `contextWindow` choices of the launch's model from that harness's catalog (the same
     source `window_choices` uses in the UI; Claude's catalog, Antigravity's `antigravity_context`,
     Codex's metadata cache, anything a future harness lists).
   - If offered is empty: set nothing and push one note naming the harness. Never fail the launch.
   - Else if wanted is offered: set it. Else lower to the nearest offered size at or below it and note
     it, as the effort path does (`lowered`). Below every offered size: set nothing, note it.
   - Delete the Codex branch, the forced Claude line and the Claude constant. The default lives only in
     proto. Update the module doc.
   - A new `levels_of`-style closure `choices_of(HarnessId, Option<&str>) -> Option<Vec<u64>>` is passed
     in beside `HarnessLevels`, so tests can fake any harness and the engine names none.
   **Decision (reviewer note a, 2026-12-01).** An explicit window the harness does not offer is kept as
   named, not lowered: the user chose it, and the harness's own last guard (Codex `within_model_limit`)
   drops what the model cannot run. Only a resolved role default is lowered, to the nearest offered size
   at or below it with a note, and a default below every offered size starts at 200K with a note. The
   launch never fails on a window.
2. UI. Remove `CODEX_ONLY` and its tooltip, and the suffix at :220. A window cell is the value plus the
   source badge. For a role whose resolved harness lists no window option, show "Not set on <harness>"
   for that harness only. `window_choices` already narrows to the model's listed sizes.
3. Docs that must change (same commit as the code):
   - `docs/work-outline.md`: the per-role defaults row (~:519, "a window is applied to Codex only"), the
     Worker context window row (~:520, "new Codex worker chat") and the paragraph at ~:576-583
     ("applies to new Codex worker chats only", "Claude workers ... are not affected").
   - `docs/guide/work-outline.md` :58 ("The context window applies to Codex launches only"), the Models
     section text.
   - `docs/guide/orchestrating.md`: the model-defaults passage. The brief named `orchestrating.md`; it
     lives under `docs/guide/`, not `docs/`.
   - The model-defaults section is the per-role defaults row in `docs/work-outline.md` plus the
     `model_defaults.rs` module doc.
   - `docs/changelog.d/`: one new fragment.
4. Compatibility. Claude launches that set no window still get 200k, so the default does not move. A
   Claude Worker with a Space default of 272k now gets 272k where it was forced to 200k, which is the
   point. Antigravity and Cursor with nothing set now start at 200k (or the nearest offered size below
   it) where they started at their own default. Say this in the changelog fragment.

Not in scope: changing the offered size list (`WORKER_CONTEXT_WINDOW_SIZES`), or adding a harness.

## 6c. Haiku 4.5 is out of date in the preview and in pricing (David, 2026-12-01)

David's feedback on the W5-T11 dropdown preview: it shows Haiku 4.5. Cause traced at `821e5992a`
(these files exist only in the W5-T11 tree, so the work starts after the cherry-pick of 8a0c29660 and
821e5992a). Findings:

1. **Preview fixture.** `preview_catalog()` in `crates/ui/src/work_outline/details_models.rs`
   (:1852-1880 at 821e5992a) hard-codes `row("claude-haiku-4-5", "Haiku 4.5", ...)` at :1874. The
   `details-models-space-editor` scene renders from it. Fix: the fixture lists the current models,
   Haiku 5.5 (`claude-haiku-5-5`), Sonnet 5.5 and Opus 5.5, and no 4.x Haiku. It rides in W5-T12d's
   preview commits, so the single light re-render shows the corrected dropdown.
2. **Real app, catalog.** `static_models()` in `crates/harness/src/claude/catalog.rs` (:381-447) lists
   both Haiku 4.5 (:433) and `HAIKU_5_5` (:440). 4.5 stays as an older, still-pickable model. No
   change. Confirm step, done at this spec's base (`work/v030-w5t12d`): no user-facing default
   resolves to 4.5.
   - `CHEAPEST_CLAUDE_MODEL` (`proto/src/agent.rs:52`) is `claude-haiku-5-5`, and
     `cheaper_claude_model` returns it for Sonnet. `DEFAULT_WORKER_CLAUDE_MODEL` is
     `claude-sonnet-5-5`.
   - Role and Space defaults carry no Haiku of their own: they hold whatever the user saved
     (`model_defaults.rs` tests use `claude-haiku-5-5`).
   - The Claude catalog's `ANTHROPIC_DEFAULT_HAIKU_MODEL: "haiku"` (`catalog.rs:225`, :259) passes the
     bare alias to the Claude CLI, which resolves it. Not a Mast default; the pricing alias below is
     the Mast-side half of the same thing.
   - Remaining 4.5 text is test or story data: `ui/src/pickers.rs:6600` (a catalog fixture),
     `ui/src/snapshot.rs:1695/1708` (a directive row's wording, "still Haiku 4.5") and
     `engine/src/directives/memory/tests.rs:4`. No change, but the guard test below covers code paths.
   - To re-check at implementation time: grep the final tree for `claude-haiku-4-5` outside tests and
     the static catalog row. Any hit that is a default gets fixed in W5-T12d.
3. **Real app, pricing.** `crates/engine/src/pricing.rs:34` maps `("haiku", "claude-haiku-4-5")` in
   `OVERRIDES`, so a chat launched with model `haiku` is priced as 4.5. Fix: map it to
   `claude-haiku-5-5`. Update `engine/src/pricing/tests.rs`: its LiteLLM fixture (:14) gains a
   `claude-haiku-5-5` key with its own prices, and the alias assertion (:108) becomes
   `price("haiku") == price("claude-haiku-5-5")`. Keep a test that `claude-haiku-4-5` still prices as
   itself (:158, :161), since 4.5 remains selectable.

Files: `ui/src/work_outline/details_models.rs` (fixture), `engine/src/pricing.rs` (alias),
`engine/src/pricing/tests.rs`. Docs: none beyond the changelog fragment (one line).

## 7. Failure matrix

Tests are unit (U) in `section_state.rs` / `details_sections_tests.rs`, or ui-flow (F) in
`project_ui_tests.rs` using its existing helpers (`instruction_overview`, `open_details`, `draw`,
`row_bounds`, `flip_section_and_check`, `drawn_section_ids`). Run targets are picked by the build
worker later.

| Case | Expected | Test |
| --- | --- | --- |
| First visit, no stored file (Space root) | Page draws five group labels and 16 section headers, all closed except forced-open Required actions. No section body is built (`detail-section-<id>` contains no body selector). | F: `space_root_first_visit_groups_and_all_closed` |
| First visit (project) | `chats` and `queue` open, other 19 closed. | F: `project_first_visit_defaults` plus U: `section_defaults_match_first_visit_rules` |
| Restart persistence | Toggle `instructions` open on the Space root, drop the store, reload from the same dir: still open. A choice stored before T12d is still honored over the new default. | U: `open_state_survives_a_restart` (extend with a Space-root id) and U: `a_stored_choice_beats_the_new_default` |
| Open parent, children collapsed | Open Required actions with a decision that has options, a rule proposal and a selected request: every card shows collapsed detail. Open Directives: the directive review card is collapsed. | F: `opening_required_actions_keeps_every_card_collapsed`, F: `directive_card_starts_collapsed` |
| Child opens only by its own click | Click one card: only that card opens, its siblings stay closed. | F: `clicking_a_card_opens_only_that_card` |
| Collapse and reopen parent | Open a child, collapse the parent, reopen the parent: the child is collapsed again (N4). | F: `reopening_a_section_resets_its_children` |
| Nested Expand all | Expand all opens all 16 sections (Space root) and no nested card, fold, "Why" row or template row. | F: `expand_all_opens_sections_but_no_nested_child` |
| Nested Collapse all | Open a child, Collapse all, Expand all: child is collapsed. | F: `collapse_all_clears_nested_state` |
| Newly added section id | Store has no entry for a registry id added later: it takes `default_open`. An id absent from the registry is closed. Unknown stored ids survive until the cap. | U: `a_new_registry_id_takes_its_default_and_unknown_ids_are_kept` (builds on `unknown_and_retired_ids_and_prefixes_are_ignored_and_kept_until_the_cap`) |
| Space vs project independence | Closing `instructions` on the Space root leaves `project:instructions` and `item:instructions` unchanged, in memory and on disk. | U: extend `a_toggle_persists_per_kind_and_applies_to_every_item_of_that_kind` to cover SpaceRoot vs Project. F: toggle on Space root, open a project, same id keeps its own state |
| Forced open never persists | A draft forces `instructions` open. Cancel the draft: the section returns to its stored choice and no entry was written. | U: `a_forced_open_for_a_draft_never_writes_the_preference` (exists) plus F for the Space root draft |
| Keyboard toggle | Tab reaches a header (focus ring), Enter toggles, Space toggles, a second press toggles back. A forced-open section does not toggle. Focus stays on the header after toggling. | F: `section_header_toggles_from_the_keyboard` using `simulate_keystrokes("tab enter")` and `"space"` |
| Registry and render agree | Every registry id of every kind draws a header and toggle, and sits under its declared group label. | F: extend `every_rendered_section_of_a_project_a_plain_item_and_the_space_root_...` to assert the group label precedes the section |
| Line budget | `details_panel.rs` stays under 1700 lines after moving `section_group`. | U: `render_stays_under_the_line_budget` (exists) |
| Missing data dir | Toggle before `data_dir` exists is flushed on load, as today. Unchanged. | U: existing tests |
| Required actions forced open while stored collapsed | `forced_open` is `open_count > 0 \|\| has_replied()` (`details_user_actions.rs:587`). With the stored choice closed and one open request, the section draws open, its header click does nothing, and no entry is written. Its cards are still collapsed (N1). When the last open request resolves, the section returns to its stored closed state. Collapse all leaves it open and keeps its nested state (it did not collapse). | F: `required_actions_forced_open_ignores_a_stored_collapse_and_keeps_cards_collapsed`; U: `a_forced_open_for_a_request_never_writes_the_preference` |
| Rule proposals lose their forced `info_open` | A rule proposal (`is_rule_proposal`, :1537) draws with its detail hidden after opening Required actions, and its Details button (:1761) opens it; a second click closes it. `info_visibility` then holds one entry, and collapsing the section clears it. | F: `a_rule_proposal_starts_with_its_detail_hidden`, F: `collapsing_required_actions_clears_info_visibility` |
| Answer/Reply stay visible on a collapsed card | With the detail hidden, a request with options still draws its choice buttons, a reply-capable request its inline reply, and an open request its action row (:2112, :1912, :1748 build them from `open`, not `info_open`, and :2236 gates only the detail text). Resolve form (`resolving`) and request/artifact links also still draw. No `required-actions-info-<id>` selector exists. | F: `a_collapsed_request_card_keeps_answer_and_reply_controls` (asserts selectors for choices, reply and actions present, info selector absent) |
| Reveal never opens a child | `reveal_section("directives")`, `("proposals")`, `("instructions")` and `sections.reveal(Project, "swarm")` open the section only: no `required-actions-info-*`, no expanded directive card, no instruction fold. A selected request revealed this way stays collapsed (N3). | F: `a_reveal_opens_the_section_but_no_child` over those ids |
| Collapse all clears reveals | Reveal a section, run Collapse all: the section is closed, the id left `revealed`, the file holds an explicit closed entry, nested state is cleared. A later reveal opens it again. | U: `collapse_all_clears_revealed_ids` in `section_state.rs`; F: `collapse_all_closes_a_revealed_section` |
| Preview fixture has no 4.x Haiku | `preview_catalog()` lists Haiku 5.5, Sonnet 5.5 and Opus 5.5 only. The `details-models-space-editor` dropdown draws those three and no "Haiku 4.5" or `claude-haiku-4-` row. | U (ui): `preview_catalog_has_no_4x_haiku`, plus F: `models_dropdown_preview_lists_current_models`. Target: `cargo test -p mast-ui details_models` |
| The `haiku` alias prices as 5.5 | `price("haiku")` equals `price("claude-haiku-5-5")` and differs from 4.5's price in the fixture; a launch with model `haiku` is costed from the 5.5 row. `claude-haiku-4-5` still prices as itself. | U (engine): `the_haiku_alias_prices_as_haiku_5_5`, `haiku_4_5_still_prices_as_itself` in `pricing/tests.rs`. Target: `cargo test -p mast-engine pricing` |
| No default model resolves to 4.5 | With nothing configured, the worker default, `CHEAPEST_CLAUDE_MODEL`, `cheaper_claude_model(sonnet)`, the Claude catalog default and the picker default (`default_model(ClaudeCode)` with no config file) are none of them `claude-haiku-4-5`. Plus whatever the grep in 6c finds. | U (proto/engine/harness): `no_default_model_is_haiku_4_5`, asserting each constant and function above, and the static catalog's default flag. Target: `cargo test -p mast-proto agent`, `-p mast-harness claude::catalog` |
| Directive card state resets on collapse | Expand the directive card by click, collapse `directives`, reopen: the card is collapsed again. Starts collapsed on first draw (N2). | F: `reopening_directives_resets_the_card` |
| Window: unset gives 200k on every harness | A Worker launch with no window set at any level starts at 200k on Claude, Codex, Antigravity and Cursor (the proto default, `proto/work_outline.rs:918`). Where a harness does not list 200k, it takes the nearest offered size at or below it and notes that. | U (engine, `model_defaults.rs`): `an_unset_window_is_200k_on_every_harness`, table-driven over `HarnessId` variants. Target: `cargo test -p mast-engine model_defaults` |
| Window: a role value applies on every harness | A Worker default of 128k (and a reviewer default via the worker fallback) lands in `model_options.contextWindow` on each harness, with no "Codex only" note. An explicit launch window still wins. | U (engine): `a_role_window_is_applied_on_every_harness`, replacing `a_context_window_reaches_codex_only`. Target: `cargo test -p mast-engine model_defaults` |
| Window: harness rejects or does not offer the value | A value above the model's largest offered size launches at that largest and the launch reply notes it. An exact offered size is applied. Any other size at or below the largest on a model that offers windows is rounded up to the smallest offered size above it, with a note on the chat (200K on 128K/272K/500K starts at 272K); this holds for any wanted size, not only the default. A model that lists no `contextWindow` option starts with none set and a note naming that harness, except when the window is only the 200K built-in (nothing was chosen at any level), which starts without one and without a note; the clamp and round-up notes are kept for the built-in. The notes travel in the launch reply and the UI shows them as a transient notice after the chat opens. When the catalog cannot be read, Claude Code, Codex, Antigravity and any harness whose saved catalog listed a window refuse the launch; every other harness starts with none set and does not wait. Codex's `within_model_limit` drop stays as the last guard. | U (engine): `a_wanted_window_above_the_largest_clamps_to_it_and_nothing_else_does`, `a_wanted_window_that_is_not_offered_rounds_up_to_the_next_size`, `a_window_the_model_does_not_offer_rounds_up_to_the_next_offered_size`, `a_launch_on_a_harness_without_a_window_ignores_an_unreadable_catalog`. Target: same |
| Window: hand-off successor inherits | A successor keeps its source's stored window on every harness (the existing copy at `model_defaults.rs:230`), re-resolves nothing, and its retry hashes the same. A Claude successor no longer gets a forced 200k that differs from its source. | U (engine): `a_successor_inherits_the_stored_window_on_every_harness`. Target: same, plus the hand-off launch tests in `work_outline_launch` |
| Window: future or unknown harness | A `HarnessId` with no entry anywhere gets the same generic path: the offered choices come from its model catalog, nothing names a provider, and an unknown harness with no catalog option starts without a window plus the same note. A new `HarnessId` variant needs no edit in `model_defaults.rs` or `details_models.rs`. | U (engine): `an_unlisted_harness_uses_the_generic_window_path`, with a fake harness levels/choices closure. Guard: a grep test that fails if `model_defaults.rs` matches `HarnessId::(Codex\|ClaudeCode\|Cursor\|Antigravity)` in the window block. Target: same |
| Window UI: no "Codex only" tag | The Worker, Reviewer and every other role row shows its window with the source badge and no "Codex only". A harness that can't set a window shows "Not set on <harness>" for that harness only. | U (ui, `details_models.rs`): `window_cell_has_no_codex_only_tag`, `a_harness_without_a_window_option_says_so`. F: scene in section 9 |

## 8. Keyboard detail

`detail_section_with_header` returns the header as a click-only `div().id(..)`. Add a `FocusHandle`
owned by the caller (the stateless component cannot own one) or use gpui's `tab_stop(true)` on the
id'd div with `on_key_down` for `enter` and `space` calling the same `on_toggle`. The simplest
reuse-friendly shape: add the key handling inside `detail_section_with_header` by cloning
`on_toggle` behind an `Rc`. This is a signature-compatible change for `detail_section` and the
Tracker. Confirm the exact gpui focus API when coding. If it needs a per-section handle, store them
in a `HashMap<&'static str, FocusHandle>` on `WorkItemDetails`.

## 9. Preview plan

One light-theme image only, nothing linked as before/after, no dark variant, no grid.

Subject: the Space root, because it carries both the new grouping and the W5-T11 Models section.
Use `preseed_detail_sections` (`snapshot.rs:1200`) with kind `SpaceRoot`.

The single image shows, top to bottom:

1. The Attention group with `required-actions` collapsed (header and chips only).
2. The Instructions group with `instructions` expanded, its instruction cards still collapsed.
3. The Models and review group with `models` expanded and the model dropdown open on the
   Worker role editor (preview helper `preview_catalog` / `open_models_editor` from W5-T11), with the
   Re-fetch pricing button and price chip visible.

4. The Worker row in the same Models section, showing its context window (for example
   "200K · Built-in") with no "Codex only" tag, on a Claude Worker. This is the one added element for
   the window slice.

If one frame cannot hold all four, tall viewport (`simulate_resize` as in the tests), not two images.
Needs W5-T11 merged first. Until it lands the preview waits, the code does not.

## 10. Decisions (resolved by David, RA 46f1b91b, 2026-12-01)

All three recommendations taken. Nothing in this section is open.

1. **Option A.** Space-root group labels are not collapsible. Sections are the only collapsible
   level. A first visit shows them mostly closed (defaults per section 3).
2. **Collapse all clears nested children.** It also resets every nested card, fold and "Why" row to
   closed (N4). A `forced_open` section stays open and keeps its nested state.
3. **One device-wide layout**, shared across Spaces, keyed per (kind, id). No per-Space key.

The option text below is kept as the record of what was weighed.

### Options considered

**Option A (recommended): labelled groups, collapsible sections, first-visit mostly closed.**
Space root gets five non-collapsible group labels like item pages. Sections are the only collapsible
level. Defaults per section 3. Fewest states, matches item pages, easiest to test. Cost: a Space-root
user who liked the long open page sees it closed until they toggle once, then it persists.

**Option B: two levels, collapsible groups and collapsible sections.**
Group headers collapse too. Collapsing a group hides its sections without changing theirs, and
opening a group never opens its sections (the nested rule applies one level higher). Cost: a second
persisted key shape (`open:space-root:group:<id>`), another set of states in Expand all, and the
cards are now three levels deep. Better only if the Space root grows well past 16 sections.

**Option C: keep today's defaults, add Space-root group labels and the nested fixes only.**
Smallest change, no default flip, nobody sees their layout move. Cost: first visit is still a long
page (12 of 16 open), so the original "easier to navigate" complaint is only half met.

Questions that change the work:

1. A, B or C?
2. Should Collapse all clear nested children (recommended, N4), or leave them as the user left them?
3. Is a device-wide layout (one per kind, shared across Spaces) acceptable? Recommended yes.
