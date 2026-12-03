# Mast UI overhaul: implementation record (living document)

This document describes how the shipped UI implements the overhaul mockups in this folder. Every ticket that lands on `work/mast-ui-overhaul` updates the section it touches. Each entry records what is built, where it lives (crate, file and the main types), how each layout differs, and any deviation from the mockup with its reason. The REQ ids refer to `docs/plans/ui-overhaul/PLAN.md`.

Owner: Mast-UI-Overhaul (item 4faa6e21). Watch paths: `crates/ui/src/**`, `crates/theme/src/**`, `docs/design/overhaul/**`.

## Styles (R1)
Built (ticket T1, directives D-62 and D-63). Mast has one visual style, the default Mast style, plus the three layouts Minimal, Compact and Guided. The Industrial and Horizon styles and their themes are gone.

What changed, and where:
- `crates/ui/src/ui_style.rs`: `UiStyleId` has the single variant `Default`. Its deserializer maps every saved value (`industrial`, `horizon`, `area`, anything unknown) to `Default`. `UiStyle::INDUSTRIAL`, `UiStyle::HORIZON`, `ConversationVariant`, `ControlVariant`, `SurfaceModel`, `StatusIndicator` and `FontPreference` are deleted, along with the `surface`, `controls`, `conversation`, `status_indicator` and `font_preference` fields of `UiStyle`. Only Industrial or Horizon used them, so the default style needed no replacement.
- `crates/ui/src/components/*` (`mod.rs`, `shell_parts.rs`, `settings_parts.rs`, `conversation_parts.rs`, `changes_parts.rs`, `browser_parts.rs`, `outline_parts*`, `linear_parts.rs`), `popover.rs`, `surface_chrome.rs`, `status_style.rs`, `context_usage.rs`, `composer.rs`, `pickers.rs`: every `is_horizon` and `is_industrial` branch is removed, along with the helpers (`segmented_key`, `icon_key`, `confirm_key`, `active_key_dot`, `grille`, `conversation_menu_*`, `settings_style_preview`). Where a function only existed to adapt Industrial or Horizon, it is deleted: the Horizon composer with harness tabs, the Horizon sidebar row and wordmark, the artifact footer and revision buttons, the rounded outline nesting, and Theme's `IndustrialColors`. Wrappers with many callers (for example `conversation_user_bubble`, `review_text_action`) stay as pass-throughs with default behaviour. The default style renders exactly as before.
- `crates/theme/src/builtins.rs`: the `horizon` and `industrial` theme families are removed (32 variants in 20 families). `canonical_variant_id` in `crates/theme/src/lib.rs` maps `industrial-*`, `horizon-*` and `area-*` to `mast-light` or `mast-dark`, so a saved selection falls back to the Mast theme of the same appearance.
- Appearance page (`crates/ui/src/settings/appearance.rs`): the Style row, the "Use {style} colours" action and its meta line are removed. The Layout row stays.
- Settings migration: `UiSettings::load` keeps loading old `uiStyle` values (`industrial`, `horizon`, `area`) silently as the default style and keeps any layout. `style_overrides::Overrides::parse` skips `industrial`, `horizon` and `area` entries without a warning.
- Tooling: `scripts/ui-preview.sh` no longer takes `--styles` (nor `MAST_PREVIEW_STYLES` or a `styles` request field). `component_lint_baseline.txt` is lowered to 410, 208, 0, 1 (the style count was 3). The macOS style/theme matrix snapshot test and the gallery's Horizon outline story are removed.

Layouts: no layout differs from before. Compact and Guided still resolve through `UiStyle::resolve(UiStyleId::Default, layout)`.

Deviations: `UiStyleId` stays as a one-variant enum rather than being deleted, so `UiSettings.ui_style`, the engine and ui-driver call sites and the on-disk `uiStyle` key keep working. The iOS app (`apps/ios`) has its own Horizon and Industrial themes; it is a separate client and was not changed.

## Layouts (R2, R6)
Built (ticket T3). The three layouts share one design language and put every function in the same place; they differ in row height, type size and how much the app explains.

Tokens (`crates/ui/src/ui_style.rs`, presets `UiStyle::MINIMAL`, `COMPACT` (renamed from `DENSE`) and `GUIDED`; `UiStyle::resolve(UiStyleId::Default, layout)` copies them onto the style):

