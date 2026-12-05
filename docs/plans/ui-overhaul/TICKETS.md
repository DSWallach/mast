# UI overhaul tickets: items and worker prompts

These are the work items to create under Mast-UI-Overhaul (4faa6e21). Workers branch from the head of `work/mast-ui-overhaul` at dispatch time; each prompt names its base. Every worker follows `docs/plans/ui-overhaul/WORKER-RULES.md`, uses Space default models, and reports to de48a21f. The REQ ids refer to `PLAN.md`.

| Ticket | Item title | REQs | Starts | Prompt |
|---|---|---|---|---|
| T1 | (existing 3e17c796) Remove Industrial and Horizon | R1 | running in de48a21f | — |
| T2 | (existing a696f7c1) Move under… submenu | R11 | running in de48a21f | — |
| T3 | (9658c8d7) Layout tokens, layout behaviours and the Appearance Layout chooser | R2, R5, R6 | after T1 lands | written at dispatch |
| T4 | (b4f5b14c) Colour rules: sidebar grey only on the Overview rail, role colour only on role rows | R3, R4 | after T1 lands | written at dispatch |
| T5 | (a1dd3558) Compact right-pane icon rail with drawer, and the Compact status bar | R7, R8 | after T3 | written at dispatch |
| T6 | (c796de53) Workspace, Overview rail and status surfaces to the mockups | R9, R10, R19 | after T3 and T4 | written at dispatch |
| T7 | (5da49068) Work item page and Needs you to the mockups | R12, R13 | after T3 and T4 | written at dispatch |
| T8 | (9471d3bf) Dialogs: Start Chat, New item, Hand off | R14 | after T3 and T4 | written at dispatch |
| T9 | (b5fe05f8) Settings, Scheduled, Review and Artifacts pages to the mockups | R15–R18 | after T3 and T4 | written at dispatch |
| T10 | (876f132b) Directive-change routes, Hand-off contents card and Open diff | R20 | after T3 and T4 | written at dispatch |
| T11 | (d873acfa) Swarm Active Leads, quota and burn, and the verification matrix table | R21, R22 | after T3 and T4 | written at dispatch |
| T12 | (3cc3c8f3) Living-docs ledger: engine data first (phase A), then the UI (phase B) | R23 | phase A: worker 12ca3c47 | below |
| T13 | (8cdafdf2) Guided explainers in the app (help cards, explainer blocks, What / How / Use strip) | R24 | after T6–T12 | written at dispatch |
| T14 | Final in-app screenshots and the PR to main | R25 | last | Manager |

## T12 · Living-docs ledger, phase A (engine data)

**Item title:** Living-docs ledger: engine data for the UI (phase A)

**Base:** `work/mast-ui-overhaul` head. **Branch:** `work/uio-t12a-living-docs-data`. **Reviewer:** Opus medium, because the change touches proto, engine and RPC.

**Prompt:**

> You are a worker on the Mast UI overhaul (project 4faa6e21). Create a worktree from origin/work/mast-ui-overhaul on the new branch work/uio-t12a-living-docs-data, call bind_chat_worktree, then read docs/plans/ui-overhaul/WORKER-RULES.md and follow it exactly: no Cargo on the laptop, desktop slots only under the D-25 gate, pushes to origin only, no agent attribution.
>
> Goal (REQ R23, phase A): give the UI the data it needs to draw the living-docs ledger in docs/design/overhaul/11-directives-swarm-docs/index.html (the "Living docs" section; read the HTML). Do not build the UI in this phase. The ledger needs, per registered doc:
> - status: Fresh, Owed with a reason, Drifted, or Pending review
> - document path or artifact, class, owner item, and linked REQ ids
> - since: the commit or directive that made it owed or drifted
> - watch paths, the verified commit and its hash
> - owed updates, each with its delta text and where it was found
> - drift findings with file and line
> - exemptions (sha, reason) and history
>
> The actions to support are: Update in a chat (start a chat carrying the delta), Dismiss an owed update, Exempt a commit, edit watch paths and linked REQs, Check drift now, Register, and Unregister.
>
> The engine already has crates/engine/src/living_docs/ (store, register, drift, staleness, summary, land, debt_gate), agent tools in crates/engine/src/agent_tools/living_doc_tools.rs, and LivingDocRow in spec_orchestrator.rs and spec_world.rs. First write a short gap table: each field and action above, whether it exists, and where. Then add only what is missing, as additive, defaulted wire types in crates/proto and engine RPC methods that the UI can call, with tests through the real entry point for persistence, restart and concurrent edits. Follow .mast/AGENTS.md: changes to EngineRpc::handle need `cargo nextest run --workspace` on the desktop.
>
> Add a "Living docs (R23)" note in docs/design/overhaul/IMPLEMENTATION.md that lists the RPC surface for phase B, and add a changelog fragment under docs/changelog.d/ if the change is user-visible.
>
> Report to your parent de48a21f with report_to_parent: branch, full SHA, base SHA, the tests run with their remote-cargo names and counts, and the gap table.

## T1 and T2 continuation (real workers)

The first T1 and T2 workers ran in-session and stopped at a session restart. Their branches are pushed, and each new worker continues on the same branch in a fresh worktree.

**T1 (item 3e17c796).** Branch `work/uio-t1-remove-industrial-horizon`, head `3ae9d0c38`, base `519e96ca4`.

