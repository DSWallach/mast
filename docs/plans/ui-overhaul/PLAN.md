# Mast UI overhaul: plan and verification matrix

Work item 4faa6e21 (Mast-UI-Overhaul) · feature branch `work/mast-ui-overhaul` (origin) · base `origin/main` v0.3.4 `a2802b782`, which already carries the D-44 quota fix.

Design source: the approved revision 2 mockups in `docs/design/overhaul/`, 11 pages each drawn in Minimal, Compact and Guided (request aa17477a, approved 2026-12-03; summary mast-artifact:49d09a86). David approved them as drawn, so the open questions take the drawn answers:
- Compact shows the right pane as an icon rail with a drawer.
- Minimal uses icon-only buttons with tooltips.
- Row height follows the layout, and the dense toggle is gone.
- The six directive routes are kept.

## How the work runs

- **Leads** own page areas (table below). Until Mast grants this chat the project's manager scope (friction 815122e9), the Manager plays every Lead and runs workers as in-session subagents. Each worker gets its own worktree and a `work/uio-<ticket>` branch cut from the feature branch head.
- **Workers** build and test only on the desktop slots, through `scripts/remote-cargo.sh start --admit --checkout`, under the D-25 gate (memory ≤75%, CPU ≤95%; slots a–d first). There is no Cargo on the laptop. A worker pushes its branch to origin, then runs `git -C ~/Work/mast fetch origin` on the desktop so the slot can check the commit out. Pushes go to `origin` only, never `fedora`.
- **Review**: each ticket gets an independent review. Sonnet high reviews UI and feature work; Opus medium reviews proto, engine, concurrency or quota changes.
- **Landing**: after review passes, the Manager merges the ticket into `work/mast-ui-overhaul` and pushes to origin straight away (D-53). The matrix row moves to Verified.
- **UI evidence**: every ticket publishes a light-only preview from `scripts/ui-preview.sh --light-only` for its screens, plus a `scripts/ui-flow.sh` storyboard for interactive changes.
- **Release**: the PR to main carries in-app screenshots of every page in all three layouts. David approves it before merge (D-54), the merge is a release with a version bump, and the Masts Manager coordinates it. Manager-UI lands first as 0.3.5, then main is merged into this branch.
- **Living document**: `docs/design/overhaul/IMPLEMENTATION.md` records what is built, where it lives and any deviation from the mockups. Every ticket updates it.

## Leads

| Lead | Area | REQs |
|---|---|---|
| F · Foundations | Styles, layout tokens, colour rules, Appearance | R1–R6 |
| W · Workspace and Overview | Pages 1–2, Compact pane drawer and status bar, Move under… | R7–R11 |
| I · Items and Needs you | Pages 3–5 | R12–R14 |
| T · Tool pages | Pages 6–9 | R15–R18 |
| S · Status, Swarm and docs | Pages 10–11 | R19–R23 |
| M · Manager (final) | Guided explainers, screenshots, PR | R24–R25 |

## Tickets (dispatch order)

1. **T1 · 3e17c796**: remove Industrial and Horizon (R1). Runs first because it touches every components file.
2. **T2 · a696f7c1**: Move under… submenu (R11). Independent, runs in parallel with T1.
3. **T3**: layout tokens and behaviours, plus the Appearance Layout chooser (R2, R5, R6). Starts after T1.
4. **T4**: colour rules (R3, R4). Starts after T1.
5. **T5**: Compact right-pane icon rail and drawer, and the Compact status bar (R7, R8).
6. **T6–T9**: page tickets, one per page group, each against its mockup (R9, R10, R12–R19).
7. **T10–T12**: page 11. Directive routes (R20), Swarm and matrix (R21, R22), living-docs ledger (R23; needs engine data, scoped at dispatch).
8. **T13**: Guided explainers (R24), which is David's deferred "update to the demo pages", built into the real UI instead of the mockups.
9. **T14**: final in-app screenshots and the PR (R25).

## Verification matrix

The pinned plan (mast-artifact:94bedc59, which replaced 7d663702 on 2026-12-03) is the structured form `plan.json` beside this file; its REQ-n is Rn here.

