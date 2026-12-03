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
