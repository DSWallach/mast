# Manager-UI verification matrix

Living document. Source of truth: `docs/plans/manager-ui-structured-plan.json` (pinned plan on the project plan item). Revised 2026-12-03 for David's decisions: one branch Manager-UI, one release (next 0.3.x), one real-app gallery, picks Outline C, Set Role C, Details C + connector tree, Role colours A (six roles), Coordination picker B, Space Manager C, Mast Manager A; Item Manager renamed Lead.

Status: **covered** = the named test or scenario exists on `work/roles-a7-integration` (8a28362c0); **MISSING** = not written yet (or written under another name: rename or add it); **manual** = checked by a person or a git command, not a test. `scripts/ui-flow.sh <scenario>#<ID>` names a ui-flow criterion. Every run is on a desktop slot (D-35, D-25 gate).

<a id="branch"></a>
## Branch and release

- One feature branch, `Manager-UI`, cut by MUI-0 from `work/roles-a7-integration`. Push `origin/Manager-UI` after every merge into it.
- Merges to `main` once, as the next 0.3.x, after David approves the real-app gallery (T16) and the release gate passes (T17).
- Retired: the A0 mockup gate, the three in-app variants behind `MAST_ROLES_VARIANT`, and the Release 1 / Release 2 split.

<a id="reused"></a>
## Approved work reused (not rebuilt)

| Item | Head | In A7? | Note |
|---|---|---|---|
| A1 coordination setting | 1782c673f | yes |  |
| A2 Coordinator + item roles | 0eff6fe2f | yes |  |
| A2 nit commit | b67e3e18f | no | T1 merges it |
| A2 re-parent retry fix | 08b37023d (pending review) | no | T1 merges it after review |
| A3 role rows | a683ce96f | yes | post-pick fixes in T2 |
| A4 Details tab | e0b10b356 | yes | post-pick fixes in T2 |
| A5 role colours | c92eafe81 | yes | post-pick fix in T2 |
| Quota-reservation agy-cap fix (D-44) | 87d701e30 | no | T1 merges it; required in every release |
| A7 integration | work/roles-a7-integration 8a28362c0 | base | ui-driver locators + scenarios |

## Workstreams, owned paths and leases

| Workstream | Tickets | Owned paths |
|---|---|---|
| MUI-0 integration | T1, T2, T3 | `Manager-UI (branch)`<br>`crates/engine/src/lead_role.rs`<br>`crates/engine/src/orchestrator_wakes.rs`<br>`crates/theme/src/lib.rs`<br>`crates/ui-driver/scenarios/roles-a4-details-tab.yaml`<br>`crates/ui-driver/scenarios/roles-a5-colours.yaml`<br>`crates/ui/src/components/outline_parts/rows.rs`<br>`crates/ui/src/settings/appearance/role_colours.rs`<br>`crates/ui/src/shell.rs`<br>`crates/ui/src/work_outline/details_project.rs`<br>`crates/ui/src/work_outline/details_tab.rs`<br>`crates/ui/src/work_outline/outline_view/role_accent.rs`<br>`crates/ui/src/work_outline/set_role.rs`<br>`docs/changelog.d/roles-a5.md`<br>`docs/guide/roles.md` |
| Lead 1 · Part A UI | T4, T5, T6, T7, T8 | `crates/theme/src/lib.rs`<br>`crates/ui-driver/scenarios/roles-a1-project-coordination.yaml`<br>`crates/ui-driver/scenarios/roles-a5-colours.yaml`<br>`crates/ui-driver/scenarios/roles-outline-c.yaml`<br>`crates/ui-driver/scenarios/roles-set-role-c.yaml`<br>`crates/ui/src/components/outline_parts/rows.rs`<br>`crates/ui/src/settings/appearance/role_colours.rs`<br>`crates/ui/src/shell/details_tab_ui.rs`<br>`crates/ui/src/shell/set_role_ui.rs`<br>`crates/ui/src/theme.rs`<br>`crates/ui/src/work_outline/context_menu.rs`<br>`crates/ui/src/work_outline/details_panel.rs`<br>`crates/ui/src/work_outline/details_project.rs`<br>`crates/ui/src/work_outline/details_role_tree.rs (new)`<br>`crates/ui/src/work_outline/details_swarm.rs`<br>`crates/ui/src/work_outline/details_tab.rs`<br>`crates/ui/src/work_outline/model.rs`<br>`crates/ui/src/work_outline/outline_view.rs`<br>`crates/ui/src/work_outline/outline_view/role_accent.rs`<br>`crates/ui/src/work_outline/set_role.rs` |
| Lead 2 · Space Manager | T9, T10, T11 | `crates/doc/src/registry/standing_roles.rs`<br>`crates/engine/src/agent_tools/admin_tool.rs`<br>`crates/engine/src/manager_status.rs`<br>`crates/engine/src/space_manager.rs (new)`<br>`crates/engine/src/space_manager/digest.rs (new)`<br>`crates/proto/src/manager_status.rs (hot: lease)`<br>`crates/proto/src/standing_role.rs (hot: lease)`<br>`crates/ui-driver/scenarios/roles-b3-space-manager-ui.yaml`<br>`crates/ui/src/overview/space_briefing.rs (new)`<br>`crates/ui/src/settings/space_manager.rs (new)` |
| Lead 3 · Mast Manager | T12, T13, T14 | `crates/engine/src/personal_assistant.rs`<br>`crates/engine/src/personal_assistant/authority.rs (new)`<br>`crates/engine/src/personal_assistant/digest.rs (new)`<br>`crates/engine/src/rpc/assistant_management.rs (hot: lease)`<br>`crates/proto/src/personal_assistant.rs (hot: lease)`<br>`crates/ui-driver/scenarios/roles-c3-mast-manager-ui.yaml`<br>`crates/ui/src/overview/top_sessions.rs`<br>`crates/ui/src/settings/mast_manager.rs (new)` |
| Final | T15, T16, T17 | `Cargo.lock (hot: lease)`<br>`Cargo.toml (version)`<br>`crates/ui-driver/scenarios/manager-ui-gallery.yaml (new)`<br>`docs/changelog.d/manager-ui.md (new)`<br>`docs/design/roles/DECISIONS.md`<br>`docs/design/roles/gallery/ (artifact output)`<br>`docs/guide/orchestrating.md`<br>`docs/guide/roles.md`<br>`docs/mcp.md` |