State values: Not started · In progress · In review · Verified · Gap.

| REQ | Requirement | Ticket | Acceptance | Doc | Lead | State |
|---|---|---|---|---|---|---|
| R1 | Industrial and Horizon removed entirely (D-69: code, assets, settings plumbing, iOS and bridge), leaving only a safe-load migration: `UiStyleId` variants, `ConversationVariant`, theme families, Appearance Style row. Old `uiStyle` and theme ids migrate silently to the Mast default with the matching layout. | T1 | `cargo nextest run -p mast-ui -p mast-theme`; migration tests for industrial/horizon/area values; component_lint baseline lowered; Appearance preview | IMPLEMENTATION §Styles | F | Verified (merged dcc6029a8; the leftover single-variant `UiStyleId` plumbing removed in FU-C 5f6220af2; iOS simulator check by David pending) |
| R2 | Layout tokens: rows 30/24/32 px; Compact 12 px type and 232 px rail; dense toggle removed | T3 | ui_style unit tests for the presets; preview of chat + overview-column in the three layouts | §Layouts | F | Verified (merged 1f0cf5f6a) |
| R3 | Panel fills (D-70): the sidebar grey only on the Overview rail; in Minimal and Guided the right pane has its own fill (`--pane`, accent mixed into the page background), distinct from the main window and the rail; settings nav, review file list, contents rail, popover headers and title bar on the page background behind a border; inset fills use the hover tint | T4b | theme tests; previews chat, appearance, walkthrough, artifact; light and dark | §Colour rules | F | Verified (T4b merged 970d8bb70) |
| R4 | Role stripe (D-68, replaces D-61's role-rows-only rule): every chat and work-item row in the rail carries a 3 px stripe in its role colour, indented to the row's depth (D-72: at x = 4 px + depth × 14 px, Compact 3 px + depth × 14 px, following the app's 8 + 14 px tree indent, right of the tree guide) (Manager-UI's role-colour model since the v0.3.13 merge: Manager cyan, Space Manager pink, Coordinator green, Lead the Manager hue at 60% (cyan), Reviewer and Verifier their role colours; a pinned chat with no role the pinned accent; any other row (a Worker, or no role) the theme accent, or the Worker colour when it is on); an item takes the colour of the role folded into it; the stripe stays on selected and multi-selected rows; project headers (unless a live role holder is combined with them), scheduled tasks, placeholders and vacant role slots have none (a Space row shows the Space Manager's stripe only when a live Space Manager is combined with it). Role hues appear elsewhere only on role badges, chips, popovers, role cards and the Role colours settings. Queued/Building is a hollow accent ring; Needs-you card edges use status colours | T4 | colour_rules lint pinning stripe colour and x-offset per depth; previews overview-column, needs-you; light and dark | §Colour rules | F | Verified (T4 merged 4beac82f9) |
| R5 | Appearance: Theme, Accent, Fonts, Layout chooser, Overview options, Status light; no Style row | T3 | appearance preview ×3 layouts | §Settings | F | Verified (merged 1f0cf5f6a) |
| R6 | Minimal: dots, icon-only controls with tooltips, no hints. Guided: status words, labels, hints, dismissible help card per page | T3 | previews ×3 layouts; ui-flow dismissing a help card | §Layouts | F | Verified (merged 1f0cf5f6a) |
| R7 | Compact has no right pane (D-70): opening Item, Team, Changes, a file, the Scheduled definition or the Review pane makes it the main window; the page's own content (chat, task table, diff; on the Item page the chat you came from) docks along the bottom at 188 px with header, last turn and composer; ⌘J expands the dock, esc or Close shuts the pane | T5 | ui-flow open and close a pane in Compact; previews chat, details, scheduled, walkthrough Compact | §Workspace | W | Verified (T5 merged 7800a849b) |
| R8 | Compact status bar: running, needs you, build, branch, quota | T5 | preview Compact; unit test for status-bar model | §Workspace | W | Verified (T5 merged 7800a849b) |
| R9 | Workspace (01): rail, chat with folded tool rows, composer, Item pane | T6 | preview chat ×3 | §Workspace | W | Verified (T6 merged 097b5bd93) |
| R10 | Overview rail (02): row anatomy per layout, hover actions, view options | T6 | preview overview-column ×3 | §Overview | W | Verified (T6 merged 097b5bd93) |
| R11 | Move under… is one row-menu line opening a pop-up grouped by project; the current parent is greyed; filter box; keys → / ↩ open, ← / esc close; scrolls; positioned on screen; both themes | T2 | unit tests for target grouping/filter; ui-flow storyboard | §Overview | W | Verified (merged 7491fdce3) |
| R12 | Work item page (03): header facts, Work group open, Context and Project closed with summary chips, glance rail | T7 | preview details ×3 | §Item page | I | Verified (T7 merged 5b95f8e62) |
| R13 | Needs you (04): cards grouped by consequence, every kind answerable in place, origin chat tail beside. Card height cap (David, 2026-12-03): every Needs-you card, wherever it appears (Needs you page, Item-pane open asks, popover and menu-bar versions), has a max height of 340 px (232 px in Compact); title and actions stay pinned; a command shows 4 lines (3 in Compact) with Show all · N lines, and the opened body scrolls inside the card | T7 | preview needs-you ×3 with a long-command approval; unit test for the cap per layout; ui-flow answer in place and expand a long command, actions still visible | §Needs you | I | Verified (T7 merged 5b95f8e62; multi-turn origin tail in follow-ups) |
| R14 | Dialogs (05): Start Chat, New item, Hand off with the directives strip (Accept all on by default) | T8 | previews hand-off-directives, start chat ×3 | §Dialogs | I | Verified (T8 merged 68159dc66) |
| R15 | Settings (06): Token usage ledger, Accounts with caps | T9 | previews token-usage, settings-accounts ×3 | §Settings | T | Verified (T9a merged 652e03eeb) |
| R16 | Scheduled tasks (07): table with next and last run, definition and run-history pane | T9 | preview scheduled ×3 | §Scheduled | T | Verified (T9a merged 652e03eeb) |
| R17 | Review (08): viewed state, diff threads and suggestions, walkthrough, checks, submit | T9 | preview walkthrough ×3 | §Review | T | Verified (T9b merged 9565d901a) |
| R18 | Artifacts (09): plan with questions in place and contents rail; options side by side | T9 | preview artifact ×3 | §Artifacts | T | Verified (T9b merged 9565d901a) |
| R19 | Status surfaces (10): command palette, running chats popover with Builds, menu bar item | T6 | previews builds ×3 | §Status | S | Verified (T6 merged 097b5bd93) |
| R20 | Directive changes reach David by six routes: bell FYI count apart from blocking, header and Manager top-bar chip, Compact status bar and menu bar count, hand-off strip, per-project confirm/lapse notice, item Directives entry. Also the Hand-off contents card and Open diff table | T10 | previews needs-you-directives, hand-off-directives ×3 | §Directives | S | Verified (T10 merged a8edc6de8) |
| R21 | Swarm: Active Leads table, quota per provider window with burn per Lead and projection, Guided S0–S7 strip | T11 | preview details-swarm ×3 | §Swarm | S | Verified (T11 merged d87105e60) |
| R22 | Verification matrix table: filters All/Gaps/Blocked/Docs owed, progress bar, gap row expands with actions | T11 | preview details-swarm; ui-flow expand gap | §Swarm | S | Verified (T11 merged d87105e60) |
| R23 | Living-docs ledger: status, class, owner, linked REQs, owed/drift/pending filters, detail pane with owed updates, drift findings, exempt form, watch paths, history, register form (Guided) | T12 | engine tests for any new data; preview ×3 | §Living docs | S | Verified (T12a + T12b merged 228ab637c; table scroll cue in follow-ups) |
| R24 | Guided explainers: explainer blocks beside each feature and the What / How / Use strip on pages 1, 3, 4, 7, 8, 9, 10, with text from the mockups; Guided only | T13 | previews Guided vs Minimal of every screen | §Guided help | M | Verified (T13 merged 3262326cd) |
| R25 | In-app light and dark screenshots of every page in the three layouts; PR to main; David approves (D-54) | T14 | screenshot set published | — | M | Not started |
