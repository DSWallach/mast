# Mast Manager item pane: Needs you from every Space

Work item: *Maint: Mast Manager item pane shows every Needs You item from all chat streams*.
Branch `work/maint-mast-manager-needs-you`, cut from `work/maint-pa-to-mast-manager` (the rename).
It rebases onto main once the rename lands.

## What exists today

- **Storage.** Every Needs you entry is a user action request row in its Space's Work Outline
  document (`crates/proto/src/work_outline_user_actions.rs`). Kinds: ask, approve, choose, review,
  handoff (Ready to merge) and notice. Due waiting items become `notice` requests raised by the
  Space's host engine (`orchestrator_wakes.rs`, `notify_due_waiting_items`). Open duplicates with
  the same `(workItemId, dedupeKey)` are flagged `deduped`, and only the canonical one counts.
- **Chats awaiting input.** A chat waiting on an in-chat question is not a request row. The UI
  derives those rows from live sessions (`pending_native_inputs`).
- **Cross-device.** The Work Outline is a synced replica: `WatchWorkOutline` reads the local copy
  and is never forwarded (`rpc.rs`). The UI already watches every Space from the Shell
  (`required_actions_ui.rs`), so Spaces hosted on the desktop are already in the laptop's state.
  When a peer is offline, its Spaces show the last synced state. Resolving a request writes the
  local replica, and the change syncs once the peer is back.
- **Global list.** `RequiredActionsList` with `RequestScope::Global` already renders every Space's
  open requests, chats awaiting input and pending instruction proposals. It groups them as
  Blocking, Ready to merge and FYI, oldest first, and links each row to its item path and chat. The
  Overview's Required Actions panel uses it. The Mast Manager slot's amber count already counts
  across all Spaces (`mast_manager_need_you`).
- **Mast Manager item pane.** The Item tab's Needs you card uses `RequestScope::Subtree` for the
  chat's own item only (`chat_item_ui.rs`, `item_needs_list`). The Mast Manager usually has no work
  item, so it shows **no** Needs you at all today.

## Change (UI only; no proto or RPC change)

1. **Role gate.** `render_item_tab_sections` asks `state.is_mast_manager(chat_id)`, which is this
   device's live designation. When it is true, the Needs you card uses `RequestScope::Global` and is
   fed from every watched Space. It also shows when the chat has no item. Every other chat keeps
   the subtree scope. The engine holds the designation per device and never syncs it, so another
   device's Mast Manager opened here shows the normal pane.
2. **Source per row.** In the global view each row shows Space › project › item. The item links
   to Work Item Details, the chat links to the chat, and a host-device tag sits next to them. The
   kind chip and age are already there. `notice` rows raised for a due waiting item show the kind
   **Due**: a shared text-prefix constant in proto that the engine and UI both read.
3. **Grouping and sorting.** The groups stay as they are (Blocking, Ready to merge, FYI), oldest
   first. A row of Space filter chips with counts sits above them, with All as the default. The
   filter is Shell-local and resets when the chat changes.
4. **Accent outlines (David, 2026-12-04).** The blue accent outline is reserved for a card's submit
   button (Reply & resolve, Approve, Send choice, Send answer) and an agent's suggested option.
   Filter chips, the picked option, the reply box, tabs and secondary buttons (Open diff, Review,
   Open item) stay neutral.
5. **Answering in place.** The controls are the same component, so Reply, Reply & resolve,
   Approve / Decline, options, Resolve, native answers and proposal Review all work unchanged.
6. **Live and no duplicates.** The list is re-fed from the state on every render pass, the same way
   `item_needs_list` works today. Rows are keyed by `(spaceId, requestId)`, and only canonical
   open rows show, with folded duplicates counted. Because the global scope is a superset of the
   chat's own subtree, nothing shows twice.
7. **Unreachable peers.** For each paired device that hosts a Space with open rows and is
   presence-dark (`device_online` is false), one banner says so: "<Device> is offline (last seen
   N ago). K entries from Spaces it hosts may be out of date. Answers reach it when it reconnects."
   Those rows' device tag turns amber. A Space whose snapshot has not loaded counts as
   "Loading…", not 0.
8. **Hover card.** On the Mast Manager's hover card the Needs you line reads "N need you across all
   Spaces" and links to the Item tab.

## Tests

- Pure-function tests: the scope choice (Mast Manager → Global, otherwise Subtree, none without an
  item), the per-Space filter counts, the offline-peer banner (which devices, how many stale rows),
  and the Due kind label.
- gpui scenario (`chat_item_tests.rs`): two Spaces with requests from a local and a peer-hosted
  Space. The Mast Manager's Item tab lists both with source links and the offline banner. A worker
  chat lists only its subtree. Resolving a row removes it.
- mast-ui-render screenshots, light and dark, for David's D-54 approval.
- Checks: `mast-ui` and `mast-proto` per crate, then full-workspace nextest and clippy `-D`, on
  desktop slots.

## Out of scope / follow-ups

- An agent-side tool that lets the Mast Manager agent itself list every Needs you entry.
  Today its `work_outline_read_current` sees only its own item.
- Showing another device's Mast Manager with the all-Spaces view (that needs the designation to
  sync).