Serialised leases (one holder at a time across all workstreams): `crates/proto/**`, `crates/engine/src/rpc.rs` and `crates/engine/src/rpc/**`, `Cargo.lock`. Also leased when shared: `crates/ui/src/settings.rs`, `crates/ui/src/work_outline/model.rs` (owned by T4), `crates/theme/src/lib.rs` (owned by T7). MUI-0 finishes before any Lead starts.

## Tickets

| Ticket | Workstream | Depends on |
|---|---|---|
| T1 · MUI-0 · Cut Manager-UI from the approved roles heads and push it | MUI-0 integration | — |
| T2 · MUI-0 · Remove MAST_ROLES_VARIANT and apply the A3/A4/A5 post-pick fixes | MUI-0 integration | T1 (build) |
| T3 · MUI-0 · Rename Item Manager to Lead across the UI | MUI-0 integration | T2 (build) |
| T4 · Lead 1 · Outline C: left rail and label for role rows | Lead 1 · Part A UI | T3 (build) |
| T5 · Lead 1 · Set Role C: quick popover anchored to the row | Lead 1 · Part A UI | T3 (build) |
| T6 · Lead 1 · Details C: smart accordion with a connector role tree | Lead 1 · Part A UI | T3 (build) |
| T7 · Lead 1 · Role colours A for all six roles, Worker toggle, pinned accent | Lead 1 · Part A UI | T3 (build) |
| T8 · Lead 1 · Coordination picker B: three role cards | Lead 1 · Part A UI | T3 (build) |
| T9 · Lead 2 · B1 Space Manager role, enablement and authority | Lead 2 · Space Manager | T1 (build) |
| T10 · Lead 2 · B2 Space Manager reporting, tidying and digests | Lead 2 · Space Manager | T9 (build) |
| T11 · Lead 2 · B3 Space Manager UI, option C (morning briefing) | Lead 2 · Space Manager | T6 (merge), T7 (merge), T10 (build) |
| T12 · Lead 3 · C1 Mast Manager designation replaces the Personal Assistant | Lead 3 · Mast Manager | T9 (build) |
| T13 · Lead 3 · C2 Mast Manager authority, digests and instructions | Lead 3 · Mast Manager | T10 (build), T12 (build) |
| T14 · Lead 3 · C3 Mast Manager UI, option A (same header slot) | Lead 3 · Mast Manager | T7 (merge), T12 (build) |
| T15 · Final · Docs: roles guide, orchestrating, MCP, DECISIONS, release changelog fragment | Final | T8 (build), T11 (build), T14 (build) |
| T16 · Final · Real-app screenshot gallery for David (approval gate) | Final | T15 (build) |
| T17 · Final · A6 release gate: one merge to main as the next 0.3.x | Final | T16 (build) |

## Requirements

98 requirements: 32 covered, 62 MISSING, 4 manual.