> You are continuing T1 of the Mast UI overhaul: remove the Industrial and Horizon UI styles (REQ R1, item 3e17c796).
> 1. Create a worktree from origin/work/uio-t1-remove-industrial-horizon (head 3ae9d0c38), call bind_chat_worktree, read docs/plans/ui-overhaul/WORKER-RULES.md and follow it exactly.
> 2. The ticket brief is the R1 row of docs/plans/ui-overhaul/PLAN.md:
>    - remove the `UiStyleId::Industrial`/`Horizon` variants, `ConversationVariant`, the theme families and the Appearance Style row;
>    - make old `uiStyle` values `industrial`, `horizon` and `area`, and saved theme ids `industrial-*`, `horizon-*` and `area-*`, load silently as the Mast default with the same layout and light or dark appearance, and test this;
>    - ignore style-overrides naming those styles;
>    - lower the component_lint baseline;
>    - leave the default style's look unchanged.
> 3. Review the 8 commits since 519e96ca4 (`git log 519e96ca4..`) against that brief and finish anything missing. A grep for Industrial|Horizon|industrial|horizon|is_horizon|is_industrial across crates/, scripts/ and docs/guide should leave only migration code, its tests and the changelog.
> 4. Verify on the desktop at your final head: `cargo clippy -p mast-ui -p mast-theme --all-targets -- -D warnings`, `cargo nextest run -p mast-ui -p mast-theme` (plus any other crate that references the removed types), and a light-only Appearance preview in Minimal, Compact and Guided, published with artifact_publish.
> 5. Report to de48a21f: branch, full SHA, base, the tests with their remote-cargo names and counts, the preview link, and any deviations.

**T2 (item a696f7c1).** Branch `work/uio-t2-move-under-submenu`, head `e1dec1948`, base `519e96ca4`.

> You are continuing T2 of the Mast UI overhaul: "Move under…" as a submenu (REQ R11, item a696f7c1).
> 1. Create a worktree from origin/work/uio-t2-move-under-submenu (head e1dec1948), call bind_chat_worktree, read docs/plans/ui-overhaul/WORKER-RULES.md and follow it exactly.
> 2. The required behaviour (from the R11 row of PLAN.md and the mockup docs/design/overhaul/02-outline/index.html):
>    - The row menu shows one "Move under…" line instead of one line per target.
>    - Hover, click, → or ↩ opens a pop-up beside the menu with the eligible targets grouped by project. The current parent is greyed and disabled.
>    - A filter box filters the targets, and ↑/↓ selects, skipping disabled rows. ↩ moves the row. ← or esc closes the pop-up, and esc again closes the menu.
>    - The pop-up scrolls when long and stays on screen (flip left, shift up).
>    - It sits on the page background behind a border, works in both themes and all three layouts, and keeps the eligibility rules and the move action exactly as before.
>    - Convert every menu that offers Move under.
> 3. Review commit e1dec1948 against that behaviour and finish anything missing. Add unit tests for grouping, the disabled parent, filtering and keyboard selection, and a ui-driver scenario if feasible; say so plainly if it isn't.
> 4. Desktop jobs uio-t2-nextest-a and uio-t2-clippy2-b were started at e1dec1948. Read their /tmp/<name>.done on the desktop before rerunning anything. Verify at your final head: clippy -D warnings and nextest for mast-ui (plus ui-driver if touched), then light-only previews or a ui-flow storyboard of the open submenu, published.
> 5. Report to de48a21f: branch, full SHA, base, the tests with their remote-cargo names and counts, the evidence links, and any deviations.

## T3 · Layout tokens, layout behaviours and the Appearance Layout chooser (item 9658c8d7)

**Base:** origin/work/mast-ui-overhaul head after T1 lands. **Branch:** `work/uio-t3-layouts`. **Reviewer:** Sonnet high.

