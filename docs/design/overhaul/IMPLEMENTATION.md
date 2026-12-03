# Mast UI overhaul: implementation record (living document)

This document describes how the shipped UI implements the overhaul mockups in this folder. Every ticket that lands on `work/mast-ui-overhaul` updates the section it touches. Each entry records what is built, where it lives (crate, file and the main types), how each layout differs, and any deviation from the mockup with its reason. The REQ ids refer to `docs/plans/ui-overhaul/PLAN.md`.

Owner: Mast-UI-Overhaul (item 4faa6e21). Watch paths: `crates/ui/src/**`, `crates/theme/src/**`, `docs/design/overhaul/**`.

## Styles (R1)
Not started. Today `UiStyleId {Default, Industrial, Horizon}` is in `crates/ui/src/ui_style.rs`, and the theme families are in `crates/theme/src/builtins.rs`.

## Layouts (R2, R6)
Not started. `UiLayout {Minimal, Compact, Guided}` already exists in `crates/ui/src/ui_style.rs`, with presets `MINIMAL`, `DENSE` and `GUIDED`. `StyleBehavior.status_bar`, `outline_columns`, `walkthrough_rail` and `reveal` have no readers yet.

## Colour rules (R3, R4)
Not started. Today the window root is painted with `theme.surface` (the shell grey) in `shell.rs`, so panes without a fill show it.

## Settings (R5, R15)
Not started.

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
Not started. The existing code is `work_outline/details_swarm.rs` (`MatrixRow`).

## Living docs (R23)
Not started. Today only freshness rows in Swarm and `details_documentation.rs` exist.

## Guided help (R24)
Not started. The mockup text is in each page's `.exp` blocks and `.learn` strip.