| REQ | Requirement | Tickets (workstream) | Test or ui-flow criterion | Doc | Status | Change |
|---|---|---|---|---|---|---|
| REQ-1 | Gallery: David approves one real-app screenshot gallery, light and dark, of every changed screen before Manager-UI merges to main (replaces the A0 mockup gate and the three-variant gallery). | T16 (Final) | `scripts/ui-flow.sh crates/ui-driver/scenarios/manager-ui-gallery.yaml#GAL-APPROVED` | `docs/guide/roles.md#surfaces` | manual | replaced 2026-12-03 |
| REQ-2 | A1: field round-trip; old JSON without the field reads as None | T1 (MUI-0) | `cargo nextest run --workspace -E 'test(coordination_survives_sync_restart_and_legacy_field_updates)'` | `docs/guide/roles.md#project-coordination` | covered | carried |
| REQ-3 | A1: inference table: no role gives Off; a role with a chain gives Manager; explicit Off overrides an existing role | T2 (MUI-0) | `cargo nextest run --workspace -E 'test(project_coordination_inference_table)'` | `docs/guide/roles.md#project-coordination` | MISSING | carried; gap test added 2026-12-03 (T2) |
| REQ-4 | A1: the placeholder shows only for Manager or Coordinator | T1 (MUI-0) | `cargo nextest run --workspace -E 'test(placeholder_follows_the_project_coordination_mode)'` | `docs/guide/roles.md#project-coordination` | covered | carried |
| REQ-5 | A1: making an item a project adds no row | T1 (MUI-0) | `cargo nextest run --workspace -E 'test(an_item_with_a_manager_gets_a_role_row_and_no_placeholder_without_one)'` | `docs/guide/roles.md#project-coordination` | covered | carried |
| REQ-6 | A1: a template copy keeps the coordination field | T1 (MUI-0) | `cargo nextest run --workspace -E 'test(template_node_sets_coordination)'` | `docs/guide/roles.md#project-coordination` | covered | carried |
| REQ-7 | A1: an older peer's snapshot decodes | T2 (MUI-0) | `cargo nextest run --workspace -E 'test(older_peer_decodes_project_coordination_snapshot)'` | `docs/guide/roles.md#project-coordination` | MISSING | carried; gap test added 2026-12-03 (T2) |
| REQ-8 | A1: ui-flow: make a project gives no Manager row; pick Manager gives the placeholder; start gives the Manager row | T1 (MUI-0) | `scripts/ui-flow.sh crates/ui-driver/scenarios/roles-a1-project-coordination.yaml#all` | `docs/guide/roles.md#project-coordination` | covered | carried |
| REQ-9 | A2: policy: a Lead parent is allowed inside its scope and refused outside; a Coordinator parent is refused; depth 4 is refused; a third sub-role is refused; a fifth role in the project is refused at any depth | T1 (MUI-0) | `cargo nextest run --workspace -E 'test(lead_parent_allowed_in_scope_and_coordinator_parent_refused)'`<br>`cargo nextest run --workspace -E 'test(depth_four_is_refused)'`<br>`cargo nextest run --workspace -E 'test(third_sub_role_is_refused)'`<br>`cargo nextest run --workspace -E 'test(fifth_project_role_is_refused)'` | `docs/guide/roles.md#limits-and-completion` | covered | carried |
| REQ-10 | A2: deepest-role routing | T1 (MUI-0) | `cargo nextest run --workspace -E 'test(deepest_role_routing_picks_the_innermost_live_role)'` | `docs/guide/roles.md#hierarchy` | covered | carried |
| REQ-11 | A2: hand-off at depth 3 keeps role, parent and lease | T1 (MUI-0) | `cargo nextest run --workspace -E 'test(handoff_at_depth_three_keeps_role_parent_and_lease_shape)'` | `docs/guide/roles.md#coordinators` | covered | carried |
| REQ-12 | A2: archive before completion is refused for agents | T1 (MUI-0) | `cargo nextest run --workspace -E 'test(an_agent_cannot_archive_a_role_holder_before_its_item_completes)'` | `docs/guide/roles.md#limits-and-completion` | covered | carried |
| REQ-13 | A2: on completion, sub-roles re-parent and wakes move | T1 (MUI-0) | `cargo nextest run --workspace -E 'test(completion_reparents_sub_roles_and_workers_moves_wakes_and_tells_the_holder_once)'` | `docs/guide/roles.md#limits-and-completion` | covered | carried |
| REQ-14 | A2: a Coordinator launches workspace-write with its instructions | T1 (MUI-0) | `cargo nextest run --workspace -E 'test(a_coordinators_first_prompt_starts_with_its_instructions)'` | `docs/guide/roles.md#coordinators` | covered | carried |
| REQ-15 | A2: an older peer decodes a snapshot holding a Coordinator role and skips it | T1 (MUI-0) | `cargo nextest run --workspace -E 'test(snapshot_decode_keeps_a_coordinator_and_skips_an_unknown_kind)'` | `docs/guide/roles.md#coordinators` | covered | carried |
| REQ-16 | A2: a forwarded launch to an owner without COORDINATOR_ROLE_V1 is refused | T1 (MUI-0) | `cargo nextest run --workspace -E 'test(a_forwarded_coordinator_launch_needs_the_owners_coordinator_capability)'` | `docs/guide/roles.md#coordinators` | covered | carried |
| REQ-17 | A2: cargo nextest run --workspace passes, because rpc.rs changes | T1 (MUI-0) | `cargo nextest run --workspace` | `docs/guide/roles.md#coordinators` | covered | carried |
| REQ-18 | A2: ordinary-chat byte-identity test passes | T1 (MUI-0) | `cargo nextest run --workspace -E 'test(ordinary_launch_request_is_byte_identical_after_enabling_coordination)'`<br>`cargo nextest run --workspace -E 'test(an_ordinary_chat_launch_carries_no_role_text)'` | `docs/guide/roles.md#hierarchy` | covered | carried |
| REQ-19 | A3: combined row keeps child order; placeholder is not combined; other chats stay | T1 (MUI-0) | `cargo nextest run --workspace -E 'test(combined_role_folds_into_the_item_row_in_child_order)'`<br>`cargo nextest run --workspace -E 'test(a_placeholder_role_never_combines)'` | `docs/guide/roles.md#combining` | covered | carried |
| REQ-20 | A3: successor rebuild after a rotation, and the pin carries | T1 (MUI-0) | `cargo nextest run --workspace -E 'test(the_combined_row_follows_a_successor_and_the_pin_carries)'` | `docs/guide/roles.md#combining` | covered | carried |
| REQ-21 | A3: key resolution | T1 (MUI-0) | `cargo nextest run --workspace -E 'test(combined_row_keys_all_resolve_to_the_item_row)'` | `docs/guide/roles.md#combining` | covered | carried |
| REQ-22 | A3: setting off gives a separate role row as today | T2 (MUI-0) | `cargo nextest run --workspace -E 'test(setting_off_gives_separate_role_row)'` | `docs/guide/roles.md#combining` | MISSING | carried; gap test added 2026-12-03 (T2) |
| REQ-23 | A3: item roles get rows | T1 (MUI-0) | `cargo nextest run --workspace -E 'test(item_roles_get_rows)'`<br>`scripts/ui-flow.sh crates/ui-driver/scenarios/roles-a3-combined-rows.yaml#REQ-23`<br>`scripts/ui-flow.sh crates/ui-driver/scenarios/roles-a3-combined-rows.yaml#REQ-23.coordinator-row` | `docs/guide/roles.md#combining` | covered | carried; the a3 flow's second REQ-23 expect renamed REQ-23.coordinator-row (T4, 2026-12-03) |
| REQ-24 | A3: ui-flow: toggle the setting and the row combines; hand off a Manager and the row follows | T1 (MUI-0) | `scripts/ui-flow.sh crates/ui-driver/scenarios/roles-a3-combined-rows.yaml#all` | `docs/guide/roles.md#combining` | covered | carried |
| REQ-25 | A3: the outline with a combined Manager, an item Coordinator, a Lead, a pinned chat and plain chats is captured offscreen in light and dark for the gallery (replaces the light-only preview). | T4 (Lead 1), T16 (Final) | `scripts/ui-flow.sh crates/ui-driver/scenarios/manager-ui-gallery.yaml#GAL-1` | `docs/guide/roles.md#combining` | MISSING | replaced 2026-12-03 |
| REQ-26 | A3: the outline matches pick Outline C (left rail + label) in light and dark (replaces 'matches the A0 mockup'). | T4 (Lead 1) | `scripts/ui-flow.sh crates/ui-driver/scenarios/roles-outline-c.yaml#OUT-C-1` | `docs/guide/roles.md#outline` | covered | replaced 2026-12-03; T4 |
| REQ-27 | A4: the tab is present only when combined and on a role chat | T1 (MUI-0) | `cargo nextest run --workspace -E 'test(the_tab_is_present_for_a_role_chat_only)'`<br>`cargo nextest run --workspace -E 'test(the_combine_setting_off_removes_the_details_tab)'` | `docs/guide/roles.md#details-tab` | covered | carried |
| REQ-28 | A4: tab order and labels | T1 (MUI-0) | `cargo nextest run --workspace -E 'test(the_strip_reads_details_chat_team_in_that_order)'`<br>`cargo nextest run --workspace -E 'test(the_tab_orders_its_sections_as_the_plan_does)'` | `docs/guide/roles.md#details-tab` | covered | carried |
| REQ-29 | A4: the glyph opens the tab | T1 (MUI-0) | `cargo nextest run --workspace -E 'test(a_combined_role_rows_glyph_opens_the_role_chats_details_tab)'` | `docs/guide/roles.md#details-tab` | covered | carried |
| REQ-30 | A4: shared draft: editing in one shows in the other, and the discard guard fires once | T1 (MUI-0) | `cargo nextest run --workspace -E 'test(typing_in_one_surface_shows_in_the_other)'`<br>`cargo nextest run --workspace -E 'test(leaving_with_a_dirty_shared_draft_asks_once)'` | `docs/guide/roles.md#details-tab` | covered | carried |
| REQ-31 | A4: ui-flow: open a combined row, Details is active, change the status, resolve a Required Action from the tab | T1 (MUI-0) | `scripts/ui-flow.sh crates/ui-driver/scenarios/roles-a4-details-tab.yaml#all` | `docs/guide/roles.md#details-tab` | covered | carried |
| REQ-32 | A4: the Details tab is captured offscreen in light and dark for the gallery. | T6 (Lead 1), T16 (Final) | `scripts/ui-flow.sh crates/ui-driver/scenarios/manager-ui-gallery.yaml#GAL-3` | `docs/guide/roles.md#details-tab` | MISSING | replaced 2026-12-03 |
| REQ-33 | A4: the Details tab matches pick Details C (smart accordion with a connector role tree) in light and dark. | T6 (Lead 1) | `scripts/ui-flow.sh crates/ui-driver/scenarios/roles-a4-details-tab.yaml#DET-C-1` | `docs/guide/roles.md#details-tab` | covered | replaced 2026-12-03 |
| REQ-34 | A5: defaults equal today's look (pixel-equivalence test) | T1 (MUI-0) | `cargo nextest run --workspace -E 'test(role_colour_defaults_match_todays_look)'` | `docs/guide/roles.md#colours` | covered | carried |
| REQ-35 | A5: every key resolves in light and dark | T1 (MUI-0) | `cargo nextest run --workspace -E 'test(every_role_colour_key_resolves_in_light_and_dark)'` | `docs/guide/roles.md#colours` | covered | carried |
| REQ-36 | A5: malformed hex falls back | T1 (MUI-0) | `cargo nextest run --workspace -E 'test(malformed_role_colour_hex_falls_back)'` | `docs/guide/roles.md#colours` | covered | carried |
| REQ-37 | A5: distinctness test covers every role in the role list (Coordinator, Manager, Lead, Verifier, Reviewer, Worker) plus Pinned, in light and dark. | T7 (Lead 1) | `cargo nextest run --workspace -E 'test(role_colour_defaults_are_distinct)'` | `docs/guide/roles.md#colours` | covered | replaced 2026-12-03 |
| REQ-38 | A5: ui-flow: pick a Coordinator highlight preset and the row repaints; Reset restores the default | T1 (MUI-0) | `scripts/ui-flow.sh crates/ui-driver/scenarios/roles-a5-colours.yaml#all` | `docs/guide/roles.md#colours` | covered | carried |
| REQ-39 | A5: the Role colours section is captured offscreen in light and dark for the gallery. | T7 (Lead 1), T16 (Final) | `scripts/ui-flow.sh crates/ui-driver/scenarios/manager-ui-gallery.yaml#GAL-4` | `docs/guide/roles.md#colours` | MISSING | replaced 2026-12-03 |
| REQ-40 | A5: Role colours matches pick A (as built) extended to all six roles, in light and dark. | T7 (Lead 1) | `scripts/ui-flow.sh crates/ui-driver/scenarios/roles-a5-colours.yaml#COL-A-1` | `docs/guide/roles.md#colours` | covered | replaced 2026-12-03 |
| REQ-41 | A6: cargo nextest run --workspace and clippy green on a desktop slot (D-25 gate) at the exact Manager-UI release SHA; never on the laptop. | T17 (Final) | `cargo nextest run --workspace`<br>`cargo clippy --workspace --all-targets -- -D warnings` | `docs/changelog.d/manager-ui.md` | MISSING | replaced 2026-12-03 |
| REQ-42 | A6: byte-identity tests for ordinary chats pass at the release SHA | T17 (Final) | `cargo nextest run --workspace -E 'test(ordinary_launch_request_is_byte_identical_after_enabling_coordination)'`<br>`cargo nextest run --workspace -E 'test(an_ordinary_chat_launch_carries_no_role_text)'` | `docs/guide/roles.md#hierarchy` | covered | carried |
| REQ-43 | B1: enable gives a placeholder; disable runs completion steps and keeps the chain for re-enable | T9 (Lead 2) | `cargo nextest run --workspace -E 'test(space_manager_enable_placeholder_and_disable_keeps_chain)'` | `docs/guide/roles.md#space-manager` | MISSING | carried |
| REQ-44 | B1: authority reaches every chat in its Space and none in another; work_outline_admin works Space-wide; a bulk change over 10 items needs approval; a file-write tool is refused | T9 (Lead 2) | `cargo nextest run --workspace -E 'test(space_manager_authority_is_space_scoped_and_read_only)'` | `docs/guide/roles.md#space-manager` | MISSING | carried |
| REQ-45 | B1: it cannot start a Worker inside a coordinated project | T9 (Lead 2) | `cargo nextest run --workspace -E 'test(space_manager_cannot_start_worker_in_coordinated_project)'` | `docs/guide/roles.md#space-manager` | MISSING | carried |
| REQ-46 | B1: an older peer decodes the snapshot (the kind is skipped) | T9 (Lead 2) | `cargo nextest run --workspace -E 'test(older_peer_skips_space_manager_kind)'` | `docs/guide/roles.md#space-manager` | MISSING | carried |
| REQ-47 | B1: cargo nextest run --workspace passes | T9 (Lead 2) | `cargo nextest run --workspace` | `docs/guide/roles.md#space-manager` | MISSING | carried |
| REQ-48 | B2: instruction text snapshot | T10 (Lead 2) | `cargo nextest run --workspace -E 'test(space_manager_instruction_text_snapshot)'` | `docs/guide/roles.md#space-manager` | MISSING | carried |
| REQ-49 | B2: digest routing with and without a Space Manager | T10 (Lead 2) | `cargo nextest run --workspace -E 'test(digest_routing_with_and_without_space_manager)'` | `docs/guide/roles.md#space-manager` | MISSING | carried |
| REQ-50 | B2: a worker event never reaches the Space Manager | T10 (Lead 2) | `cargo nextest run --workspace -E 'test(worker_event_never_reaches_space_manager)'` | `docs/guide/roles.md#space-manager` | MISSING | carried |
| REQ-51 | B2: scripted engine test: two projects report digests and the Space Manager wakes once per batch | T10 (Lead 2) | `cargo nextest run --workspace -E 'test(space_manager_wakes_once_per_digest_batch)'` | `docs/guide/roles.md#space-manager` | MISSING | carried |
| REQ-52 | B3: model tests: Space row combine and placeholder | T11 (Lead 2) | `cargo nextest run --workspace -E 'test(space_row_combines_role_and_shows_placeholder)'` | `docs/guide/roles.md#space-manager` | MISSING | carried |
| REQ-53 | B3: ui-flow: enable, start, and the Details tab shows the Space status | T11 (Lead 2) | `scripts/ui-flow.sh crates/ui-driver/scenarios/roles-b3-space-manager-ui.yaml#all` | `docs/guide/roles.md#space-manager` | MISSING | carried |
| REQ-54 | B3: the Space Manager briefing and settings row are captured offscreen in light and dark for the gallery. | T11 (Lead 2), T16 (Final) | `scripts/ui-flow.sh crates/ui-driver/scenarios/manager-ui-gallery.yaml#GAL-7` | `docs/guide/roles.md#space-manager` | MISSING | replaced 2026-12-03 |
| REQ-55 | B3: the Space Manager UI matches pick C (morning briefing) in light and dark. | T11 (Lead 2) | `scripts/ui-flow.sh crates/ui-driver/scenarios/roles-b3-space-manager-ui.yaml#SM-C-1` | `docs/guide/roles.md#space-manager` | MISSING | replaced 2026-12-03 |
| REQ-56 | C1: migration: designated gives enabled; none gives disabled | T12 (Lead 3) | `cargo nextest run --workspace -E 'test(mast_manager_migration_maps_designation_to_enabled)'` | `docs/guide/roles.md#mast-manager` | MISSING | carried |
| REQ-57 | C1: old RPC names still work | T12 (Lead 3) | `cargo nextest run --workspace -E 'test(old_personal_assistant_rpc_names_still_work)'` | `docs/guide/roles.md#mast-manager` | MISSING | carried |
| REQ-58 | C1: disable removes authority at the next authenticate | T12 (Lead 3) | `cargo nextest run --workspace -E 'test(disable_removes_mast_manager_authority_on_next_authenticate)'` | `docs/guide/roles.md#mast-manager` | MISSING | carried |
| REQ-59 | C1: start creates a chat without a Space | T12 (Lead 3) | `cargo nextest run --workspace -E 'test(start_mast_manager_creates_chat_without_space)'` | `docs/guide/roles.md#mast-manager` | MISSING | carried |
| REQ-60 | C1: a hand-off keeps the designation and appends to chain | T12 (Lead 3) | `cargo nextest run --workspace -E 'test(handoff_keeps_mast_manager_designation)'` | `docs/guide/roles.md#mast-manager` | MISSING | carried |
| REQ-61 | C1: a scheduled-task designation still shows the latest run | T12 (Lead 3) | `cargo nextest run --workspace -E 'test(scheduled_designation_shows_latest_run)'` | `docs/guide/roles.md#mast-manager` | MISSING | carried |
| REQ-62 | C1: cargo nextest run --workspace passes | T12 (Lead 3) | `cargo nextest run --workspace` | `docs/guide/roles.md#mast-manager` | MISSING | carried |
| REQ-63 | C2: can send to a role holder in another Space | T13 (Lead 3) | `cargo nextest run --workspace -E 'test(mast_manager_sends_to_role_holder_in_other_space)'` | `docs/guide/roles.md#mast-manager` | MISSING | carried |
| REQ-64 | C2: refused when sending to a plain worker in another Space | T13 (Lead 3) | `cargo nextest run --workspace -E 'test(mast_manager_refused_for_plain_worker_in_other_space)'` | `docs/guide/roles.md#mast-manager` | MISSING | carried |
| REQ-65 | C2: digest routing with and without Space Managers | T13 (Lead 3) | `cargo nextest run --workspace -E 'test(mast_manager_digest_routing_with_and_without_space_managers)'` | `docs/guide/roles.md#mast-manager` | MISSING | carried |
| REQ-66 | C2: the propose-only path raises a Required Action | T13 (Lead 3) | `cargo nextest run --workspace -E 'test(mast_manager_propose_only_raises_required_action)'` | `docs/guide/roles.md#mast-manager` | MISSING | carried |
| REQ-67 | C2: ordinary chats are unchanged | T13 (Lead 3) | `cargo nextest run --workspace -E 'test(ordinary_chats_unchanged_by_mast_manager_authority)'` | `docs/guide/roles.md#mast-manager` | MISSING | carried |
| REQ-68 | C3: UI tests for the slot when enabled, disabled and with no chat | T14 (Lead 3) | `cargo nextest run --workspace -E 'test(mast_manager_slot_enabled_disabled_and_no_chat)'` | `docs/guide/roles.md#mast-manager` | MISSING | carried |
| REQ-69 | C3: ui-flow: toggle off, slot gone; toggle on, Start Mast Manager | T14 (Lead 3) | `scripts/ui-flow.sh crates/ui-driver/scenarios/roles-c3-mast-manager-ui.yaml#all` | `docs/guide/roles.md#mast-manager` | MISSING | carried |
| REQ-70 | C3: the Mast Manager slot and settings row are captured offscreen in light and dark for the gallery. | T14 (Lead 3), T16 (Final) | `scripts/ui-flow.sh crates/ui-driver/scenarios/manager-ui-gallery.yaml#GAL-8` | `docs/guide/roles.md#mast-manager` | MISSING | replaced 2026-12-03 |
| REQ-71 | C3: the Mast Manager UI matches pick A (same header slot) in light and dark. | T14 (Lead 3) | `scripts/ui-flow.sh crates/ui-driver/scenarios/roles-c3-mast-manager-ui.yaml#MM-A-1` | `docs/guide/roles.md#mast-manager` | MISSING | replaced 2026-12-03 |
| REQ-72 | Branch: all roles work (Part A, Space Manager, Mast Manager, engine and UI) is built on the single feature branch Manager-UI, pushed to origin after every merge into it. | T1 (MUI-0) | `manual:MUI-BR-1 git rev-parse Manager-UI == git rev-parse origin/Manager-UI after each merge` | `docs/plans/manager-ui-matrix.md#branch` | manual | new 2026-12-03 |
| REQ-73 | Release: Manager-UI merges to main once, as a single release taking the next 0.3.x version; no Release 1/Release 2 split. | T17 (Final) | `manual:MUI-REL-1 workspace version is the next 0.3.x at the release SHA and main gains exactly one merge of Manager-UI` | `docs/changelog.d/manager-ui.md` | manual | new 2026-12-03 |
| REQ-74 | Approved work is reused: A1 1782c673f, A2 0eff6fe2f + b67e3e18f (+ the re-parent fix once reviewed), A3 a683ce96f, A4 e0b10b356, A5 c92eafe81 and A7 work/roles-a7-integration are ancestors of Manager-UI and are not rebuilt. | T1 (MUI-0) | `manual:MUI-BR-2 git merge-base --is-ancestor <head> Manager-UI for each listed head` | `docs/plans/manager-ui-matrix.md#reused` | manual | new 2026-12-03 |
| REQ-75 | Variants: MAST_ROLES_VARIANT and every roles_variant() branch are removed; the chosen layouts are the only code path. | T2 (MUI-0) | `cargo nextest run --workspace -E 'test(no_roles_variant_switch_remains)'`<br>`manual:MUI-VAR-1 git grep -n MAST_ROLES_VARIANT -- crates is empty` | `docs/guide/roles.md#surfaces` | MISSING | new 2026-12-03 |
| REQ-76 | A3 post-pick: a hoisted pinned combined row under a collapsed ancestor keeps only its combined children. | T2 (MUI-0) | `cargo nextest run --workspace -E 'test(hoisted_pinned_combined_row_keeps_only_combined_kids)'` | `docs/guide/roles.md#combining` | MISSING | new 2026-12-03 |
| REQ-77 | A3 post-pick: the placeholder summary names Manager once, and row_kind_name gives coordinator for Coordinator roles. | T2 (MUI-0) | `cargo nextest run --workspace -E 'test(placeholder_summary_names_manager_once)'`<br>`cargo nextest run --workspace -E 'test(row_kind_name_names_coordinator)'` | `docs/guide/roles.md#combining` | MISSING | new 2026-12-03 |
| REQ-78 | A4 post-pick: only the chat-switch block of on_state_changed is guarded, and the Details header strip uses the colour of the role the active chat holds. | T2 (MUI-0) | `cargo nextest run --workspace -E 'test(state_change_guard_only_blocks_chat_switch)'`<br>`cargo nextest run --workspace -E 'test(details_header_strip_uses_active_role_colour)'` | `docs/guide/roles.md#details-tab` | MISSING | new 2026-12-03 |
| REQ-79 | A4 post-pick: roles-a4-details-tab.yaml opens the right pane explicitly and checks the Keep Editing / Discard guard and the Reports to line. | T2 (MUI-0) | `scripts/ui-flow.sh crates/ui-driver/scenarios/roles-a4-details-tab.yaml#DET-GUARD-1` | `docs/guide/roles.md#details-tab` | covered | new 2026-12-03 |
| REQ-80 | A5 post-pick: the default role colours raise no similar-highlight warning. | T2 (MUI-0) | `cargo nextest run --workspace -E 'test(default_role_colours_show_no_similar_highlight_warning)'` | `docs/guide/roles.md#colours` | covered | new 2026-12-03 |
| REQ-81 | Rename: "Item Manager" is called Lead everywhere in the UI, scenarios, guide and changelog; old stored colour keys still load. | T3 (MUI-0) | `cargo nextest run --workspace -E 'test(item_manager_colour_key_loads_as_lead)'`<br>`manual:MUI-REN-1 git grep -n 'Item Manager' -- crates docs/guide docs/changelog.d is empty` | `docs/guide/roles.md#roles` | MISSING | new 2026-12-03 |
| REQ-82 | Outline C: Coordinator, Manager and Lead rows draw a left rail and a text label in their role colour, as a partial strip, never a full-row tint. | T4 (Lead 1) | `cargo nextest run --workspace -E 'test(outline_role_rows_draw_rail_and_label)'`<br>`scripts/ui-flow.sh crates/ui-driver/scenarios/roles-outline-c.yaml#OUT-C-1` | `docs/guide/roles.md#outline` | covered | new 2026-12-03; T4 (light and dark flows; OUT-C-1.coordinator checks the Coordinator rail) |
| REQ-83 | Outline C: Reviewer and Verifier rows get a rail and label. | T4 (Lead 1) | `cargo nextest run --workspace -E 'test(reviewer_and_verifier_rows_draw_rail_and_label)'`<br>`scripts/ui-flow.sh crates/ui-driver/scenarios/roles-outline-c.yaml#OUT-C-2` | `docs/guide/roles.md#outline` | covered | new 2026-12-03; T4 |
| REQ-84 | Outline C: Worker rows stay plain by default and get a rail only when the Worker colour is turned on. | T4 (Lead 1), T7 (Lead 1) | `cargo nextest run --workspace -E 'test(worker_rows_plain_unless_worker_colour_enabled)'`<br>`scripts/ui-flow.sh crates/ui-driver/scenarios/roles-outline-c.yaml#OUT-C-3` | `docs/guide/roles.md#outline` | covered | new 2026-12-03; T4 |
| REQ-85 | Pinned rows keep the pinned accent colour; a role rail never replaces it. | T4 (Lead 1) | `cargo nextest run --workspace -E 'test(pinned_row_keeps_accent_with_role_rail)'`<br>`scripts/ui-flow.sh crates/ui-driver/scenarios/roles-outline-c.yaml#OUT-C-4` | `docs/guide/roles.md#colours` | covered | new 2026-12-03; T4 |
| REQ-86 | Set Role C: Set Manager / Coordinator / Lead opens a quick popover anchored to the row (role cards and reports-to chain), replacing the dialog; Esc and an outside click dismiss it. | T5 (Lead 1) | `cargo nextest run --workspace -E 'test(set_role_popover_anchors_to_row)'`<br>`cargo nextest run --workspace -E 'test(set_role_popover_dismisses_on_escape_and_outside_click)'` | `docs/guide/roles.md#set-role` | covered | new 2026-12-03; T5 |
| REQ-87 | Set Role C ui-flow: right-click an item, Set Role, pick Coordinator; the row shows the Coordinator rail; pick Lead under it; the popover reports refusal reasons inline. | T5 (Lead 1) | `scripts/ui-flow.sh crates/ui-driver/scenarios/roles-set-role-c.yaml#SR-C-1`<br>`scripts/ui-flow.sh crates/ui-driver/scenarios/roles-set-role-c.yaml#SR-C-2`<br>`scripts/ui-flow.sh crates/ui-driver/scenarios/roles-set-role-c.yaml#SR-C-3` | `docs/guide/roles.md#set-role` | covered | new 2026-12-03; T5 (the Coordinator rail has no row selector: checked on the SR-C-2 storyboard frame; light and dark flows) |
| REQ-88 | Details C: the Details tab is an accordion; sections needing attention (open Required Actions, blocked or failing status) open, the rest collapse, and user toggles persist per item. | T6 (Lead 1) | `cargo nextest run --workspace -E 'test(details_accordion_opens_sections_needing_attention)'`<br>`cargo nextest run --workspace -E 'test(details_accordion_toggle_persists_per_item)'`<br>`cargo nextest run --workspace -E 'test(tab_expand_collapse_and_reveal_use_the_tabs_own_keys)'`<br>`cargo nextest run --workspace -E 'test(past_attention_episodes_are_pruned)'` | `docs/guide/roles.md#details-tab` | covered | new 2026-12-03 |
| REQ-89 | Details C: the role tree is a connector tree (Manager, Leads, Coordinators, Reviewers, Verifiers to depth 3), each node in its role colour. | T6 (Lead 1) | `cargo nextest run --workspace -E 'test(details_role_tree_draws_connectors_to_depth_three)'`<br>`scripts/ui-flow.sh crates/ui-driver/scenarios/roles-a4-details-tab.yaml#DET-C-3` | `docs/guide/roles.md#details-tab` | covered | new 2026-12-03 |
| REQ-90 | Role colours A: the section lists every role in the model's role list (Coordinator, Manager, Lead, Verifier, Reviewer, Worker) plus Pinned, each with presets and Reset in light and dark. | T7 (Lead 1) | `cargo nextest run --workspace -E 'test(role_colours_section_lists_every_role)'`<br>`scripts/ui-flow.sh crates/ui-driver/scenarios/roles-a5-colours.yaml#COL-A-2` | `docs/guide/roles.md#colours` | covered | new 2026-12-03 |
| REQ-91 | Role colours A: the Worker colour is off by default and can be turned on. | T7 (Lead 1) | `cargo nextest run --workspace -E 'test(worker_colour_off_by_default_and_toggles)'`<br>`scripts/ui-flow.sh crates/ui-driver/scenarios/roles-a5-colours.yaml#COL-A-3` | `docs/guide/roles.md#colours` | covered | new 2026-12-03 |
| REQ-92 | Coordination picker B: the project's coordination is chosen from three role cards (Off, Manager, Coordinator), each saying what it starts; the choice persists and the placeholder rule is unchanged. | T8 (Lead 1) | `cargo nextest run --workspace -E 'test(coordination_picker_shows_three_role_cards)'`<br>`scripts/ui-flow.sh crates/ui-driver/scenarios/roles-a1-project-coordination.yaml#CP-B-1`<br>`scripts/ui-flow.sh crates/ui-driver/scenarios/roles-a1-project-coordination.yaml#CP-B-2` | `docs/guide/roles.md#project-coordination` | covered | new 2026-12-03; on work/mui-t8-coordination-picker |
| REQ-93 | Space Manager C: the Space Manager Details page is a morning briefing: a written summary of the Space status and numbered asks for David, built from the Space status artifact. | T11 (Lead 2) | `cargo nextest run --workspace -E 'test(space_manager_briefing_renders_summary_and_numbered_asks)'`<br>`scripts/ui-flow.sh crates/ui-driver/scenarios/roles-b3-space-manager-ui.yaml#SM-C-2` | `docs/guide/roles.md#space-manager` | MISSING | new 2026-12-03 |
| REQ-94 | Mast Manager A: the Mast Manager uses the existing header slot; disabled, it shows nothing but its Settings toggle. | T14 (Lead 3) | `cargo nextest run --workspace -E 'test(mast_manager_uses_existing_header_slot)'`<br>`cargo nextest run --workspace -E 'test(disabled_mast_manager_shows_only_settings_toggle)'` | `docs/guide/roles.md#mast-manager` | MISSING | new 2026-12-03 |
| REQ-95 | Gallery coverage: the real-app gallery captures, light and dark, the outline (GAL-1), Set Role popover (GAL-2), Details accordion (GAL-3), Role colours (GAL-4), Coordination picker (GAL-5), Lead labels (GAL-6), Space Manager briefing (GAL-7), Mast Manager slot (GAL-8), Space and Mast Manager settings rows (GAL-9) and the Worker colour on (GAL-10). | T16 (Final) | `scripts/ui-flow.sh crates/ui-driver/scenarios/manager-ui-gallery.yaml#GAL-1..10` | `docs/guide/roles.md#surfaces` | MISSING | new 2026-12-03 |
| REQ-96 | Docs: docs/guide/roles.md documents all six roles, the Lead name, the outline rails, Set Role, Details, colours, the coordination picker, the Space Manager and the Mast Manager; orchestrating.md and docs/mcp.md link it; DECISIONS.md records the picks. | T15 (Final) | `manual:MUI-DOC-1 every docRequirements anchor in this plan resolves in docs/guide/roles.md` | `docs/guide/roles.md#roles`<br>`docs/design/roles/DECISIONS.md` | MISSING | new 2026-12-03 |
| REQ-97 | Changelog: one release fragment docs/changelog.d/manager-ui.md replaces roles-a1..a5 and describes the release. | T15 (Final) | `manual:MUI-DOC-2 docs/changelog.d/manager-ui.md exists and roles-a1..a5.md are folded into it` | `docs/changelog.d/manager-ui.md` | MISSING | new 2026-12-03 |
| REQ-98 | Manager-UI carries the quota-reservation fix (87d701e30 via origin/swarm-fix), required in every release by D-44; checked at the final gate. | T1 (MUI-0) | `manual:MUI-QF-1 git merge-base --is-ancestor 87d701e30 <gated head>`<br>`cargo nextest run --workspace -E 'test(a_reservation_inside_the_settle_still_counts_after_a_fresh_reading)'`<br>`cargo nextest run --workspace -E 'test(a_reservation_older_than_the_settle_is_not_counted_again_after_a_fresh_reading)'`<br>`cargo nextest run --workspace -E 'test(an_overridden_claim_starts_a_capped_provider_without_a_reservation)'`<br>`cargo nextest run --workspace -E 'test(an_overridden_launch_is_never_rerouted_off_its_capped_provider)'`<br>`cargo nextest run --workspace -E 'test(an_overridden_chat_is_admitted_and_the_providers_own_error_reaches_it_unchanged)'`<br>`cargo nextest run --workspace -E 'test(the_capped_note_never_shows_a_total_above_a_full_window)'` | `docs/plans/manager-ui-matrix.md#reused` | MISSING | new 2026-12-03 |

