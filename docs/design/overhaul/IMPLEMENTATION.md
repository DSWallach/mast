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
