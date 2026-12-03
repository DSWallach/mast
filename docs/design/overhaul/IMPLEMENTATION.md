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