<a id="a2-failure-matrix"></a>
## A2 failure matrix (carried by reference)

Rows 1–22 of [roles-a2-failure-matrix.md](../internal/roles-a2-failure-matrix.md) carry over unchanged. They are covered by REQ-9..18 and REQ-74 (heads reused), and their named tests must stay green at the release SHA (REQ-41). Rows 20–21 also depend on the A2 nit commit b67e3e18f and the re-parent fix, which T1 merges.

| A2 rows | Plan REQs |
|---|---|
| 1, 2, 18 replay and restart | REQ-13, REQ-74 |
| 3, 4 stale or missing references | REQ-10, REQ-74 |
| 5, 22 older peer | REQ-15, REQ-16 |
| 6, 8, 16, 21 counts and caps | REQ-9 |
| 7, 9, 17 hand-off | REQ-11, REQ-13 |
| 10 completion with open sub-roles | REQ-13 |
| 11, 20 archive refusal | REQ-12 |
| 12 reach | REQ-9, REQ-74 |
| 13 Coordinator children | REQ-9 |
| 14 budget carving | REQ-9, REQ-74 |
| 15 ordinary chats | REQ-18, REQ-42 |
| 19 deepest-role routing | REQ-10 |

## Resolved question

> [!question] Q-1 · Does Manager-UI also carry the quota-reservation fix 87d701e30?
> blocking: false
> blocks: T1
> status: resolved
> decision: Yes. Manager-UI carries 87d701e30, and every future release must too (D-44). T1 merges it; REQ-98 checks it.

Answered by David on 2026-12-03.