> You are a worker on the Mast UI overhaul (project 4faa6e21, item 9658c8d7, REQs R2, R5 and R6).
> 1. Create a worktree from origin/work/mast-ui-overhaul on the new branch work/uio-t3-layouts, call bind_chat_worktree, read docs/plans/ui-overhaul/WORKER-RULES.md and follow it exactly.
> 2. Read docs/design/overhaul/README.md, _shared/overhaul.css and _shared/layouts.js for the layout rules, and 06-settings/index.html for Appearance.
> 3. The three layouts already exist as `UiLayout {Minimal, Compact, Guided}` in crates/ui/src/ui_style.rs, with presets `MINIMAL`, `DENSE` (= Compact) and `GUIDED`, `StyleBehavior` and `LabelMode`. Bring them to the mockup.
>
> **R2 · Tokens.**
> - Sidebar and list rows are 30 px in Minimal, 24 px in Compact and 32 px in Guided; today they are 29/22/29, plus 4 extra in Guided.
> - Compact uses 12 px base type and a 232 px Overview rail. Minimal and Guided keep their rail width per the mockup.
> - Rename the `DENSE` preset to `COMPACT` if that is cheap; otherwise leave it.
> - Row height follows the layout, with no separate density control. None exists today, so make sure none is added.
>
> **R5 · Appearance.**
> - The settings page shows, in order: Theme, Accent, Fonts, a Layout chooser (three cards: Minimal, Compact, Guided, each with a one-line description from the mockup and a small preview), Overview options and Status light.
> - There is no Style row (T1 removed it). Match the mockup's labels.
>
> **R6 · Behaviours.**
> - Minimal: status shown as dots without words, icon-only buttons and tabs with tooltips (`LabelMode::IconOnly`), no hints and no help cards, and one summary chip on closed sections.
> - Guided: status words beside dots, labels on every control, full breadcrumbs, hints under fields, key hints, and a dismissible help card at the top of each page.
> - Build the help card as one reusable component. It takes a page id, a title and a body; dismissal persists per page in the UI settings; Settings → Appearance gets a "Show help cards again" action.
> - Wire it to the pages that already call `help_card` (walkthrough.rs, sidebar_resort.rs, details_panel.rs, outline_view.rs). T13 adds the remaining pages' text later.
> - `StyleBehavior.status_words`, `labels`, `hints` and `help_cards` must be read by the components that the mockups show differing. List them in IMPLEMENTATION.md.
> - Don't build the Compact status bar or the right-pane drawer; that is T5.
>
> Keep the component_lint ratchet: new layout branches belong in components/*_parts.rs.
> 4. Tests: ui_style unit tests for each preset's tokens and behaviour, a settings round-trip for help-card dismissal, and the existing tests passing.
> 5. Verify on the desktop: clippy -D warnings and nextest for mast-ui, plus light-only previews of chat, overview-column and appearance in all three layouts, published.
> 6. Update IMPLEMENTATION.md §Layouts and §Settings, and add a changelog fragment.
> 7. Report to de48a21f: branch, full SHA, base, the tests with their remote-cargo names and counts, the preview links, and any deviations.

## T4 · Colour rules (item b4f5b14c)

**Base:** origin/work/mast-ui-overhaul head after T1 lands. **Branch:** `work/uio-t4-colour-rules`. **Reviewer:** Sonnet high.

> You are a worker on the Mast UI overhaul (project 4faa6e21, item b4f5b14c, REQs R3 and R4; directive D-61).
> 1. Create a worktree from origin/work/mast-ui-overhaul on the new branch work/uio-t4-colour-rules, call bind_chat_worktree, read docs/plans/ui-overhaul/WORKER-RULES.md and follow it exactly.
> 2. Read docs/design/overhaul/README.md §Colour rules and _shared/overhaul.css.
>
> **R3.** The sidebar grey (`ThemeColors.shell` → `Theme.surface`, plus its glass variant `Theme::glass()`) is used only on the Overview rail of chats and work items.
> - Today the whole window root is painted with it in shell.rs, around `.bg(frost)` at ~4309, so the transcript, right pane and title bar inherit it.
> - Paint the main content, the right pane (including the right_tab_strip.rs strip), the settings navigation (shell.rs ~3582), the review file list (changes_parts.rs `changes_file_list`) and walkthrough nav, the artifact contents rail, popover header and footer strips, and the title bar (shell_parts.rs `titlebar_overlay`) on the page background (`--bg`). Separate them from the rail with a 1 px border.
> - Inset fills that currently use `theme.surface` should use the hover tint, as the mockup's `--hover` does. These include user bubbles, answer inputs, callouts, code blocks, the outline status group and code block, required_instructions, markdown code and mermaid, and the menu card in components/mod.rs.
> - Translucent or frosted window settings must keep working: the rail stays glass, and the content area is opaque `--bg`. Check how the theme blends the glass first.
>
> **R4.**
> - Role colours (`Theme::manager_accent`, `manager_wash`) appear only on role chat rows, their badge avatars and chips that name a role chat. Today they appear only there; keep it that way and add a test or lint so it stays true.
> - Queued and Building statuses render as a hollow accent ring.
> - Needs-you card edges use status colours: amber for ask or choose, accent for approve or review, green for ready, grey for notice.
> - Pinned rows keep `pinned_accent`.
>
> Token changes to docs/design/roles/_shared/mast-tokens.css are owned by Manager-UI. Don't edit that file; if a token is missing, add it in crates/theme only and note it in your report.
> 3. Tests: theme unit tests for the new panel colour, the existing tests passing, and macOS snapshot baselines left alone (they run only on macOS; say so).
> 4. Verify on the desktop: clippy -D warnings and nextest for mast-ui and mast-theme, plus light-only previews of chat, appearance, walkthrough, artifact, overview-column and needs-you, in Guided at least and in all three layouts for chat. Publish them.
> 5. Update IMPLEMENTATION.md §Colour rules, and add a changelog fragment.
> 6. Report to de48a21f: branch, full SHA, base, the tests with their remote-cargo names and counts, the preview links, and any deviations.

## Follow-ups (batched; one branch, one review, one landing)

- **T1 iOS/bridge leftovers:** done inside T1 under D-69 (64fcbc968).
- ~~**T1b · single-variant `UiStyleId` plumbing (D-69):** remove the now one-variant `UiStyleId` and its plumbing (about 130 references in 27 files, plus the style field in the settings and style-overrides schema, keeping a safe load of old files) and the unused `_` parameters T1 left. This must wait until T3 and T4 have merged, because they edit the same files. Reviewer: Sonnet high.~~ Done in FU-C (`work/uio-fu-c-t1b`).
- **T1 Swift check:** moved to a post-release work item: David approved landing without the Mac check (2026-12-04). The iOS changes in T1 haven't been built (there is no Swift on Linux). They need a build and a simulator check on a Mac before the PR to main.
- ~~**T2 nits:** hover reopens the pop-up after Esc or ←; the placeholder says "items and chats"; `MoveUnder::has_choice` is unused; the pop-up keeps keyboard focus while other rows are hovered.~~ done in FU-A 26d200df3
- ~~**T12a docs (fold into T12 phase B):** the `CheckLivingDocDriftParams` doc in crates/proto/src/project_document_inventory.rs and the "Check drift now" bullet in IMPLEMENTATION.md still say Space-folder HEAD. Correct both to the last landed commit.~~ done in FU-A already correct in base 046134dea
- ~~**After D-70 sign-off:** redraw the Appearance Layout card previews (crates/ui/src/components/settings_parts.rs). They still draw a right pane in every layout. T3 only fixed the Compact card text.~~ done in FU-A 36998482f
- ~~**T2 review nit:** in crates/ui-driver/scenarios/reparent-chat.yaml step 7 (line 22), add `not_visible` for the row the filter hides.~~ done in FU-A 26d200df3
- ~~**T1 review nit:** add a test that the bridge's `/appearance` route now returns 404.~~ done in FU-A 919997edd
- ~~**TM follow-up:** light-theme Worker vs Coordinator accent distinguishability (Manager-UI's light `worker_accent` is a green close to the Coordinator green; it shows when the Worker colour is on).~~ done in FU-A 93e980108 (mast-light Worker defaults to blue #2563eb)
- ~~T5 review nits (9bf8fa3e):~~ done in FU-A 8a48116e1, fddbdfc55
  - The status bar's native Needs-you count uses the running snapshot's needs_you (awaiting, errored and tool-failed chats), not pending_native_inputs, so it can differ from the Overview pill when a chat has errored. Use the same source as the pill.
  - Remove the unread `walkthrough_rail` field beside `pane_dock` in ui_style.rs (a base merge restored it, and T9a keeps it).
- ~~T9a review nits (ae7fcfc9):~~ done in FU-A 7339c5e26, fddbdfc55
  - N3: switch the Token usage page to the shared `side_column` flag once T7 and T11 have landed.
  - D1: a failed toggle leaves `toggling` set; clear it on Err.
  - D2: the leave guard can fire when the host normalises fields on a toggle; compare against the normalised values.
  - D3: trimming name and cwd counts trailing spaces as edits; compare trimmed values.
- ~~Modifier audit (from T6 review 4f63a3ab): "open in new pane" and other ⌘ shortcuts must use `Modifiers::secondary()` (⌘ on Mac, Ctrl elsewhere), not `modifiers.platform` (Super off Mac). T6 fixes its own handlers and running_ui.rs:341. Audit the remaining `modifiers.platform` uses that predate the overhaul: changes/file_list.rs:1083, changes/ref_and_checkout_menus.rs:100/229, changes/ref_picker.rs:104, pickers.rs:3931/3941, popover/choice_menu.rs:88, settings/appearance.rs:837/2239. Some may be correct as is (for example, "no modifier held" guards).~~ done in FU-A f20c6f4bc
- ~~Living-docs table scroll cue (T12b review 63d6428c): GPUI draws no horizontal scrollbar, so a narrow pane hides columns with no hint. Add a right-edge (and, once scrolled, left-edge) fade on `#living-docs-table-scroll` from its ScrollHandle, and drop Since, Watch and Class by width below the table's minimum width. Include a narrow preview and a unit test for the fade rule.~~ done in FU-A a635195ec
- Needs-you origin chat tail, multi-turn (R13, from T7) — done in FU-B 0b8c612e0: the side card shows the origin chat's last three turns, read through the same doc watch a side chat uses, cached per request and independent of the selected chat. Sub-watched docs keep their prepared rows and baselines in their own maps, so a chat open in both the main view and a sub-watch keeps the main cache. It falls back to Chat.last_message_preview when the chat isn't loaded.
- T7 review nits (f426a94a, 7a9cdcb1): the capped rule lags one frame; section_is_open ignores the layout; the docked Items title is about 70 px; native approvals are counted under Asks; add tests for a many-option wizard and the Compact 232 px cap. Done in FU-A 71359f406, cc21f43e5, except the docked Items title, which is still open: dropping or narrowing a column at 320 px is a design choice.
- ~~T10 review nits (da626ef4): directive CardState entries are never removed per project, and the card body's scroll position carries over after Review later; drop a project's entry when its card goes and reset the scroll on reopen.~~ done in FU-A a776d2eaf
- ~~T10 review nit: `RequiredActionsList::directive_cards_open` (required_actions_view.rs:440) is used only by the preview snapshots but is compiled into release builds; gate it behind the snapshot feature.~~ done in FU-A a776d2eaf
- ~~T9b review nits (96990dec): the walkthrough risk chip uses the warning colour at 0 risks (use the muted chip then); the `walkthrough` preview has one step and no diff, so Compact's current-step-only list never shows (give the fixture several steps and a diff); Guided revision rows in the artifact contents rail lack time and author (`rev N · note` only).~~ done in FU-A 5ab996b22, edcbd3b78, fd7736865
- ~~Base scenarios (from T9b): compact-dock.yaml and scheduled-dock.yaml scroll −600 and probably click #layout-card-Compact off-screen now that TM's Role colours section moves the Layout chooser down; rerun, use −1400 plus an on-screen check like review-dock.~~ done in FU-A d753cc76d
- ~~T9b delta review (96990dec): re-review (Changed/Removed since you reviewed, Since <commit>, Mark all reviewed) works only for `pr:` targets; make it work for branch reviews with no PR yet, as mockup 08 expects.~~ done in FU-A 90da123e8
- ~~T9b delta nits (96990dec): pane.rs `page_width` starts at 0 and goes stale while the pane is closed, docked or on another route, so the side-by-side layout paints for one frame before stacking; the stacked pane has only the `stacks()` unit test (add a render or scenario check); a comment-row click in a Markdown artifact focuses the comment but doesn't scroll to its anchor.~~ done in FU-A 1e9abffce, 313763e55
- ~~T11 delta nits (e93be8df): details_swarm.rs `doc_status_label` (~267) looks unused since docs_lines went (confirm and delete); details_swarm.rs ~82 maps Lead status by matching role_state_label's words, so match on (role.state, digest.status) instead; IMPLEMENTATION.md ~272 still calls the three StyleBehavior flags "new", and the `side_column` doc in ui_style.rs doesn't mention the Swarm side column.~~ done in FU-A fddbdfc55
- **Glance rail width (pre-release, from the FU-A preview 90d52ea4):** the item details' glance rail is not width-gated (details_header.rs ~221). At about 280 px (Item tab beside the outline, or a narrow right pane) it squeezes the sections into a one-letter-wide strip and the Living-docs table falls below the fold. Hide or collapse the rail below a width threshold.
- FU-A review nits (68121f21): (a) for branch targets, reconcile_current_review_head can prune against a user-picked base; compare with ReviewTarget::Branch.base_ref when set. (b) reparent-chat step 14 passes only because the Manager row is an Item row. (c) native_filter_tests copies the logic it checks; no tests for the capped rule settling on the next frame, branch-target prune and stamp, or the Layout cards beyond previews. (d) text_block takes the first matching block and ignores the anchor's prefix and suffix. (e) moving diagonally from Move under to its pop-up closes it (no safe triangle). The MAST_PREVIEW_ITEM_TAB preview cannot show the Living-docs fade at 700 px.
- T13 review nits (dae84c61): the Help cards row still says "N pages' cards" (appearance.rs ~2617); the two Guided rail explainers say much the same thing; stacked strip columns keep their right border (help_card_parts.rs ~186); the dropped directive-card sentence is not listed in IMPLEMENTATION; the guided-explainers flow's restore check is weak; on macOS the open key in the running popover hints and the palette explainer reads "Enter" rather than ↩.
- FU-B review nits (f96dd28a): hovered_row is not cleared when a row unmounts (the Overview has reconcile_hovered_row); the View menu's radio and toggle checks look the same (add checked/radio roles); hover actions are mouse-only (the row menu covers them by keyboard); no tests for a request switch releasing the old watch, a side pane and origin tail on the same chat, hover Pin/Archive clicks, or Compact open_chat_beside; the peer-pane cache test injects the sub frame with set_prepared_subagent_snapshot rather than through the pump.
- FU-C review nits (6587ce09): add "uiStyle" to the retired keys in deserialize_unknown_settings (settings.rs ~997; harmless today because load drops it); stale docs still name the style: docs/internal/gallery.md ~15 ("style" state), theme-system.md ~78-83 (uiStyle combination), design-panel.md ~4-5 and ~20 ("selected Style", "Reset style"); labels naming a removed style: appearance.rs ~1814 "Recommended for Default" (make it "Recommended"), design_panel.rs ~334 "Design · Default" and ~549 "Style: Default"; dead code: walkthrough.rs ~369 note_height is never read, walkthrough_note_more_visible() is always true, the identity pass-throughs review_text_action, walkthrough_progress, walkthrough_note_more and walkthrough_review_action, and gallery stories.rs ~241-298 loops over a one-element [layout] with a stale style_index name; the components sheet is still as wide as the old style grid. Pre-existing (since T1): the child-table status glyph in details_chats.rs ~202 lost its status colour (outline_item_indicator).

## After D-70 is approved

**D-70 was approved by David on 2026-12-03 at 14:41, so the hold is lifted.** At dispatch, T3 and T4 had not landed yet. So each worker below creates its branch from origin/work/mast-ui-overhaul at 7dfc9b0b7, then first merges its predecessor's reviewed branch:
- T4b merges origin/work/uio-t4-r4 (head b8d7b182d, R4 stripe and ring).
- T5 merges origin/work/uio-t3-layouts (head 519e9bc30, approved).
When the Manager lands those branches, the merge is already in, so it lands cleanly. If the predecessor's head moves, merge the new head before you hand in.

### T4b · Right-pane fill and panel fills (R3; item b4f5b14c, or a new child item)

**Base:** origin/work/mast-ui-overhaul at 7dfc9b0b7 plus a merge of origin/work/uio-t4-r4. **Branch:** `work/uio-t4b-pane-fill`. **Item:** 1eef841d, "Right-pane fill and panel fills (R3, D-70)". Worker started 2026-12-03. **Reviewer:** Sonnet high.

> You are a worker on the Mast UI overhaul (project 4faa6e21, REQ R3, directive D-70).
> 1. Create a worktree from origin/work/mast-ui-overhaul on the new branch work/uio-t4b-pane-fill, then `git merge origin/work/uio-t4-r4`. Call bind_chat_worktree, read docs/plans/ui-overhaul/WORKER-RULES.md and follow it exactly.
> 2. Read docs/design/overhaul/README.md §Colour rules and the `D-70` block at the end of `_shared/overhaul.css`.
> 3. **Panel fills.**
>    - The sidebar grey (`Theme.surface`/glass) stays only on the Overview rail.
>    - In Minimal and Guided, the right pane gets its own fill, `--pane`: the accent mixed 8% into the page background (10% in dark). That covers the right pane in shell/right_surfaces.rs, its tab strip in right_tab_strip.rs, the Scheduled definition pane and the Review pane. Add it as a theme colour derived from the accent, so it follows accent changes.
>    - The main window (transcript, pages), settings navigation, the review file list, the artifact contents rail, popover header and footer strips, and the title bar all sit on the page background behind a 1 px border.
>    - Inset fills use the hover tint.
>    - Translucent and frosted windows must keep working: the rail stays glass, everything else is opaque.
> 4. An earlier attempt is on worker 36b2496a's local branch `uio-t4-r3-panels-parked`, at 35ab476 on origin's history. Reuse what fits, but add the pane fill it lacks.
> 5. Verify on the desktop: clippy (no new diagnostics in touched files), nextest for mast-ui and mast-theme, and light and dark previews of chat, details, walkthrough, scheduled and artifact in Minimal and Guided. Publish them.
> 6. Update IMPLEMENTATION.md §Colour rules and add a changelog fragment. Report to de48a21f with the branch, full SHA, base, tests and counts, and the preview links.

### T5 · Compact without a right pane: the pane as main window plus a bottom dock (R7, R8; item a1dd3558)

**Base:** origin/work/mast-ui-overhaul at 7dfc9b0b7 plus a merge of origin/work/uio-t3-layouts. **Branch:** `work/uio-t5-compact-dock`. **Reviewer:** Sonnet high.

> You are a worker on the Mast UI overhaul (project 4faa6e21, item a1dd3558, REQs R7 and R8, directive D-70).
> 1. Create a worktree from origin/work/mast-ui-overhaul on the new branch work/uio-t5-compact-dock, then `git merge origin/work/uio-t3-layouts`. Call bind_chat_worktree, read docs/plans/ui-overhaul/WORKER-RULES.md and follow it exactly.
> 2. Read the D-70 rule in docs/design/overhaul/README.md, the Compact views of pages 01, 03, 07, 08 and 10 (open the HTML with `#light,Compact`), and the D-70 CSS block at the end of `_shared/overhaul.css`.
> 3. **R7 · Compact has no right pane and no icon rail.**
>    - Opening any right-pane surface (Item, Team, Changes, a file or artifact tab, the Scheduled definition, the Review pane) makes it the main window, using the existing right-pane tab strip as its header, with a Close (esc) control.
>    - The page's own content shrinks to a dock along the bottom, 188 px by default. On chat pages that's the chat: dock header, last turn, composer. On Scheduled it's the task table; on Review, the diff. On the work item page, the chat you came from docks if there is one.
>    - ⌘J expands the dock to full height and collapses it again. esc or Close shuts the pane and returns the full window. With no pane open, the page is as today.
>    - The dock keeps the composer usable: typing and sending work while docked.
>    - Minimal and Guided are unchanged, and keep their right pane.
>    - `StyleBehavior` gets a flag for this behaviour instead of a `layout == Compact` check, per the component_lint ratchet. The existing `walkthrough_rail` and `reveal` flags have no readers; reuse or remove them.
> 4. **R8 · Compact status bar.** Along the bottom: running, needs you, the active build, branch and quota, as in the mockups. `StyleBehavior.status_bar` exists with no readers; wire it up. Add a unit test for the status-bar model.
> 5. Tests: unit tests for the pane/dock state machine (open, close, expand, switch tab, navigate away), and a ui-driver scenario `compact-dock` that opens the Item tab in Compact, types in the docked composer, presses ⌘J and esc. Run it on the desktop and publish the storyboard.
> 6. Verify: clippy (no new diagnostics in touched files), nextest for mast-ui and mast-ui-driver, and light and dark previews of chat with the Item tab open, details, scheduled and walkthrough in Compact. Publish them.
> 7. Update IMPLEMENTATION.md §Workspace and add a changelog fragment. Report to de48a21f with the branch, full SHA, base, tests and counts, and the evidence links.
- **T3 review nit:** remove the inline `let compact = true;` at crates/ui/src/work_outline/outline_view.rs:2660 (left over from the removed Compact rows toggle).

## Page tickets T6–T11 and T12b

**Dispatch** after T3 and T4 (R4) land on the feature branch. If either hasn't landed yet, merge its reviewed branch first, as T4b and T5 do. Every page ticket uses the template below, with its own fields filled in from its section. **Reviewer:** Sonnet high (T12b: Sonnet high, plus Opus medium if it changes proto or engine).

### Template prompt

> You are a worker on the Mast UI overhaul (project 4faa6e21, item <ITEM>, REQs <REQS>).
> 1. Create a worktree from origin/work/mast-ui-overhaul on the new branch <BRANCH>, merging any branch listed under "Merge first". Call bind_chat_worktree, read docs/plans/ui-overhaul/WORKER-RULES.md and follow it exactly: no Cargo on the laptop, the D-73 slots a/b/c, pushes to origin only, no agent attribution.
> 2. The design is <PAGES> in docs/design/overhaul/. Open each page in a browser, then switch layouts with keys 1–3 and the theme with d, or use the hash `#light,Compact`. Read its `.note`, its Minimal, Compact and Guided notes, and README.md (the layout and colour rules, D-68/D-72 stripe, and D-70 pane). The PLAN.md rows for <REQS> are the acceptance criteria.
> 3. Build the page in the app to match the mockup's structure, labels, order and per-layout differences. Read layout differences through `StyleBehavior` flags (status_words, labels, hints, help_cards, and the new ones from T3 and T5), never through `layout == X` checks outside components/, per the component_lint ratchet. Use existing components; add a component only when two or more places need it. Data the mockup shows but the engine doesn't have: don't fake it. Leave a clear empty state and list each gap in your report.
> 4. Guided help cards and explainer text belong to T13. Only put in the help-card slot with a TODO title where the mockup draws one.
> 5. Tests: unit tests for any new view models; the existing tests pass; add a ui-driver scenario for each interactive change named in your section and publish its storyboard.
> 6. Verify on the desktop: clippy with no new diagnostics in touched files, nextest for mast-ui (and other touched crates), and light and dark previews of <SCREENS> in Minimal, Compact and Guided. Add a preview screen if one is missing. Publish the sheets, then compare each with its mockup and fix the differences.
> 7. Update the IMPLEMENTATION.md sections for your REQs and add a changelog fragment. Report to de48a21f with the branch, full SHA, base, tests and counts, evidence links, deviations and data gaps.

### T6 · Workspace, Overview rail, status surfaces (item c796de53; R9, R10, R19)
- Branch `work/uio-t6-workspace`. Pages: 01-workspace, 02-outline (except Move under, already done in T2), 10-status.
- Code: shell.rs, shell/main_content.rs, transcript.rs, components/conversation_parts.rs, composer*.rs, overview/*, shell/sidebar_*.rs, work_outline/outline_view.rs, components/outline_parts/rows.rs, shell/command_palette.rs, running_chats.rs, shell/running_ui.rs, build_watch.rs, menu_bar*.rs.
- In the mockup: folded tool rows (one line each with a count or duration, click to expand), the top bar's crumb, status and branch chip, the composer bar (model, effort, context, Auto/Ask), row anatomy and hover actions per layout, view options, the palette groups (Actions, Chats, Items & artifacts) and footer legend, and the running-chats popover with the Builds block first.
- Screens: chat, overview-column, builds (add palette and popover screens if missing).
- Interactive: fold and unfold a tool row; palette search and ⌘↩.
- Don't touch: right-pane and Compact dock geometry (T5), the pane fill (T4b), the stripe (T4).

### T7 · Work item page and Needs you (item 5da49068; R12, R13)
- Branch `work/uio-t7-item-needs-you`. Pages: 03-item-page, 04-needs-you.
- Code: work_outline/details_panel.rs and details_*.rs, shell/work_item_tab_ui.rs, work_outline/required_actions_view.rs, required_actions.rs, shell/required_actions_ui.rs, chat_item_ui.rs.
- In the mockup: header facts as chips, Work open and Context/Project closed with summary chips, tables in place of card lists, the glance rail, and the Needs-you cards grouped by consequence with every kind answerable in place (the edges are T4's) and the origin chat tail beside them.
- Screens: details, needs-you.
- Interactive: answer an ask in place; open a closed section.
- **Addendum, card height cap (David, 2026-12-03; R13).** Put the cap in the shared card component so every place a Needs-you card renders gets it: the Needs you page (required_actions_view.rs / required_actions_ui.rs), the open asks in the Item pane (chat_item_ui.rs), and any popover or menu-bar version.
  - Max height 340 px (232 px in Compact), taken from the layout tokens, not hard-coded per call site.
  - The header (kind, title, origin) and the action row (Approve/Decline/…) never scroll away; only the body between them scrolls, with its own scroll handle.
  - A command or other long monospace text shows 4 lines (3 in Compact) with a fade and `Show all · N lines`; opened, it shows in full and the body scrolls inside the card; `Show less` collapses it.
  - Mockup: 04-needs-you, "Card height cap" panel below the window, in all three layouts.
  - Tests: a unit test for the cap per layout; the needs-you preview carries a long-command approval; a ui-flow step expands it and checks the actions are still on screen.

### T8 · Dialogs (item 9471d3bf; R14)
- Branch `work/uio-t8-dialogs`. Page: 05-dialogs.
- Code: shell/start_chat_ui.rs, start_chat_prefill.rs, shell/create_item_ui.rs, shell/hand_off_ui.rs, hand_off_directives.rs, popover.rs `dialog_card`.
- In the mockup: Start Chat with the four launch choices on one line each, New item with title, parent and status first, and Hand off with the directive strip (Accept all on by default) and the workers before the summary.
- Screens: hand-off-directives, plus start-chat and new-item screens (add them).
- Interactive: keyboard path title → Enter in New item.

### T9 · Settings, Scheduled, Review, Artifacts (item b5fe05f8; R15–R18)
- Branch `work/uio-t9-tool-pages`. Pages: 06-settings (Token usage and Accounts; Appearance is T3's), 07-scheduled, 08-review, 09-artifacts.
- Code: settings/token_usage*, settings/accounts.rs, quota_caps.rs, scheduled_tasks.rs, components/scheduled_task_parts.rs, changes/*, shell/review_ui.rs, pr_page/, artifacts/*.
- In the mockup: the Token usage ledger with a cost column and KPIs (6 Guided / 4 Minimal), Accounts with hard cap, freeze cap and reservations, the Scheduled task table with the 24-hour strip, the Review viewed state, threads and the walkthrough, and the Artifacts plan with questions in place, the contents rail and side-by-side options.
- Compact pane and dock behaviour is T5's; build only the panes' contents.
- Screens: token-usage, settings-accounts, walkthrough, artifact, plus a scheduled screen (add it).
- Splitting: if the diff passes ~2500 lines, split it into T9a (settings and scheduled) and T9b (review and artifacts) and tell me.

### T10 · Directive routes, Hand-off contents card, Open diff (item 876f132b; R20)
- Branch `work/uio-t10-directives`. Page: 11-directives-swarm-docs, first section.
- Code: work_outline/directive_card.rs, directive_diff.rs, details_directives.rs, shell/hand_off_directives.rs, the Needs-you bell, menu_bar*.rs.
- In the mockup: the card (New/Changed/Dropped groups, per-row buttons, inline Edit, Which holds?, footer) and the six routes:
  - the bell's FYI count separate from blocking;
  - the header and Manager top-bar chip;
  - the Compact status bar and menu bar count (the status bar is T5's; expose the count it needs);
  - the hand-off strip (T8);
  - the per-project confirm/lapse notice;
  - the item's Directives entry.
- Screens: needs-you-directives, hand-off-directives.
- Interactive: accept one row; open the diff.
- **R13 cap applies (2026-12-03):** the directive card renders through RequiredActionsList (Needs You page, item Needs You list, details requests), so after T7 lands it moves into T7's capped card. The title and chips go in the pinned header, and Accept all, Accept mine, Open diff and Review later in the pinned action row. Its first flow run showed a 727 px card with Open diff off-screen; the -400 scroll workaround (bc9253443) is reverted, and a view test checks 340/232 px with Open diff visible.

### T11 · Swarm and the verification matrix (item d873acfa; R21, R22)
- Branch `work/uio-t11-swarm-matrix`. Page: 11-directives-swarm-docs, Swarm section.
- Code: work_outline/details_swarm.rs (`MatrixRow`), plus the engine's spec_orchestrator and spec_world for what data exists.
- In the mockup: the Active Leads table (digest and burn per hour have no data source yet: show an empty state and report it), quota per provider window with a projection, the Guided S0–S7 strip, and the matrix table with All/Gaps/Blocked/Docs owed filters, a progress bar, and a gap row that expands with its actions.
- Screens: details-swarm.
- Interactive: filter to Gaps; expand a gap row.

### T12b · Living-docs ledger UI (item 3cc3c8f3; R23 phase B)
- Branch `work/uio-t12b-living-docs-ui`. Page: 11-directives-swarm-docs, Living docs section.
- Data: the RPC surface from T12a, documented in IMPLEMENTATION.md §Living docs. Also fix the T12a docs nit there: drift is checked at the last landed commit, not the Space folder HEAD.
- In the mockup: the ledger table with filters, the detail pane (owed updates with Update… and Dismiss, drift findings with Go, the Exempt form, watch paths and linked REQs with Add, history, Unregister), Check drift now, and the Guided Register form.
- Screens: add a living-docs screen.
- Interactive: dismiss an owed update; exempt a commit.
- **T4b deviations, to T9:** no Scheduled definition pane fill or artifact contents rail yet. Those panes arrive with T9, and T9 must give them `--pane` or the page background per the D-70 rule. Toolbar, walkthrough and artifact roots are transparent.
- **T4b review follow-ups:** remove the dead `details_page_surface` toggle (crates/ui/src/settings/design_panel.rs:411/597/683). Also, the `page_colour=false` override makes resting Sidebar and Outline rows paint `inset_bg`; resting rows should stay unpainted.
- **T4 follow-up:** cache the role accents (lead, coordinator and the others) per theme instead of recomputing them per row per frame. This needs Theme fields that every accent and `with_*` call refreshes.

## Workers (2026-12-03, started by the Masts Manager, reporting through it)

| Ticket | Worker chat | Item | Branch |
|---|---|---|---|
| T4 | 36b2496a | b4f5b14c | work/uio-t4-r4 |
| T4b | d3e1d971 | 1eef841d | work/uio-t4b-pane-fill |
| T5 | 3196d09a | a1dd3558 | work/uio-t5-compact-dock |
| T6 | 4613bb7d | c796de53 | work/uio-t6-workspace |
| T7 | 99285c5f | 5da49068 | work/uio-t7-item-needs-you |
| T9a | 0d7d11c8 | b5fe05f8 | work/uio-t9-tool-pages: Settings token usage and Accounts, the Scheduled table, 24h strip and definition pane, and the Compact Tasks dock. Lands after T5. |
| T9b | 0d7d11c8 (after T9a) | b5fe05f8 | work/uio-t9b-review-artifacts: Review viewed state, threads and walkthrough, the Diff dock, and the Artifacts contents rail and options |
| T12b | 6fad7665 | 3cc3c8f3 | work/uio-t12b-living-docs-ui |
| T8 | f70619af | 9471d3bf | work/uio-t8-dialogs |
| T10 | 427df61f | 876f132b | work/uio-t10-directives |
| T11 | 43a7450b | d873acfa | work/uio-t11-swarm-matrix |

T4, T4b, T5, T9a, T8, T6, T7, T12b and TM (main v0.3.13 with Manager-UI; reviewed CLEAR at 16eb1dc77, delta to 051025702 checked by the UI overhaul Manager; workspace nextest and clippy -D green at cb2585134, one known flake re-run green) are merged (4beac82f9, 970d8bb70, 7800a849b, 652e03eeb, 68159dc66, 097b5bd93, 5b95f8e62, 228ab637c, cb2585134). T11 is merged at d87105e60 (delta review e93be8df CLEAR; workspace clippy -D green; workspace nextest green apart from the timing flake workspace_files::symbols checkout_index_budget_and_no_changes, which passes on re-run). T9b is merged at 9565d901a (reviewed CLEAR by 96990dec; workspace nextest 10328/10328 and clippy -D green). T10 is merged at a8edc6de8 (cap rework reviewed CLEAR at dd90da4f8, add-on test checked by the UI overhaul Manager; workspace clippy -D green; workspace nextest green apart from the engine work_outline_launch flake, which passes alone at the same commit). T11 is reviewed CLEAR at 7e15549df and lands last. Merge order (from 2026-12-04, one worker and one reviewer at a time): T7, T12b, TM (main v0.3.13 / Manager-UI merge, in chat 43a7450b), T10 (cap rework), T9b (d5c0279e9, unreviewed; chat 0d7d11c8), T11, the follow-up batch, T13, then T14, a final merge of the latest main (it was at 0.3.14 b99b391a9 on 2026-12-04), and the release.

Main v0.3.30 (f090c1be3) is merged at f535c421a (one conflict, crates/proto/src/workspace.rs capabilities: LIVING_DOCS_LEDGER_V1 and BRIEFING_V1 both kept). FU-A (follow-up batch A, work/uio-fu-a-nits 1d575a267) is merged at 83fa9ee3d: reviewed by 68121f21 (CHANGES: Living-docs fade fill on the Item tab, fixed in 63a70ab33 with a unit test; delta checked by the UI overhaul Manager); workspace nextest 10535/10535 and clippy -D green at 83fa9ee3d (uio-int-nextest-b-190436, uio-int-clippy-a-191853). Known issue: ui-flow reparent-chat fails from step 18 because, with default settings, live Leads and Managers fold into Item rows whose menu has no Move under; this predates the overhaul and is Bugs item 3e3f255a. T13 (Guided explainers, work/uio-t13-explainers) is merged at 3262326cd: reviewed by dae84c61 (CHANGES: platform shortcut text and the running popover height; delta CLEAR at 51e97c0ca; the scroll-body rework c9822b732 and the merge resolution checked by the UI overhaul Manager); workspace clippy -D green (uio-int-clippy-a-201852); workspace nextest 10542/10543 (uio-int-nextest-e-200109), the one failure being the known timing flake workspace_files::symbols checkout_index_budget_and_no_changes, which passes on re-run at the same commit. FU-B (follow-up batch B: T6b rail and composer extras, multi-turn origin tail; work/uio-fu-b-t6b) is merged at dcbe6b768: reviewed by f96dd28a (CHANGES: sub-watched docs shared the main transcript caches; fixed with separate sub maps, delta CLEAR at eb80520a4; the origin-watch release on panel close 0b8c612e0 and the merge resolutions checked by the UI overhaul Manager); workspace clippy -D green (uio-int-clippy-a-204631); workspace nextest 10551/10552 (uio-int-nextest-a-203511), the one failure being the engine flake quota_probes archiving_a_chat_drops_its_holds (friction 4ae691dd), which passes on re-run at the same commit.

Main v0.3.32 (e32c82035) is merged at bcdf14707 (clean merge, no conflicts); workspace nextest 10584/10584 (uio-int-nextest-e-003031) and clippy -D green (uio-int-clippy-e-092613). Release clippy of mast-ui without the snapshot feature fails on this base and on main (pin_mast_manager_digest and open_change_list are dead code); FU-D carries the cfg-gate fix.

FU-C (T1b: single-variant `UiStyleId` plumbing removed; work/uio-fu-c-t1b) is merged at 5f6220af2 (fast-forward): reviewed CLEAR by 6587ce09 at 0aa49f990; the merge of the feature head bf777d45b is clean and leaves the reviewed diff unchanged; workspace nextest 10581/10581 (uio-int-nextest-d-124012) and clippy -D green (uio-int-clippy-d-150210).
- **Engine data gaps found by the page tickets:**
  - token usage needs per-model prices (`GetPricingStatus`) and a per-model usage split, so T9a can show a cost column;
  - tool calls have no recorded durations (T6);
  - there is no file index for the palette (T6);
  - Lead digests and burn per hour (T11).
- **T6b** — done in FU-B 0b8c612e0 (item 3 not done by decision: the dock reuses the full composer, and the mockup's split effort/context/Auto-Ask chips are deliberately not followed because the combined chip was a user request) (no new chat while new UIO chats are paused; continue in T6's chat 4613bb7d after T6 lands, or join the follow-up batch). Brief from T6 (241b84d21):
  1. Rail hover open, pin and archive on chat and item rows: work_outline/outline_view.rs render_row and components/outline_parts/rows.rs, gated on secondary_surfaces, with the D-68 stripe only.
  2. Flat View options menu per mockup 02-outline: shell/spaces/sidebar_view_menu.rs. "Pinned always visible" has no setting yet.
  3. Composer effort, context and Auto/Ask controls on top of T5's dock.
  4. A distinct ⌘↩ / ⌘-click on a chat (palette, running popover, rail): open it in the right pane in Minimal and Guided (D-70), and as the main window with the dock in Compact. In T6, ⌘↩ = ↩, because the Shell's Overview is in_sidebar and open_chat_panel opens the chat route.
  5. Reword the Guided legend "open in right pane" (true only for items and artifacts until item 4 lands).
  Each needs a ui-flow plus previews in all 3 layouts.