| Token | Minimal | Compact | Guided |
|---|---|---|---|
| Row height (`sidebar_row_compact_h`; list rows are 28 + `outline_row_delta`) | 30 | 24 | 32 |
| Type scale (`type_scale`) | 1.0 | 12/13 (12 px base) | 1.0 |
| Control size (`control_size`) | 28 | 24 | 30 |
| Rail width (`rail_width`) | your width | 232 (`COMPACT_RAIL_WIDTH`) | your width |

There is no separate density control: the layout is the density. Compact keeps its own rail width in `UiSettings.compact_sidebar_width` (default 232), so dragging the rail in Compact does not change the Minimal and Guided width (`UiSettings::rail_width`, `set_rail_width`, `reset_rail_width`; used by `shell.rs`, `shell/pane_geometry.rs` and the two spaces menus).

Behaviour (`StyleBehavior`). These components read the flags:
- `status_words` (Guided): `components::status_indicator`, outline status cells (`components/outline_parts.rs`).
- `labels` (`LabelMode::All` in Guided, `IconOnly` otherwise): `components::icon_button`, `changes_parts.rs` review actions, `outline_parts.rs` row actions, `required_instructions.rs`, the shell header and sidebar buttons in `shell_parts.rs`.
- `hints` (`HintMode::Inline` in Guided): `components::conversation_send_hint` (key hint), `changes_parts.rs` walkthrough hints, the `shell_parts.rs` shortcuts footer, and `components::section_header` help text.
- `help_cards` (Guided): `components::help_card` (`components/help_card_parts.rs`) and `changes_parts.rs` walkthrough guidance.
- `full_breadcrumbs` (new, Guided): `components::breadcrumb_depth`, read by the chat header breadcrumb (`shell/chat_item_ui.rs`). Minimal and Compact show the last two path segments.
- `single_summary_chip` (new, Minimal): `components::visible_summary_chips`, read by `detail_section_keyed` (`components/outline_parts/sections.rs`), so a closed section shows one summary chip.

Help cards: one component, `components::help_card(page, title, body, theme, cx)`. It renders only when the layout has help cards and the page id isn't in `UiSettings.dismissed_help_cards`. "Dismiss" calls `ui_style::dismiss_help_card` (saved immediately); Settings → Appearance → Layout → "Show help cards again" calls `ui_style::show_help_cards_again`. Pages with a card: Appearance (`appearance`), review walkthrough (`review-walkthrough`), Overview sidebar (`sidebar`), item details (`item-details`), work outline (`outline`), project Swarm section (`swarm`). Selectors: `help-card-<page>`, `dismiss-help-<page>`.

Sidebar density: the layout is the only density control. The sidebar View menu's "Compact rows" toggle and `UiSettings.sidebar_compact` are removed; Overview sidebar rows are always one line at the layout's row height (search results keep their two-line rows). An older settings file's `sidebarCompact` value loads silently, is ignored and isn't written back (`removed_sidebar_compact_setting_loads_silently_and_is_dropped`).

Not in this ticket: the Compact status bar and right-pane drawer (T5). `StyleBehavior.status_bar`, `outline_columns`, `walkthrough_rail` and `reveal` still have no readers.

Deviations:
- Guided type is no longer 1/16 larger, and its controls are 30 px rather than 34, matching the mockup's 13 px base and 30 px controls.
- Compact applies both the 12/13 type scale and the existing −1 px component adjustment.
- The mockup brings help cards back after a layout switch. Here dismissals persist until "Show help cards again".
- The default Minimal and Guided rail width stays 360 px (the mockup draws 300).

## Colour rules (R3, R4)
R4 built on `work/uio-t4-r4`; R3 built on `work/uio-t4b-pane-fill` (D-70 approved 2026-12-03). The role and status rules apply in Minimal, Compact and Guided alike.

