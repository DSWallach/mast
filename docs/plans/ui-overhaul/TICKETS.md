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
- **T1b · single-variant `UiStyleId` plumbing (D-69):** remove the now one-variant `UiStyleId` and its plumbing (about 130 references in 27 files, plus the style field in the settings and style-overrides schema, keeping a safe load of old files) and the unused `_` parameters T1 left. This must wait until T3 and T4 have merged, because they edit the same files. Reviewer: Sonnet high.
- **T1 Swift check:** the iOS changes in T1 haven't been built (there is no Swift on Linux). They need a build and a simulator check on a Mac before the PR to main.
- **T2 nits:** hover reopens the pop-up after Esc or ←; the placeholder says "items and chats"; `MoveUnder::has_choice` is unused; the pop-up keeps keyboard focus while other rows are hovered.
- **T12a docs (fold into T12 phase B):** the `CheckLivingDocDriftParams` doc in crates/proto/src/project_document_inventory.rs and the "Check drift now" bullet in IMPLEMENTATION.md still say Space-folder HEAD. Correct both to the last landed commit.
- **After D-70 sign-off:** redraw the Appearance Layout card previews (crates/ui/src/components/settings_parts.rs). They still draw a right pane in every layout. T3 only fixed the Compact card text.
- **T2 review nit:** in crates/ui-driver/scenarios/reparent-chat.yaml step 7 (line 22), add `not_visible` for the row the filter hides.
- **T1 review nit:** add a test that the bridge's `/appearance` route now returns 404.

## After D-70 is approved

**D-70 was approved by David on 2026-12-03 at 14:41, so the hold is lifted.** At dispatch, T3 and T4 had not landed yet. So each worker below creates its branch from origin/work/mast-ui-overhaul at 7dfc9b0b7, then first merges its predecessor's reviewed branch:
- T4b merges origin/work/uio-t4-r4 (head b8d7b182d, R4 stripe and ring).
- T5 merges origin/work/uio-t3-layouts (head 519e9bc30, approved).
When the Manager lands those branches, the merge is already in, so it lands cleanly. If the predecessor's head moves, merge the new head before you hand in.

### T4b · Right-pane fill and panel fills (R3; item b4f5b14c, or a new child item)

**Base:** origin/work/mast-ui-overhaul at 7dfc9b0b7 plus a merge of origin/work/uio-t4-r4. **Branch:** `work/uio-t4b-pane-fill`. **Item:** a new child item, "Right-pane fill and panel fills (R3, D-70)". **Reviewer:** Sonnet high.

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
