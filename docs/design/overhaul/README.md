# Mast UI overhaul · mockups

HTML mockups for every Mast surface, drawn for the Mast-UI-Overhaul project. Revision 3 (2026-12-03, D-68 role stripe and D-70 right pane) follows revision 2, which draws each page three times, once per **Layout** setting (Minimal, Compact, Guided), confines the sidebar colour to the Overview rail and the role colours to role rows, and drops the Industrial and Horizon styles.

Open `index.html` from disk. On every page: keys `1`–`3` switch layout, `d` toggles dark; the state lives in the URL hash, so `03-item-page/index.html#dark,Compact` opens a specific view.

Tokens come from `../roles/_shared/mast-tokens.css` (owned by Manager-UI). Components are in `_shared/overhaul.css`; `_shared/layouts.js` clones each page's `[data-layouts]` block three times and tags the clones `data-layout="minimal|compact|guided"`, which the CSS uses for sizes and the conditional classes (`.g` Guided only, `.c` Compact only, `.m` Minimal only, `.mg` hidden in Compact, `.nm` hidden in Minimal, `.lbl` button label shown in Guided only, `.st .w` status word shown in Guided only).

## Layouts

| Layout | Window | Rows | What changes |
|---|---|---|---|
| Minimal | 1440 × 900 | 30 px | Dots instead of status words, icon-only buttons and tabs with tooltips, no hints or help cards, one summary chip on closed sections. |
| Compact | 1280 × 800 | 24 px | 12 px type, 232 px rail, no right pane (its content takes over the main window and the page's own content, the chat on chat pages, docks along the bottom at 188 px), a status bar along the bottom (running, needs you, build, branch, quota). Secondary columns and rows are dropped. |
| Guided | 1440 × 900 | 32 px | Status words, labels on every control, full breadcrumbs, hints and provenance lines, key hints, a dismissible help card per page. |

The same places hold the same things in all three; what changes is size, labels and explanations.

## Colour rules

- `--shell` (the Overview sidebar grey) is used only on the chats / work items rail. Settings navigation, review file lists, table of contents and popover headers sit on `--bg` behind a border; inset fills (bubbles, callouts, code) use the hover tint.
- **Right pane (D-70).** In Minimal and Guided the right pane (Item, Team, Changes, files; the Scheduled definition; the Review pane) has its own fill `--pane`, the accent mixed 8% into `--bg` (10% in dark), so it reads apart from both the main window and the grey rail. Compact has no right pane: opening one makes it the main window, and the page's own content (the chat on chat pages, the task table on Scheduled, the diff on Review; on the Item page, the chat you came from) shrinks to a 188 px dock along the bottom with its header, last turn and composer. ⌘J expands the dock; esc or Close shuts the pane and returns the window.
- **Role stripe (D-68, replaces the earlier role-rows-only rule).** Every chat and work-item row in the rail carries a 3 px accent stripe, coloured by the row's role and (D-72) indented to the row's depth in the Space tree: it sits at the row's own indent, just right of the tree guide line and left of the row's content, at x = 2 px + depth × 16 px (Compact: 1 px + depth × 12 px), inset 4 px top and bottom (3 px in Compact). Row hover and selection backgrounds stay full width. Colours follow Manager-UI's role-colour model (v0.3.13): Manager `--manager` (cyan), Space Manager `--space-manager` (pink), Coordinator `--coordinator` (green), Lead `--lead` (the Manager cyan at 60%), and the Reviewer and Verifier their own role colours. A Worker row is striped only when the Worker colour is turned on in Settings → Appearance → Role colours (off by default); a pinned chat with no role takes the pinned accent; a plain chat or item with no role has no stripe. A work item takes the colour of the role folded into it. Project headers, scheduled tasks and placeholders carry no stripe; a Space row carries the Space Manager's stripe only when that role is combined with it. Beyond the stripe, role hues appear on the role's badges, chips and popovers, role cards and the Role colours settings.
- Queued / Building is a hollow accent ring; Needs-you card edges are status colours, never role colours.
- `--lead` comes from `_shared/mast-tokens.css` (Manager-UI): the Manager hue at 60%, so cyan, not the earlier Lead blue.

## Pages

| # | Page | What it shows |
|---|------|---------------|
| 1 | [Workspace](01-workspace/index.html) | Overview rail, chat with folded tool rows and composer, Item pane (in Compact, the main window with the chat docked below), status bar in Compact |
| 2 | [Overview sidebar](02-outline/index.html) | The rail at each layout's width, row anatomy, hover actions, row menu with the **Move under…** submenu (item a696f7c1), view options |
| 3 | [Work item page](03-item-page/index.html) | Header facts, Work group open, Context and Project closed with chips, glance rail |
| 4 | [Needs you](04-needs-you/index.html) | Cards grouped by consequence, every kind answerable in place, origin chat tail beside |
| 5 | [Dialogs](05-dialogs/index.html) | Start Chat, New item, Hand off |
| 6 | [Settings](06-settings/index.html) | Appearance with the Layout chooser and no Style row (item 3e17c796), Token usage ledger, Accounts with caps |
| 7 | [Scheduled tasks](07-scheduled/index.html) | Task table with next and last run, definition and run history pane |
| 8 | [Review](08-review/index.html) | Changes with viewed state, diff with threads and suggestions, walkthrough, checks, submit |
| 9 | [Artifacts](09-artifacts/index.html) | Plan with questions in place and contents rail; options side by side |
| 10 | [Status surfaces](10-status/index.html) | Command palette, running chats popover with Builds, menu bar item |
| 11 | [Directives, Swarm, matrix, living docs](11-directives-swarm-docs/index.html) | Hand-off contents card and the six routes a directive change reaches you by; Swarm with Active Leads, quota and burn, and the verification matrix as a table; the living-docs ledger with owed updates, drift findings, exemptions and registration |

Role-specific surfaces (Set Manager flow, role colours, Space Manager, Mast Manager) stay in the [roles gallery](../roles/index.html).

## Review notes

Sample data is illustrative. Self-check renders: headless Chromium at 1500 px, every page in the three layouts, light and dark (`/tmp/overhaul-shots/v2/`). In-app screenshots come later, after the tickets land on the feature branch.