**Panel fills (R3, D-70).** Three backgrounds, all from `crate::theme::Theme`:
- `rail_bg` (the sidebar grey `--shell`, glass when the window is translucent or frosted) is the Overview rail of chats and work items only. The floating Overview rail keeps the grey, opaque.
- `pane_bg` (`--pane`) is the right pane's own fill in Minimal and Guided: the accent mixed 8% into the page background in sRGB (10% in dark), computed from the current accent (`pane_tint`), so it follows accent changes, and always opaque. It paints the pane frame (`components::shell_parts::right_panel_frame`, via `panel_bg`), the Files column (`shell/files_panel.rs`), the Item tab (`WorkItemDetails::panel_surface`) and the tab strip's edge fades (`shell/right_tab_strip.rs`). Surfaces hosted in the pane (Review and its walkthrough, artifacts, files, browser chrome, side chats) no longer paint a fill of their own, and `surface_chrome::toolbar` strips take their host's fill, so they sit on the tint in the pane and on the page background in the main window or a pop-out. The layout switch is `StyleBehavior::pane_fill` (on in Minimal and Guided, off in Compact), so no `layout == Compact` check is needed: in Compact `pane_bg` is the page background until T5 replaces the right pane with the dock.
- `page_bg` (`--bg`, always opaque) is everything else: the main window (`main_panel`, transcript, pages, chat header), settings navigation (with a 1 px right border), the review file list (`changes_file_list`), the Needs-you panel, the chat-type page, pop-outs and the Linear panel. The title bar is a transparent overlay, so it shows the page or pane beneath it.
- Inset fills (user bubbles, answer inputs, callouts, code blocks, menu cards) use `inset_bg`, the hover tint (`--inset`), instead of the sidebar grey.

Translucent and frosted windows: only the rail is glass; `page_bg` and `pane_bg` are opaque in every surface preference (theme tests `only_the_rail_wears_the_sidebar_grey_and_glass` and `the_right_pane_wears_an_accent_tint_in_minimal_and_guided_only`).

R3 deviations and gaps: the app has no Scheduled definition pane and no artifact contents rail yet (the Scheduled page swaps its list for the editor in place, and artifacts have no table of contents); T9 builds them, and they should use `pane_bg` and `page_bg` behind a border respectively. Popover header and footer strips already sit on the popover card. The Appearance Layout card previews (`components/settings_parts.rs`) still draw a right pane in every layout; that redraw is the batched follow-up.

