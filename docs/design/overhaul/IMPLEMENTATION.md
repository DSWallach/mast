# Mast UI overhaul: implementation record (living document)

This document describes how the shipped UI implements the overhaul mockups in this folder. Every ticket that lands on `work/mast-ui-overhaul` updates the section it touches. Each entry records what is built, where it lives (crate, file and the main types), how each layout differs, and any deviation from the mockup with its reason. The REQ ids refer to `docs/plans/ui-overhaul/PLAN.md`.

Owner: Mast-UI-Overhaul (item 4faa6e21). Watch paths: `crates/ui/src/**`, `crates/theme/src/**`, `docs/design/overhaul/**`.

## Styles (R1)
Built (ticket T1, directives D-62 and D-63). Mast has one visual style, the default Mast style, plus the three layouts Minimal, Compact and Guided. The Industrial and Horizon styles and their themes are gone.

What changed, and where:
- `crates/ui/src/ui_style.rs`: `UiStyleId` is deleted (ticket T1b), along with `UiStyle.id`, `UiStyle::of`, `set_style` and `recommended_themes`. The `UiStyleState` global holds only the `UiLayout`; `init_with_layout`, `set_layout` and `set_layout_in_memory` replace the style-taking functions. `UiStyle::INDUSTRIAL`, `UiStyle::HORIZON`, `ConversationVariant`, `ControlVariant`, `SurfaceModel`, `StatusIndicator` and `FontPreference` are deleted, along with the `surface`, `controls`, `conversation`, `status_indicator` and `font_preference` fields of `UiStyle`. Only Industrial or Horizon used them, so the default style needed no replacement.
- `crates/ui/src/components/*` (`mod.rs`, `shell_parts.rs`, `settings_parts.rs`, `conversation_parts.rs`, `changes_parts.rs`, `browser_parts.rs`, `outline_parts*`, `linear_parts.rs`), `popover.rs`, `surface_chrome.rs`, `status_style.rs`, `context_usage.rs`, `composer.rs`, `pickers.rs`: every `is_horizon` and `is_industrial` branch is removed, along with the helpers (`segmented_key`, `icon_key`, `confirm_key`, `active_key_dot`, `grille`, `conversation_menu_*`, `settings_style_preview`). Where a function only existed to adapt Industrial or Horizon, it is deleted: the Horizon composer with harness tabs, the Horizon sidebar row and wordmark, the artifact footer and revision buttons, the rounded outline nesting, and Theme's `IndustrialColors`. Wrappers with many callers (for example `conversation_user_bubble`, `review_text_action`) stay as pass-throughs with default behaviour. The default style renders exactly as before.
- `crates/theme/src/builtins.rs`: the `horizon` and `industrial` theme families are removed (32 variants in 20 families). `canonical_variant_id` in `crates/theme/src/lib.rs` maps `industrial-*`, `horizon-*` and `area-*` to `mast-light` or `mast-dark`, so a saved selection falls back to the Mast theme of the same appearance.
- Appearance page (`crates/ui/src/settings/appearance.rs`): the Style row, the "Use {style} colours" action and its meta line are removed. The Layout row stays.
- Settings migration: `UiSettings` no longer has a `ui_style` field and saving no longer writes `uiStyle`. `UiSettings::load` removes any old `uiStyle` value (`minimal`, `dense`, `guided`, `industrial`, `horizon`, `area`, anything unknown, or a non-string) and uses it only to pick a layout when the file has no `uiLayout` (`dense` gives Compact, `guided` gives Guided, everything else Minimal). `style_overrides::Overrides` reads the `default` entry (`style_overrides::STYLE_KEY`) and skips `industrial`, `horizon` and `area` entries without a warning.
- Tooling: `scripts/ui-preview.sh` no longer takes `--styles` (nor `MAST_PREVIEW_STYLES` or a `styles` request field). `component_lint_baseline.txt` is lowered to 410, 208, 0, 1 (the style count was 3). The macOS style/theme matrix snapshot test and the gallery's Horizon outline story are removed.

Layouts: no layout differs from before. Each layout resolves through `UiStyle::resolve(layout)`.

Deviations: T1 kept `UiStyleId` as a one-variant enum; T1b deleted it and its plumbing, including the gallery's style chip and the preview harness's style axis (preview labels now read `{layout} · {theme}`). The iOS app (`apps/ios`) has its own Horizon and Industrial themes; it is a separate client and was not changed.

## Layouts (R2, R6)
Built (ticket T3). The three layouts share one design language and put every function in the same place; they differ in row height, type size and how much the app explains.

