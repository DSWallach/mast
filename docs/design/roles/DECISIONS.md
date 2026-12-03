# Role UI design: decisions

## Picks (David, 2026-12-03)

These picks replace the "Recommended" lines below, which are kept as the design record.

| Surface | Pick |
|---|---|
| Outline sidebar | **C Left rail + label** |
| Set Manager / Coordinator / Lead | **C Quick popover** anchored to the row |
| Details tab | **C Smart accordion**, with the role tree drawn as a connector tree |
| Role colours | **A As built**, covering every role in the role list |
| Coordination picker | **B Role cards** (three cards) |
| Space Manager | **C Morning briefing** |
| Mast Manager | **A Same slot** (existing header slot) |

- Roles everywhere (colours and flows): Coordinator, Manager, Lead, Verifier, Reviewer, Worker. "Item Manager" is renamed **Lead** throughout the UI.
- Outline rows: Coordinator, Manager, Lead, Reviewer and Verifier rows get a rail and a label. Worker rows stay plain by default; Worker has a colour in Role colours that can be turned on.
- Pinned keeps its accent colour.
- Details order (D-52): Required Actions is the first section, under the item header; Coordination (the role tree) is the last. The same order applies to the Space Manager's Details.
- No in-app variant switch: `MAST_ROLES_VARIANT` and the unchosen variants are removed. Before the release reaches main, David approves one real-app screenshot gallery, light and dark, of every changed screen.
- All of it ships on the feature branch `Manager-UI` as one release (the next 0.3.x). Plan and matrix: [manager-ui-structured-plan.json](../../plans/manager-ui-structured-plan.json), [manager-ui-matrix.md](../../plans/manager-ui-matrix.md).

## Mockup gallery

Open `index.html` from disk (file://) for the gallery. Every page has a Light/Dark toggle (key `d`) and an option switch (keys `1`–`3`). The state lives in the URL hash, so a link such as `outline-rows/index.html#dark,B` opens a specific view.

Role colours in every page come from `_shared/mast-tokens.css`: Manager cyan, Coordinator green, pinned = accent, Space Manager magenta, and `--lead`, the Manager hue at 60% as the app draws the Lead rail. The mockups predate the Lead rename and show "Item Manager".

## 1. Outline sidebar ([outline-rows](outline-rows/index.html))
- **A Tinted rows**: the whole row is washed in the role colour.
- **B Avatar badges**: a small role badge on the avatar, with calm rows.
- **C Left rail + label**: a coloured rail and a text label.
- **Recommended: B.** Roles stay readable without a wall of colour, and the badge works in both themes.

## 2. Set Manager / Coordinator ([set-role-flow](set-role-flow/index.html))
- **A Dialog**: centred confirm dialog with the full explanation.
- **B Sidebar panel**: inline panel beside the outline.
- **C Quick popover**: light popover anchored to the row.
- **Recommended: A**, plus B's Details → Roles button as a second entry point. The modal shows the role cards, the reports-to chain and the packet meter in one place, with 5 frames per option in the page.

## 3. Details tab ([details-tab](details-tab/index.html))
- **A Stacked cards**: one scrolling page of cards.
- **B Index rail**: a left rail jumps between sections.
- **C Smart accordion**: sections open according to what needs attention.
- **Recommended: A.** It is the simplest and everything is visible without hidden state.

## 4. Role colours ([role-colours](role-colours/index.html))
- **A As built**: mirrors branch `1c31cc8c3`.
- **B Swatch cards**: one card per role with swatches. Simpler alternative.
- **C Role list + detail**: a list of roles and a detail pane for the chosen one.
- **Recommended: C.** It scales to more roles and keeps the live preview next to the pickers.

## 5. Coordination picker ([coordination-picker](coordination-picker/index.html))
- **A Faithful**: as built on branch `8d0c5de70`.
- **B Role cards**: three cards, one per mode.
- **C Segmented + explainer**: a segmented control with a live explanation.
- **Recommended: C.** It stays compact in the Details tab and explains the consequence before the choice is made.

## 6. Space Manager ([space-manager](space-manager/index.html))
- **A Dashboard cards**: KPI strip, "Needs David" panel and project cards.
- **B Triage board**: projects sorted by urgency, with action tiles.
- **C Morning briefing**: a written summary and numbered asks.
- **Recommended: A.** It is the most scannable, and the cards reuse the Details-tab language.

## 7. Mast Manager ([mast-manager](mast-manager/index.html))
- **A Same slot**: reuses the existing header slot.
- **B Avatar chip + dashboard**: a header chip that opens a dashboard.
- **C Command card + board**: a command card with a task board.
- **Recommended: B.** The chip gives it a recognisable identity without moving existing UI.