**Role stripe (D-68).**
- Every chat and work-item row in the Overview rail carries a 3 px stripe (`components::outline_role_stripe`, painted in `work_outline/outline_view.rs`) in its role colour from `Theme::role_stripe`: Manager cyan, Space Manager pink, Coordinator green, Lead blue, and a worker or plain row the app accent. A work item takes the colour of the role that runs it (`OutlineModel::row_role`; Manager wins when an item has several). Project headers, the Unassociated group, scheduled tasks and placeholders get no stripe.
- D-72: the stripe is indented with the row, right of its tree guide and just left of its content: 3 px wide, 2 px radius, starting 4 px before the content and inset 4 px top and bottom (Compact: 5 px before, inset 3 px), from `components::outline_role_stripe_geometry`. Selection and hover fills stay full width. The app's tree indent is 8 + 14 px per level in every layout, so the stripe x is 4 + 14 px per level (Compact 3 + 14 px), not the mockups' 2 + 16 px (Compact 1 + 12 px); the 14 px tree step is final in every layout (confirmed by the UI overhaul Manager), so the mockups' 16 / 12 px steps and Compact's 6 px padding are not followed. `colour_rules_lint` pins the x at depth 0, 1 and 2 per layout.
- Colours come from `mast_theme::RoleColour` (light and dark tokens from the mockups, `--lead` included, defined in `crates/theme` only). On the Mast palette they are used exactly; on other palettes a token that would sit too close in hue to the accent, pinned accent or status colours falls back to a clear ANSI colour.
- Role colours must sit at least `ROLE_HUE_APART` = 0.06 of hue (about 22°) from each other (`Theme::role_hue_clear`), lowered from 0.08 so the D-68 Lead blue is used as drawn: it sits 0.079 from Manager cyan in light and 0.070 in dark, and at 0.08 Lead fell back to an ANSI purple. No other Mast role pair is affected; the next closest is Manager and Coordinator, at 0.141 light and 0.128 dark. On other palettes, a role or ANSI fallback colour 0.06 to 0.08 from another role is now accepted where it was skipped before; the gaps to the pinned accent (0.06, Manager 0.12) and to danger and warning (0.05, Manager 0.08) are unchanged.
- `StandingRoleKind::Assistant` (the Space root's assistant) takes the Space Manager colour (confirmed by the UI overhaul Manager). The Coordinator colour is defined, but no row uses it until the roles-a2 Coordinator role data lands.
- Beyond the stripe, role colours stay on the role row (the Manager wash in `outline_view.rs` and the label in `outline_view/quiet_tree.rs`).

**Status colours.**
- Queued and Building render as a hollow accent ring (`status_style::in_flight_ring`, colour `in_flight_color` = accent): on sidebar chat rows (delivery and build queue, label in accent) and on Builds panel rows (`build_watch`, `PanelRow::in_flight`).
- Needs-you card edges: a 3 px left edge from `status_style::needs_you_edge`: warning for Ask and Choose, accent for Approve and Review, success for Handoff, faint for Notice. Request rows and the directive review card use it; these edges never use role colours.
- Pinned rows keep `pinned_accent` (unchanged).

**Enforcement.** `crates/ui/src/colour_rules_lint.rs` counts role-colour calls and `outline_role_stripe` per file against an allowlist with a reason for each entry, so a new use outside chat and work-item rows fails.

**Deviations.** The stripe is on the Overview rail rows only; the flat session list and command palette rows have none. Role colours are recomputed per row on each frame (a few hue comparisons each); caching them per theme is a follow-up.

## Settings (R5, R15)
Appearance page built (ticket T3, R5) in `crates/ui/src/settings/appearance.rs`. Order: help card, Theme (mode cards, theme and library rows), Accent, Fonts, Layout, Overview, Background effect, Status light, Panels. There is no Style row.

- Layout: three cards from `components::settings_layout_card` (`components/settings_parts.rs`, selector `layout-card-<layout>`), each with a small preview (rail, main and right pane) and the mockup's one-line description (`settings_layout_description`). Under the cards, a "Help cards" row reports how many are dismissed and has "Show help cards again" (`show-help-cards-again`).
- Layout card previews still draw a right pane for every layout, including Compact. They will be redrawn once David signs off the D-70 panel mockups (8be5aee84). The Compact description already drops the status bar and drawer.
- Status light: the Live app icon toggle (`appearance-live-app-icon-toggle`), the same `live_app_icon` setting as on the Notifications page.
- Settings: `UiSettings.dismissed_help_cards` (list of page ids) and `UiSettings.compact_sidebar_width` (new, default 232) round-trip with the rest of the settings file.

Deviations: the mockup puts Layout first; the ticket order (Theme, Accent, Fonts, Layout, Overview, Status light) is used. The mockup's per-state status light toggles don't exist in the app, so the section holds the single Live app icon toggle. Background effect and Panels hold existing rows the mockup doesn't place.

## Workspace (R7–R9)
Not started.

## Overview (R10, R11)
Not started. The row menu is in `work_outline/context_menu.rs` and `shell/work_outline_menu_ui.rs`.

**R11 (T2) Move under… submenu: built.** The row menu shows one `Move under…` line (id `move-under`, chevron) in place of one line per target. Hovering it, clicking it, or `→` / `↩` on it opens a pop-up beside the menu (`render_move_under` in `shell/work_outline_menu_ui.rs`, hung off the row with `popover::nested_menu`, which flips left or right and snaps to the window). The target model, with grouping, filter and the cursor that skips disabled rows, is `work_outline/move_under.rs`. Targets come from `Shell::reparent_targets` (`shell/hand_off_ui.rs`) with the same eligibility as before; the only change is that the present parent is now listed greyed with a `current` tag instead of being left out. The line is shown only when at least one other target exists. Targets are grouped under `Space › project` headers. The pop-up has a filter box (typing filters, `↑`/`↓` move, `↩` moves the chat, `←` or `esc` closes the pop-up and `esc` again the menu) and scrolls past 320 px. It uses the popover card on the page surface behind a border, with no role colour, so it reads the same in both themes. Layouts: Minimal and Compact show the filter and the list only; Guided (the `help_cards` behaviour) adds the one-line key help under the list, as in the mockup. Only the Outline row menu (`work_outline_menu_rows`, which also serves the sidebar and Compact chat rows) offers Move under; no other menu builds a `ReparentChat` entry, so there is nothing else to convert. Clicking the filter box keeps the keyboard on the menu card, which feeds the filter. Deviations: the filter box always shows (the mockup shows it only past eight targets) so the keys behave the same at every list length, and the mockup's "Project root" line is not drawn because detaching has its own menu entry. Moving the pointer from the line to another menu row does not close the pop-up; `esc`, `←` or a click elsewhere does.

## Item page (R12)
Not started.

## Needs you (R13)
Not started.

## Dialogs (R14)
Not started.

## Scheduled (R16)
Not started.

## Review (R17)
Not started.

## Artifacts (R18)
Not started.

## Status (R19)
Not started.

## Directives (R20)
Not started.

## Swarm (R21, R22)
Built (ticket T11, `work/uio-t11-swarm-matrix`). The project item's Swarm section (`work_outline/details_swarm.rs` models, `details_swarm_view.rs` rendering, parts in `components/swarm_parts.rs`) has a main column (Active Leads, Verification matrix) and a side column (Quota, Living docs and, in Guided, the control loop). Selector `details-swarm`.

Layouts, through three new `StyleBehavior` flags (the same flags and doc text as the T7 and T9 branches, so the merges are identical):
- `side_column` (Minimal, Guided): Quota and Living docs sit right of the tables; Compact stacks them below.
- `secondary_columns` (Minimal, Guided): the matrix Commands and Docs columns, and the Leads blockers chip. Compact drops them and their Blocked and Docs owed filter chips, and shows the first 8 matching requirements (`COMPACT_MATRIX_ROWS`, `matrix_page`) with "Show all N" (`swarm-show-all`). A Blocked or Docs owed filter chosen in another layout falls back to All in Compact (`MatrixFilter::effective`) rather than filtering by a chip that isn't shown.
- `detail_columns` (Guided): the Leads Digest column, the matrix "pinned plan · N requirements" line, quota projections and the control loop.
- `labels == All` (Guided): state chips carry their reason ("Gap · Q-1", "docs/mcp.md · drifted"), the quota block is titled "Quota and token burn" (else "Quota") and the matrix column reads "Acceptance commands" (else "Acceptance").

**Active Leads** (`lead_rows`, selector `swarm-leads`, rows `swarm-lead-<index>`): Lead chats under the project with their status dot, title, item, workers (working / waiting / total from the chats in the Lead's subtree), last update and an "Open" button that opens the Lead chat. Guided adds a Digest column (the Lead's digest, else the first line of its item summary, else "No digest yet").

**Verification matrix** (`matrix_rows`, `req_rows`, selector `swarm-matrix`): read from the pinned plan artifact and joined with `GetLivingDocs`. One row per REQ: id, text, ticket chips, commands, docs, state. States (`ReqState`): Traced, Docs owed, Blocked (a ticket blocked on an open question), Gap (a linked doc drifted, or the REQ maps to no ticket, command or doc, or a ticket isn't in the plan), and Not read (`DocsNotRead`). Each row has exactly one state, in the order Gap, Blocked, Not read, Docs owed, Traced, and the header chips, the bar and the filter chips all count by that state, so their counts agree (a gap that is also blocked counts under Gaps only). Gap rows get a warning wash. While the Living Docs read is loading or has failed, no row is Traced or Docs owed: rows that would be read "Not read", the header and section summary add "N not read" / "docs not read", a note under the header (`swarm-docs-not-read`, `docs_not_read_note`) says doc freshness is being read or is unavailable and that doc status is not read, and the row detail lists docs as "(status not read)" rather than "(not a Living Doc)". The rows are resolved once per matrix or docs change (`SwarmState::refresh_reqs`), not on every render. Above the table: the summary chips, the progress bar (`swarm-req-bar`, one segment per state, tooltip with the counts), filter chips All / Gaps / Blocked / Docs owed with counts (`swarm-filter-<all|gaps|blocked|docs-owed>`) and "Open plan" (`swarm-open-plan`). Clicking a row (`swarm-req-<REQ id>`) toggles its detail (`swarm-req-detail-<REQ id>`): why, tickets with titles and state, commands, docs with status, and "Open plan" plus one "Answer Q-n" per open question (both open the plan). Expansion works in every layout, since Compact needs it to reach the dropped columns.

**Quota** (`QuotaRow`, `fullest_quota`, `quota_note`): one meter per provider window with used %, window length and reset time; Guided adds the projected use at reset. **Living docs** (`DocFreshness`): fresh / owed / drifted counts and the docs that need attention. **Control loop** (Guided): the S0–S7 spec stages, drawn neutral.

Help card page `swarm`. The section header summary is "N Leads · X / Y REQ traced · K gaps" (`swarm_summary`).

Tests: `details_swarm_tests.rs` (models, filters and their counts against the header, the Compact limit and Show all, the not-read state while the docs load or fail, empty lines); ui-driver preset `swarm-matrix` (`crates/ui-driver/src/world.rs`, seeded by `seed_swarm_matrix` in `materialize.rs`: a project with a Lead, a pinned plan of four REQs and Living Docs rows that are fresh, drifted and owed) and scenario `crates/ui-driver/scenarios/swarm-matrix.yaml` (filter to Gaps, expand a gap row).

Data gaps (drawn as notes or left out, not invented):
- Lead digests and burn per Lead per hour: no source; `SwarmState.digests` stays empty and no burn column is shown.
- REQ to Lead mapping: the plan has none, so the matrix has no Lead column.
- Spec loop stage per project: no source, so the control loop has no current stage.
- Command run results and ticket landing: not in the plan or any RPC, so the best state is "Traced" (not the mockup's "Verified") and the detail says no run results reach the app yet.
- "Run spec audit" and "Export": no backing action; omitted. The mockup's "max 4" Leads chip has no source and is omitted.
- `Plan::validate` rejects REQs without tickets, commands or docs and unknown tickets, so in real data a Gap comes only from a drifted Living Doc; the other Gap reasons are defensive.

## Living docs (R23)
Phase A (data and RPCs) is done on `work/uio-t12a-living-docs-data`. Phase B (the ledger UI) is not started. Today the only UI is the freshness rows in Swarm and `details_documentation.rs`. A peer that advertises capability `living-docs-ledger-v1` (`crates/proto/src/workspace.rs`) offers all of the surface below. Wire types are in `crates/proto/src/project_document_inventory.rs`.

- **Read:** `GetLivingDocs {projectId, spaceId?}` returns `GetLivingDocsReply`:
  - `rows`: `LivingDocRow` (path or artifact, class, owner item, linked REQs, watch globs, verified commit and hash, owed updates)
  - `details`: one `LivingDocDetail` per row, in the same order:
    - `status` (`fresh`, `owed`, `drifted` or `pendingReview`) and a one-line `reason`
    - `since {commit, deltaKey, at}`
    - `findings [{kind, symbol, line}]`
    - `exemptions [{commit, reason}]`
    - `history [{at, kind, status, commit, text}]`, at most 50 per row
  - `staleReqIds` (only with `spaceId`)
  - `driftCheckedCommit`

  Each owed update (`DocDeltaRef`) carries its `summary`, and a directive retirement also carries the doc `line` where the stale wording starts. Engine code: `living_docs/read.rs`, with the history in `living_docs/history.rs`.
- **Register, Unregister, edit links and watch paths:** `RegisterLivingDoc {spaceId, projectId, op: register|unregister, docId, ownerScopeItemId, linkedReqIds?, watchGlobs, removeWatchGlobs, operationId}`.
  - `linkedReqIds: []` clears the links.
  - A glob added by a built-in seed rule cannot be removed.
- **Exempt a commit:** `ExemptLivingDocCommit {spaceId, projectId, docId, commit, reason}` returns `{docId, commit, applies, releasedLand}`.
  - A short id is resolved in the Space repository. A full id is also accepted for a commit that repository does not have.
  - `applies: false` means the commit already landed, so the exemption does not clear existing debt.
- **Check drift now:** `CheckLivingDocDrift {spaceId, projectId}` returns `{commit, changes [{docId, from, to}]}`. It checks the commit checked out in the Space folder.
- **Dismiss:** `DismissOwedUpdate`. This is unchanged and only applies to owed updates that have a key.
- **Update in a chat:** `CreateChatForWorkItem` with the row's owner item. The owed update's summary goes in the first prompt.

All of these RPCs are forwardable with `targetDeviceId` to the device that hosts the project's ledger. Engine code: `crates/engine/src/rpc/living_docs.rs`.

## Guided help (R24)
Not started. The mockup text is in each page's `.exp` blocks and `.learn` strip.