Tokens (`crates/ui/src/ui_style.rs`, presets `UiStyle::MINIMAL`, `COMPACT` (renamed from `DENSE`) and `GUIDED`; `UiStyle::resolve(layout)` returns the preset):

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
- `side_column` (Minimal and Guided): the item page side column, the Needs you origin column, the Swarm Quota and Living docs column and the Token usage side cards; Compact also starts the item page Models section closed.
- `help_cards` (Guided): `components::help_card` (`components/help_card_parts.rs`) and `changes_parts.rs` walkthrough guidance.
- `full_breadcrumbs` (new, Guided): `components::breadcrumb_depth`, read by the chat header breadcrumb (`shell/chat_item_ui.rs`). Minimal and Compact show the last two path segments.
- `single_summary_chip` (new, Minimal): `components::visible_summary_chips`, read by `detail_section_keyed` (`components/outline_parts/sections.rs`), so a closed section shows one summary chip.
- `secondary_columns` (new, T9; Minimal and Guided, the mockups' `.mg`): tables and KPI rows keep their secondary columns. Readers: the Scheduled table's Agent and Run/Open columns, its Paused filter and the next-24-hours strip (`scheduled_tasks/table.rs`); the Token usage Share column (`settings/token_usage/ledger.rs`).
- `detail_columns` (new, T9; Guided only, the mockups' `.g`): detail columns and fields. Readers: the Scheduled Work item column, `interactive` tag and device note; the Token usage trend bar, the fifth and sixth KPIs and the filter row labels; six account windows instead of four (`settings/accounts/windows.rs`).

Help cards: one component, `components::help_card(page, title, body, theme, cx)`. It renders only when the layout has help cards and the page id isn't in `UiSettings.dismissed_help_cards`. "Dismiss" calls `ui_style::dismiss_help_card` (saved immediately); Settings → Appearance → Layout → "Show help cards again" calls `ui_style::show_help_cards_again`. Pages with a card: Appearance (`appearance`), review walkthrough (`review-walkthrough`), Overview sidebar (`sidebar`), item details (`item-details`), work outline (`outline`), project Swarm section (`swarm`). Selectors: `help-card-<page>`, `dismiss-help-<page>`.

Sidebar density: the layout is the only density control. The sidebar View menu's "Compact rows" toggle and `UiSettings.sidebar_compact` are removed; Overview sidebar rows are always one line at the layout's row height (search results keep their two-line rows). An older settings file's `sidebarCompact` value loads silently, is ignored and isn't written back (`removed_sidebar_compact_setting_loads_silently_and_is_dropped`).

Not in this ticket: the Compact status bar and right-pane drawer (T5, see Workspace). `StyleBehavior.outline_columns` still has no readers.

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

R3 deviations and gaps: the app has no Scheduled definition pane and no artifact contents rail yet (the Scheduled page swaps its list for the editor in place, and artifacts have no table of contents); T9 builds them, and they should use `pane_bg` and `page_bg` behind a border respectively. Popover header and footer strips already sit on the popover card. The Appearance Layout card previews (`components/settings_parts.rs`) follow D-70: Minimal and Guided draw a tinted right pane, Compact the bottom dock.

**Role stripe (D-68).**
- Chat and work-item rows in the Overview rail carry a 3 px stripe (`components::outline_role_stripe`, painted in `work_outline/outline_view.rs`) in the colour Manager-UI's `role_accent::row_paint` gives the row: `Theme::role_strip` of its `RowRole` (`OutlineRow::row_role`: the role row's own, the role folded into a combined item, else the launch role of the Chat it opens). Manager cyan, Space Manager pink, Coordinator green, Lead the Manager hue at 60% (cyan), Reviewer and Verifier their role colours. A pinned Chat with no visible role takes the pinned accent. Any other eligible row (a Worker, or no role) keeps D-68's stripe: the theme accent, or the Worker colour when it is on (Settings → Appearance → Role colours, off by default); this fallback is `role_accent::plain_row_stripe`. Decided: plain rows always show the stripe (D-68, confirmed by David on 2026-12-04). The stripe stays on selected and multi-selected rows. Eligibility is its own gate (`OutlineRow::stripe_eligible`), separate from labels and badges: project headers (unless a live role holder is combined with them, as the Manager on its project), the Unassociated group, notices, scheduled tasks, placeholders, vacant role slots and dangling chats get no stripe. A Space row carries the Space Manager's stripe only when a live Space Manager is combined with it, and the Space Manager's own row only when it is live (`SpaceManagerRow::is_live`); the single-Space entry's card edge follows the same rule. Selector: `outline-role-stripe-<key>`, with a child `outline-rail-<role>` (or `-pinned`) for flows.
- D-72: the stripe is indented with the row, right of its tree guide and just left of its content: 3 px wide, 2 px radius, starting 4 px before the content and inset 4 px top and bottom (Compact: 5 px before, inset 3 px), from `components::outline_role_stripe_geometry`. Selection and hover fills stay full width. The app's tree indent is 8 + 14 px per level in every layout, so the stripe x is 4 + 14 px per level (Compact 3 + 14 px), not the mockups' 2 + 16 px (Compact 1 + 12 px); the 14 px tree step is final in every layout (confirmed by the UI overhaul Manager), so the mockups' 16 / 12 px steps and Compact's 6 px padding are not followed. `colour_rules_lint` pins the x at depth 0, 1 and 2 per layout.
- Colours come from Manager-UI's model in `crates/ui/src/theme.rs` (`RoleColorKey`, `RoleColors`, `OutlineColor` and the cached `RoleAccents`), configurable per role in Settings → Appearance → Role colours. The overhaul's parallel hex path (`mast_theme::RoleColour`, `Theme::role_stripe`, `lead_accent`, `role_colour`) was removed in the v0.3.13 merge.
- `StandingRoleKind::Assistant` (the Space root's assistant) takes the Space Manager colour (confirmed by the UI overhaul Manager). The Coordinator colour is defined, but no row uses it until the roles-a2 Coordinator role data lands.
- Beyond the stripe, role colours stay on the role row (the Manager wash in `outline_view.rs` and the label in `outline_view/quiet_tree.rs`).

**Status colours.**
- Queued and Building render as a hollow accent ring (`status_style::in_flight_ring`, colour `in_flight_color` = accent): on sidebar chat rows (delivery and build queue, label in accent) and on Builds panel rows (`build_watch`, `PanelRow::in_flight`).
- Needs-you card edges: a 3 px left edge from `status_style::needs_you_edge`: warning for Ask and Choose, accent for Approve and Review, success for Handoff, faint for Notice. Request rows and the directive review card use it; these edges never use role colours.
- Pinned rows keep `pinned_accent` (unchanged).

**Enforcement.** `crates/ui/src/colour_rules_lint.rs` counts role-colour calls (`role_strip`, `manager_accent`, `coordinator_accent`, `role_border`), `outline_role_stripe` and the flush card edge `role_accent_strip` per file against allowlists with a reason for each entry. Outline rows take only the indented stripe; the card edge stays on role cards, briefings and the settings preview; a new role-colour use anywhere fails until it is listed.

**Deviations.** The stripe is on the Overview rail rows only; the flat session list and command palette rows have none. Role colours are cached per palette by Manager-UI's `RoleAccentCache`.

## Settings (R5, R15)
Appearance page built (ticket T3, R5) in `crates/ui/src/settings/appearance.rs`. Order: help card, Theme (mode cards, theme and library rows), Accent, Role colours (Manager-UI), Fonts, Layout, Overview, Background effect, Status light, Panels. There is no Style row.

- Layout: three cards from `components::settings_layout_card` (`components/settings_parts.rs`, selector `layout-card-<layout>`), each with a small preview (rail, main and right pane) and the mockup's one-line description (`settings_layout_description`). Under the cards, a "Help cards" row reports how many are dismissed and has "Show help cards again" (`show-help-cards-again`).
- Layout card previews follow D-70: Minimal and Guided draw the right pane in its own fill, Compact draws the page content docked at the bottom. The Compact description drops the status bar and drawer.
- Status light: the Live app icon toggle (`appearance-live-app-icon-toggle`), the same `live_app_icon` setting as on the Notifications page.
- Settings: `UiSettings.dismissed_help_cards` (list of page ids) and `UiSettings.compact_sidebar_width` (new, default 232) round-trip with the rest of the settings file.

Token usage and Accounts built (ticket T9a, R15):
- Token usage (`settings/token_usage.rs`, `settings/token_usage/ledger.rs`): a KPI row (Total tokens, Cache read share, Output, Runs; Guided adds Failed or partial and Findings), then on Overview an activity ledger (`usage-ledger`, rows `usage-activity-<n>`: Activity, Runs, Tokens, Share in Minimal and Guided, a trend bar in Guided) beside a side column (By role, top three Efficiency findings). Compact puts the side column under the ledger. Filter rows lose their labels outside Guided. All six existing tabs stay, so every view is reachable in every layout (D-63).
- Accounts (`settings/accounts.rs`, `settings/accounts/windows.rs`): under the subtitle, a strip of the active accounts' usage windows (`accounts-windows`): percent used, reset and the cap that applies (hard cap, or freeze cap once past it). Four tiles, six in Guided; more windows than fit end in a `+N` tile (`accounts-windows-more`). A Guided help card (`accounts`) explains the windows and caps (text in `guided_help::ACCOUNTS_CARD`, R24). Caps, overrides and headroom stay in the Quota caps section below.
- Shared parts: `components/table_parts.rs` (data table, header, row, cells, state dot, chip, KPI tile and row, segmented control, page top bar, pane section header). `CELL_GAP` is the cell gap and row padding, so a page can work out which columns fit.

Data gaps (shown as `—` or left out, not faked): no per-group cost, output or cache figures, so no Cost column or Estimated cost KPI (the engine keeps a price list but sends the UI only its status through `GetPricingStatus`, not per-model prices, and the snapshot has no per-model split to price; engine gap) and no per-activity Agent type, Output or Trend columns; no By model or By token type breakdown; no Headroom KPI on Token usage; no Export CSV; Accounts has no "Used by N chats" count, no reservation list or Release reservation action, and no credit fallback order editor.

Deviations: the mockup puts Layout first; the ticket order (Theme, Accent, Fonts, Layout, Overview, Status light) is used. The mockup's per-state status light toggles don't exist in the app, so the section holds the single Live app icon toggle. Background effect and Panels hold existing rows the mockup doesn't place.

## Workspace (R7–R9)
Compact pane dock (ticket T5, R7, D-70). `StyleBehavior.pane_dock` (Compact only) replaces the unread `walkthrough_rail` flag. With it set, Compact has no right pane: opening any right-pane surface on a chat (Item, Team, Changes, a file or artifact tab, Review) makes the pane the main window, and the chat docks below it. The pane's tab strip stays in the titlebar band and carries Close (esc) instead of the expand toggle. The dock has a 28 px header with the `▴ Chat ⌘J` control and the chat title, then the transcript and composer, so typing and sending work while docked.
- State machine: `crates/ui/src/pane_dock.rs` (`PaneDock`, `DockEvent`, `DockLayout`). It holds only whether ⌘J expanded the dock. Opening or closing a pane, switching tab, navigating to another chat or route, and switching layout all collapse it again. The shell applies these from `set_surfaces_open` and from `sync_pane_dock`, which runs once a frame and compares the layout's `pane_dock` flag, the route, the chat and the active tab (`pane_dock::change_event`).
- Shell: `dock_layout`, `pane_takeover`, `dock_owns_keys`, `toggle_dock_expand` and `close_docked_pane` in `shell.rs`. The docked layout reuses the takeover width (`pane_takeover` stands in for `right_pane_expanded` in `right_target`, the frame, the resize handle and the bounce), and the root render stacks the pane over the dock in the centre column. The conversation keeps the column's full width, with no rail and no chat header metadata.
- Keys: ⌘J (the Toggle terminal binding) expands and collapses the dock only while a Compact pane is open; otherwise it still toggles the terminal (`shell/action_bindings.rs`). esc closes the pane before "esc stops the agent" is considered, so a second esc still interrupts (`shell/key_routing.rs`). Overlays keep esc first.
- Components: `components/dock_parts.rs` (`dock_header`, `dock_expand_control`, `pane_close`, `key_cap`). Selectors: `pane-dock`, `dock-header`, `dock-expand`, `pane-close`.
- Dock height: `pane_dock::docked_height`, computed rather than fixed. It is the 28 px header + an 8 px top inset + 3 transcript lines at the layout's line height (`transcript::USER_LINE_HEIGHT` × `type_scale`, 20.3 px in Compact) + the composer stack as measured that frame (`bottom_stack`: the pill, its status line and the Worktree/branch row, about 110 px when empty). That is about 207 px in Compact. Why: the mockup's dock is header + last turn + composer, and the 188 px figure left almost no transcript once the composer took its share. Three lines show the end of the last turn. A taller draft grows the dock instead of squeezing the transcript out, and the dock never exceeds the column. David judges the result in the D-54 screenshot review.
- Minimal and Guided are unchanged: their `pane_dock` is false, so `DockLayout` is always `Full`.

Status bar (R8). `StyleBehavior.status_bar` (Compact) shows a 24 px bar along the window's bottom edge, under the sidebar and the content. Left to right it shows running chats, needs you, the active build, then (right-aligned) the selected chat's branch and quota.
- Model: `crates/ui/src/status_bar.rs` (`StatusBar::new(StatusBarInput)`).
  - Running is the running popover's active count.
  - Needs you is `required_actions::needs_you_count` (unresolved requests plus pending proposals, the Overview's count), with chats waiting on input as its native inputs.
  - The build is the first building job, else the first queued one, plus "quiet window" when the desktop is in one.
  - Quota is the Default-login account with the fullest window (managed accounts only when there is none), warning at the provider's hard cap or 90%.
- Inputs: gathered by `shell/status_bar_ui.rs`, which caches the bar and rebuilds it only when its inputs change: the shell's state fingerprint, each outline snapshot, the usage revision, the branch, or the clock's second. Element: `dock_parts::status_bar` (selector `status-bar`).
- It replaces the sidebar footer (01-workspace Compact note). With `status_bar` set, the sidebar drops its footer row, and Settings (a gear, `status-bar-settings`) and the account menu (`user-menu`) sit at the bar's right end, so both keep a route (D-63). Minimal and Guided keep the footer. Tests: `shell/sidebar_settings_tests.rs`. The mockup's usage pill (a titlebar quota meter) and build chip have no in-window counterpart in the app: usage lives in the OS menu bar and builds in the running popover, so there is nothing else to remove.

`reveal` keeps its readers (`reveal_on_hover` in comment, history, changes and conversation parts), so it stays.

Not in this ticket: the Scheduled definition and Review panes (T9). The Scheduled page has no definition pane yet, and full-width Review is its own route, so their docks (`▴ Tasks`, `▴ Diff`) aren't wired. Review opened as a right-pane tab on a chat docks the chat like any other surface.

**R9 (T6) Folded tool rows: built in part.** A turn's tools still fold behind the group line ("Ran 1 command · edited 1 file"). Unfolded, each tool is one line, and now ends with its count from `tool_count_label` (`transcript/tool_detail.rs`): `N lines` of output (`4.1k lines` past 1000, counting truncated lines) or `+A −D` for an edit, patch or diff stat. A click on the line unfolds or folds its output, as before. Each line has the driver selector `tool-row-{part_id}`; the `tool-row-fold` scenario covers unfolding and folding. Data gap: the engine records no per-tool duration, so no row shows one and thoughts show no count. Top bar (T6): the chat header keeps its breadcrumb and branch chip and now shows the status (`render_header_status` in `shell/chat_item_ui.rs`, selector `chat-header-status`): the dot, the word in Guided (`status_words`) or as a tooltip otherwise, and how long the turn has run (`header_status`). Idle chats show none. T6b (FU-B, `work/uio-fu-b-t6b`): rail rows in Minimal and Guided (`secondary_surfaces`) show hover actions after the row body (`work_outline/outline_view/hover_actions.rs`, parts `components::outline_hover_actions` / `outline_hover_action`, selectors `outline-hover-{open,pin,archive}-{key}`). Open shows an item's page or opens a chat in the right pane; Pin pins or unpins the row's chat; Archive opens an item's Archive dialog or archives a plain chat row. Compact keeps these in the row menu. The D-68 stripe is unchanged. View options (`shell/spaces/sidebar_view_menu.rs`, trigger `sidebar-view-options`) is one flat menu, with no submenus: Harness mark, Branch, Pull request, Project label, then "Sort search results" (Last updated, Created), then Pinned always visible and Show Scheduled (`SidebarViewRow`, rows `sidebar-view-row-{slug}`). It stays open while toggling. Compact drops Project label and Show Scheduled, which its rail does not draw. Composer: the dock reuses the full page composer, so its model chip (model plus effort and context as one chip) and Ask/Auto chip match the rest of the app. The mockup's split effort and context dropdowns and its Auto|Ask segment are deliberately not followed: the combined chip was a user request (`pickers.rs`).

## Overview (R10, R11)
**R10 (T6) Running popover: built in part.** `render_running_overlay` (`shell/running_ui.rs`) now draws the headline, then the Builds block, then restart and interruption notices, then a `Chats` group header (only when Builds is shown) and the chat list. Compact (`secondary_surfaces` off) drops the finished builds ("Recent") and keeps the live queue; Minimal and Guided keep both. The log tail stays on demand in every layout, so the Show log button never does nothing. The `builds` preview shows it. The outline row anatomy is otherwise unchanged in T6. The row menu is in `work_outline/context_menu.rs` and `shell/work_outline_menu_ui.rs`.

**R11 (T2) Move under… submenu: built.** The row menu shows one `Move under…` line (id `move-under`, chevron) in place of one line per target. Hovering it, clicking it, or `→` / `↩` on it opens a pop-up beside the menu (`render_move_under` in `shell/work_outline_menu_ui.rs`, hung off the row with `popover::nested_menu`, which flips left or right and snaps to the window). The target model, with grouping, filter and the cursor that skips disabled rows, is `work_outline/move_under.rs`. Targets come from `Shell::reparent_targets` (`shell/hand_off_ui.rs`) with the same eligibility as before; the only change is that the present parent is now listed greyed with a `current` tag instead of being left out. The line is shown only when at least one other target exists. Targets are grouped under `Space › project` headers. The pop-up has a filter box (typing filters, `↑`/`↓` move, `↩` moves the chat, `←` or `esc` closes the pop-up and `esc` again the menu) and scrolls past 320 px. It uses the popover card on the page surface behind a border, with no role colour, so it reads the same in both themes. Layouts: Minimal and Compact show the filter and the list only; Guided (the `help_cards` behaviour) adds the one-line key help under the list, as in the mockup. Only the Outline row menu (`work_outline_menu_rows`, which also serves the sidebar and Compact chat rows) offers Move under; no other menu builds a `ReparentChat` entry, so there is nothing else to convert. Clicking the filter box keeps the keyboard on the menu card, which feeds the filter. Deviations: the filter box always shows (the mockup shows it only past eight targets) so the keys behave the same at every list length, and the mockup's "Project root" line is not drawn because detaching has its own menu entry. Moving the pointer from the line to another menu row does not close the pop-up; `esc`, `←` or a click elsewhere does.

## Item page (R12)
Built (ticket T7). The page is `work_outline/details_panel.rs`; its parts are in `components/outline_parts/item_page.rs` (tables, fact chips, the side column, glance cards, key hints) and its data in `work_outline/item_page_model.rs` (chat rows, chat counts, child rows, the project, its Manager, Reports to, the item branch; unit tested).
- Header (`details_header.rs`): status segments, then fact chips: Manager (`work-item-manager-chip`, opens the Manager chat; "Manager · title" in Guided), branch, needs-you (`work-item-needs-you-chip`, a bare count in Minimal), working (`work-item-working-chip`), waiting, archived, project, created by. Guided (`full_breadcrumbs`) adds the path line "ancestors › title · item id".
- Chats (`details_chats.rs`): a table (`work-item-chats-table`) of the item's own chats then its descendants' live chats, newest first. Columns: status dot, Chat, Item (only with the side column and when descendant rows exist), Model, Branch, Updated, and actions (Open in Guided; Disassociate on own chats). The summary is "N chats · W working · K need you" (`section_summaries::chats_summary`).
- Items: a table (`work-item-items-table`) with Item, Status, Lead (Guided), Chats, Needs you, Updated.
- Side column (`StyleBehavior.side_column`, new: Minimal and Guided on, Compact off; drawn only in the full-page Item tab, `panel_surface`, not in the Overview's docked details): "At a glance" (`work-item-glance`: Status, Manager, Reports to in Guided, Branch), "Activity" (`work-item-activity`: the four latest chat activities), and in Guided "Keys" (`work-item-keys`, bound commands only, from `hints::hint_keys`).
- Sections open by Work first. Without the side column (Compact) Models starts closed (`section_state::is_open_in_layout`).
- Deviations: the Manager chip is neutral, not violet, because role colours are kept to Overview rail rows (D-68). The full status control stays in every layout. Disassociate stays on own chat rows. The `j`/`k` and `r` hints are not shown because they have no bindings.
- Data gaps (shown as empty or left out, not faked): chat tokens (no Tokens column), behind/ahead of main, quota and 7-day spend (a note on the glance card), an item activity feed (chat activity is used instead), the Coordination chip and the version target.

## Needs you (R13)
Built (ticket T7). The list is `work_outline/required_actions_view.rs`; groups and filters are in `work_outline/required_actions.rs`.
- Group headings read "Blocking a worker", "Ready for you" and "Notices" (`NeedsGroup::heading`); selectors stay on `NeedsGroup::label`.
- A filter strip (`needs-you-filters`, chips `needs-you-filter-{label}`) with counts: All, Asks, Choices, Approvals, Ready to merge, Reviews, Notices (`NeedsFilter::ALL`). Compact keeps the four that block a worker (`NeedsFilter::COMPACT`). Pending native questions count under All and Asks; proposals show under All only. Guided adds the "1–9 pick an option" hint and a kind label on each open card.
- Origin column (global list, `side_column`, list at least 760 px wide; the Overview passes its width with `set_panel_width`): card `needs-you-origin` with Waiting, Item, Model and Branch for the selected request, the origin chat's last three turns (FU-B: `work_outline/origin_tail.rs`, `origin_tail`, `needs-you-origin-tail`, turns `needs-you-origin-turn-{n}`). These are read from a watch on the origin chat's doc (`watch_subagent_doc`, refcounted with `acquire_subagent_doc`), held while that request is selected and cached per request, so they do not depend on the selected chat. Until the watch replays, `Chat.last_message_preview` stands in. Guided labels it "Last turns" or "Last message", and shows "The chat has no messages yet." when there are none, and buttons `needs-you-origin-open-chat` and `needs-you-origin-open-item`. Asks are answered in place on the card.
- Card height cap (addendum): cards stop at `StyleTokens::needs_card_max_h`, 340 px (232 px in Compact). The shared parts are in `components/outline_parts/needs_card.rs`: `needs_card_capped`, a pinned `needs_card_head` (kind, title, origin), a scrolling `needs_card_body` with its own `ScrollHandle` per card (`RequiredActionsList::card_scroll`, selectors `required-actions-body-{id}` and `approval-body-{id}`), and a pinned `needs_card_actions` that draws its top rule once the body scrolls. Only bounded content is pinned: the head's title stays clamped to two lines (with Details open the full text shows in the body, `required-actions-full-text-{id}`), and a native question's prompt and options and the resolve form's input sit in the body, with only their button rows pinned. The native approval card is the a11y group "Approval request", so flows can check its buttons with the ui-driver `bounds` `inside` check. Request cards and native command approvals both use them, so the cap covers Needs you, the item pane's open asks and any popover that shows the list. Command text is a `needs_command_block` (monospace, 11.5 px, 11 px in Compact): closed, it shows `needs_card_mono_lines` lines (4, 3 in Compact) under a fade, with `needs_command_toggle` reading "Show all · N lines" / "Show less" (`approval-command-toggle-{id}`). The ui-driver `command` mock (`MAST_MOCK_COMMAND_APPROVAL`) asks a nine-line approval for the `needs-you-command-cap` flow.
- Deviations: the origin column needs 760 px, so narrow panels keep the single list. The approval card keeps its labels "Allow once", "Deny" and "Always allow commands like this…" (the mockup says Approve once, Decline, Create rule…), and cwd, reason and sandbox stay text lines, not chips. The directive review card is its own component and is not capped. "N lines" counts the command's lines; a long single line wraps and scrolls in the body without a toggle.
- Filters: a filter picked in Minimal or Guided that Compact does not offer falls back to All in Compact (`effective_filter`), and a filter that leaves nothing shows `required-actions-filter-empty`.
- Data gaps: request priority numbers (the kind label shows the group instead).

## Dialogs (R14)
Built on `work/uio-t8-dialogs` (T8). Start Chat, New item and Hand off share a dialog kit, `components::dialog_parts`: a card in three bands (header, scrolling body, footer with a rule above), labelled fields, one-line radio options, checkboxes, segmented choices, dropdown buttons, a tinted callout and Guided-only key chips on the footer buttons. Widths follow the mockup: Start Chat 640 px, the others 520 px; Compact 560 and 460 px with tighter padding. All three also shrink to the window.

Layout differences are read from two new `StyleBehavior` flags and `labels`, never from `UiLayout`. The flags match the ones T9 adds, so the merge dedupes them:
- `detail_columns` (the mockups' `.g`, Guided only): hints under fields, provenance wording and footer keys.
- `secondary_columns` (`.mg`, Minimal and Guided): paths, the directive rows on Hand off, and the wide widths.
- `labels` = `All` picks the long labels (`.lbl`); the other layouts use the short ones.

Radios, checkboxes and segments report their on/off state to assistive tech (`aria_toggled`); radio labels truncate rather than overflow in narrow layouts.

**Start Chat.**
- Header: "Start chat in" (or "Start Manager in") with the item as an accent chip, and the parent path on the right (`start-chat-item`), hidden in Compact. With no item path the header reads "Start chat" and drops the chip.
- Help card (Guided): "Start a chat on this item" — the agent and settings come from the item's launch defaults, the item's instructions travel with the prompt, and the chat runs where the user picks below.
- Prompt field, with the instructions toggle under it: "Instructions delivered with it: N" in Guided, "Instructions: N" otherwise. It still expands the effective list.
- Agent field: the existing launcher pickers chip, then the model source line. In Guided the line reads "Launch settings: …"; elsewhere it shows just the source.
- "Where it runs" as one-line radio options: New worktree, each existing checkout (with its branch), and "Space folder, no worktree" (short label "Space folder"). Each shows its path or branch on the right, dropped in Compact. Beside it are the worktree name (for New worktree) and "Runs in" (execution and validation).
- Footer: the account chip on the left, then Cancel (esc) and Start Chat (mod-enter). All existing selectors are kept.
- Preview `start-chat-worktrees` shows the radios with a resolved Space and listed worktrees; `start-chat-prefill` shows the unresolved Space.

**New item.**
- Title first. Then Parent (dropdown, with a Guided hint that names the path) beside Placement (First / Last). Then Status (Pending / Active / Completed; Compact hides Completed unless it is selected) beside Space. Description last ("optional" suffix in Guided).
- The Parent and Space lists open under their own row (`create-item-choices`, a list box whose options are named by their path). The title field shows the focus ring while focused, as the Start chat worktree name does.
- Enter in the title still creates the item, so the keyboard path is title → Enter. Covered by the ui-flow scenario `crates/ui-driver/scenarios/new-item-title-enter.yaml`, which then reopens New item and finds the new item in the Parent list.

**Hand off.**
- Header: "Hand off", a neutral chip naming the source (item + role, such as "API Manager", or the chat title), and a `ctx N%` tag. The tag shows only when the source is the selected chat, and turns warning at 80% or more.
- Body:
  - Directive callout: counts and Open diff.
  - The directive rows, in Minimal and Guided only.
  - "Accept all waiting rows" (" before handing off" in Guided), on by default.
  - Workers ("Workers that move with it" in Guided): one row each, with a status dot, the status spelled out after the title in every layout, and an open-requests tag.
  - Then "Summary for the successor" and "Archive this chat".
- Footer: "Successor:" with the model pickers, then Cancel (esc) and Hand off.
- Workers are now structured (`HandOffWorker`), built once by `live_workers` for both open and refresh.

**Deviations.**
- The Hand off source chip is neutral, not in the role colour the mockup note asks for: D-68 keeps role colours on outline rows (`colour_rules_lint`).
- Start Chat keeps the composer's single pickers chip for agent, model, reasoning, context window and approvals instead of the mockup's six separate fields; splitting it means a second picker UI over the same state.
- The model source line also shows in Minimal and Compact (short form), because it is the only cue that a default was changed.
- New item keeps Pending as the default status (the mockup shows Active).
- The Hand off summary sits after the workers, as the ticket and mockup note say (the mockup's HTML draws it before them).
- Hand off and New item have Guided explainers (R24, §Guided help); Start Chat's help card became two explainers, under the agent chip and under Where it runs.

**Data gaps (shown as nothing, not faked).**
- New item: Kind (Item / Project), Template, "Start a chat after creating" and "After selection" placement.
- Start Chat: Bind and Wake the Manager options; directive counts in the instructions line; the base commit / D-44 hint under the branch; the "default branch" tag on the Space folder.
- Hand off: per-worker toggles (`HandOffOrchestratorParams` has no worker selection), Keep pin, "since generation N", and the summary's provenance.

## Scheduled (R16)
Built (ticket T9a) in `crates/ui/src/scheduled_tasks.rs` and `scheduled_tasks/table.rs`.
- Top bar: device segments (`task-host-<id>`), filter segments All, Due (next run within 24 h), Failing (newest run failed or interrupted) and Paused (Minimal and Guided; `tasks-filter-<name>`), Refresh, New task.
- Table (`scheduled-task-table`, rows `task-row-<id>`): state dot, Task, Schedule, Next run, Last run (`ok · 6h · 2m 10s`; the state word only in Guided), Agent (the model's catalog name, the id only when no catalog lists it) and Run/Open (Minimal and Guided), Work item (Guided), and the enabled switch (`task-toggle-<id>`). Clicking a row opens its definition.
- Adaptive columns: the table measures its own width (`table_width_probe`) and `table_columns` drops Work item, Agent, Run/Open, Schedule and Last run, in that order, until the row fits; Task, Next run and the switch always stay. Beside the sidebar and the 400 px pane the table keeps Task, Next run and the switch at any window width the app allows.
- Compact has no Paused segment; a Paused choice made in another layout reads as All there (`shown_filter`).
- Next 24 hours strip (`scheduled-day-strip`, Minimal and Guided): one mark per enabled task at its first run, `×N` for repeats, counted with the engine's schedule evaluator. Times read on the schedule's own clock (`07:00 EST`, `evaluator::clock_time`), not the viewer's.
- Enabled state: the stored task is the one source. The row switch and the pane's Pause or Enable save the stored definition with only `enabled` changed; when that task is open, the reply updates the editor's revision and enabled state in place, so unsaved edits stay. A saved task has no enabled toggle in the editor; a new task picks it there and saves it with the rest.
- Unsaved edits: a row click, New, Close and esc ask before leaving a definition that differs from the stored task (`task-leave-guard`: Keep editing, Discard). esc on the question keeps editing. Clicking the open task's row keeps it.
- Opening a definition (row, New, or `show_task` from elsewhere) sends `PaneOpened`, so an expanded Compact dock collapses and the definition shows.
- Definition pane (`scheduled-task-pane`): name, active or paused chip, run count and Close (`tasks-manage`); sections Definition (the existing editor fields, then Save, Preview, Run now, Pause or Enable, Delete), Last result (the newest results artifact's title and revision, Open run chat) and Runs (`N ok · M failed`; three rows in Compact, five otherwise, then Show all).
- Minimal and Guided put the pane on the right at 400 px on the pane fill (`pane_bg`). Compact (D-70, `pane_dock`) makes the definition the main window with the table docked under it at 188 px (`scheduled-tasks-dock`, header `▴ Tasks ⌘J`). ⌘J expands the dock and esc closes the definition; the shell routes both to the page while it owns them (`Shell::scheduled_dock_page`).
- Guided help card (`scheduled`) says what runs when and where results go (text in `guided_help::SCHEDULED_CARD`, R24).
- Tests: view-model units in `scheduled_tasks/table.rs` (columns, filters, strip); gpui tests for Pause keeping edits and the unsaved-edits guard in `scheduled_tasks.rs`; ui-driver scenario `scheduled-dock` (sidebar showing, the switch clear of the pane in Minimal and Guided); preview screens `scheduled` and `scheduled-beside-sidebar` (1000 px, the width a 1280 px window leaves beside the sidebar).

Data gaps: no task order field, so no reordering; no per-task account; the Agent column shows a model's id until that harness's catalog has loaded (the page loads one harness's catalog at a time); runs carry no tokens or cost, so the Runs rows show date, title and state only; the page can open a run's chat but not the results artifact itself (`TaskPageEvent` has only `OpenChat`).

Deviations: the import, cleanup, briefing index, retention, retired tasks and import candidates controls stay under the table. The editor keeps every field in every layout so nothing becomes unreachable.

## Review (R17)
Built (ticket T9b) in `crates/ui/src/changes/walkthrough.rs` and `changes/walkthrough/pane.rs`.
- Review pane (`review-pane`): header with Review, the target (`PR #312` or the branch) and Close (`review-pane-close`); a scrolling body with the help card, the stale-head banner (`review-stale`; Guided explains the re-anchoring), the Tour / All changes switch and progress (`review-progress`), the Walkthrough heading with step and risk chips (numbers only outside Guided), the steps (`review-steps`; Guided adds `N hunks · what` under each), the current step's note and Not in the tour, then Agent review, Checks and Your review (draft count chip, one chip per draft as `rows.rs:260`, and in Guided the note on how Submit posts).
- Minimal and Guided put the pane on the right at 380 px on the pane fill (`pane_bg`), the diff with its toolbar on the page background to its left. Compact (D-70, `pane_dock`) makes the pane the main window with the diff docked under it at 188 px (`review-diff-dock`, header `▴ Diff ⌘J` and the target) and lists only the current step. ⌘J expands the dock; the shell routes it to the walkthrough while the Compact dock owns it (`Shell::review_dock_page`, `ReviewHost::walkthrough`). esc closes an open pane on the Review route in every layout, as its Close chip says (`Shell::review_pane_page`, `Walkthrough::esc_closes_pane`). Below 760 px of page width (the review in the right sidebar) Minimal and Guided stack the pane above the diff at 45% of the height, so the diff and its toolbar keep the full width (`pane::stacks`, measured by a paint probe). A closed pane leaves a `▸ Review` bar (`review-pane-open`) to reopen it.
- Viewed state, threads and suggestions stay in the Changes diff, which the pane hosts unchanged. Re-review comes from the Changes review-state row, which records the reviewed head (`reviewed_head`, `reviewed_at`) and a snapshot of the reviewed hunk identities (`reviewed_hunks`), with per-hunk viewed marks by content identity (`viewed_hunks`): the file list groups "Changed since you reviewed" (`review_state::changed_since_files`) and, in the Since view, "Removed since you reviewed"; the diff toolbar carries `Since <commit> · <age>` (`changes-rereview-toggle`) and Mark all reviewed (`changes-mark-all-reviewed`).
- Tests: units in `changes/walkthrough/pane.rs` (listed steps, risk count, chip labels, draft place, stale text, narrow stacking) and `esc_closes_the_open_pane_in_minimal_but_cmd_j_stays_compact_only`; ui-driver scenario `review-dock` (criteria include `review-dock.esc-closes-minimal`) with the `review-dock` world preset (a review artifact on chat 0); preview screen `walkthrough`.

Data gaps: no agent-review verdict or findings reach the page, so Agent review is an empty state; no CI or check results reach it, so Checks is an empty state; there is no Refresh walkthrough action; drafts carry no "placeable" state; viewed time per hunk is not tracked.

Deviations: Submit stays the popover in the diff toolbar (`Submit review…`), so the pane shows the drafts and the posting note instead of an inline Comment / Approve / Request changes form. Re-review (the Changed and Removed groups, Since and Mark all reviewed) applies to PR targets (`pr:`) and to branch reviews with no PR yet (`branch:`), gated by `review_state::rereviewable_target`; ref and working-tree diffs have no reviewed head. A branch target has no fixed base, so a moved base does not clear its reviewed head. `Since <commit>` and Mark all reviewed sit in the diff toolbar rather than at the foot of the file list. Compact keeps branch and keys in the pane rather than the status bar.

## Artifacts (R18)
Built (ticket T9b) in `crates/ui/src/artifacts/tab/find_view.rs` and `artifacts/tab/contents_rail.rs`.
- Contents rail (`artifact-index`): moved to the right of the document, on the page background behind a left border, titled Contents. Under the section rows it lists the plan's questions (`artifact-rail-question-<id>`, `!` on an open blocking one, answered ones muted) and the comments (`artifact-rail-comment-<id>`, outdated or addressed marks). A question row scrolls its card to the top and focuses the document (`ArtifactTab::goto_question`: `MarkdownPreview::question_block` in Markdown, the frame's `mastQuestion` command on `[data-mast-question]` in HTML); a comment row shows the comment in the page (`focus_comment`); a comment row in a Markdown artifact also scrolls its quoted block to the top (`ArtifactTab::goto_comment_quote`, `MarkdownPreview::text_block`); Guided adds Revisions (up to five, `rev N · <age> · <author> · note`, `contents_rail::revision_line`) and Stored (the stored path, `not in git`). It still shows only when the document has enough headings, since it is the index.
- Compact (`pane_dock`) starts with the rail folded to its strip; the toggle opens it. ⌥⌘S opens (unfolds) the rail and focuses it in every layout.
- Side-by-side options keep their equal design width, widen/narrow and one-click pick; Compact (no `secondary_columns`) drops the pick note.
- Help card on a pinned plan (`artifact-plan`): what a pinned plan is, answering its questions, and the rail's jumps (text in `guided_help::PLAN_CARD`, R24).
- Tests: `the_contents_rail_sits_right_and_lists_the_questions`, `a_rail_question_row_scrolls_to_its_card_and_focuses_the_document`, `cmd_alt_s_unfolds_and_focuses_the_rail_in_every_layout` and the rail units in `contents_rail.rs`; preview screen `artifact` now shows a pinned Markdown plan with questions.

Data gaps: options manifests carry no pros text or recommended flag, so option cards show the label only; there is no per-comment section link, so comments are not grouped under their section; question examples ("Example: …") are not a field.

Deviations: Compact folds the rail but does not move question and comment state to the status bar.

## Status (R19)
**R19 (T6) Command palette: built.** `shell/command_palette.rs` groups results under the headers `Actions`, `Chats` and `Items & artifacts` (`Entry::group`, `palette_group_header`, driver selectors `command-group-{label}`), replacing the separator. Items & artifacts lists up to eight live work items, then artifacts, whose title matches the query, from every Space's outline and artifact snapshots (`item_and_artifact_entries`). It is empty for an empty query, and Compact (`secondary_surfaces` off) leaves it out. `↩` goes to the entry: it runs an action, opens a chat, shows an item in the Outline, or opens an artifact in the right pane. `⌘↩` (Ctrl+Enter off macOS, `Modifiers::secondary`), or a ⌘-click on an item row, opens it in the right pane instead: an item as its details pane, and an artifact as with `↩`. A chat opens beside the main one (FU-B, `Shell::open_chat_beside`): a peer chat pane in the right pane in Minimal and Guided, and in Compact the main window over the dock. The pane (`shell/side_chat_ui.rs`, `peer`) shows the chat's transcript and a composer that sends to it. Its Open button (`peer-chat-open`) makes it the main chat, and closing it never archives it. With no chat open, a chat opens as with `↩`. The running chats popover's `⌘↩` and ⌘-click, and ⌘-click on a rail chat row, do the same (`open_chat_in_overview_pane`). The key legend (`↑ ↓ navigate`, `↵ open`, `⌘↩ open chat in right pane`, `Esc close`) shows only in Guided (`hints == Inline`). Minimal and Compact rely on the rows' shortcut badges. Preview screen `palette` (the search "review"); scenario `palette-search`. Entries whose item or artifact no longer resolves are dropped before rendering, so the headers and the `↩` target match the list. Data gaps: files are not indexed, so the palette lists no files; and Items & artifacts searches only the outlines and artifact sets already loaded (`work_outline(space).snapshot()`), so items in a Space that has not been opened this session are not found.

## Directives (R20)
Built on `work/uio-t10-directives` (T10). The engine raises one FYI card per project (`directives:<project>`) and keyed notices (`directive-autoconfirm:`, `directive-lapsed:`); every route reads those requests from the Work Outline snapshot through `work_outline/directive_routes.rs`, so no route opens the ledger.

**The six routes.**
1. Needs you entry (`overview/outline_integration.rs`): the count is what waits on David (blocking, ready to merge, native inputs, instruction proposals); FYI requests, notices and directive cards are a separate grey `+N FYI` chip (`#outline-required-actions-fyi`, `NeedsYouSplit`). The two always add up to `needs_you_count`.
2. Chips (`components::directive_review_chip`): the project page header (`#work-item-directives-chip`, opens the Directives section) and the top bar of the project's Manager chat (`#chat-header-directives-chip`, found through the Manager standing role; opens the project's details with the Directives section revealed). Label `Directives: 4 to review · confirms 5h`; Compact drops the countdown.
3. Menu bar: a `Directives: N to review · confirms 5h` line under the title (`menu_bar::insert_directives_line`). The Compact status bar is T5's; it can build its `directives 4 · 5h` item from `DirectiveSummary`.
4. Hand off dialog strip (`shell/hand_off_directives.rs`, T8's dialog): unchanged apart from the shared chips and row meta below.
5. Notices: the engine's confirm and lapse notices get an action button, `Undo` or `Accept anyway` (`#directive-notice-undo-<request>`, `#directive-notice-accept-anyway-<request>`), which opens the project's details with the Directives section revealed, from the item's own Needs you, the global Needs you page and the chat panel alike (`Overview::open_directives`, `pending_directives`).
6. The item's one-line entry `Hand-off contents · N to review` (`directive_card.rs` compact form), unchanged.

**The card** (`directive_card.rs`, `directive_rows.rs`): a Guided kind line `Directive review · FYI`; the title; a source line (project · N hand-offs merged, and in Guided what is compared); the new/dropped/changed/carried chips on the right (source line `#directive-card-source-<project>`) (carried hidden in Compact). The strip has a clock and `Your cited changes confirm themselves in …`, plus `Agent proposals are not in force until you accept them.` (hidden in Compact). The groups are in the order New, Changed, Dropped. Row meta drops the topic, source and copies in Compact. A row's first button is secondary and the rest are ghost; Compact has no Edit (edit from the Directives section), and `Undo replacement` reads `Undo` outside Guided. The footer is `Accept all (N)`, `Accept David's only (N)` (no count in Compact), a ghost `Open diff`, and `Review later`. Guided has a help card (`directive-review`) saying what the card compares and what its buttons do (text in `guided_help::DIRECTIVE_CARD`, R24). These layout switches read `StyleBehavior` (`labels`, `status_bar`, `help_cards`). The card uses the R13 cap (`needs_card_capped`): the kind line, title, source line and chips are the pinned head; the strip, help card, groups and conflicts scroll in `#directive-card-body-<project>` (its handle lives in the card's `CardState`); the footer and a batch error are the pinned actions, so Open diff is on screen at 340 px (232 px in Compact) without scrolling.

**Deviations.**
- Route 5 notices carry labels, not directive ids. Their action opens the project's Directives section, where the row's own Undo or Accept anyway acts, instead of acting in place.
- The diff view keeps its Copies column and the successor note in every layout, because the Copies column holds the Dismiss actions and D-63 needs a route to them everywhere. It has no separate Kind·state column; state and timer sit under the Now text.
- The countdown is shown as a duration (`in 22h 25m (Nov 30, 6:18 PM)`) rather than the mockup's clock time.
- The bell (route 1) is the Overview toolbar's Needs you entry; the app has no separate bell icon.

**Data gaps.** The strip's Guided key hints (a accept, u undo, e edit, j/k rows) are not drawn: the card has no such key bindings. Open diff has no diff icon in the icon set; the button is text only.

## Swarm (R21, R22)
Built (ticket T11, `work/uio-t11-swarm-matrix`). The project item's Swarm section (`work_outline/details_swarm.rs` models, `details_swarm_view.rs` rendering, parts in `components/swarm_parts.rs`) has a main column (Active Leads, Verification matrix) and a side column (Quota, Living docs and, in Guided, the control loop). Selector `details-swarm`.

Layouts, through the shared `StyleBehavior` flags (T7 and T9 use the same ones):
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
Phase A (data and RPCs) is done on `work/uio-t12a-living-docs-data`. Phase B (the ledger UI) is done on `work/uio-t12b-living-docs-ui`; see **Ledger UI** below. The freshness rows in Swarm and `details_documentation.rs` stay. A peer that advertises capability `living-docs-ledger-v1` (`crates/proto/src/workspace.rs`) offers all of the surface below. Wire types are in `crates/proto/src/project_document_inventory.rs`.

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
- **Check drift now:** `CheckLivingDocDrift {spaceId, projectId}` returns `{commit, changes [{docId, from, to}]}`. It checks the project's last landed commit; the commit checked out in the Space folder is used only before anything has landed.
- **Dismiss:** `DismissOwedUpdate`. This is unchanged and only applies to owed updates that have a key.
- **Update in a chat:** `CreateChatForWorkItem` with the row's owner item. The owed update's summary goes in the first prompt.

All of these RPCs are forwardable with `targetDeviceId` to the device that hosts the project's ledger. Engine code: `crates/engine/src/rpc/living_docs.rs`.

**Ledger UI.** A "Living docs" section on the project page (`work_outline/details_living_docs.rs`; view model `living_docs_ledger.rs`; parts `components/ledger_parts.rs`). It is a section of the project page, not a page of its own.
- Toolbar: All / Owed / Drifted / Pending filters with counts, the owner-device chip, Register, and Check drift now (which reports the checked commit and how many docs changed).
- Table: status, doc (or `artifact <id>`), class, owner, linked REQs (a REQ the pinned plan no longer has shows in the warning colour), watch-path count and since. The pane shows the chosen row, or else the first row the filter keeps that needs attention.
- Width: the table keeps its fixed columns plus 100 px for the doc name (`LedgerLayout::table_min_width`: 808 Guided, 654 Minimal, 416 Compact). Where there is room the detail pane sits beside it; otherwise the pane wraps below, and a space narrower than the table (the right pane's Item tab) scrolls the table sideways rather than cutting columns off. GPUI draws no horizontal scrollbar, so `#living-docs-table-scroll` fades its right edge while more columns lie to the right and its left edge once scrolled (`ledger_parts::ledger_edge_fades`, from the ScrollHandle). Below the table's minimum width the optional columns drop in order Since, Watch, Class (`LedgerLayout::fit_width`) before it scrolls.
- Detail pane: owed updates with Update… (starts a chat on the owner item, the owed lines in the prompt) and Dismiss (only for keyed updates); findings with Go (opens the file at the line); the Exempt form (commit sha + reason, checked like the engine); watch paths and linked REQs, each with Add; history (newest first); Open file; Unregister.
- Register form: doc path or `artifact:<id>`, watch globs and REQs. The owner is the project and the engine picks the class, as the RPC has no class field.
- Layouts (D-63): Guided shows the Since column, longer labels, field hints and keeps the Register form open. Minimal drops those. Compact drops the Class, Owner and Watch columns, hides the Pending filter unless it is on, uses a 300 px pane and puts History behind a "History…" button. Every action is reachable in all three.
- Preview screen `details-living-docs`; ui-driver scenario `living-docs-dismiss-exempt` (preset `living-docs`).
- Data gaps (not faked): the reply has no artifact titles, no registering actor and no artifact revision; Owner and Class cannot be edited from the UI; Open file needs an active chat's checkout to resolve the path. The Guided help card is titled Living docs (text in `guided_help::LIVING_DOCS_CARD`, R24).

## Guided help (R24)
Built in T13. All the text is in one catalogue, `crates/ui/src/guided_help.rs`, copied word for word from the mockups' `.exp` blocks and `.learn` strips except where noted below. `**bold**` in the text marks a term.

**Components** (`components/help_card_parts.rs`). There are three Guided-only pieces, and they share one gate and one dismissal model:
- Each renders only when `StyleBehavior.help_cards` is on (Guided) and its key is not in `UiSettings.dismissed_help_cards`.
- Each has a Dismiss control.
- Settings → Appearance → **Show help cards again** clears the list and brings every one back.

The three pieces:
- `help_card(page, …)`: the page card, with an accent edge.
  - Selectors `help-card-<page>` and `dismiss-help-<page>`; key `<page>`.
  - Its body now takes `**bold**`.
- `explainer(&Explainer)`: the `.exp` block beside a feature. One muted paragraph on the inset fill, with a faint info icon.
  - Selectors `explainer-<id>` and `dismiss-explainer-<id>`; key `explainer-<id>`.
- `learn_strip(&LearnStrip)`: the `.learn` strip. Three columns (What this page is / How it works / How to use it) on the page background, under a top border. The columns wrap under each other when the space falls below 220 px each.
  - Selectors `learn-strip-<page>` and `dismiss-learn-<page>`; key `learn-<page>`.

None of them adds a layout branch outside `ui_style`. Sizes use the help card's tokens. They use no role colour and no rail grey.

**Keys.** The text names a key by its combo in braces, such as `{mod-k}`. `guided_help::fill_keys` spells it at render with `settings::badge_combo`, so it reads ⌘K on macOS and Ctrl+K on Linux, matching the app's own key legends. The running popover's key hints use the same helper.

**Running popover.** The popover's card is capped to the window below its anchor. The headline and the key hints stay fixed. Everything between them (the Running explainer, Builds, notices, the chat list and the Status strip) scrolls as one body, so the help never squeezes the list to nothing and is never clipped. Preview screen `running-full` shows it with a full list, and `running-full-end` shows the same popover scrolled to its end.

**Where they are.**

| Page | Strip | Explainers | Help card |
|---|---|---|---|
| 01 Workspace | `workspace`, under the composer and terminal when a chat is open (`shell/main_content.rs`) | `overview-rail` (top of the rail; replaces the old `sidebar` card), `item-pane` (Item tab, under its header), `item-pane-ask` (the Item pane's open asks) | — |
| 02 Overview | — | `outline` (replaces the old `outline` card), `view-options` (view options popover), `move-under` (Move under… pop-up) | — |
| 03 Item page | `item-page`, at the foot of the full item page (`panel_surface`) | `item-work`, `item-launch-roles`, `item-context`, `item-project` under each group header; `item-required-actions` | `item-details` (unchanged) |
| 04 Needs you | `needs-you`, at the foot of the panel | `needs-blocking`, `needs-ready`, `needs-notices` under each group heading; `needs-card-cap` under the filters | — |
| 05 Dialogs | — | `start-chat-agent`, `start-chat-where` (replace the `start-chat` card), `new-item`, `hand-off` | — |
| 06 Settings | — | `appearance-layout` (under the Layout cards), `token-usage` (under the subtitle) | `appearance` (unchanged), `accounts` (revised) |
| 07 Scheduled | `scheduled`, under the scrolling page | `scheduled-each-run` (definition pane, after the editor) | `scheduled` (revised) |
| 08 Review | `review`, under the diff and pane | `review-agent` (under Agent review) | `review-walkthrough` (revised) |
| 09 Artifacts | `artifact`, at the foot of the tab | `artifact-options` (options artifacts) | `artifact-plan` (revised) |
| 10 Status | `status`, at the foot of the running chats popover | `running` (popover, under the headline), `palette` (palette, above the results) | — |
| 11 Directives, Swarm, docs | — | `directive-diff` (Open diff dialog), `swarm-matrix` (above the matrix), `living-docs-actions` (under Owed updates) | `directive-review`, `swarm`, `living-docs` (revised) |

**Text written here (no mockup text).**
- The Living docs card title.
- The Appearance Layout explainer, rewritten around Show help cards again.
- The New item and Hand off explainers use the mockup's sentences, trimmed as listed below.

**Deviations from the mockup text.** In each case the app lacks what the line claims, or names it differently.
- Overview rail and Item pane:
  - Owner and Lease are dropped; the Item tab has no such fields.
  - There is no worktree explainer, because the Item tab has no worktree section.
- Workspace strip:
  - Turn durations and the build queue position are dropped; the chat doesn't show them.
  - The composer wording is generic.
  - Only bound keys are named: /, @, ⌥⌘;, ⌥⌘R, and dragging a tab out.
- Outline: "or press ⌘. on the selected row" is dropped; ⌘. isn't bound.
- View options: "Harness mark" becomes "Harness".
- Item page strip: "how far behind main" is dropped, as are the claims about the ⌘↩, ⇧N and ⌘I keys.
- Needs you:
  - "see page 11" is dropped.
  - "Approve and Decline" becomes "the action buttons".
  - The bell becomes the Needs you entry.
  - The j, k and r keys are dropped.
  - "last words and facts" becomes "last message".
- Start Chat: Role, Bind and Wake are dropped (data gaps, see §Dialogs).
- New item: the Project kind is dropped.
- Hand off: "workers you tick" becomes "workers that move with it".
- Token usage: "Cached" becomes "Cache read share", and the per-turn breakdown sentence is dropped.
- Accounts: the accurate hard-cap wording stays; the credit fallback sentence is dropped.
- Scheduled:
  - "starts paused" is dropped; new tasks start active.
  - Missed runs follow the grace period.
  - The each-run labels are the app's "Start a new chat" and "Continue the same chat".
  - Drag reorder is dropped.
  - "Run history" becomes "Runs".
  - "Import Claude schedules" becomes "Import from Claude".
- Review: "Free diff" becomes "All changes"; the n, p, ], [, v and t keys and "changed locally" are dropped.
- Palette: files are not mentioned, because the palette has no file results.
- Status strip: reworded for the popover; the "idle · 1 background running" sentence is dropped.
- Menu bar: no explainer, because the menu bar item is a native menu.
- Swarm matrix: "Verified" becomes "Traced", the app's word; the spec audit sentence is dropped.

**Tests.**
- `components/help_card_parts_tests.rs`:
  - Explainers and strips render only in Guided.
  - Dismissing one hides only that one and saves its key.
  - Show help cards again restores both.
- `guided_help.rs` tests:
  - Bold markers are balanced.
  - Keys are unique and prefixed.
  - There are strips for pages 1, 3, 4, 7, 8, 9 and 10.
  - No text keeps a Mac key glyph on Linux.
  - The key placeholders match the bound combos.
- ui-flow `guided-explainers`: switches to Guided, shows the Layout explainer, dismisses the Scheduled strip, then restores it with Show help cards again.
